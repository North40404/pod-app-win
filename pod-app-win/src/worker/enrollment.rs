//! 新设备入网（M2）：手机作为老设备批准桌面新设备。
//!
//! 只含 `impl Worker` 方法块；命令/事件/进度类型定义在 `worker.rs`。
//!
//! # 触发
//!
//! [`Worker::handle_login`] 在**手工登录 + 密码非空**时调用 `Core::login_password`；若返回
//! `LoginOutcome::DeviceNotRegistered`，转入 [`Worker::handle_new_device_enrollment`]：
//!
//! 1. `Core::begin_device_enrollment(accountId, password)` → `EnrollmentPending`
//!    （设备名由服务端按平台分配；UI 展示完整 16 位指纹等待老设备批准）；
//! 2. 主循环 [`Worker::tick_enrollment`] 每约 2 秒 `poll_device_enrollment(requestId)`：
//!    - `pending` → 继续等；
//!    - `approved` → `complete_device_enrollment(requestId)` → `AuthOutcome` →
//!      [`Worker::complete_authentication`]（既有密钥落盘/SSE/同步/`Authenticated` 收尾）；
//!    - `rejected`/`expired`/`invalidated` → [`WorkerEvent::EnrollmentEnded`]；
//!    - 404 `device_request_not_found` → 按终态处理；
//! 3. `UiCommand::CancelEnrollment`（UI 同时 `WorkerHandle::request_cancel` 打断在途轮询）→
//!    `Core::cancel_device_enrollment(requestId)`（仅本地）→ `Ended{Cancelled}` → 登录表单。
//!
//! # 取消/超时/失败策略
//!
//! - `begin` 用 `cancelable=false`：避免 future 在 HTTP 途中被 drop 导致 core 来不及回滚刚
//!   暂存的设备密钥（没有 requestId 可清理）；若用户此前已点取消，`begin` 返回后立刻本地取消。
//! - 轮询/complete 可取消（`request_cancel` 25ms 内打断）；取消后调用 `cancel_device_enrollment`
//!   清理 core 内存记录与暂存密钥。
//! - 连续可重试失败（Transport / 5xx / 401 / 单次超时）≤ [`ENROLLMENT_MAX_CONSECUTIVE_FAILURES`]
//!   次：保留 core 的 pending 记录（`begin` 幂等，重试会继续**同一指纹**的请求）；达到上限则
//!   `Ended{Failed}` 回登录页，用户重新点「连接并登录」可继续/重试。
//! - 429 按 `details.retryAfterMs` 退避后继续（不计失败次数）。
//! - 等待总时长 ≥ [`ENROLLMENT_MAX_WAIT`] → `Ended{Expired}`（服务端 pending TTL 10 分钟）。

use super::*;

use pod_core::runtime::DeviceEnrollmentInfo;
use pod_core::runtime::enrollment::{
    STATE_APPROVED, STATE_EXPIRED, STATE_INVALIDATED, STATE_PENDING, STATE_REJECTED,
};

/// worker 内部的新设备入网进度（不持久化；`requestToken` 只在 core 内存）。
pub(super) struct EnrollmentProgress {
    /// begin 返回并展示给 UI 的快照（轮询回填后更新）。
    pub(super) pending: EnrollmentPending,
    /// 本次等待开始时刻（总上限 [`ENROLLMENT_MAX_WAIT`]）。
    pub(super) started: Instant,
    /// 下一次轮询时刻（`Instant::now() >= next_poll_at` 才轮询）。
    pub(super) next_poll_at: Instant,
    /// 连续可重试失败计数（成功轮询清零）。
    pub(super) consecutive_failures: u32,
}

