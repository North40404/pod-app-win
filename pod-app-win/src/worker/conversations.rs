//! 会话：结构同步/刷新、会话列表快照、已读上报、打开 agent 会话。
//!
//! 只含 `impl Worker` 方法块；`Worker` 结构、公开命令/事件与共享状态仍在 `worker.rs`。

use super::*;

impl Worker {
    // ------------------------------------------------------------------
    // 结构同步
    // ------------------------------------------------------------------

    /// 从服务端拉结构并重建会话列表（`/sync` + `/conversations`）。
    ///
    /// `force=false` 时遵守 1s 节流（事件驱动路径）；失败只影响状态条，不影响已登录外壳。
    ///
    /// FLOW-PERF-01：本函数不再在 worker 线程 `block_on` 网络——只做本地准备
    /// （`begin_refresh_sync`）后把 `/sync` + `/conversations` 整段投到网络 runtime 的
    /// 独立 task；结果经 `poll_net_jobs` → `apply_refresh_outcome` 回 worker 线程应用。
    /// 两步共用一个 task/deadline（等价原 run_op 包住组合 future）。
    pub(super) fn run_sync(&mut self, force: bool) {
        if self.core.is_none() || !self.logged_in {
            return;
        }
        // 旧会话 epoch 的刷新流水线已作废（回执按 token 丢弃）：允许新会话立即重新开始。
        if self.sync_in_flight && self.sync_epoch != self.signal.session_epoch() {
            self.reset_sync_in_flight();
            self.sync_token = self.sync_token.wrapping_add(1);
        }
        if self.sync_in_flight {
            self.pending_refresh = true;
            return;
        }
        if !force
            && self
                .last_sync
                .is_some_and(|at| at.elapsed() < REFRESH_THROTTLE)
        {
            self.pending_refresh = true;
            return;
        }
        self.pending_refresh = false;
        self.last_sync = Some(Instant::now());
        // 已在在线态时，周期兜底/事件驱动刷新是静默的：不要把顶栏/底栏状态切成
        // 「同步中…」再切回「已连接…」（每 15s 闪一次）。首次登录、重连、错误恢复等
        // 非 Online 状态仍照常显示 Syncing。
        if self.state != ConnState::Online {
            self.state_signal(StateSignal::SyncStarted, Some("同步中…".to_owned()));
        }
        let prepared = match self.core.as_ref() {
            Some(core) => core.begin_refresh_sync(),
            None => return,
        };
        let (local_rev, client) = match prepared {
            Ok(pair) => pair,
            Err(error) => {
                let text = error.to_string();
                self.emit(WorkerEvent::SyncFailed(text.clone()));
                self.state_signal(StateSignal::SyncFailed, Some(format!("同步失败：{text}")));
                self.send_conversations_snapshot();
                return;
            }
        };
        let token = self.sync_token.wrapping_add(1);
        self.sync_token = token;
        self.sync_in_flight = true;
        self.sync_epoch = self.signal.session_epoch();
        let deadline = Instant::now() + self.config.command_timeout;
        let epoch = self.event_epoch;
        let request_id = self.event_request_id;
        let tx = self.net_tx.clone();
        let signal = Arc::clone(&self.signal);
        let poll = self.config.cancel_poll;
        self.net.spawn(async move {
            // 两步共用同一个 deadline；sync 返回 CoreError 时仍继续 /conversations
            // （与原 async 块里两次 await 的语义一致）。
            let outcome = async {
                match guard(client.sync(Some(local_rev)), deadline, &signal, false, poll).await {
                    Err(interrupt) => Err(interrupt),
                    Ok(sync_result) => match guard(
                        client.list_conversations(CONVERSATIONS_LIMIT, None),
                        deadline,
                        &signal,
                        false,
                        poll,
                    )
                    .await
                    {
                        Err(interrupt) => Err(interrupt),
                        Ok(conversations_result) => Ok((sync_result, conversations_result)),
                    },
                }
            }
            .await;
            let _ = tx.send(NetJobOutcome::Refresh {
                epoch,
                request_id,
                token,
                local_rev,
                outcome,
            });
        });
    }

    /// 事件驱动结构同步（rev 变化/恢复在线；1s 节流 + 不在同步中）。
    pub(super) fn flush_pending_refresh(&mut self) {
        if !self.pending_refresh || !self.logged_in || self.core.is_none() {
            return;
        }
        if self.state == ConnState::Syncing {
            return;
        }
        self.run_sync(false);
    }

