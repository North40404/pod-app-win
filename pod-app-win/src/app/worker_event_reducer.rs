//! worker 事件的纯 reducer（从 worker_events.rs 抽出）。
//!
//! 边界：
//! - `SessionViewState` 是本文件主动迁移的会话视图字段（不含 egui/worker thread-local）；
//! - `reduce_worker_event` 只改 state 并返回 `Vec<UiEffect>`（不做入队/持久化/附件 thread-local 写）；
//! - `PodApp::execute_ui_effects` 是薄壳，按顺序执行副作用；
//! - 全部 WorkerEvent 变体都在本文件的 match 中（51/51）；需要入队/持久化/复杂 UI 方法的操作一律经
//!   `UiEffect` 返回，由 `PodApp::execute_ui_effects` 薄壳执行；无 legacy fallback。

use super::state::*;
use super::*;
use pod_core::protocol::errors::codes;

/// worker 事件消费所需的会话视图状态（可 Default/Clone，可无 GUI 纯测试）。
#[derive(Clone, Debug, Default)]
pub(super) struct SessionViewState {
    pub conn_state: ConnState,
    pub connected: bool,
    pub connection: String,
    pub busy: bool,
    pub login_cancelling: bool,
    pub sync_error: Option<String>,
    pub notifications_ready: bool,
    pub server_info: Option<ServerInfo>,
    pub auth: Option<AuthInfo>,
    pub login_error: Option<String>,
    pub register_blocked: Option<String>,
    pub auto_login: Option<AutoLoginStatus>,
    pub enrollment_wait: Option<EnrollmentWait>,
    pub pending_auth_server: Option<String>,
    pub device_name_sync_pending: bool,
    pub trust_devices: Vec<pod_core::net::DeviceInfo>,
    pub trust_requests: Vec<pod_core::net::DeviceRequestStatus>,
    pub trust_loading: bool,
    pub trust_error: Option<String>,
    pub trust_purge_pending: Option<String>,
    pub device_request_busy: bool,
    pub trust_inflight: HashMap<u64, TrustRequestKind>,
    pub device_rename: Option<DeviceRenameDialog>,
    pub send_in_flight: u32,
    pub send_count: u32,
    pub retry_in_flight: u32,
    pub moments: Vec<Moment>,
    pub moments_has_more: bool,
    pub moments_cursor: Option<String>,
    pub moments_load_request: Option<u64>,
    pub moments_error: Option<String>,
    pub core_available: bool,
    pub core_error: Option<String>,
    pub key_persistent: Option<bool>,
    pub key_detail: String,
    pub forget_key_pending: bool,
    pub frame_time: f64,
    pub manual_refresh_enabled: bool,
    pub reader: Option<crate::ui::reader::ReaderState>,
    pub last_sync_at: f64,
    pub agents: Vec<AgentSummary>,
    pub agents_loading: bool,
    pub agents_error: Option<String>,
    pub agent_create: Option<contacts::AgentCreateDialog>,
    pub agent_edit: Option<contacts::AgentEditDialog>,
    pub read_only_conversations: HashSet<ConversationId>,
    pub conversations: Vec<Conversation>,
    pub core_meta: HashMap<ConversationId, CoreMeta>,
    pub selected: Option<ConversationId>,
    pub history: HistoryPager,
    pub reported_read: HashMap<ConversationId, i64>,
    pub screen: Screen,
    pub nav: NavSection,
    pub pod_system: crate::pod_system::PodSystemState,
    pub demo_mode: bool,
    pub login_server: String,
    pub login_mode: LoginMode,
}

/// 纯 reducer 的副作用描述；由 `PodApp::execute_ui_effects` 执行。
#[derive(Debug)]
pub(super) enum UiEffect {
    Notice {
        text: String,
        at: f64,
    },
    Info(String),
    RefreshTrust,
    ApplyServerDeviceName(String),
    SyncTrustRequestsToPodSystem,
    ClearSessionRecord,
    ResetAfterLogout,
    ClearWorkerHandle,
    DeliverAttachmentReady {
        file_id: String,
        image: crate::attachments::DecodedImage,
    },
    DeliverAttachmentFailed {
        file_id: String,
        error: String,
    },
    DeliverAttachmentProgress {
        file_id: String,
        received: u64,
        total: Option<u64>,
        request_id: u64,
    },
    ClearDownloadProgress {
        file_id: String,
        /// 结束回执所属的命令 request id（D-06：只清同一次下载的进度）。
        request_id: u64,
    },
    HandleDeviceRequestSettled {
        request_id: String,
        state: String,
    },
    RefreshMoments,
    LoadMessages(ConversationId),
    MarkReadSelected,
    SelectConversation(ConversationId),
    ConsumePendingRoute,
    MaybeNotify(Box<MessageRow>),
    OnDeviceRequest(crate::pod_system::DeviceRequestEventFields),
    CompleteAuthentication {
        auth: AuthInfo,
        submitted_server: String,
        source: RecoveryCodeSource,
    },
}