impl Worker {
    /// 手工登录遇到 `DeviceNotRegistered`（本机无可用设备密钥）→ 发起新设备入网并进入等待。
    ///
    /// 调用前 `handle_login` 已完成 `/info` 闸门与 `configure_server`，且状态为 `Authenticating`；
    /// 设备名不再上送（服务端按平台分配默认名，poll 回填）。
    pub(super) fn handle_new_device_enrollment(&mut self, account_id: &str, password: &str) {
        let timeout = self.config.command_timeout;
        let poll = self.config.cancel_poll;

        // begin 前记录「未落盘暂存密钥」基线：若 begin 被超时/退出中断（future 被 drop，core
        // 来不及回滚刚暂存的密钥），只清理本次新增的孤儿密钥（保留此前 pending 在用的暂存密钥，
        // 否则 `persist_unsaved` 可能把孤儿与正确密钥一并写同一账号文件、后写覆盖）。
        let unsaved_baseline = self.key_store.unsaved_key_ids();

        self.state_signal(
            StateSignal::CredentialsSent,
            Some("正在发起新设备入网…".to_owned()),
        );
        let outcome = {
            let Some(core) = self.core.as_mut() else {
                self.finish_login_failure(
                    LoginMode::Manual,
                    "本地内核不可用：无法发起新设备入网（见动态页错误，可重试打开）".to_owned(),
                );
                return;
            };
            // cancelable=false：见模块文档「取消/超时/失败策略」。
            run_op(
                &self.net,
                &self.signal,
                timeout,
                poll,
                false,
                core.begin_device_enrollment(account_id, password),
            )
        };
        let cancelled = self.signal.cancelled();
        self.signal.clear_cancel();

        match outcome {
            Ok(Ok(info)) => {
                if cancelled {
                    // begin 已创建服务端 pending：立刻本地取消（服务端记录保留至 TTL/被拒）。
                    if let Some(core) = self.core.as_mut() {
                        core.cancel_device_enrollment(&info.request_id);
                    }
                    // 防御：若取消后仍有本次新增的未落盘密钥（理论上 core 已删），一并清理。
                    self.cleanup_enrollment_orphans(&unsaved_baseline);
                    self.finish_login_failure(
                        LoginMode::Manual,
                        "已取消发起新设备入网（老设备上的待批准记录可能仍会保留，可等待其自动过期）。"
                            .to_owned(),
                    );
                    return;
                }
                let pending = EnrollmentPending {
                    request_id: info.request_id.clone(),
                    device_id: info.device_id.clone(),
                    device_name: info.device_name.clone(),
                    fingerprint: info.fingerprint.clone(),
                    account_id: pod_core::crypto::normalize_account_id(account_id)
                        .unwrap_or_else(|| account_id.trim().to_owned()),
                    expires_at: info.expires_at,
                };
                crate::info!(
                    "worker",
                    "新设备入网 pending 已创建（request={}，device={}，fingerprint={}，account={}；等待老设备批准）",
                    pending.request_id,
                    pending.device_id,
                    pending.fingerprint,
                    mask_account_id(&pending.account_id)
                );
                let now = Instant::now();
                self.enrollment = Some(EnrollmentProgress {
                    pending: pending.clone(),
                    started: now,
                    next_poll_at: now + self.config.enrollment_poll,
                    consecutive_failures: 0,
                });
                self.emit(WorkerEvent::EnrollmentPending(pending));
                self.state_signal(
                    StateSignal::CredentialsSent,
                    Some("等待老设备批准…".to_owned()),
                );
            }
            Ok(Err(error)) => {
                let text = enrollment_begin_failure_text(&error);
                crate::warn!(
                    "worker",
                    "新设备入网发起失败（account={}）：{text}",
                    mask_account_id(account_id)
                );
                // core 失败路径已回滚暂存密钥；这里防御性清理本次新增的未落盘孤儿记录。
                self.cleanup_enrollment_orphans(&unsaved_baseline);
                self.finish_login_failure(LoginMode::Manual, text);
            }
            Err(Interrupt::Cancelled) => {
                // begin 在途时取消不会打断它（cancelable=false）；这里只作兜底。
                self.cleanup_enrollment_orphans(&unsaved_baseline);
                self.finish_login_failure(LoginMode::Manual, "已取消发起新设备入网".to_owned());
            }
            Err(Interrupt::Timeout) => {
                // future 被 drop：core 不会回滚刚暂存的设备密钥 → 清理本次新增的孤儿记录。
                self.cleanup_enrollment_orphans(&unsaved_baseline);
                self.finish_login_failure(
                    LoginMode::Manual,
                    format!(
                        "发起新设备入网超时（{COMMAND_TIMEOUT_SECONDS}s）：网络不可用或服务端无响应，请重试"
                    ),
                );
            }
            Err(Interrupt::Shutdown) => {
                // 应用退出：不再发事件；`finish` 会停内核。清理本次 begin 新增的孤儿暂存密钥。
                self.cleanup_enrollment_orphans(&unsaved_baseline);
            }
        }
    }