    /// H4：查本地会话列表并推快照给 UI（顺序=core `conversations::list` 唯一 owner，含 pinned 排序；
    /// snapshot.view.pinned_at 由 view 投影携带；worker 不重排、不增删顺序）。
    pub(super) fn send_conversations_snapshot(&self) {
        let Some(core) = self.core.as_ref() else {
            return;
        };
        let rows = match core.conversations(false, CONVERSATIONS_LIMIT) {
            Ok(rows) => rows,
            Err(error) => {
                self.emit(WorkerEvent::Notice(format!("读取本地会话失败：{error}")));
                return;
            }
        };
        let snapshots: Vec<ConversationSnapshot> = rows
            .iter()
            .map(|row| ConversationSnapshot {
                view_id: view::view_id(&row.conversation_id),
                protocol_id: row.conversation_id.clone(),
                last_seq: row.last_seq,
                raw_title: row.title.clone(),
                muted: row.muted,
                is_group: row.conversation_type
                    == pod_core::protocol::types::ConversationType::Group,
                view: view::conversation(row),
            })
            .collect();
        self.emit(WorkerEvent::Conversations(snapshots));
        self.send_contact_groups_snapshot();
    }

    /// 联系人页「群聊」栏快照：所有活跃 group（`ConversationType::Group`），**含本机隐藏**。
    ///
    /// 来源仍只有 `Core::conversations(true, MAX_QUERY_LIMIT)` + `view::conversation`（成员/设置
    /// 单一来源）。已解散的本地历史行也是 hidden，不能仅凭 hidden 区分：优先按最近一次完整
    /// `/conversations` 响应里的活跃 group id 过滤；本进程解散/创建会即时增删该集合。
    pub(super) fn send_contact_groups_snapshot(&self) {
        let Some(core) = self.core.as_ref() else {
            return;
        };
        let rows = match core.conversations(true, pod_core::runtime::MAX_QUERY_LIMIT) {
            Ok(rows) => rows,
            Err(error) => {
                self.emit(WorkerEvent::Notice(format!("读取本地群聊失败：{error}")));
                return;
            }
        };
        let active = self.active_group_ids.as_ref();
        let snapshots = rows
            .iter()
            .filter(|row| {
                row.conversation_type == pod_core::protocol::types::ConversationType::Group
            })
            .filter(|row| active.is_none_or(|ids| ids.contains(&row.conversation_id)))
            .map(|row| ContactGroupSnapshot {
                view_id: view::view_id(&row.conversation_id),
                protocol_id: row.conversation_id.clone(),
                hidden: row.is_hidden(),
                view: view::conversation(row),
            })
            .collect();
        self.emit(WorkerEvent::ContactGroups(snapshots));
    }

    /// 本轮登录/核心重开时清掉活跃 group 过滤（下一次完整响应会重建）。
    pub(super) fn reset_group_contact_state(&mut self) {
        self.active_group_ids = None;
    }

    /// 已读：本地推进（`Command::MarkRead`）+ 在线时上报服务端。
    ///
    /// FLOW-PERF-01：`POST /read` 的网络等待改由网络 runtime 的独立 task 承担；本地
    /// `Command::MarkRead`/`ReadUpdated` 立即完成，回执由 `apply_mark_read_outcome` 发。
    pub(super) fn handle_mark_read(
        &mut self,
        view_id: ConversationId,
        protocol_id: String,
        read_seq: i64,
        at_ms: i64,
    ) {
        {
            let Some(core) = self.core.as_mut() else {
                return;
            };
            let _ = core.send(Command::MarkRead {
                conversation_id: protocol_id.clone(),
                read_seq,
                at_ms,
            });
        }
        if self.logged_in {
            let begun = match self.core.as_ref() {
                Some(core) => core.begin_report_read(read_seq),
                None => return,
            };
            match begun {
                Ok(Some(client)) => {
                    let epoch = self.event_epoch;
                    let request_id = self.event_request_id;
                    let deadline = Instant::now() + self.config.command_timeout;
                    let tx = self.net_tx.clone();
                    let signal = Arc::clone(&self.signal);
                    let poll = self.config.cancel_poll;
                    self.net.spawn(async move {
                        let outcome = guard(
                            async { client.mark_read(&protocol_id, read_seq).await.map(|_| ()) },
                            deadline,
                            &signal,
                            false,
                            poll,
                        )
                        .await;
                        let _ = tx.send(NetJobOutcome::MarkRead {
                            epoch,
                            request_id,
                            view_id,
                            read_seq,
                            outcome,
                        });
                    });
                    return;
                }
                Ok(None) => {}
                Err(error) => {
                    self.pump_core_events();
                    self.emit(WorkerEvent::ReadReported {
                        view_id,
                        read_seq,
                        error: Some(error.to_string()),
                    });
                    return;
                }
            }
        }
        self.pump_core_events();
        self.emit(WorkerEvent::ReadReported {
            view_id,
            read_seq,
            error: None,
        });
    }

