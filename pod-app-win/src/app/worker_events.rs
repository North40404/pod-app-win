//! 后台 worker 事件泵（P2-C）：每帧非阻塞排空 [`crate::worker::WorkerEvent`] 并应用到 UI 状态。
//!
//! 命令发送在 [`super::actions`]；本模块只处理「事件 → 状态/视图快照」方向。

use super::worker_event_reducer::{SessionViewState, UiEffect, reduce_worker_event};
use super::*;

impl PodApp {
    // ==================================================================
    // worker 事件泵（每帧非阻塞排空）
    // ==================================================================

    /// 排空 worker 事件并应用到 UI 状态。
    pub fn pump_worker_events(&mut self) {
        let mut processed = 0;
        while processed < worker::MAX_EVENTS_PER_FRAME {
            let (request_id, event) = match self
                .worker
                .as_ref()
                .and_then(|worker| worker.try_recv_with_id())
            {
                Some(item) => item,
                None => break,
            };
            processed += 1;
            self.apply_worker_event(request_id, event);
        }
    }

    /// 单条 worker 事件 → UI 状态（纯 reducer：state → effects，薄壳执行副作用）。
    pub(super) fn apply_worker_event(&mut self, request_id: u64, event: WorkerEvent) {
        let mut state = SessionViewState::take_from(self);
        let effects = reduce_worker_event(&mut state, request_id, event);
        state.apply_to(self);
        self.execute_ui_effects(effects);
    }

    /// 执行纯 reducer 返回的副作用（薄壳；唯一允许入队/持久化/动 thread-local 的地方）。
    fn execute_ui_effects(&mut self, effects: Vec<UiEffect>) {
        for effect in effects {
            match effect {
                UiEffect::Notice { text, at } => self.set_notice(text, at),
                UiEffect::Info(message) => info!("app", "{message}"),
                UiEffect::RefreshTrust => self.refresh_trust(),
                UiEffect::ApplyServerDeviceName(name) => self.apply_server_device_name(&name),
                UiEffect::SyncTrustRequestsToPodSystem => {
                    let requests = self.trust_requests.clone();
                    self.sync_trust_requests_to_pod_system(&requests);
                }
                UiEffect::ClearSessionRecord => self.clear_session_record(),
                UiEffect::ResetAfterLogout => self.reset_after_logout(),
                UiEffect::ClearWorkerHandle => self.worker = None,
                UiEffect::PersistProfileSession => self.persist_profile_session(),
                UiEffect::DeliverAttachmentReady { file_id, image } => {
                    attachments::deliver_ready(file_id, image);
                }
                UiEffect::DeliverAttachmentFailed { file_id, error } => {
                    attachments::deliver_failed(&file_id, error);
                }
                UiEffect::DeliverAttachmentProgress {
                    file_id,
                    received,
                    total,
                    request_id,
                } => attachments::deliver_download_progress(&file_id, received, total, request_id),
                UiEffect::ClearDownloadProgress {
                    file_id,
                    request_id,
                } => {
                    attachments::clear_download_progress(&file_id, request_id);
                }
                UiEffect::HandleDeviceRequestSettled { request_id, state } => {
                    self.handle_device_request_settled(request_id, state);
                }
                UiEffect::RefreshMoments => self.refresh_moments(),
                UiEffect::LoadMessages(id) => self.load_messages(id),
                UiEffect::MarkReadSelected => self.mark_read_selected(),
                UiEffect::SelectConversation(id) => self.select_conversation(id),
                UiEffect::ConsumePendingRoute => self.consume_pending_route(),
                UiEffect::MaybeNotify(message) => self.maybe_notify(&message),
                UiEffect::NotificationReadUpdated {
                    conversation_id,
                    read_seq,
                    peer,
                } => self.dispatch_read_updated_notification(conversation_id, read_seq, peer),
                UiEffect::OnDeviceRequest(fields) => self.on_device_request_event(fields),
                UiEffect::CompleteAuthentication {
                    auth,
                    submitted_server,
                    source,
                } => {
                    // H2：登录完成（新认证会话）是 NotificationGate 的 Reset 边界；
                    // notifications_ready false→true 只是 host 输入，不是 Reset 时点。
                    self.notification_gate.reset();
                    self.login.account_id = auth.account_id.clone();
                    self.save_session(&auth, &submitted_server);
                    let has_recovery_seed = auth.recovery_seed.is_some();
                    let now = self.frame_time;
                    self.enter_shell(now);
                    self.device_name_sync_pending = true;
                    self.refresh_trust();
                    self.refresh_moments();
                    // 登录成功后刷新附件 limits/usage（预检/配额显示用；失败保留默认）。
                    self.request_attachment_meta_refresh();
                    if has_recovery_seed {
                        self.show_recovery_modal(&auth, source);
                    }
                    self.login.clear_sensitive_fields_after_authentication();
                    self.consume_pending_route();
                }
            }
        }
    }
}

/// D-03：成功的已读回执只能清理它覆盖到的未读；旧 `read_seq` 不得清掉新消息的 unread。
pub(super) fn read_report_clears_unread(read_seq: i64, latest_seq: i64) -> bool {
    read_seq >= latest_seq
}

/// D-03：失败回执只回滚同一 seq 的乐观 claim；若已有更高的 claim 取代它，不动。
pub(super) fn read_report_releases_claim(current: Option<i64>, failed_seq: i64) -> bool {
    current == Some(failed_seq)
}

/// D-01：认证成功写会话记录用的服务器：取提交时快照；没有快照（旧路径）才退回当前登录表单。
pub(super) fn session_server_for_authenticated(
    submitted: Option<&str>,
    live_login_server: &str,
) -> String {
    submitted.unwrap_or(live_login_server).trim().to_owned()
}

/// D-03：是否应为该会话发起已读上报。只在 seq 高于已有 claim 时发；同一 seq 重选/重复点击不会
/// 产生第二份回执（失败时 claim 已按 seq 回滚，下一次快照即可重新触发）。
pub(super) fn should_report_read(last_seq: i64, reported: i64) -> bool {
    last_seq > reported
}