    /// 新设备入网 begin 被中断后：只清理本次新增（不在 `baseline` 基线里）的未落盘暂存密钥。
    fn cleanup_enrollment_orphans(&mut self, baseline: &[String]) {
        let discarded = self.key_store.discard_unsaved_except(baseline);
        if discarded > 0 {
            crate::info!(
                "worker",
                "新设备入网 begin 被中断：清理本次新增的孤儿暂存密钥 {discarded} 条（未落盘）"
            );
        }
    }

    /// 主循环调用：到点轮询一次入网状态（未在等待/未到点则立即返回）。
    ///
    /// 在 worker 线程上执行网络请求（`run_op` 带 10s 上限 + 取消/退出中断），UI 线程不阻塞。
    pub(super) fn tick_enrollment(&mut self) {
        let Some(progress) = self.enrollment.as_ref() else {
            return;
        };
        if Instant::now() < progress.next_poll_at {
            return;
        }
        if progress.started.elapsed() >= ENROLLMENT_MAX_WAIT {
            self.finish_enrollment(
                EnrollmentOutcome::Expired,
                format!(
                    "等待老设备批准超时（已超过 {} 分钟）。请返回登录页后重新点击「连接并登录」重新发起入网。",
                    ENROLLMENT_MAX_WAIT.as_secs() / 60
                ),
                false,
            );
            return;
        }
        let request_id = progress.pending.request_id.clone();
        let timeout = self.config.command_timeout;
        let poll = self.config.cancel_poll;
        let outcome = {
            let Some(core) = self.core.as_mut() else {
                self.finish_enrollment(
                    EnrollmentOutcome::Failed,
                    enrollment_failed_message("本地内核不可用"),
                    false,
                );
                return;
            };
            run_op(
                &self.net,
                &self.signal,
                timeout,
                poll,
                true,
                core.poll_device_enrollment(&request_id),
            )
        };
        match outcome {
            Ok(Ok(info)) => {
                // 成功轮询清零连续失败计数（中间偶发一次网络失败不累计到上限）。
                if let Some(progress) = self.enrollment.as_mut() {
                    progress.consecutive_failures = 0;
                }
                self.on_enrollment_polled(info);
            }
            Ok(Err(error)) => self.on_enrollment_error(&error, false),
            Err(Interrupt::Cancelled) => {
                // 轮询在途时用户点了「取消等待」（request_cancel 打断了本次 poll）。
                self.finish_enrollment(
                    EnrollmentOutcome::Cancelled,
                    enrollment_outcome_message(EnrollmentOutcome::Cancelled),
                    true,
                );
            }
            Err(Interrupt::Shutdown) => self.cancel_enrollment_silently(),
            Err(Interrupt::Timeout) => self.enrollment_transient_failure(&format!(
                "查询批准状态超时（{COMMAND_TIMEOUT_SECONDS}s）"
            )),
        }
    }

    /// 取消等待（`UiCommand::CancelEnrollment`）：仅本地取消 pending，回登录页。
    pub(super) fn handle_cancel_enrollment(&mut self) {
        if self.enrollment.is_none() {
            return;
        }
        self.finish_enrollment(
            EnrollmentOutcome::Cancelled,
            enrollment_outcome_message(EnrollmentOutcome::Cancelled),
            true,
        );
    }

    /// 一次成功轮询 → 按服务端 `state` 分支（pending/approved/终态/未知）。
    fn on_enrollment_polled(&mut self, info: DeviceEnrollmentInfo) {
        match info.state.as_str() {
            STATE_PENDING => {
                self.apply_enrollment_info(info);
                self.enrollment_wait_next();
            }
            STATE_APPROVED => {
                self.apply_enrollment_info(info);
                self.complete_enrollment();
            }
            STATE_REJECTED => self.finish_enrollment(
                EnrollmentOutcome::Rejected,
                enrollment_outcome_message(EnrollmentOutcome::Rejected),
                false,
            ),
            STATE_EXPIRED => self.finish_enrollment(
                EnrollmentOutcome::Expired,
                enrollment_outcome_message(EnrollmentOutcome::Expired),
                false,
            ),
            STATE_INVALIDATED => self.finish_enrollment(
                EnrollmentOutcome::Invalidated,
                enrollment_outcome_message(EnrollmentOutcome::Invalidated),
                false,
            ),
            other => {
                // 未知 state：保持等待（不自动 complete；服务端升级/灰度时保守处理）。
                crate::warn!(
                    "worker",
                    "新设备入网轮询返回未知状态 {other:?}：继续等待下一轮"
                );
                self.apply_enrollment_info(info);
                self.enrollment_wait_next();
            }
        }
    }

