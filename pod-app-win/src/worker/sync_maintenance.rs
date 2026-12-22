//! H1 S2：Windows sync-maintenance（backfill + warm-start）薄适配器。
//!
//! 设计：tmp/pod-app-android/m4/post-release/backfill-warm-start-scheduler-design-v0.md
//! v0.1.1 §3 + §6。全部队列/合并/deferred/轮次/尝试/退避/warm 候选/hint/foreground/
//! anti-starvation/terminal/stale/online gate/epoch 由 core SyncMaintenanceScheduler 决定；
//! 本模块只做：
//! - 触发映射（BackfillNeeded / ConnectionChanged / SyncStateChanged / refresh 成功 / auth）；
//! - pendingWarmStarts → WarmCandidate 快照、active conversation → foreground hint；
//! - 用 host 单调 now_ms 调 next_action，按 action 调既有 Core API，再带 report 时刻 now_ms 报告；
//! - effects → 既有 Notice / log / active reload；一个 job 取到后必 report（超时/取消也报告）；
//! - wake_at_ms → worker 主循环的等待时间（不忙轮询、离线/未登录不消费）。
//!
//! 不读 DB 水位、不算 gap/窗口阈值、不写持久状态；旧 host 队列与重试常量已删除。

use pod_core::runtime::{
    BackfillDeferReason, BackfillFailReason, BackfillOutcome, SyncAction, SyncEffect,
    SyncFailureFacts, SyncFailureKind, SyncJobKind, SyncSchedulerConfig, SyncTrigger,
    WarmCandidate, WarmStartOutcome,
};

use super::*;

/// 一次 pump 最多执行的 sync action 数（单 lane 的防饿死预算；到点后把 wake 设为立即）。
/// 正常情况下一批 gap / 一轮 warm 远小于此值。
const MAX_SYNC_ACTIONS_PER_TURN: u32 = 64;

/// WorkerConfig 的兼容默认值：策略常量只在 core（SyncSchedulerConfig::default()）。
pub(super) fn default_backfill_max_attempts() -> u32 {
    SyncSchedulerConfig::default().backfill_max_attempts
}

/// WorkerConfig 的兼容默认退避（core 默认 500/1000ms）。
pub(super) fn default_backfill_backoff() -> [Duration; 2] {
    let retry = SyncSchedulerConfig::default().backfill_retry_ms;
    [
        Duration::from_millis(retry[0]),
        Duration::from_millis(retry[1]),
    ]
}

/// 从 Windows 兼容 WorkerConfig 构造 core scheduler 配置（次数/退避可覆盖；其它取 core 默认）。
pub(super) fn scheduler_config_for_worker(config: &WorkerConfig) -> SyncSchedulerConfig {
    SyncSchedulerConfig {
        backfill_max_attempts: config.backfill_max_attempts.max(1),
        backfill_retry_ms: [
            u64::try_from(config.backfill_backoff[0].as_millis()).unwrap_or(u64::MAX),
            u64::try_from(config.backfill_backoff[1].as_millis()).unwrap_or(u64::MAX),
        ],
        ..SyncSchedulerConfig::default()
    }
}

fn timeout_failure_facts() -> SyncFailureFacts {
    SyncFailureFacts {
        kind: SyncFailureKind::Transport,
        http_status: None,
        retryable: Some(true),
        code: Some("timeout".to_owned()),
    }
}

fn cancelled_failure_facts() -> SyncFailureFacts {
    SyncFailureFacts {
        kind: SyncFailureKind::Cancelled,
        http_status: None,
        retryable: Some(false),
        code: Some("cancelled".to_owned()),
    }
}

fn code_suffix(code: &Option<String>) -> String {
    code.as_deref()
        .filter(|value| !value.is_empty())
        .map(|value| format!("（{value}）"))
        .unwrap_or_default()
}

fn backfill_deferred_notice(
    conversation_id: &str,
    reason: BackfillDeferReason,
    code: &Option<String>,
) -> Option<String> {
    match reason {
        BackfillDeferReason::RetryExhausted => Some(format!(
            "消息补拉失败：会话 {conversation_id} 重试已用尽{}，请稍后重试或刷新会话列表",
            code_suffix(code)
        )),
        BackfillDeferReason::Incomplete => Some(format!(
            "消息补拉未完成：会话 {conversation_id} 已续调最大轮数仍未覆盖缺口{}，请稍后重试或刷新会话列表",
            code_suffix(code)
        )),
        BackfillDeferReason::NoProgress => Some(format!(
            "消息补拉失败：会话 {conversation_id} 服务端未返回新的消息{}，请稍后重试或刷新会话列表",
            code_suffix(code)
        )),
        BackfillDeferReason::NotReady => None,
        BackfillDeferReason::Cancelled => None,
    }
}