    /// 隐藏会话（本机列表软隐藏；历史/未读/游标/服务端保留）。
    pub(super) fn handle_hide_conversation(
        &mut self,
        view_id: ConversationId,
        protocol_id: String,
        at_ms: i64,
    ) {
        let error = self
            .core
            .as_mut()
            .ok_or_else(|| "本地内核不可用：无法隐藏会话".to_owned())
            .and_then(|core| {
                core.hide_conversation(&protocol_id, at_ms)
                    .map_err(|error| error.to_string())
            })
            .err();
        self.emit(WorkerEvent::ConversationHidden { view_id, error });
    }

    /// 清空本机某会话的聊天记录（保留会话/游标/水位；服务端消息保留）。
    pub(super) fn handle_clear_conversation_messages(
        &mut self,
        view_id: ConversationId,
        protocol_id: String,
    ) {
        let outcome = self
            .core
            .as_mut()
            .ok_or_else(|| "本地内核不可用：无法清空聊天记录".to_owned())
            .and_then(|core| {
                core.clear_conversation_messages(&protocol_id)
                    .map_err(|error| error.to_string())
            });
        match outcome {
            Ok(deleted) => self.emit(WorkerEvent::ConversationCleared {
                view_id: Some(view_id),
                deleted,
                error: None,
                read_error: None,
            }),
            Err(error) => self.emit(WorkerEvent::ConversationCleared {
                view_id: Some(view_id),
                deleted: 0,
                error: Some(error),
                read_error: None,
            }),
        }
    }

    /// 清空本机所有聊天记录，并逐会话上报最新已读（不删服务端消息）。
    pub(super) fn handle_clear_all_conversation_messages(&mut self) {
        let rows = {
            let Some(core) = self.core.as_mut() else {
                self.emit(WorkerEvent::ConversationCleared {
                    view_id: None,
                    deleted: 0,
                    error: Some("本地内核不可用：无法清空聊天记录".to_owned()),
                    read_error: None,
                });
                return;
            };
            match core.conversations(true, CONVERSATIONS_LIMIT) {
                Ok(rows) => rows,
                Err(error) => {
                    self.emit(WorkerEvent::ConversationCleared {
                        view_id: None,
                        deleted: 0,
                        error: Some(error.to_string()),
                        read_error: None,
                    });
                    return;
                }
            }
        };
        let deleted = {
            let Some(core) = self.core.as_mut() else {
                return;
            };
            match core.clear_all_conversation_messages() {
                Ok(deleted) => deleted,
                Err(error) => {
                    self.emit(WorkerEvent::ConversationCleared {
                        view_id: None,
                        deleted: 0,
                        error: Some(error.to_string()),
                        read_error: None,
                    });
                    return;
                }
            }
        };
        let mut read_error = None;
        if self.logged_in {
            for row in rows.iter().filter(|row| row.last_seq > 0) {
                let outcome = {
                    let Some(core) = self.core.as_mut() else {
                        break;
                    };
                    run_op(
                        &self.net,
                        &self.signal,
                        self.config.command_timeout,
                        self.config.cancel_poll,
                        false,
                        core.report_read(&row.conversation_id, row.last_seq),
                    )
                };
                match outcome {
                    Ok(Ok(())) => {}
                    Ok(Err(error)) => {
                        if read_error.is_none() {
                            read_error = Some(error.to_string());
                        }
                    }
                    Err(interrupt) => {
                        if read_error.is_none() {
                            read_error = Some(interrupt_text(interrupt, "已读上报"));
                        }
                        break;
                    }
                }
            }
        }
        self.emit(WorkerEvent::ConversationCleared {
            view_id: None,
            deleted,
            error: None,
            read_error,
        });
    }