    /// 老设备已批准 → `Core::complete_device_enrollment`（poll 确认 → 挑战登录 → commit_auth）。
    ///
    /// 成功后走既有 [`Self::complete_authentication`]：落盘设备密钥/会话记录、`Authenticated`、
    /// SSE、首次同步；**不**重复 begin、**不**生成新 key（入网密钥在 begin 时已生成并暂存）。
    fn complete_enrollment(&mut self) {
        let Some(request_id) = self
            .enrollment
            .as_ref()
            .map(|progress| progress.pending.request_id.clone())
        else {
            return;
        };
        let timeout = self.config.command_timeout;
        let poll = self.config.cancel_poll;
        let outcome = {
            let Some(core) = self.core.as_mut() else {
                self.finish_enrollment(
                    EnrollmentOutcome::Failed,
                    enrollment_failed_message("本地内核不可用"),
                    false,
                );
                return;
            };
            run_op(
                &self.net,
                &self.signal,
                timeout,
                poll,
                true,
                core.complete_device_enrollment(&request_id),
            )
        };
        match outcome {
            Ok(Ok(auth_outcome)) => {
                self.enrollment = None;
                self.signal.clear_cancel();
                let auth = auth_info(auth_outcome);
                crate::info!(
                    "worker",
                    "新设备入网完成（老设备已批准；account={}，device={}）",
                    mask_account_id(&auth.account_id),
                    auth.device_id
                );
                self.complete_authentication(auth, LoginMode::Manual);
            }
            Ok(Err(error)) => self.on_enrollment_error(&error, true),
            Err(Interrupt::Cancelled) => {
                self.finish_enrollment(
                    EnrollmentOutcome::Cancelled,
                    enrollment_outcome_message(EnrollmentOutcome::Cancelled),
                    true,
                );
            }
            Err(Interrupt::Shutdown) => self.cancel_enrollment_silently(),
            Err(Interrupt::Timeout) => {
                self.enrollment_transient_failure(&format!(
                    "完成入网超时（{COMMAND_TIMEOUT_SECONDS}s）"
                ));
            }
        }
    }

    /// 轮询/complete 的 `CoreError` 分类：终态 → 结束；可重试 → 计数/退避；其余 → 失败。
    fn on_enrollment_error(&mut self, error: &CoreError, during_complete: bool) {
        match error {
            CoreError::Protocol {
                status: 404, code, ..
            } if code == codes::DEVICE_REQUEST_NOT_FOUND => {
                // 404 按终态处理（core 已清记录 + 暂存密钥）。
                self.finish_enrollment(
                    EnrollmentOutcome::NotFound,
                    enrollment_outcome_message(EnrollmentOutcome::NotFound),
                    false,
                );
            }
            CoreError::Protocol { code, details, .. }
                if code == codes::DEVICE_REQUEST_ALREADY_RESOLVED =>
            {
                let reason = details
                    .as_deref()
                    .and_then(|details| details.reason.as_deref())
                    .unwrap_or_default();
                let outcome = match reason {
                    "rejected" => EnrollmentOutcome::Rejected,
                    "expired" => EnrollmentOutcome::Expired,
                    "invalidated" => EnrollmentOutcome::Invalidated,
                    _ => EnrollmentOutcome::Failed,
                };
                let message = if outcome == EnrollmentOutcome::Failed {
                    enrollment_failed_message(&format!("入网请求已终结（{reason}）"))
                } else {
                    enrollment_outcome_message(outcome)
                };
                self.finish_enrollment(outcome, message, false);
            }
            CoreError::Protocol { code, .. }
                if during_complete && code == codes::REQUEST_NOT_PENDING =>
            {
                // 竞态：poll 刚看到 approved，complete 复核时服务端仍说 pending → 回等待下一轮。
                crate::info!(
                    "worker",
                    "新设备入网 complete 时服务端仍为 pending：继续等待下一轮轮询"
                );
                self.enrollment_wait_next();
            }
            CoreError::Protocol {
                status: 429,
                code,
                details,
                ..
            } => {
                // 限流：按服务端 retryAfterMs 退避后继续（不计失败次数；总上限仍由 tick 检查）。
                let wait_ms = retry_after_ms(details.as_deref()).unwrap_or(2_000);
                let wait = Duration::from_millis(
                    u64::try_from(wait_ms).unwrap_or(2_000).clamp(500, 60_000),
                );
                crate::warn!(
                    "worker",
                    "新设备入网轮询被限流（{code}）：等待 {} ms 后继续",
                    wait.as_millis()
                );
                if let Some(progress) = self.enrollment.as_mut() {
                    progress.next_poll_at = Instant::now() + wait;
                }
            }
            CoreError::Protocol {
                status, retryable, ..
            } if *retryable || *status == 401 => {
                // 5xx / 401（如 approved 后挑战登录暂未通过）等：保留 pending，计数重试。
                self.enrollment_transient_failure(&error.to_string());
            }
            CoreError::Transport { .. } => self.enrollment_transient_failure(&error.to_string()),
            other => self.finish_enrollment(
                EnrollmentOutcome::Failed,
                enrollment_failed_message(&other.to_string()),
                false,
            ),
        }
    }