fn backfill_failed_notice(
    conversation_id: &str,
    reason: BackfillFailReason,
    code: &Option<String>,
) -> String {
    match reason {
        BackfillFailReason::NotFound => format!(
            "消息补拉失败：会话 {conversation_id} 不存在或已删除（404）{}",
            code_suffix(code)
        ),
        BackfillFailReason::Fatal => {
            if let Some(code) = code.as_deref().filter(|value| !value.is_empty()) {
                format!("消息补拉失败：{code}")
            } else {
                "消息补拉失败：请稍后重试或刷新会话列表".to_owned()
            }
        }
    }
}

impl Worker {
    /// host 单调毫秒：生产 = 启动起经过毫秒；测试可注入 now 而不睡真实时间。
    pub(super) fn sync_now_ms(&self) -> u64 {
        #[cfg(test)]
        if let Some(now_ms) = self.sync_test_now_ms {
            return now_ms;
        }
        u64::try_from(self.sync_clock_origin.elapsed().as_millis()).unwrap_or(u64::MAX)
    }

    #[cfg(test)]
    pub(super) fn sync_set_test_now_ms(&mut self, now_ms: u64) {
        self.sync_test_now_ms = Some(now_ms);
    }

    /// host gate：只有已登录 + 连接处于可实时收发（ConnState::Online）才消费 next/wake。
    pub(super) fn sync_maintenance_active(&self) -> bool {
        self.logged_in && self.state.is_online() && self.core.is_some()
    }

    /// 读取 core pendingWarmStarts 并更新 scheduler 候选快照；失败不得用旧快照回填。
    pub(super) fn sync_refresh_warm_candidates(&mut self) -> bool {
        let pending = match self.core.as_ref() {
            Some(core) => core.pending_warm_starts(),
            None => return false,
        };
        match pending {
            Ok(rows) => {
                let candidates: Vec<WarmCandidate> = rows
                    .into_iter()
                    .map(|row| WarmCandidate {
                        conversation_id: row.conversation_id,
                        generation: row.generation,
                    })
                    .collect();
                self.sync_scheduler.update_warm_candidates(&candidates);
                true
            }
            Err(error) => {
                crate::warn!("worker", "读取 pending warm-start 失败：{error}");
                false
            }
        }
    }

    /// 普通 trigger：交给 core，刷新候选快照，清 wake 以便本次 pump 立即选下一个 action。
    pub(super) fn sync_trigger(&mut self, trigger: SyncTrigger) {
        self.sync_scheduler.on_trigger(trigger);
        let _ = self.sync_refresh_warm_candidates();
        self.sync_wake_at_ms = None;
    }

    /// 登录成功顺序（R6）：reset 后 → 刷新 candidates → AuthSucceeded →（若已在线）Online。
    pub(super) fn sync_auth_succeeded(&mut self) {
        let _ = self.sync_refresh_warm_candidates();
        self.sync_scheduler.on_trigger(SyncTrigger::AuthSucceeded);
        if self.state.is_online() {
            self.sync_scheduler.on_trigger(SyncTrigger::Online);
        }
        self.sync_wake_at_ms = None;
    }

    /// 结构同步/SyncStateChanged 进入 Online：首次进 Online 时开 gate；再映射对应 trigger。
    pub(super) fn sync_note_online(&mut self, trigger: SyncTrigger) {
        if !self.logged_in {
            return;
        }
        if !self.sync_scheduler.is_online() {
            self.sync_scheduler.on_trigger(SyncTrigger::Online);
        }
        self.sync_scheduler.on_trigger(trigger);
        let _ = self.sync_refresh_warm_candidates();
        self.sync_wake_at_ms = None;
    }

    /// host 收到 core BackfillNeeded：只转发给 scheduler（不建本地 queue/策略）。
    pub(super) fn sync_enqueue_backfill(
        &mut self,
        conversation_id: &str,
        after_seq: i64,
        until_seq: i64,
    ) {
        self.sync_scheduler
            .enqueue_backfill(conversation_id, after_seq, until_seq);
        self.sync_wake_at_ms = None;
    }

