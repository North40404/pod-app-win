//! FLOW-PERF-01：把会等网络的命令从 worker 主循环解耦。
//!
//! 背景：worker 单线程持有 `Core`；旧实现 `dispatch → run_op → net.block_on(...)` 会把
//! 线程停住最长 10s（15s 兜底 RefreshSync、MarkRead 上报、Send HTTP 等），期间
//! `LoadMessages` 等纯本地命令只能在命令队列里等。
//!
//! 现在：worker 只做「本地准备（`begin_*`）」与「结果应用（`finish_*`）」两段短操作；
//! HTTP 用克隆出来的 `ApiClient`（共享 `AuthSession`）在同一个 worker 网络 runtime 的
//! 独立 task 上 await，完成后把带 `epoch`/`request_id` 的 [`NetJobOutcome`] 发回；
//! `run` 每轮非阻塞 `poll_net_jobs()` 后应用。命令队列与本地事件泵不再被网络等待阻塞。
//!
//! 语义保持：
//! - 结果回执仍带命令入队时的 epoch（D-02）与全局 request id，UI 的 epoch 过滤不变；
//! - 过期 epoch 的结果直接丢弃（不应用、不发事件；不再可能用旧请求的 401 清掉新会话）；
//! - 超时/取消/退出仍走 `guard()`：`command_timeout` 是同一个 deadline（RefreshSync 的
//!   两步 `/sync` → `/conversations` 共用一个 task+一个 deadline，与原 `run_op` 包裹
//!   组合 future 时一致）；
//! - 中断/Cancelled 的文案与既有分支相同；
//! - 仍然只有 worker 线程能改 `Core`（网络 task 只拿 `ApiClient` 克隆，不碰 Core）。

use std::time::Instant;

use pod_core::net::SyncResponse;
use pod_core::protocol::types::{ConversationListResponse, SendMessageResponse};
use pod_core::runtime::core::SendAttempt;
use pod_core::runtime::message_context::{MessageContextFetchOutcome, MessageContextHandle};

use super::*;

/// task-117：LoadMessageContext 整段 guard 预算。core fetch 最多两次串行 GET，
/// 每次受 `HttpSettings.request_timeout`（默认 `DEFAULT_REQUEST_TIMEOUT` 30s）约束；
/// 取 `max(command_timeout, 2×per_request + 2s)`，避免旧 10s guard 在 6s+5s 合法慢请求
/// 完成前打断而丢弃 before 页（after 真超时会由 core 返回 AfterError → before-only partial）。
pub(super) fn message_context_guard_budget(
    command_timeout: Duration,
    request_timeout: Option<Duration>,
) -> Duration {
    let per_request = request_timeout.unwrap_or(pod_core::config::DEFAULT_REQUEST_TIMEOUT);
    let total = per_request + per_request + Duration::from_secs(2);
    command_timeout.max(total)
}

/// 一次网络任务的最终回执（`guard` 包装：外为中断，内为业务结果）。
pub(super) type Guarded<T> = Result<Result<T, CoreError>, Interrupt>;

/// 整个刷新流水线（`/sync` → `/conversations`）的 Guarded 结果（一个 task、一个 deadline）。
pub(super) type RefreshGuarded = Result<
    (
        Result<SyncResponse, CoreError>,
        Result<ConversationListResponse, CoreError>,
    ),
    Interrupt,
>;

/// 发送类命令的两种回执形态（Send → SendSettled；RetrySend → RetrySettled）。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum SendJobKind {
    /// `UiCommand::Send`。
    Send,
    /// `UiCommand::RetrySend`。
    Retry,
}

/// 网络 task → worker 主循环的完成回执（std mpsc，非阻塞轮询）。
pub(super) enum NetJobOutcome {
    /// 一次 RefreshSync（`/sync` + `/conversations` 两段共用 deadline）的结果。
    Refresh {
        epoch: u64,
        request_id: u64,
        token: u64,
        local_rev: i64,
        outcome: RefreshGuarded,
    },
    /// 发送/重试的响应。
    Send {
        epoch: u64,
        request_id: u64,
        kind: SendJobKind,
        client_msg_id: String,
        outcome: Guarded<SendMessageResponse>,
    },
    /// H5：窗口外引用上下文（锁外 fetch 完成回 worker 短锁 finish）。
    MessageContext {
        epoch: u64,
        request_id: u64,
        view_id: ConversationId,
        target_message_id: String,
        target_seq: i64,
        handle: MessageContextHandle,
        outcome: Guarded<MessageContextFetchOutcome>,
    },
    /// 已读上报的响应。
    MarkRead {
        epoch: u64,
        request_id: u64,
        view_id: ConversationId,
        read_seq: i64,
        outcome: Guarded<()>,
    },
}