impl SessionViewState {
    /// 维护注意：新增或删除 `SessionViewState` 字段时，必须同步修改 `take_from` 与 `apply_to` 两处赋值。
    /// 按字段手动同步（无 derive 自动生成）；改完对照两侧字段集合复核。
    pub(super) fn take_from(app: &mut PodApp) -> Self {
        Self {
            conn_state: app.conn_state,
            connected: app.connected,
            connection: std::mem::take(&mut app.connection),
            busy: app.busy,
            login_cancelling: app.login_cancelling,
            sync_error: std::mem::take(&mut app.sync_error),
            notifications_ready: app.notifications_ready,
            server_info: std::mem::take(&mut app.server_info),
            auth: std::mem::take(&mut app.auth),
            login_error: std::mem::take(&mut app.login_error),
            register_blocked: std::mem::take(&mut app.register_blocked),
            auto_login: std::mem::take(&mut app.auto_login),
            enrollment_wait: std::mem::take(&mut app.enrollment_wait),
            pending_auth_server: std::mem::take(&mut app.pending_auth_server),
            device_name_sync_pending: app.device_name_sync_pending,
            trust_devices: std::mem::take(&mut app.trust_devices),
            trust_requests: std::mem::take(&mut app.trust_requests),
            trust_loading: app.trust_loading,
            trust_error: std::mem::take(&mut app.trust_error),
            trust_purge_pending: std::mem::take(&mut app.trust_purge_pending),
            device_request_busy: app.device_request_busy,
            trust_inflight: std::mem::take(&mut app.trust_inflight),
            device_rename: std::mem::take(&mut app.device_rename),
            send_in_flight: app.send_in_flight,
            send_count: app.send_count,
            retry_in_flight: app.retry_in_flight,
            moments: std::mem::take(&mut app.moments),
            moments_has_more: app.moments_has_more,
            moments_cursor: std::mem::take(&mut app.moments_cursor),
            moments_load_request: app.moments_load_request,
            moments_error: std::mem::take(&mut app.moments_error),
            core_available: app.core_available,
            core_error: std::mem::take(&mut app.core_error),
            key_persistent: app.key_persistent,
            key_detail: std::mem::take(&mut app.key_detail),
            forget_key_pending: app.forget_key_pending,
            frame_time: app.frame_time,
            manual_refresh_enabled: app.ui_settings.manual_refresh_enabled,
            reader: std::mem::take(&mut app.reader),
            last_sync_at: app.last_sync_at,
            agents: std::mem::take(&mut app.agents),
            agents_loading: app.agents_loading,
            agents_error: std::mem::take(&mut app.agents_error),
            agent_create: std::mem::take(&mut app.agent_create),
            agent_edit: std::mem::take(&mut app.agent_edit),
            read_only_conversations: std::mem::take(&mut app.read_only_conversations),
            conversations: std::mem::take(&mut app.conversations),
            core_meta: std::mem::take(&mut app.core_meta),
            selected: app.selected,
            history: std::mem::take(&mut app.history),
            reported_read: std::mem::take(&mut app.reported_read),
            screen: app.screen,
            nav: app.nav,
            pod_system: std::mem::take(&mut app.pod_system),
            demo_mode: app.demo_mode,
            login_server: std::mem::take(&mut app.login.server),
            login_mode: app.login.mode,
        }
    }

    /// 维护注意：与 `take_from` 双侧同步字段；见该函数注释。
    pub(super) fn apply_to(self, app: &mut PodApp) {
        app.conn_state = self.conn_state;
        app.connected = self.connected;
        app.connection = self.connection;
        app.busy = self.busy;
        app.login_cancelling = self.login_cancelling;
        app.sync_error = self.sync_error;
        app.notifications_ready = self.notifications_ready;
        app.server_info = self.server_info;
        app.auth = self.auth;
        app.login_error = self.login_error;
        app.register_blocked = self.register_blocked;
        app.auto_login = self.auto_login;
        app.enrollment_wait = self.enrollment_wait;
        app.pending_auth_server = self.pending_auth_server;
        app.device_name_sync_pending = self.device_name_sync_pending;
        app.trust_devices = self.trust_devices;
        app.trust_requests = self.trust_requests;
        app.trust_loading = self.trust_loading;
        app.trust_error = self.trust_error;
        app.trust_purge_pending = self.trust_purge_pending;
        app.device_request_busy = self.device_request_busy;
        app.trust_inflight = self.trust_inflight;
        app.device_rename = self.device_rename;
        app.send_in_flight = self.send_in_flight;
        app.send_count = self.send_count;
        app.retry_in_flight = self.retry_in_flight;
        app.moments = self.moments;
        app.moments_has_more = self.moments_has_more;
        app.moments_cursor = self.moments_cursor;
        app.moments_load_request = self.moments_load_request;
        app.moments_error = self.moments_error;
        app.core_available = self.core_available;
        app.core_error = self.core_error;
        app.key_persistent = self.key_persistent;
        app.key_detail = self.key_detail;
        app.forget_key_pending = self.forget_key_pending;
        app.frame_time = self.frame_time;
        app.ui_settings.manual_refresh_enabled = self.manual_refresh_enabled;
        app.reader = self.reader;
        app.last_sync_at = self.last_sync_at;
        app.agents = self.agents;
        app.agents_loading = self.agents_loading;
        app.agents_error = self.agents_error;
        app.agent_create = self.agent_create;
        app.agent_edit = self.agent_edit;
        app.read_only_conversations = self.read_only_conversations;
        app.conversations = self.conversations;
        app.core_meta = self.core_meta;
        app.selected = self.selected;
        app.history = self.history;
        app.reported_read = self.reported_read;
        app.screen = self.screen;
        app.nav = self.nav;
        app.pod_system = self.pod_system;
        app.demo_mode = self.demo_mode;
        app.login.server = self.login_server;
        app.login.mode = self.login_mode;
    }