    /// active conversation 变化：Windows 只传 active/foreground（Q14）。
    pub(super) fn sync_hint_foreground(&mut self, conversation_id: &str) {
        self.sync_scheduler.hint_warm_start(conversation_id, true);
        self.sync_wake_at_ms = None;
    }

    /// 主循环/pump 末调用（旧 warm 也是每 pump 扫描）：先刷新 candidate 快照，再让 core
    /// 按 now_ms 决定是否 action（未到 retry_at/wake 时 next_action 自己返回 None，不消费）。
    /// 这样 ConversationsChanged/空批 poll 静默出现的 warm_pending 会被发现；wake_at 仍由
    /// 主循环缩短 recv_timeout。
    pub(super) fn process_sync_maintenance_if_due(&mut self) {
        if !self.sync_maintenance_active() {
            return;
        }
        self.process_sync_maintenance();
    }

    /// 单 lane 执行循环：next_action → 调现有 Core API → 带 report 时刻 now_ms 报告 → effects。
    /// 同一时刻 repeat until None/wake 或预算用尽；离开时把 wake_at_ms 留给主循环 timer。
    pub(super) fn process_sync_maintenance(&mut self) {
        if !self.sync_maintenance_active() {
            return;
        }
        let mut remaining = MAX_SYNC_ACTIONS_PER_TURN;
        loop {
            if self.signal.shutdown() {
                self.sync_wake_at_ms = None;
                return;
            }
            if remaining == 0 {
                self.sync_wake_at_ms = Some(self.sync_now_ms());
                return;
            }
            // 每次选 action 前刷新 pendingWarmStarts 快照（report 后也从下一轮循环顶部刷新）。
            if !self.sync_refresh_warm_candidates() {
                self.sync_wake_at_ms = None;
                return;
            }
            let poll = self.sync_scheduler.next_action(self.sync_now_ms());
            let Some(action) = poll.action else {
                self.sync_wake_at_ms = poll.wake_at_ms;
                return;
            };
            self.sync_wake_at_ms = None;
            remaining = remaining.saturating_sub(1);
            let job_id = action.job_id;
            let effects = match action.kind {
                SyncJobKind::Backfill => {
                    let result = self.execute_sync_backfill(&action);
                    let now_ms = self.sync_now_ms();
                    self.sync_scheduler.report_backfill(job_id, now_ms, result)
                }
                SyncJobKind::WarmStart => {
                    let result = self.execute_sync_warm(&action);
                    let now_ms = self.sync_now_ms();
                    self.sync_scheduler.report_warm(job_id, now_ms, result)
                }
            };
            self.sync_apply_effects(effects);
            if self.signal.shutdown() {
                self.sync_wake_at_ms = None;
                return;
            }
        }
    }

    /// 执行一个 Backfill action；任何路径（含超时/取消）都返回可 report 的 result/facts。
    fn execute_sync_backfill(
        &mut self,
        action: &SyncAction,
    ) -> Result<BackfillOutcome, SyncFailureFacts> {
        let outcome = {
            let Some(core) = self.core.as_mut() else {
                return Err(cancelled_failure_facts());
            };
            run_op(
                &self.net,
                &self.signal,
                self.config.command_timeout,
                self.config.cancel_poll,
                false,
                core.backfill_conversation(
                    &action.conversation_id,
                    action.after_seq,
                    action.until_seq,
                    action.limit,
                ),
            )
        };
        match outcome {
            Ok(Ok(outcome)) => Ok(outcome),
            Ok(Err(error)) => Err(SyncFailureFacts::from_core_error(&error)),
            Err(Interrupt::Timeout) => Err(timeout_failure_facts()),
            Err(Interrupt::Cancelled | Interrupt::Shutdown) => Err(cancelled_failure_facts()),
        }
    }

    /// 执行一个 WarmStart action；同样 try/finally 必 report。
    fn execute_sync_warm(
        &mut self,
        action: &SyncAction,
    ) -> Result<WarmStartOutcome, SyncFailureFacts> {
        let outcome = {
            let Some(core) = self.core.as_mut() else {
                return Err(cancelled_failure_facts());
            };
            run_op(
                &self.net,
                &self.signal,
                self.config.command_timeout,
                self.config.cancel_poll,
                false,
                core.warm_start_conversation(&action.conversation_id),
            )
        };
        match outcome {
            Ok(Ok(outcome)) => Ok(outcome),
            Ok(Err(error)) => Err(SyncFailureFacts::from_core_error(&error)),
            Err(Interrupt::Timeout) => Err(timeout_failure_facts()),
            Err(Interrupt::Cancelled | Interrupt::Shutdown) => Err(cancelled_failure_facts()),
        }
    }