    /// 可重试失败：计数并安排下一次轮询；达到上限 → `Ended{Failed}`（保留 core pending 可重试）。
    fn enrollment_transient_failure(&mut self, detail: &str) {
        let Some(progress) = self.enrollment.as_mut() else {
            return;
        };
        progress.consecutive_failures = progress.consecutive_failures.saturating_add(1);
        let failures = progress.consecutive_failures;
        progress.next_poll_at = Instant::now() + self.config.enrollment_poll;
        crate::warn!(
            "worker",
            "新设备入网轮询失败第 {failures}/{ENROLLMENT_MAX_CONSECUTIVE_FAILURES} 次（保留 pending，可重试）：{detail}"
        );
        if failures >= ENROLLMENT_MAX_CONSECUTIVE_FAILURES {
            self.finish_enrollment(
                EnrollmentOutcome::Failed,
                enrollment_failed_message(detail),
                false,
            );
        }
    }

    /// 安排下一次轮询（约 2 秒后）。
    fn enrollment_wait_next(&mut self) {
        let poll = self.config.enrollment_poll;
        if let Some(progress) = self.enrollment.as_mut() {
            progress.next_poll_at = Instant::now() + poll;
        }
    }

    /// 把服务端回填的 deviceId/deviceName/fingerprint/expiresAt 同步到快照；
    /// 有变化时重发 `EnrollmentPending` 让等待面板刷新（UI 保留原 started_at）。
    fn apply_enrollment_info(&mut self, info: DeviceEnrollmentInfo) {
        let Some(progress) = self.enrollment.as_mut() else {
            return;
        };
        let changed = progress.pending.device_id != info.device_id
            || progress.pending.device_name != info.device_name
            || progress.pending.fingerprint != info.fingerprint
            || progress.pending.expires_at != info.expires_at;
        if !changed {
            return;
        }
        progress.pending.device_id = info.device_id;
        progress.pending.device_name = info.device_name;
        progress.pending.fingerprint = info.fingerprint;
        progress.pending.expires_at = info.expires_at;
        let pending = progress.pending.clone();
        self.emit(WorkerEvent::EnrollmentPending(pending));
    }

    /// 结束等待：清进度 → 可选本地取消 pending → `EnrollmentEnded` → 状态回 `Idle`。
    ///
    /// `cancel_local=true` 仅用于「取消等待」：`Core::cancel_device_enrollment` 只删本地记录/
    /// 暂存密钥，**不向服务端撤销**（老设备侧可能仍看到 pending，直到其拒绝或 TTL 过期）。
    fn finish_enrollment(
        &mut self,
        outcome: EnrollmentOutcome,
        message: String,
        cancel_local: bool,
    ) {
        let Some(progress) = self.enrollment.take() else {
            return;
        };
        if cancel_local && let Some(core) = self.core.as_mut() {
            core.cancel_device_enrollment(&progress.pending.request_id);
        }
        self.signal.clear_cancel();
        crate::info!(
            "worker",
            "新设备入网结束（outcome={outcome:?}，request={}，device={}，account={}；本地取消={cancel_local}）",
            progress.pending.request_id,
            progress.pending.device_id,
            mask_account_id(&progress.pending.account_id)
        );
        self.emit(WorkerEvent::EnrollmentEnded { outcome, message });
        self.state_signal(StateSignal::Reset, Some(ConnState::Idle.label().to_owned()));
    }