impl Worker {
    /// 主循环每轮调用：非阻塞处理已完成的异步网络任务。
    ///
    /// 放在命令排空之后、`pump_core_events` 之前（与附件下载结果同一位置）；结果最迟
    /// 一个 `tick`（默认 40ms）内被应用。
    pub(super) fn poll_net_jobs(&mut self) {
        while let Ok(outcome) = self.net_rx.try_recv() {
            self.apply_net_job(outcome);
        }
    }

    fn apply_net_job(&mut self, outcome: NetJobOutcome) {
        match outcome {
            NetJobOutcome::Refresh {
                epoch,
                request_id,
                token,
                local_rev,
                outcome,
            } => self.apply_refresh_outcome(epoch, request_id, token, local_rev, outcome),
            NetJobOutcome::Send {
                epoch,
                request_id,
                kind,
                client_msg_id,
                outcome,
            } => self.apply_send_outcome(epoch, request_id, kind, client_msg_id, outcome),
            NetJobOutcome::MarkRead {
                epoch,
                request_id,
                view_id,
                read_seq,
                outcome,
            } => self.apply_mark_read_outcome(epoch, request_id, view_id, read_seq, outcome),
            NetJobOutcome::MessageContext {
                epoch,
                request_id,
                view_id,
                target_message_id,
                target_seq,
                handle,
                outcome,
            } => self.apply_message_context_outcome(
                epoch,
                request_id,
                view_id,
                target_message_id,
                target_seq,
                &handle,
                outcome,
            ),
        }
    }

    /// 刷新流水线结束（成功/失败/中断）后清在途标记。
    pub(super) fn reset_sync_in_flight(&mut self) {
        self.sync_in_flight = false;
    }

    /// 结构同步成功：与原 `run_sync` 的 `Ok((Ok(rev), Ok(conversations)))` 分支一致。
    fn finish_sync_ok(&mut self, rev: i64, conversations: Vec<pod_core::db::Conversation>) {
        self.state_signal(
            StateSignal::SyncSucceeded,
            Some(format!(
                "已连接（rev {rev}，{} 个会话）",
                conversations.len()
            )),
        );
        // H1：结构同步成功进入 Online：开 gate + RefreshSucceeded（promote deferred / 清 suppressed）。
        self.sync_note_online(pod_core::runtime::SyncTrigger::RefreshSucceeded);
        self.send_conversations_snapshot();
        self.reset_sync_in_flight();
        self.pump_core_events();
    }

    /// 结构同步失败（含业务错误）：与原 `Ok((sync, conversations))` 的非全成功分支一致。
    fn finish_sync_error(&mut self, error: String) {
        self.emit(WorkerEvent::SyncFailed(error.clone()));
        self.state_signal(StateSignal::SyncFailed, Some(format!("同步失败：{error}")));
        self.send_conversations_snapshot();
        self.reset_sync_in_flight();
        self.pump_core_events();
    }

    /// 结构同步被超时/取消/退出打断：与原 `Err(interrupt)` 分支一致（不发会话快照）。
    fn finish_sync_interrupt(&mut self, interrupt: Interrupt) {
        let error = interrupt_text(interrupt, "结构同步");
        self.emit(WorkerEvent::SyncFailed(error.clone()));
        self.state_signal(StateSignal::SyncFailed, Some(error));
        self.reset_sync_in_flight();
        self.pump_core_events();
    }

    fn apply_refresh_outcome(
        &mut self,
        epoch: u64,
        request_id: u64,
        token: u64,
        local_rev: i64,
        outcome: RefreshGuarded,
    ) {
        // 过期（被新的刷新流水线取代/旧会话 epoch）→ 丢弃，不应用。
        if !self.sync_in_flight || token != self.sync_token || epoch != self.signal.session_epoch()
        {
            return;
        }
        self.event_epoch = epoch;
        self.event_request_id = request_id;
        match outcome {
            Err(interrupt) => self.finish_sync_interrupt(interrupt),
            Ok((sync_result, conversations_result)) => {
                // 完整 `/conversations` 响应里的活跃 group（含本机隐藏）→ 联系人群聊栏过滤依据；
                // 不用本地 hidden 判断（解散后 core 也只置 hidden，没有 deleted 字段）。
                if let Ok(response) = &conversations_result
                    && response.next_cursor.is_none()
                {
                    let ids: std::collections::HashSet<String> = response
                        .conversations
                        .iter()
                        .filter(|conversation| {
                            conversation.conversation_type
                                == pod_core::protocol::types::ConversationType::Group
                        })
                        .map(|conversation| conversation.conversation_id.clone())
                        .collect();
                    self.active_group_ids = Some(ids);
                }
                let Some(core) = self.core.as_mut() else {
                    self.finish_sync_error("本地内核不可用".to_owned());
                    self.event_request_id = 0;
                    return;
                };
                // 与原 run_sync 的 await 之后顺序完全一致：先应 /sync，再应 /conversations。
                let sync = core.finish_refresh_sync(local_rev, sync_result);
                let conversations = core.finish_refresh_conversations(conversations_result);
                match (sync, conversations) {
                    (Ok(rev), Ok(conversations)) => self.finish_sync_ok(rev, conversations),
                    (sync, conversations) => {
                        let error = sync
                            .err()
                            .or_else(|| conversations.err())
                            .map_or_else(|| "未知错误".to_owned(), |error| error.to_string());
                        self.finish_sync_error(error);
                    }
                }
            }
        }
        self.event_request_id = 0;
    }