    /// effects → 既有 Notice / log / active reload（不改 scheduler/queue）。
    fn sync_apply_effects(&mut self, effects: Vec<SyncEffect>) {
        for effect in effects {
            match effect {
                SyncEffect::BackfillCompleted {
                    conversation_id,
                    rounds,
                    fetched,
                    applied,
                    last_seq,
                } => {
                    crate::info!(
                        "worker",
                        "消息补拉完成（会话 {conversation_id}：rounds={rounds} fetched={fetched} applied={applied} lastSeq={last_seq}）"
                    );
                }
                SyncEffect::BackfillDeferred {
                    conversation_id,
                    reason,
                    code,
                } => {
                    if let Some(notice) = backfill_deferred_notice(&conversation_id, reason, &code)
                    {
                        crate::warn!(
                            "worker",
                            "消息补拉 deferred（会话 {conversation_id}，reason={reason:?}，code={code:?}）"
                        );
                        self.emit(WorkerEvent::Notice(notice));
                    } else {
                        // NotReady/Cancelled：统一静默 deferred（无 Notice/Error/重试 timer）。
                        crate::info!(
                            "worker",
                            "消息补拉静默 deferred（会话 {conversation_id}，reason={reason:?}，code={code:?}）"
                        );
                    }
                }
                SyncEffect::BackfillFailed {
                    conversation_id,
                    reason,
                    code,
                } => {
                    let notice = backfill_failed_notice(&conversation_id, reason, &code);
                    crate::warn!(
                        "worker",
                        "消息补拉失败（会话 {conversation_id}，reason={reason:?}，code={code:?}）：{notice}"
                    );
                    self.emit(WorkerEvent::Notice(notice));
                }
                SyncEffect::WarmCompleted {
                    conversation_id,
                    fetched,
                    applied,
                    last_seq,
                } => {
                    crate::info!(
                        "worker",
                        "warm-start 完成（{conversation_id}）：fetched={fetched} applied={applied} lastSeq={last_seq}"
                    );
                    // 当前会话被 warm 成功后：复用本地最新页通路重发 Messages（只读本地）。
                    if self.active_conversation.as_deref() == Some(conversation_id.as_str())
                        && let Some(view_id) = self.active_view
                    {
                        self.handle_load_messages(view_id, &conversation_id);
                    }
                }
                SyncEffect::WarmStale {
                    conversation_id,
                    generation,
                } => {
                    crate::info!(
                        "worker",
                        "warm-start stale（{conversation_id}，generation={generation}）"
                    );
                }
                SyncEffect::WarmFailed {
                    conversation_id,
                    generation,
                    attempt,
                    retry_after_ms,
                    code,
                } => {
                    crate::warn!(
                        "worker",
                        "warm-start 暂时失败（{conversation_id}，generation={generation}，attempt={attempt}，retryAfter={retry_after_ms}ms，code={code:?}）"
                    );
                }
                SyncEffect::WarmTerminal {
                    conversation_id,
                    generation,
                    code,
                } => {
                    crate::warn!(
                        "worker",
                        "warm-start 终态（{conversation_id}，generation={generation}，code={code:?}）：同 (conversation, generation) 不再自动重试，仅日志"
                    );
                }
                SyncEffect::AuthRequired { conversation_id } => {
                    // 不弹 Notice/Error：core 已记网络错误并会发 AuthRequired；下一轮 pump 走既有认证失效路径。
                    crate::info!(
                        "worker",
                        "同步维护遇到认证失效（{conversation_id}）：交由既有 AuthRequired 路径处理"
                    );
                }
            }
        }
    }

    /// 清掉 host 侧 warm 活动会话/调度状态 + 群联系人状态（登录/登出/核心重开时）。
    pub(super) fn reset_warm_start_state(&mut self) {
        self.active_conversation = None;
        self.active_view = None;
        self.sync_scheduler.reset();
        self.sync_wake_at_ms = None;
        self.reset_group_contact_state();
    }
}