    /// 静默中止入网（应用退出/内核重启）：只本地取消 pending，不发事件。
    pub(super) fn cancel_enrollment_silently(&mut self) {
        if let Some(progress) = self.enrollment.take() {
            if let Some(core) = self.core.as_mut() {
                core.cancel_device_enrollment(&progress.pending.request_id);
            }
            crate::info!(
                "worker",
                "新设备入网已中止（应用退出/内核重启；仅本地取消 pending，request={}）",
                progress.pending.request_id
            );
        }
    }
}

// ======================================================================
// 文案（纯函数，便于单测；UI 原样展示 `EnrollmentEnded.message`）
// ======================================================================

/// 新设备入网「发起（begin）」失败文案（错密码 401 / 限流 429 / 本机绑定其它账号 NotReady）。
///
/// 返回 `AuthFailed` 走既有登录失败展示路径。
pub(crate) fn enrollment_begin_failure_text(error: &CoreError) -> String {
    match error {
        CoreError::Protocol {
            status: 401, code, ..
        } if code == codes::INVALID_CREDENTIALS => {
            "无法发起新设备入网：账号 ID 或密码不正确（invalid_credentials）。\
             请核对账号 ID 与密码后重试（连续失败可能触发限流）。"
                .to_owned()
        }
        CoreError::Protocol {
            status: 429,
            code,
            details,
            ..
        } => {
            let wait = retry_after_hint(details.as_deref());
            format!("无法发起新设备入网：尝试过于频繁（{code}），{wait}")
        }
        CoreError::NotReady { reason } => format!(
            "无法发起新设备入网：{reason}。请改用本机已绑定的账号登录；若要在这台设备上使用其它账号，\
             请先清空本机数据后重试（登录页注册被拒面板 / 设置 → 账号与设备）。"
        ),
        other => format!("无法发起新设备入网：{other}"),
    }
}

/// 固定类别的入网结束提示（取消/拒绝/过期/作废/404）。
pub(crate) fn enrollment_outcome_message(outcome: EnrollmentOutcome) -> String {
    match outcome {
        EnrollmentOutcome::Cancelled => "已取消等待老设备批准。本机已放弃本次入网请求；\
             老设备上的待批准记录可能仍会保留，可让对方点「拒绝」或等待其自动过期。"
            .to_owned(),
        EnrollmentOutcome::Rejected => "老设备拒绝了本次入网请求。\
             请返回登录页后重新点击「连接并登录」重新发起入网。"
            .to_owned(),
        EnrollmentOutcome::Expired => "入网请求已过期（老设备未在有效期内批准）。\
             请返回登录页后重新点击「连接并登录」重新发起入网。"
            .to_owned(),
        EnrollmentOutcome::Invalidated => "入网请求已作废（可能因为账号被找回或设备被吊销）。\
             请返回登录页后重新点击「连接并登录」重新发起入网。"
            .to_owned(),
        EnrollmentOutcome::NotFound => "入网请求已不存在（可能已被拒绝、过期或服务端已清理）。\
             请返回登录页后重新点击「连接并登录」重新发起入网。"
            .to_owned(),
        EnrollmentOutcome::Failed => "等待老设备批准失败。\
             请返回登录页后重试。"
            .to_owned(),
    }
}

/// 网络/超时/其它失败的提示（带 detail + 重试路径）。
///
/// 注意：达到重试上限时 core 的 pending 记录仍保留（未本地取消）——重新点「连接并登录」时
/// `begin_device_enrollment` 幂等返回同一请求（同一指纹），可继续等待或重试 complete。
pub(crate) fn enrollment_failed_message(detail: &str) -> String {
    format!(
        "等待老设备批准失败：{detail}。请返回登录页后重试——若待批准请求仍有效，\
         重新点击「连接并登录」会继续同一请求（同一指纹）。"
    )
}