    pub(super) fn apply_conversations_view(
        &mut self,
        snapshots: Vec<ConversationSnapshot>,
    ) -> Vec<UiEffect> {
        let previous_selected = self.selected;
        // FLOW-PERF-06：消息窗口是当前 view 的内存态，不随每个快照 clone 正文。把旧
        // conversations 整体 mem::take 出来，按 id 把 messages Vec move 给新 view
        // （同分配地址/容量；旧会话被快照淘汰时其窗口随之释放）。
        let previous = std::mem::take(&mut self.conversations);
        let mut previous_messages: HashMap<ConversationId, Vec<crate::demo::Message>> = previous
            .into_iter()
            .map(|conversation| (conversation.id, conversation.messages))
            .collect();
        self.core_meta.clear();
        let mut views: Vec<Conversation> = Vec::with_capacity(snapshots.len());
        for snapshot in snapshots {
            self.core_meta.insert(
                snapshot.view_id,
                CoreMeta {
                    protocol_id: snapshot.protocol_id,
                    last_seq: snapshot.last_seq,
                },
            );
            let mut view = snapshot.view;
            if let Some(messages) = previous_messages.remove(&view.id) {
                view.messages = messages;
            }
            views.push(view);
        }
        // M4：把本地合成的「Pod系统」普通会话按最后活动时间并入（不置顶）；必须在
        // still_present 判断之前并入（与 PodApp::merge_pod_system_view 同规则）。
        let now_ms = super::wall_now_ms();
        let _ = self.pod_system.expire_due(now_ms);
        if self.auth.is_some() && !self.demo_mode {
            let pod = self.pod_system.conversation_view(now_ms);
            crate::pod_system::merge_conversation(&mut views, pod);
        }
        let still_present = previous_selected
            .is_some_and(|id| views.iter().any(|conversation| conversation.id == id));
        if !still_present {
            self.selected = views.first().map(|conversation| conversation.id);
        }
        self.conversations = views;
        let mut effects = Vec::new();
        if let Some(id) = self.selected {
            let needs_messages = self
                .conversations
                .iter()
                .find(|conversation| conversation.id == id)
                .is_some_and(|conversation| conversation.messages.is_empty());
            if needs_messages {
                effects.push(UiEffect::LoadMessages(id));
            }
            effects.push(UiEffect::MarkReadSelected);
        }
        effects
    }

    /// 内核消息行 → 选中会话的视图摘要/未读（PodApp::apply_message_row 的纯 state 版）。
    pub(super) fn apply_message_row(&mut self, row: &MessageRow) {
        let view_id = crate::view::view_id(&row.conversation_id);
        let Some(conversation) = self
            .conversations
            .iter_mut()
            .find(|conversation| conversation.id == view_id)
        else {
            return;
        };
        if self.selected != Some(view_id) {
            return;
        }
        let view_message = crate::view::message(row);
        if let Some(index) = crate::view::find_message_index(&conversation.messages, row) {
            conversation.messages[index] = view_message;
        } else {
            conversation.messages.push(view_message);
            crate::view::sort_messages(&mut conversation.messages);
        }
        if row.seq > 0
            && let Some(meta) = self.core_meta.get_mut(&view_id)
        {
            meta.last_seq = meta.last_seq.max(row.seq);
        }
        conversation.last_message = row.text.lines().next().unwrap_or_default().to_owned();
        conversation.updated_at = crate::view::clock(row.at_ms);
        conversation.sort_at_ms = row.at_ms;
    }

    pub(super) fn finish_trust_request(&mut self, request_id: u64) {
        if self.trust_inflight.remove(&request_id).is_some() {
            let (loading, busy) = super::settings_actions::trust_busy_flags(&self.trust_inflight);
            self.trust_loading = loading;
            self.device_request_busy = busy;
        }
    }

    pub(super) fn finish_device_request_action(&mut self, target_request_id: &str) {
        self.trust_inflight.retain(|_, kind| match kind {
            TrustRequestKind::Approve(id) | TrustRequestKind::Reject(id) => id != target_request_id,
            _ => true,
        });
        let (loading, busy) = super::settings_actions::trust_busy_flags(&self.trust_inflight);
        self.trust_loading = loading;
        self.device_request_busy = busy;
    }

    fn reset_after_logout_view(&mut self) {
        self.auth = None;
        self.pending_auth_server = None;
        self.server_info = None;
        self.auto_login = None;
        self.forget_key_pending = false;
        self.register_blocked = None;
        self.enrollment_wait = None;
        self.connected = false;
        self.conn_state = ConnState::Idle;
        self.connection = ConnState::Idle.label().to_owned();
        self.sync_error = None;
        self.login_error = None;
        self.busy = false;
        self.login_cancelling = false;
        self.send_in_flight = 0;
        self.retry_in_flight = 0;
        self.last_sync_at = 0.0;
        self.trust_devices.clear();
        self.trust_requests.clear();
        self.trust_loading = false;
        self.trust_inflight.clear();
        self.moments_load_request = None;
        self.trust_error = None;
        self.trust_purge_pending = None;
        self.device_rename = None;
        self.device_name_sync_pending = false;
        self.device_request_busy = false;
        self.notifications_ready = false;
    }
}

