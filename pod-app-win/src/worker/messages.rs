//! 消息：本地窗口装载 / 更早一页分页 / 乐观发送结算 / 失败重试。
//!
//! 只含 `impl Worker` 方法块；`Worker` 结构、公开命令/事件与共享状态仍在 `worker.rs`。

use super::*;

impl Worker {
    // ------------------------------------------------------------------
    // 消息（装载 / 发送 / 重试 / 已读）
    // ------------------------------------------------------------------

    /// 装载某会话的最新一页消息（本地库窗口分页，不联网）。
    pub(super) fn handle_load_messages(&self, view_id: ConversationId, protocol_id: &str) {
        let Some(core) = self.core.as_ref() else {
            return;
        };
        match core.messages_page(protocol_id, MessageAnchor::Latest, MESSAGE_PAGE_LIMIT) {
            Ok(page) => self.emit(WorkerEvent::Messages {
                view_id,
                has_more: has_earlier(&page),
                rows: page.messages,
                last_seq: page.last_seq,
            }),
            Err(error) => self.emit(WorkerEvent::Notice(format!("读取本地消息失败：{error}"))),
        }
    }

    /// 装载更早一页消息（`beforeSeq` 前插；本地库分页，不联网）。
    pub(super) fn handle_load_earlier_messages(
        &self,
        view_id: ConversationId,
        protocol_id: &str,
        before_seq: i64,
        limit: u32,
    ) {
        let Some(core) = self.core.as_ref() else {
            self.emit(WorkerEvent::EarlierMessagesFailed {
                view_id,
                before_seq,
                error: "本地内核不可用".to_owned(),
            });
            return;
        };
        match core.messages_before(protocol_id, before_seq, limit) {
            Ok(page) => self.emit(WorkerEvent::EarlierMessages {
                view_id,
                before_seq,
                rows: page.messages,
                has_more: page.has_more,
                head_seq: page.head_seq,
            }),
            Err(error) => self.emit(WorkerEvent::EarlierMessagesFailed {
                view_id,
                before_seq,
                error: format!("读取更早消息失败：{error}"),
            }),
        }
    }

    /// 发送：乐观落库（`MessageAppended` 先回 UI）→ HTTP 结算/失败。
    pub(super) fn handle_send(
        &mut self,
        protocol_id: String,
        text: String,
        client_msg_id: String,
        at_ms: i64,
    ) {
        let optimistic = {
            let Some(core) = self.core.as_mut() else {
                self.emit(WorkerEvent::SendSettled {
                    client_msg_id,
                    result: Err("本地内核不可用：无法发送".to_owned()),
                    error_code: None,
                });
                return;
            };
            core.send(Command::SendText {
                client_msg_id: client_msg_id.clone(),
                conversation_id: protocol_id.clone(),
                text: text.clone(),
                attachments: Vec::<MessageAttachment>::new(),
                mentions: Vec::<MemberRef>::new(),
                reply_to_id: None,
                at_ms,
            })
            .map_err(|error| format!("发送失败（未落库）：{error}"))
        };
        if let Err(error) = optimistic {
            self.emit(WorkerEvent::Notice(error));
            self.emit(WorkerEvent::SendSettled {
                client_msg_id,
                result: Err("消息未落库，请重试".to_owned()),
                error_code: None,
            });
            return;
        }
        // 乐观行先到 UI（不等网络）。
        self.pump_core_events();

        // FLOW-PERF-01：本地准备（校验/幂等/构造请求）后，HTTP 交由网络 runtime 的
        // 独立 task；结果经 poll_net_jobs → apply_send_outcome 回（SendSettled）。
        let attempt = match self
            .core
            .as_mut()
            .map(|core| core.prepare_send(&protocol_id, &text, &client_msg_id, None))
        {
            Some(Ok(attempt)) => attempt,
            Some(Err(error)) => {
                let code = error.code().map(str::to_owned);
                self.pump_core_events();
                self.emit(WorkerEvent::SendSettled {
                    client_msg_id,
                    result: Err(send_failure_text("发送", &error)),
                    error_code: code,
                });
                return;
            }
            None => return,
        };
        match attempt {
            SendAttempt::Settled(row) => {
                self.pump_core_events();
                self.emit(WorkerEvent::SendSettled {
                    client_msg_id,
                    result: Ok(row.seq),
                    error_code: None,
                });
            }
            network => self.spawn_send_job(SendJobKind::Send, client_msg_id, network),
        }
    }

    /// 重试失败发送（复用同 `clientMsgId`，不新增行）。
    ///
    /// FLOW-PERF-01：与 Send 一样走 prepare_send + 网络 runtime task（RetrySettled 回执）。
    pub(super) fn handle_retry_send(
        &mut self,
        protocol_id: String,
        text: String,
        client_msg_id: String,
    ) {
        let attempt = {
            let Some(core) = self.core.as_mut() else {
                self.emit(WorkerEvent::RetrySettled(Err(
                    "本地内核不可用：无法重试".to_owned()
                )));
                return;
            };
            core.prepare_send(&protocol_id, &text, &client_msg_id, None)
        };
        match attempt {
            Ok(SendAttempt::Settled(_)) => {
                self.pump_core_events();
                self.emit(WorkerEvent::RetrySettled(Ok(())));
            }
            Ok(network) => self.spawn_send_job(SendJobKind::Retry, client_msg_id, network),
            Err(error) => {
                self.pump_core_events();
                self.emit(WorkerEvent::RetrySettled(Err(send_failure_text(
                    "重试", &error,
                ))));
            }
        }
    }
}