    /// 异步发送任务：把 `prepare_send` 得到的 Network 结果投到网络 runtime。
    pub(super) fn spawn_send_job(
        &mut self,
        kind: SendJobKind,
        client_msg_id: String,
        attempt: SendAttempt,
    ) {
        let SendAttempt::Network {
            client,
            conversation_id,
            request,
        } = attempt
        else {
            return;
        };
        let epoch = self.event_epoch;
        let request_id = self.event_request_id;
        let deadline = Instant::now() + self.config.command_timeout;
        let tx = self.net_tx.clone();
        let signal = Arc::clone(&self.signal);
        let poll = self.config.cancel_poll;
        self.net.spawn(async move {
            let outcome = guard(
                client.send_message(&conversation_id, &request),
                deadline,
                &signal,
                true,
                poll,
            )
            .await;
            let _ = tx.send(NetJobOutcome::Send {
                epoch,
                request_id,
                kind,
                client_msg_id,
                outcome,
            });
        });
    }

    /// H5：LoadMessageContext begin → 独立 net task（fetch 不占 worker 主循环）→ 结果回主循环。
    pub(super) fn handle_load_message_context(
        &mut self,
        view_id: ConversationId,
        protocol_id: String,
        target_message_id: String,
        target_seq: i64,
        limit: u32,
    ) {
        let begin = match self.core.as_ref() {
            Some(core) => {
                core.begin_message_context(&protocol_id, &target_message_id, target_seq, limit)
            }
            None => {
                self.emit(WorkerEvent::MessageContextFailed {
                    view_id,
                    target_message_id,
                    target_seq,
                    error: "本地内核不可用".to_owned(),
                });
                return;
            }
        };
        let handle = match begin {
            Ok(handle) => handle,
            Err(error) => {
                self.emit(WorkerEvent::MessageContextFailed {
                    view_id,
                    target_message_id,
                    target_seq,
                    error: format!("{error}"),
                });
                return;
            }
        };
        let epoch = self.event_epoch;
        let request_id = self.event_request_id;
        // task-117：context 是 before+after 两个串行 GET（每请求最大 request_timeout，
        // default 30s），不能沿用单次命令 10s 的整段 guard——否则合法慢 after 的 before
        // 页会被 Interrupt::Timeout 整体丢弃。guard 预算 >= 2×单请求 + 2s slack。
        let deadline = Instant::now()
            + message_context_guard_budget(
                self.config.command_timeout,
                self.config.http.request_timeout,
            );
        let tx = self.net_tx.clone();
        let signal = Arc::clone(&self.signal);
        let poll = self.config.cancel_poll;
        self.net.spawn(async move {
            // fetch() 自身返回 MessageContextFetchOutcome；guard 只负责超时/取消/退出。
            let outcome = guard(handle.fetch(), deadline, &signal, true, poll)
                .await
                .map(Ok::<MessageContextFetchOutcome, CoreError>);
            let _ = tx.send(NetJobOutcome::MessageContext {
                epoch,
                request_id,
                view_id,
                target_message_id,
                target_seq,
                handle,
                outcome,
            });
        });
    }