/// 不经过旧 UI 路径、在此模块可纯回放的事件。
///
/// 不能纯化（需要 conversations/agents/附件 thread-local）的事件原样返回 `Err`。
pub(super) fn reduce_worker_event(
    state: &mut SessionViewState,
    request_id: u64,
    event: WorkerEvent,
) -> Vec<UiEffect> {
    let mut effects = Vec::new();
    match event {
        WorkerEvent::State {
            state: next_state,
            detail,
        } => {
            let was_online = state.connected;
            state.conn_state = next_state;
            state.connected = next_state.is_online();
            state.connection = detail.unwrap_or_else(|| next_state.label().to_owned());
            state.busy = next_state.is_login_busy();
            if !state.busy {
                state.login_cancelling = false;
            }
            if next_state.is_online() {
                state.sync_error = None;
                state.notifications_ready = true;
                if !was_online {
                    effects.push(UiEffect::RefreshTrust);
                }
            }
        }
        WorkerEvent::ServerInfo(info) => state.server_info = Some(info),
        WorkerEvent::AuthFailed(error) => {
            state.pending_auth_server = None;
            state.login_error = Some(error);
            state.busy = false;
            state.login_cancelling = false;
            state.connected = false;
            state.conn_state = ConnState::Idle;
            state.connection = ConnState::Idle.label().to_owned();
            state.auto_login = None;
            state.enrollment_wait = None;
        }
        WorkerEvent::EnrollmentPending(pending) => {
            let wait = EnrollmentWait::from_pending(
                &pending,
                state.frame_time,
                state.enrollment_wait.as_ref(),
            );
            effects.push(UiEffect::Info(format!(
                "新设备入网：等待老设备批准（request={} device={} fingerprint={} account={} expires_at={}）",
                wait.request_id,
                wait.device_id,
                wait.fingerprint,
                crate::logging::mask_account_id(&wait.account_id),
                wait.expires_at
            )));
            state.enrollment_wait = Some(wait);
            state.login_error = None;
            state.register_blocked = None;
            state.auto_login = None;
            state.busy = true;
            state.login_cancelling = false;
            state.conn_state = ConnState::Authenticating;
            state.connection = "等待老设备批准…".to_owned();
        }
        WorkerEvent::EnrollmentEnded { outcome, message } => {
            state.pending_auth_server = None;
            effects.push(UiEffect::Info(format!(
                "新设备入网等待结束：outcome={outcome:?}"
            )));
            state.enrollment_wait = None;
            state.busy = false;
            state.login_cancelling = false;
            state.connected = false;
            state.conn_state = ConnState::Idle;
            state.connection = ConnState::Idle.label().to_owned();
            state.auto_login = None;
            state.login_error = Some(message);
            effects.push(UiEffect::Notice {
                text: "新设备入网未完成：请查看登录页提示后重试".to_owned(),
                at: state.frame_time,
            });
        }
        WorkerEvent::RegisterBlocked { reason } => {
            state.pending_auth_server = None;
            effects.push(UiEffect::Info(
                "注册被本地绑定守卫拒绝（不联网）：引导清空本机数据".to_owned(),
            ));
            state.busy = false;
            state.login_cancelling = false;
            state.connected = false;
            state.conn_state = ConnState::Idle;
            state.connection = ConnState::Idle.label().to_owned();
            state.auto_login = None;
            state.login_error = None;
            state.register_blocked = Some(reason);
            state.enrollment_wait = None;
            effects.push(UiEffect::Notice {
                text: "本机已绑定账号：请用已有账号登录，或「清空本机数据」后重新注册".to_owned(),
                at: state.frame_time,
            });
        }
        WorkerEvent::AutoLoginSkipped {
            reason,
            clear_session,
        } => {
            state.pending_auth_server = None;
            effects.push(UiEffect::Info(format!("自动登录跳过：{reason}")));
            state.auto_login = None;
            state.busy = false;
            state.login_cancelling = false;
            state.connected = false;
            state.conn_state = ConnState::Idle;
            state.connection = ConnState::Idle.label().to_owned();
            state.login_error = Some(reason);
            state.enrollment_wait = None;
            if clear_session {
                effects.push(UiEffect::ClearSessionRecord);
            }
        }
        WorkerEvent::KeyStorage { persistent, detail } => {
            state.key_persistent = Some(persistent);
            state.key_detail = detail;
            if !persistent {
                effects.push(UiEffect::Notice {
                    text: "设备密钥不可用：本次登录不会保留（重启需重新登录）".to_owned(),
                    at: state.frame_time,
                });
            }
        }
        WorkerEvent::DeviceKeyForgotten { deleted, error } => {
            state.forget_key_pending = false;
            match error {
                None => {
                    state.key_persistent = Some(false);
                    state.key_detail = if deleted {
                        "本机设备密钥已删除：下次登录需重新注册设备".to_owned()
                    } else {
                        "本机没有可删除的设备密钥文件".to_owned()
                    };
                    effects.push(UiEffect::ClearSessionRecord);
                    effects.push(UiEffect::Notice {
                        text: if deleted {
                            "已忘记本机密钥：下次登录需要重新注册设备".to_owned()
                        } else {
                            "本机没有设备密钥文件可删除（会话记录已清除）".to_owned()
                        },
                        at: state.frame_time,
                    });
                }
                Some(error) => effects.push(UiEffect::Notice {
                    text: format!("忘记本机密钥失败：{error}"),
                    at: state.frame_time,
                }),
            }
        }
        WorkerEvent::LoggedOut { reason } => {
            state.reset_after_logout_view();
            effects.push(UiEffect::ResetAfterLogout);
            if let Some(reason) = reason {
                effects.push(UiEffect::Notice {
                    text: reason,
                    at: state.frame_time,
                });
            }
        }
        WorkerEvent::SyncFailed(error) => {
            let first_failure = state.sync_error.is_none();
            state.sync_error = Some(error.clone());
            if first_failure {
                let retry_hint = if state.manual_refresh_enabled {
                    "（可点会话页「刷新」重试）"
                } else {
                    "（稍后会自动重试）"
                };
                effects.push(UiEffect::Notice {
                    text: format!("同步失败：{error}{retry_hint}"),
                    at: state.frame_time,
                });
            }
        }
        WorkerEvent::SendSettled {
            client_msg_id,
            result,
            error_code,
        } => {
            state.send_in_flight = state.send_in_flight.saturating_sub(1);
            let now = state.frame_time;
            match result {
                Ok(seq) => {
                    state.send_count = state.send_count.saturating_add(1);
                    effects.push(UiEffect::Notice {
                        text: format!("已发送（seq {seq}）"),
                        at: now,
                    });
                }
                Err(error) => {
                    let hint = if error_code.as_deref() == Some(codes::AGENT_NOT_ATTACHED) {
                        ""
                    } else {
                        "（点聊天页「重试失败消息」可复用同幂等键）"
                    };
                    effects.push(UiEffect::Notice {
                        text: format!("{error}{hint}"),
                        at: now,
                    });
                }
            }
            let _ = client_msg_id;
        }
        WorkerEvent::RetrySettled(result) => {
            state.retry_in_flight = state.retry_in_flight.saturating_sub(1);
            let now = state.frame_time;
            effects.push(UiEffect::Notice {
                text: match result {
                    Ok(()) => "重试已结算".to_owned(),
                    Err(error) => error,
                },
                at: now,
            });
        }
        WorkerEvent::Moments {
            items,
            has_more,
            cursor,
            append,
        } => {
            if append {
                if state.moments_load_request != Some(request_id) {
                    effects.push(UiEffect::Info(format!(
                        "忽略过期动态分页回包 request_id={request_id}"
                    )));
                } else {
                    state.moments_load_request = None;
                    state.moments.extend(items);
                    state.moments_has_more = has_more;
                    state.moments_cursor = cursor;
                    state.moments_error = None;
                }
            } else {
                state.moments_load_request = None;
                state.moments = items;
                state.moments_has_more = has_more;
                state.moments_cursor = cursor;
                state.moments_error = None;
            }
        }
        WorkerEvent::MomentsError(error) => {
            if state.moments_load_request == Some(request_id) {
                state.moments_load_request = None;
            }
            state.moments_error = Some(error);
        }
        WorkerEvent::Notice(text) => effects.push(UiEffect::Notice {
            text,
            at: state.frame_time,
        }),
        WorkerEvent::TrustState { devices, requests } => {
            state.finish_trust_request(request_id);
            state.trust_devices = devices;
            state.trust_requests = requests;
            state.trust_error = None;
            let synced_name =
                device_name_sync_from_trust(state.device_name_sync_pending, &state.trust_devices);
            if let Some(name) = synced_name {
                effects.push(UiEffect::ApplyServerDeviceName(name));
            }
            state.device_name_sync_pending = false;
            effects.push(UiEffect::SyncTrustRequestsToPodSystem);
        }
        WorkerEvent::TrustActionFailed(error) => {
            state.finish_trust_request(request_id);
            state.trust_error = Some(error.clone());
            effects.push(UiEffect::Notice {
                text: error,
                at: state.frame_time,
            });
        }
        WorkerEvent::DeviceRequestSettled {
            request_id: target,
            state: next,
        } => {
            state.finish_device_request_action(&target);
            effects.push(UiEffect::HandleDeviceRequestSettled {
                request_id: target,
                state: next,
            });
        }
        WorkerEvent::DeviceRenamed { device } => {
            if let Some(existing) = state
                .trust_devices
                .iter_mut()
                .find(|known| known.device_id == device.device_id)
            {
                *existing = device.clone();
            } else {
                state.trust_devices.push(device.clone());
            }
            effects.push(UiEffect::ApplyServerDeviceName(device.name.clone()));
            state.trust_error = None;
            if state
                .device_rename
                .as_ref()
                .is_some_and(|dialog| dialog.device_id == device.device_id)
            {
                state.device_rename = None;
            }
            effects.push(UiEffect::Notice {
                text: format!("已重命名当前设备为「{}」", device.name),
                at: state.frame_time,
            });
        }
        WorkerEvent::DeviceRenameFailed { error } => {
            if let Some(dialog) = state.device_rename.as_mut() {
                dialog.submitting = false;
                dialog.error = Some(error);
            } else {
                effects.push(UiEffect::Notice {
                    text: error,
                    at: state.frame_time,
                });
            }
        }
        WorkerEvent::Agents(agents) => {
            state.agents = agents;
            state.agents_loading = false;
            state.agents_error = None;
        }
        WorkerEvent::AgentsFailed(error) => {
            state.agents_loading = false;
            state.agents_error = Some(error);
        }
        WorkerEvent::AgentCreated(agent) => {
            state.agent_create = None;
            if !state
                .agents
                .iter()
                .any(|existing| existing.agent_id == agent.agent_id)
            {
                state.agents.push(agent.clone());
            }
            effects.push(UiEffect::Notice {
                text: format!("已创建「{}」：等待桥接接入后收发消息", agent.name),
                at: state.frame_time,
            });
        }
        WorkerEvent::AgentCreateFailed(error) => {
            if let Some(dialog) = state.agent_create.as_mut() {
                dialog.submitting = false;
                dialog.error = Some(error);
            } else {
                effects.push(UiEffect::Notice {
                    text: error,
                    at: state.frame_time,
                });
            }
        }
        WorkerEvent::AgentUpdated(agent) => {
            state.agent_edit = None;
            if let Some(existing) = state
                .agents
                .iter_mut()
                .find(|existing| existing.agent_id == agent.agent_id)
            {
                *existing = agent.clone();
            } else {
                state.agents.push(agent.clone());
            }
            effects.push(UiEffect::Notice {
                text: format!("已更新「{}」", agent.name),
                at: state.frame_time,
            });
        }
        WorkerEvent::AgentUpdateFailed { agent_id, error } => {
            if let Some(dialog) = state.agent_edit.as_mut()
                && dialog.agent_id == agent_id
            {
                dialog.submitting = false;
                dialog.error = Some(error);
            } else {
                effects.push(UiEffect::Notice {
                    text: error,
                    at: state.frame_time,
                });
            }
        }
        WorkerEvent::AgentDeleted { agent_id } => {
            let (name, conversation_id) = state
                .agents
                .iter()
                .find(|agent| agent.agent_id == agent_id)
                .map(|agent| (agent.name.clone(), agent.conversation_id.clone()))
                .unwrap_or_else(|| (agent_id.clone(), None));
            if let Some(conversation_id) = conversation_id {
                state
                    .read_only_conversations
                    .insert(view::view_id(&conversation_id));
            }
            state.agents.retain(|agent| agent.agent_id != agent_id);
            if state
                .agent_edit
                .as_ref()
                .is_some_and(|dialog| dialog.agent_id == agent_id)
            {
                state.agent_edit = None;
            }
            effects.push(UiEffect::Notice {
                text: format!("已删除联系人「{name}」：历史消息保留，只读"),
                at: state.frame_time,
            });
        }
        WorkerEvent::AgentDeleteFailed { agent_id, error } => {
            if let Some(dialog) = state.agent_edit.as_mut()
                && dialog.agent_id == agent_id
            {
                dialog.deleting = false;
                dialog.error = Some(error);
            } else {
                effects.push(UiEffect::Notice {
                    text: error,
                    at: state.frame_time,
                });
            }
        }
        WorkerEvent::Authenticated(auth) => {
            let submitted_server = super::worker_events::session_server_for_authenticated(
                state.pending_auth_server.as_deref(),
                &state.login_server,
            );
            let source = if state.login_mode == LoginMode::Recover {
                RecoveryCodeSource::Recover
            } else {
                RecoveryCodeSource::Register
            };
            state.auth = Some(auth.clone());
            state.busy = false;
            state.login_cancelling = false;
            state.login_error = None;
            state.register_blocked = None;
            state.auto_login = None;
            state.enrollment_wait = None;
            state.pending_auth_server = None;
            state.device_name_sync_pending = true;
            effects.push(UiEffect::CompleteAuthentication {
                auth,
                submitted_server,
                source,
            });
        }
        WorkerEvent::Conversations(snapshots) => {
            effects.extend(state.apply_conversations_view(snapshots));
            effects.push(UiEffect::ConsumePendingRoute);
        }
        WorkerEvent::ConversationHidden { view_id, error } => {
            let now = state.frame_time;
            if let Some(error) = error {
                effects.push(UiEffect::Notice {
                    text: format!("隐藏会话失败：{error}"),
                    at: now,
                });
            } else {
                if state.selected == Some(view_id) {
                    let pod_system_id = crate::pod_system::POD_SYSTEM_VIEW_ID;
                    state.selected = Some(pod_system_id);
                    effects.push(UiEffect::SelectConversation(pod_system_id));
                }
                effects.push(UiEffect::Notice {
                    text: "已隐藏会话".to_owned(),
                    at: now,
                });
            }
        }
        WorkerEvent::ConversationCleared {
            view_id,
            deleted,
            error,
            read_error,
        } => {
            let now = state.frame_time;
            if let Some(error) = error {
                effects.push(UiEffect::Notice {
                    text: format!("清空聊天记录失败：{error}"),
                    at: now,
                });
            } else {
                let targets: Vec<ConversationId> = match view_id {
                    Some(id) => vec![id],
                    None => state
                        .conversations
                        .iter()
                        .filter(|conversation| {
                            conversation.id != crate::pod_system::POD_SYSTEM_VIEW_ID
                        })
                        .map(|conversation| conversation.id)
                        .collect(),
                };
                for id in targets {
                    if let Some(conversation) = state
                        .conversations
                        .iter_mut()
                        .find(|conversation| conversation.id == id)
                    {
                        conversation.messages.clear();
                        conversation.unread = 0;
                    }
                    state.history.forget(id);
                }
                let message = match view_id {
                    Some(_) => format!("已清空本机聊天记录（{deleted} 条）"),
                    None => match read_error {
                        Some(error) => {
                            format!("已清空本机所有聊天记录（{deleted} 条）；已读上报失败：{error}")
                        }
                        None => format!("已清空本机所有聊天记录（{deleted} 条）"),
                    },
                };
                effects.push(UiEffect::Notice {
                    text: message,
                    at: now,
                });
            }
        }
        WorkerEvent::Messages {
            view_id,
            rows,
            last_seq,
            has_more,
        } => {
            let messages = crate::view::messages(&rows);
            let oldest = crate::history::oldest_confirmed_seq(&messages);
            if let Some(conversation) = state
                .conversations
                .iter_mut()
                .find(|conversation| conversation.id == view_id)
            {
                conversation.messages = messages;
            }
            if let Some(meta) = state.core_meta.get_mut(&view_id) {
                meta.last_seq = meta.last_seq.max(last_seq);
            }
            state.history.reset(view_id, oldest, has_more && oldest > 0);
        }
        WorkerEvent::EarlierMessages {
            view_id,
            before_seq,
            rows,
            has_more,
            head_seq,
        } => {
            let older = crate::view::messages(&rows);
            let mut prepended = 0usize;
            if let Some(conversation) = state
                .conversations
                .iter_mut()
                .find(|conversation| conversation.id == view_id)
            {
                prepended = crate::history::prepend_messages(&mut conversation.messages, older);
            }
            let apply =
                state
                    .history
                    .apply_page(view_id, before_seq, head_seq, rows.len(), has_more);
            if !apply.has_more && (prepended > 0 || rows.is_empty()) {
                effects.push(UiEffect::Notice {
                    text: "已到最早消息".to_owned(),
                    at: state.frame_time,
                });
            }
            if let Some(conversation) = state
                .conversations
                .iter()
                .find(|conversation| conversation.id == view_id)
            {
                state.history.sync_oldest(
                    view_id,
                    crate::history::oldest_confirmed_seq(&conversation.messages),
                );
            }
        }
        WorkerEvent::EarlierMessagesFailed {
            view_id,
            before_seq,
            error,
        } => {
            state.history.fail(view_id, before_seq);
            effects.push(UiEffect::Notice {
                text: format!("{error}（可再次上滑重试）"),
                at: state.frame_time,
            });
        }
        WorkerEvent::Core(events) => {
            let mut flags = PumpFlags::default();
            for event in events {
                match event {
                    Event::MessageAppended { message, .. } => {
                        state.apply_message_row(&message);
                        if !message.is_mine && message.state == MessageState::Synced {
                            flags.mark_read = true;
                            effects.push(UiEffect::MaybeNotify(message));
                        }
                    }
                    Event::MessageUpdated { message, .. } => {
                        state.apply_message_row(&message);
                        if !message.is_mine && message.state == MessageState::Synced {
                            flags.mark_read = true;
                        }
                    }
                    Event::ReadUpdated {
                        conversation_id,
                        unread,
                        ..
                    } => {
                        let view_id = crate::view::view_id(&conversation_id);
                        if let Some(conversation) = state
                            .conversations
                            .iter_mut()
                            .find(|conversation| conversation.id == view_id)
                        {
                            conversation.unread = u32::try_from(unread.max(0)).unwrap_or(0);
                        }
                    }
                    Event::MomentCreated { .. }
                    | Event::MomentUpdated { .. }
                    | Event::MomentDeleted { .. } => flags.moments_refresh = true,
                    Event::DeviceRequest {
                        event,
                        request_id,
                        state,
                        device_id,
                        new_device_pubkey,
                        fingerprint,
                        roles,
                        expires_at,
                        server_time,
                    } => {
                        effects.push(UiEffect::OnDeviceRequest(
                            crate::pod_system::DeviceRequestEventFields {
                                event,
                                request_id,
                                state,
                                device_id,
                                new_device_pubkey,
                                fingerprint,
                                roles,
                                expires_at,
                                server_time,
                            },
                        ));
                    }
                    Event::TypingChanged { .. }
                    | Event::QueryResult { .. }
                    | Event::BackfillNeeded(_)
                    | Event::SessionStarted { .. }
                    | Event::SessionStateChanged { .. }
                    | Event::ConversationsChanged { .. }
                    | Event::ConnectionChanged { .. }
                    | Event::SyncStateChanged { .. }
                    | Event::AuthRequired { .. }
                    | Event::Closed { .. }
                    | Event::Error { .. }
                    | Event::Shutdown => {}
                }
            }
            if flags.moments_refresh {
                effects.push(UiEffect::RefreshMoments);
            }
            if flags.mark_read {
                effects.push(UiEffect::MarkReadSelected);
            }
        }
        WorkerEvent::ReadReported {
            view_id,
            read_seq,
            error,
        } => {
            if let Some(error) = error {
                if super::worker_events::read_report_releases_claim(
                    state.reported_read.get(&view_id).copied(),
                    read_seq,
                ) {
                    state.reported_read.remove(&view_id);
                }
                effects.push(UiEffect::Notice {
                    text: format!("已读上报失败：{error}（本地已读 {read_seq} 已推进）"),
                    at: state.frame_time,
                });
            } else {
                let latest_seq = state
                    .core_meta
                    .get(&view_id)
                    .map_or(read_seq, |meta| meta.last_seq);
                if super::worker_events::read_report_clears_unread(read_seq, latest_seq)
                    && let Some(conversation) = state
                        .conversations
                        .iter_mut()
                        .find(|conversation| conversation.id == view_id)
                {
                    conversation.unread = 0;
                }
            }
        }
        WorkerEvent::AgentConversation { agent_id, result } => match result {
            Ok(protocol_id) => {
                let view_id = crate::view::view_id(&protocol_id);
                state.screen = Screen::Shell;
                state.nav = NavSection::Conversations;
                state.selected = Some(view_id);
                let (agent_name, agent_attached) = if let Some(agent) = state
                    .agents
                    .iter_mut()
                    .find(|agent| agent.agent_id == agent_id)
                {
                    agent.conversation_id = Some(protocol_id.clone());
                    (agent.name.clone(), agent.is_attached())
                } else {
                    ("Agent".to_owned(), true)
                };
                effects.push(UiEffect::SelectConversation(view_id));
                let text = if agent_attached {
                    format!("已打开「{agent_name}」的会话")
                } else {
                    format!("已打开「{agent_name}」的会话：该 agent 未接入，等待桥接接入后收发消息")
                };
                effects.push(UiEffect::Notice {
                    text,
                    at: state.frame_time,
                });
            }
            Err(error) => {
                effects.push(UiEffect::Notice {
                    text: format!("{error}（可在联系页重试）"),
                    at: state.frame_time,
                });
            }
        },
        WorkerEvent::CoreUnavailable(error) => {
            state.core_available = false;
            state.core_error = Some(error);
        }
        WorkerEvent::CoreReady => {
            state.core_available = true;
            state.core_error = None;
            state.moments_error = None;
        }
        WorkerEvent::AttachmentReady { file_id, image } => {
            effects.push(UiEffect::DeliverAttachmentReady { file_id, image });
        }
        WorkerEvent::AttachmentFailed { file_id, error } => {
            effects.push(UiEffect::DeliverAttachmentFailed { file_id, error });
            effects.push(UiEffect::Notice {
                text: "图片附件加载失败（点击可重试）".to_owned(),
                at: state.frame_time,
            });
        }
        WorkerEvent::AttachmentSaved {
            file_id,
            path,
            request_id,
        } => {
            effects.push(UiEffect::ClearDownloadProgress {
                file_id: file_id.clone(),
                request_id,
            });
            effects.push(UiEffect::Info(format!("附件已保存：{file_id} → {path}")));
            effects.push(UiEffect::Notice {
                text: format!("已保存附件到 {path}"),
                at: state.frame_time,
            });
        }
        WorkerEvent::AttachmentProgress {
            file_id,
            received,
            total,
            request_id,
        } => {
            effects.push(UiEffect::DeliverAttachmentProgress {
                file_id,
                received,
                total,
                request_id,
            });
        }
        WorkerEvent::AttachmentDownloadCancelled {
            file_id,
            request_id,
        } => {
            effects.push(UiEffect::ClearDownloadProgress {
                file_id,
                request_id,
            });
        }
        WorkerEvent::AttachmentDownloadFailed {
            file_id,
            error,
            request_id,
        } => {
            effects.push(UiEffect::ClearDownloadProgress {
                file_id,
                request_id,
            });
            effects.push(UiEffect::Notice {
                text: error,
                at: state.frame_time,
            });
        }
        WorkerEvent::AttachmentPreviewReady { file_id, text } => {
            if let Some(reader) = state.reader.as_mut()
                && reader.file_id == file_id
            {
                reader.content = crate::ui::reader::ReaderContent::Ready(text);
            }
        }
        WorkerEvent::AttachmentPreviewFailed { file_id, error } => {
            if let Some(reader) = state.reader.as_mut()
                && reader.file_id == file_id
            {
                reader.content = crate::ui::reader::ReaderContent::Failed(error);
            }
        }
        WorkerEvent::AttachmentPreviewCancelled { file_id } => {
            if let Some(reader) = state.reader.as_mut()
                && reader.file_id == file_id
                && reader.is_loading()
            {
                reader.content =
                    crate::ui::reader::ReaderContent::Failed("预览加载已取消".to_owned());
            }
        }
        WorkerEvent::Stopped => {
            state.core_available = false;
            effects.push(UiEffect::ClearWorkerHandle);
        }
    }
    effects
}
