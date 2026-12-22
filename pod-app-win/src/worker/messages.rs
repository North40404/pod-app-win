//! 消息：本地窗口装载 / 更早一页分页 / 乐观发送结算 / 失败重试。
//!
//! 只含 `impl Worker` 方法块；`Worker` 结构、公开命令/事件与共享状态仍在 `worker.rs`。

use super::*;

impl Worker {
    // ------------------------------------------------------------------
    // 消息（装载 / 发送 / 重试 / 已读）
    // ------------------------------------------------------------------

    /// 装载某会话的最新一页消息（本地库窗口分页，不联网）。
    pub(super) fn handle_load_messages(&mut self, view_id: ConversationId, protocol_id: &str) {
        // 当前会话优先：warm-start 调度只保存这个活动 id/view，不读写窗口水位。
        self.active_conversation = Some(protocol_id.to_owned());
        self.active_view = Some(view_id);
        // H1 Q14：Windows 只把 active conversation 当 foreground hint（排序由 core scheduler）。
        self.sync_hint_foreground(protocol_id);
        let Some(core) = self.core.as_ref() else {
            return;
        };
        // U-15：本地库空窗口可能是 warm-start 还没取回（last_seq>0）；把该状态随
        // Messages 显式报给 UI/reducer，避免把 warm-pending 空窗口误当 loaded-empty。
        // 查询失败保守按 pending（宁可暂不显示空态，也不误称“还没有消息”）。
        let warm_pending = match core.pending_warm_starts() {
            Ok(pending) => pending
                .iter()
                .any(|row| row.is_warm_pending() && row.conversation_id == protocol_id),
            Err(error) => {
                crate::warn!("worker", "读取 pending warm-start 失败：{error}");
                true
            }
        };
        match core.messages_page(protocol_id, MessageAnchor::Latest, MESSAGE_PAGE_LIMIT) {
            Ok(page) => self.emit(WorkerEvent::Messages {
                view_id,
                has_more: has_earlier(&page),
                rows: page.messages,
                last_seq: page.last_seq,
                warm_pending,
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

    /// 显式远端更早一页（`Core::load_older_messages`）：只在本地 `messages_before` 已无更早、
    /// 用户上滑触发时调用；不改调用方水位/窗口策略（由 core 负责），结果只上报 core 的
    /// `server_has_more` 等字段。成功新增的历史行由 core `MessageAppended`（同一 dispatch
    /// 末尾的 pump 转发）前插 UI；本方法不弹成功 Notice。
    pub(super) fn handle_load_older_messages(
        &mut self,
        view_id: ConversationId,
        protocol_id: &str,
        before_seq: i64,
        limit: u32,
    ) {
        let failed = |worker: &Worker, error: String| {
            worker.emit(WorkerEvent::OlderMessagesFailed {
                view_id,
                before_seq,
                error,
            });
        };
        if self.core.is_none() || !self.logged_in {
            failed(self, "未登录：无法加载更早消息".to_owned());
            return;
        }
        let outcome = {
            let Some(core) = self.core.as_mut() else {
                return;
            };
            run_op(
                &self.net,
                &self.signal,
                self.config.command_timeout,
                self.config.cancel_poll,
                false,
                core.load_older_messages(protocol_id, before_seq, limit),
            )
        };
        match outcome {
            Ok(Ok(outcome)) => self.emit(WorkerEvent::OlderMessages {
                view_id,
                before_seq,
                fetched: outcome.fetched,
                head_seq: outcome.head_seq,
                server_has_more: outcome.server_has_more,
            }),
            Ok(Err(error)) => failed(self, format!("加载更早消息失败：{error}")),
            Err(interrupt) => {
                failed(self, interrupt_text(interrupt, "加载更早消息"));
            }
        }
    }

    /// 发送：乐观落库（`MessageAppended` 先回 UI）→ HTTP 结算/失败。
    ///
    /// `upload_ids` 非空 = 附件发送：从 worker 待发区按顺序取 Ready 项的 upload 200 快照，
    /// core 请求体仍只序列化 attachment refs；待发项在本地准备成功后移除（不是上传成功）。
    #[allow(clippy::too_many_arguments)]
    pub(super) fn handle_send(
        &mut self,
        view_id: ConversationId,
        protocol_id: String,
        text: String,
        client_msg_id: String,
        at_ms: i64,
        upload_ids: Vec<u64>,
        reply_to_message_id: Option<String>,
    ) {
        // 发送门在 worker 重验一次（UI 快照可能落后 ≤1 tick：到期/失败/已移除）。
        let attachments = if upload_ids.is_empty() {
            Vec::new()
        } else {
            match self
                .uploads
                .sendable_attachments(view_id, &upload_ids, crate::app::wall_now_ms())
            {
                Ok(attachments) => attachments,
                Err(reason) => {
                    // app 在乐观入队时已清待发条；发送门失败需把权威快照重新推回 UI。
                    self.publish_uploads_snapshot();
                    self.emit(WorkerEvent::Notice(format!("发送失败：{reason}")));
                    self.emit(WorkerEvent::SendSettled {
                        client_msg_id,
                        result: Err(reason),
                        error_code: Some("attachment_not_ready".to_owned()),
                    });
                    return;
                }
            }
        };
        let with_attachments = !attachments.is_empty();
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
                attachments: attachments.clone(),
                mentions: Vec::<MemberRef>::new(),
                reply_to_id: reply_to_message_id.clone(),
                at_ms,
            })
            .map_err(|error| format!("发送失败（未落库）：{error}"))
        };
        if let Err(error) = optimistic {
            if with_attachments {
                self.publish_uploads_snapshot();
            }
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
        let attempt = match self.core.as_mut().map(|core| {
            core.prepare_send_with_attachments(
                &protocol_id,
                &text,
                &client_msg_id,
                reply_to_message_id.as_deref(),
                &attachments,
            )
        }) {
            Some(Ok(attempt)) => attempt,
            Some(Err(error)) => {
                let code = error.code().map(str::to_owned);
                if with_attachments {
                    self.publish_uploads_snapshot();
                }
                // task-115：Send 先落 optimistic pending+outbox；若本地 prepare 校验失败
                // （典型 invalid_reply：引用目标缺失/未确认/异会话），必须把本次 pending 行
                // 走 core 既有 fail_pending_send 置 failed（保留 reply pointer/outbox failed），
                // 否则永久「发送中」且 RetrySend 不可用。复用 public finish_send(Err(error))，
                // 它返回原 error，并 emit MessageUpdated(failed)+Event::Error（原逻辑不删）。
                // 认证/未就绪/取消类仍按既有语义保留 pending（fail_pending_send 自身也如此）。
                if matches!(
                    &error,
                    CoreError::AuthRequired { .. }
                        | CoreError::NotReady { .. }
                        | CoreError::Cancelled
                ) {
                    self.pump_core_events();
                    self.emit(WorkerEvent::SendSettled {
                        client_msg_id,
                        result: Err(send_failure_text("发送", &error)),
                        error_code: code,
                    });
                    return;
                }
                let failed_error = match self
                    .core
                    .as_mut()
                    .map(|core| core.finish_send(&client_msg_id, Err(error)))
                {
                    Some(Err(error)) => error,
                    Some(Ok(_)) => {
                        self.pump_core_events();
                        self.emit(WorkerEvent::SendSettled {
                            client_msg_id,
                            result: Err("发送失败：本地校验未通过".to_owned()),
                            error_code: code,
                        });
                        return;
                    }
                    None => {
                        self.emit(WorkerEvent::SendSettled {
                            client_msg_id,
                            result: Err("本地内核不可用：无法发送".to_owned()),
                            error_code: code,
                        });
                        return;
                    }
                };
                self.pump_core_events();
                self.emit(WorkerEvent::SendSettled {
                    client_msg_id,
                    result: Err(send_failure_text("发送", &failed_error)),
                    error_code: code,
                });
                return;
            }
            None => return,
        };
        if with_attachments {
            // 本地准备成功：这些 pending 引用已随本地行提交；待发区移除，不 DELETE（可能已 attached）。
            self.uploads.mark_sent(&upload_ids);
            self.publish_uploads_snapshot();
        }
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