    /// H5：context fetch 回包 → 短锁 finish → MessageContextLoaded/Failed（不写 DB、
    /// 不发普通事件；AuthRequired 例外由 core.finish 走 note_net_error 后 pump 转发）。
    #[allow(clippy::too_many_arguments)]
    fn apply_message_context_outcome(
        &mut self,
        epoch: u64,
        request_id: u64,
        view_id: ConversationId,
        target_message_id: String,
        target_seq: i64,
        handle: &MessageContextHandle,
        outcome: Guarded<MessageContextFetchOutcome>,
    ) {
        if epoch != self.signal.session_epoch() {
            // 旧登录代次结果直接丢弃（不打开 jump、不发事件、不触发 401 清理）。
            return;
        }
        self.event_epoch = epoch;
        self.event_request_id = request_id;
        let failure = |worker: &mut Worker, error: String| {
            worker.emit(WorkerEvent::MessageContextFailed {
                view_id,
                target_message_id: target_message_id.clone(),
                target_seq,
                error,
            });
        };
        let fetch_outcome = match outcome {
            Ok(Ok(outcome)) => outcome,
            Ok(Err(error)) => {
                failure(self, format!("{error}"));
                self.event_request_id = 0;
                return;
            }
            Err(interrupt) => {
                failure(self, interrupt_text(interrupt, "加载引用原文"));
                self.event_request_id = 0;
                return;
            }
        };
        let window = match self.core.as_mut() {
            Some(core) => core.finish_message_context(handle, fetch_outcome),
            None => Err(pod_core::error::CoreError::NotReady {
                reason: "本地内核不可用".to_owned(),
            }),
        };
        match window {
            Ok(window) => {
                // AuthRequired 已在 finish 内 note_net_error/发 Event::AuthRequired；
                // 401 是 Err 分支（不是 target_found=true 的 partial）。
                self.pump_core_events();
                let messages = window
                    .messages
                    .iter()
                    .map(crate::view::context_message)
                    .collect();
                self.emit(WorkerEvent::MessageContextLoaded {
                    view_id,
                    target_message_id,
                    target_seq,
                    messages,
                    target_found: window.target_found,
                    after_loaded: window.after_loaded,
                    after_error_code: window.after_error_code,
                });
            }
            Err(error) => {
                self.pump_core_events();
                failure(self, format!("{error}"));
            }
        }
        self.event_request_id = 0;
    }

    fn apply_send_outcome(
        &mut self,
        epoch: u64,
        request_id: u64,
        kind: SendJobKind,
        client_msg_id: String,
        outcome: Guarded<SendMessageResponse>,
    ) {
        if epoch != self.signal.session_epoch() {
            // 旧会话的发送结果：不应用（不污染新会话，也不触发 401 清 token）。
            // 但把本机 pending 明确置 failed，避免「发送中」永久残留（FLOW-PERF-04）。
            let prev_epoch = self.event_epoch;
            self.event_epoch = epoch;
            if let Some(core) = self.core.as_mut() {
                let _ = core.fail_send_interrupted(&client_msg_id);
            }
            self.pump_core_events();
            self.event_epoch = prev_epoch;
            self.event_request_id = 0;
            return;
        }
        self.event_epoch = epoch;
        self.event_request_id = request_id;
        match kind {
            SendJobKind::Send => {
                let (result, error_code) = match outcome {
                    Ok(inner) => match self.core.as_mut() {
                        Some(core) => match core.finish_send(&client_msg_id, inner) {
                            Ok(row) => (Ok(row.seq), None),
                            Err(error) => (
                                Err(send_failure_text("发送", &error)),
                                error.code().map(str::to_owned),
                            ),
                        },
                        None => (Err("本地内核不可用".to_owned()), None),
                    },
                    Err(interrupt) => {
                        if let Some(core) = self.core.as_mut() {
                            let _ = core.fail_send_interrupted(&client_msg_id);
                        }
                        (
                            Err(format!(
                                "{}（已标记失败，可重试）",
                                interrupt_text(interrupt, "发送")
                            )),
                            None,
                        )
                    }
                };
                self.pump_core_events();
                self.emit(WorkerEvent::SendSettled {
                    client_msg_id,
                    result,
                    error_code,
                });
            }
            SendJobKind::Retry => {
                let result = match outcome {
                    Ok(inner) => match self.core.as_mut() {
                        Some(core) => match core.finish_send(&client_msg_id, inner) {
                            Ok(_) => Ok(()),
                            Err(error) => Err(send_failure_text("重试", &error)),
                        },
                        None => Err("本地内核不可用".to_owned()),
                    },
                    Err(interrupt) => {
                        // 重试已把 failed 行抬回 pending：中断后再置 failed，保留重试入口。
                        if let Some(core) = self.core.as_mut() {
                            let _ = core.fail_send_interrupted(&client_msg_id);
                        }
                        Err(interrupt_text(interrupt, "重试"))
                    }
                };
                self.pump_core_events();
                self.emit(WorkerEvent::RetrySettled(result));
            }
        }
        self.event_request_id = 0;
    }

    fn apply_mark_read_outcome(
        &mut self,
        epoch: u64,
        request_id: u64,
        view_id: ConversationId,
        read_seq: i64,
        outcome: Guarded<()>,
    ) {
        if epoch != self.signal.session_epoch() {
            return;
        }
        self.event_epoch = epoch;
        self.event_request_id = request_id;
        let error = match outcome {
            Ok(inner) => match self.core.as_mut() {
                Some(core) => match core.finish_report_read(inner) {
                    Ok(()) => None,
                    Err(error) => Some(error.to_string()),
                },
                None => Some("本地内核不可用".to_owned()),
            },
            Err(interrupt) => Some(interrupt_text(interrupt, "已读上报")),
        };
        self.pump_core_events();
        self.emit(WorkerEvent::ReadReported {
            view_id,
            read_seq,
            error,
        });
        self.event_request_id = 0;
    }
}