    /// 打开某 agent 的 `dm_agent` 会话（已存在 → 直接打开；不存在 → 服务端创建后落库）。
    ///
    /// 成功顺序固定：先推**会话快照**（UI 的 `conversations` 先有该项），再推
    /// [`WorkerEvent::AgentConversation`]，保证 UI 收到事件时能直接选中该会话。
    pub(super) fn handle_open_agent_conversation(&mut self, agent_id: &str) {
        if self.core.is_none() || !self.logged_in {
            self.emit(WorkerEvent::AgentConversation {
                agent_id: agent_id.to_owned(),
                result: Err("未登录：无法打开 agent 会话".to_owned()),
            });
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
                async { core.ensure_dm_agent_conversation(agent_id).await },
            )
        };
        let result = match outcome {
            Ok(Ok(conversation_id)) => Ok(conversation_id),
            Ok(Err(error)) => Err(format!("打开 agent 会话失败：{error}")),
            Err(interrupt) => Err(interrupt_text(interrupt, "打开 agent 会话")),
        };
        if let Ok(conversation_id) = &result {
            // 从联系人再次打开隐藏会话：恢复显示（快照在 AgentConversation 之前推给 UI）。
            if let Some(core) = self.core.as_mut() {
                let _ = core.unhide_conversation(conversation_id);
            }
            self.send_conversations_snapshot();
        }
        self.emit(WorkerEvent::AgentConversation {
            agent_id: agent_id.to_owned(),
            result,
        });
    }

    /// 从联系人页群聊行打开（含恢复隐藏）：`unhide_conversation`（本地写）→ 先推既有会话快照
    /// → 再发 [`WorkerEvent::GroupConversation`]。UI 收到时 `conversations` 已含该群。
    pub(super) fn handle_open_group_conversation(&mut self, protocol_id: &str) {
        if self.core.is_none() || !self.logged_in {
            self.emit(WorkerEvent::GroupConversation {
                protocol_id: protocol_id.to_owned(),
                result: Err("未登录：无法打开群聊".to_owned()),
            });
            return;
        }
        let outcome = {
            let Some(core) = self.core.as_mut() else {
                return;
            };
            core.unhide_conversation(protocol_id)
        };
        let result = match outcome {
            Ok(()) => Ok(()),
            Err(error) => Err(format!("打开群聊失败：{error}")),
        };
        if result.is_ok() {
            if let Some(ids) = self.active_group_ids.as_mut() {
                ids.insert(protocol_id.to_owned());
            }
            self.send_conversations_snapshot();
        }
        self.emit(WorkerEvent::GroupConversation {
            protocol_id: protocol_id.to_owned(),
            result,
        });
    }
}

impl Worker {
    /// H5：设置/取消置顶（仅本地 core setter；成功后由 core 事件 pref→ConversationsChanged
    /// 驱动菜单/列表/全快照，host 不乐观改字段、不本地排序）。
    pub(super) fn handle_set_conversation_pinned(
        &mut self,
        _view_id: ConversationId,
        protocol_id: String,
        pinned: bool,
        at_ms: i64,
    ) {
        let outcome = match self.core.as_mut() {
            Some(core) => core.set_conversation_pinned(&protocol_id, pinned, at_ms),
            None => {
                self.emit(WorkerEvent::Notice(
                    "设置置顶失败：本地内核不可用".to_owned(),
                ));
                return;
            }
        };
        match outcome {
            Ok(()) => self.pump_core_events(),
            Err(error) => self.emit(WorkerEvent::Notice(format!("设置置顶失败：{error}"))),
        }
    }

    /// H5：设置/取消免打扰（仅本地 core setter；H2 gate 从 CoreMeta.muted 读新值；
    /// Windows 按 Q-ENH-01 不 cancel 已显示 toast，只保证后续消息不 Show）。
    pub(super) fn handle_set_conversation_muted(
        &mut self,
        _view_id: ConversationId,
        protocol_id: String,
        muted: bool,
    ) {
        let outcome = match self.core.as_mut() {
            Some(core) => core.set_conversation_muted(&protocol_id, muted),
            None => {
                self.emit(WorkerEvent::Notice(
                    "设置免打扰失败：本地内核不可用".to_owned(),
                ));
                return;
            }
        };
        match outcome {
            Ok(()) => self.pump_core_events(),
            Err(error) => self.emit(WorkerEvent::Notice(format!("设置免打扰失败：{error}"))),
        }
    }
}
