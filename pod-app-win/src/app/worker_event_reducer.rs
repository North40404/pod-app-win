//! worker 事件的纯 reducer（从 worker_events.rs 抽出）。
//!
//! 边界：
//! - `SessionViewState` 是本文件主动迁移的会话视图字段（不含 egui/worker thread-local）；
//! - `reduce_worker_event` 只改 state 并返回 `Vec<UiEffect>`（不做入队/持久化/附件 thread-local 写）；
//! - `PodApp::execute_ui_effects` 是薄壳，按顺序执行副作用；
//! - 全部 WorkerEvent 变体都在本文件的 match 中；需要入队/持久化/复杂 UI 方法的操作一律经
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
    pub attachment_uploads: crate::attachment_send::AttachmentUploadState,
    pub attachment_cleanup: Option<AttachmentCleanupDialog>,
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
    pub profile_page: Option<profile::ProfilePage>,
    pub profile_update_request: Option<u64>,
    pub group_create: Option<group::GroupCreateDialog>,
    pub group_info_page: Option<group::GroupInfoPage>,
    pub group_dissolve_confirm: Option<group::GroupDissolveConfirm>,
    pub group_remove_confirm: Option<group::GroupRemoveMemberConfirm>,
    pub read_only_conversations: HashSet<ConversationId>,
    pub conversations: Vec<Conversation>,
    pub contact_groups: Vec<worker::ContactGroupSnapshot>,
    pub core_meta: HashMap<ConversationId, CoreMeta>,
    pub selected: Option<ConversationId>,
    pub history: HistoryPager,
    /// H5：引用目标/窗口外 jump 临时只读视图 + quote cache（宿主 reducer 改；不写 DB）。
    pub quote_target: Option<crate::quote::QuoteTarget>,
    pub quote_jump: Option<crate::quote::QuoteJump>,
    pub highlight_message_seq: Option<i64>,
    pub highlight_until: f64,
    pub quote_cache: HashMap<crate::quote::QuoteCacheKey, crate::demo::Message>,
    /// H5：pin/mute 命令在途（Conversations/Notice 收敛）。
    pub preference_in_flight: bool,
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
    /// 资料更新成功：把新昵称/头像写回 settings.json 的 session 元数据。
    PersistProfileSession,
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
    /// H2：所有 CoreEvent::ReadUpdated 都经 gate 判定 Cancel（peer=true 也传；gate 会忽略）。
    NotificationReadUpdated {
        conversation_id: String,
        read_seq: i64,
        peer: bool,
    },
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
            attachment_uploads: std::mem::take(&mut app.attachment_uploads),
            attachment_cleanup: std::mem::take(&mut app.attachment_cleanup),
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
            profile_page: std::mem::take(&mut app.profile_page),
            profile_update_request: app.profile_update_request.take(),
            group_create: std::mem::take(&mut app.group_create),
            group_info_page: std::mem::take(&mut app.group_info_page),
            group_dissolve_confirm: std::mem::take(&mut app.group_dissolve_confirm),
            group_remove_confirm: std::mem::take(&mut app.group_remove_confirm),
            read_only_conversations: std::mem::take(&mut app.read_only_conversations),
            conversations: std::mem::take(&mut app.conversations),
            contact_groups: std::mem::take(&mut app.contact_groups),
            core_meta: std::mem::take(&mut app.core_meta),
            selected: app.selected,
            history: std::mem::take(&mut app.history),
            quote_target: app.quote_target.take(),
            quote_jump: app.quote_jump.take(),
            highlight_message_seq: app.highlight_message_seq,
            highlight_until: app.highlight_until,
            quote_cache: std::mem::take(&mut app.quote_cache),
            preference_in_flight: app.preference_in_flight,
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
        app.attachment_uploads = self.attachment_uploads;
        app.attachment_cleanup = self.attachment_cleanup;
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
        app.profile_page = self.profile_page;
        app.profile_update_request = self.profile_update_request;
        app.group_create = self.group_create;
        app.group_info_page = self.group_info_page;
        app.group_dissolve_confirm = self.group_dissolve_confirm;
        app.group_remove_confirm = self.group_remove_confirm;
        app.read_only_conversations = self.read_only_conversations;
        app.conversations = self.conversations;
        app.contact_groups = self.contact_groups;
        app.core_meta = self.core_meta;
        app.selected = self.selected;
        app.history = self.history;
        app.quote_target = self.quote_target;
        app.quote_jump = self.quote_jump;
        app.highlight_message_seq = self.highlight_message_seq;
        app.highlight_until = self.highlight_until;
        app.quote_cache = self.quote_cache;
        app.preference_in_flight = self.preference_in_flight;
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
        // H4：普通会话顺序唯一 owner 是 core `conversations::list`（hidden→pinned_at DESC→
        // last_message_at DESC→id ASC）。这里严格按快照顺序 push，**绝不重排普通行**；
        // 只随后对「Pod系统」做 pinned-aware 单行插入。
        let mut views: Vec<Conversation> = Vec::with_capacity(snapshots.len());
        for snapshot in snapshots {
            self.core_meta.insert(
                snapshot.view_id,
                CoreMeta {
                    protocol_id: snapshot.protocol_id,
                    last_seq: snapshot.last_seq,
                    raw_title: snapshot.raw_title,
                    muted: snapshot.muted,
                    is_group: snapshot.is_group,
                },
            );
            let mut view = snapshot.view;
            // H5：用同一 ConversationSnapshot.muted 填 Conversation.muted（列表/聊天菜单）与
            // CoreMeta.muted（H2 gate 输入），两者同源；view 的 db 投影不另成真值。
            view.muted = snapshot.muted;
            if let Some(messages) = previous_messages.remove(&view.id) {
                view.messages = messages;
            }
            views.push(view);
        }
        // M4/H4：把本地合成的「Pod系统」按 pinned-aware 单行插入普通会话列表（永不置顶、
        // 不重排普通行）；必须在 still_present 判断之前并入（与 PodApp::merge_pod_system_view 同规则）。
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
            // task-115：transient quote jump 只读；Conversations 全快照绝不触发 markRead/清 unread。
            if self.quote_jump.is_none() {
                effects.push(UiEffect::MarkReadSelected);
            }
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
        // H4：仅更新当前选中行的显示字段，不在此重排/推新顺序；worker 随后发 core 有序的
        // Conversations 全快照（MessageAppended/Updated → conversations_changed）覆盖顺序。
        conversation.sort_at_ms = row.at_ms;
        // H5：新入站/结算行可能带 reply/被引用目标出现；在会话窗口内重算 quote 块派生。
        let cache = self.quote_cache.clone();
        crate::quote::enrich_quotes(&mut conversation.messages, view_id, &cache);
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
        self.attachment_uploads = Default::default();
        self.attachment_cleanup = None;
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
        self.profile_page = None;
        self.profile_update_request = None;
        self.group_create = None;
        self.group_info_page = None;
        self.group_dissolve_confirm = None;
        self.group_remove_confirm = None;
        self.contact_groups.clear();
        self.quote_target = None;
        self.quote_jump = None;
        self.quote_cache.clear();
        self.highlight_message_seq = None;
        self.highlight_until = 0.0;
        self.preference_in_flight = false;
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
                // H2 硬约束：notifications_ready false→true 只改变 host.system_enabled 输入，
                // **不是** NotificationGate reset 时点（Reset 只在 CompleteAuthentication /
                // ResetAfterLogout / on_exit 等会话边界）；见 worker_events / actions。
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
        WorkerEvent::Notice(text) => {
            // H5：pin/mute 失败只发 Notice（不乐观改状态）；清在途禁用。
            state.preference_in_flight = false;
            effects.push(UiEffect::Notice {
                text,
                at: state.frame_time,
            });
        }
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
        WorkerEvent::ProfileUpdated(profile) => {
            // 只认当前在途 request_id（旧回包不得覆盖新输入/新资料）。
            if state.profile_update_request.is_some()
                && state.profile_update_request != Some(request_id)
            {
                effects.push(UiEffect::Info(format!(
                    "忽略过期资料更新回包 request_id={request_id}"
                )));
            } else {
                state.profile_update_request = None;
                let same_account = state.auth.as_ref().is_some_and(|auth| {
                    profile.account_id.is_empty() || auth.account_id == profile.account_id
                });
                if same_account {
                    let nickname = if profile.nickname.trim().is_empty() {
                        crate::worker::DEFAULT_NICKNAME.to_owned()
                    } else {
                        profile.nickname.trim().to_owned()
                    };
                    if let Some(auth) = state.auth.as_mut() {
                        auth.nickname = nickname.clone();
                        auth.avatar = profile.avatar.clone();
                    }
                    if let Some(page) = state.profile_page.as_mut() {
                        page.nickname = nickname.clone();
                        page.original_nickname = nickname;
                        page.avatar = profile.avatar.clone();
                        page.original_avatar = profile.avatar.clone();
                        page.saving = false;
                        page.error = None;
                    }
                    effects.push(UiEffect::PersistProfileSession);
                    effects.push(UiEffect::Notice {
                        text: "资料已更新".to_owned(),
                        at: state.frame_time,
                    });
                } else {
                    effects.push(UiEffect::Info(format!(
                        "忽略账号不匹配的资料更新回包 account_id={}",
                        profile.account_id
                    )));
                }
            }
        }
        WorkerEvent::ProfileUpdateFailed(error) => {
            if state.profile_update_request.is_some()
                && state.profile_update_request != Some(request_id)
            {
                effects.push(UiEffect::Info(format!(
                    "忽略过期资料更新失败回包 request_id={request_id}"
                )));
            } else {
                state.profile_update_request = None;
                if let Some(page) = state.profile_page.as_mut() {
                    page.saving = false;
                    page.error = Some(error.clone());
                }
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
            // H5：置顶/免打扰成功由 pref→ConversationsChanged 全快照收敛；清在途。
            state.preference_in_flight = false;
            effects.extend(state.apply_conversations_view(snapshots));
            effects.push(UiEffect::ConsumePendingRoute);
        }
        WorkerEvent::ContactGroups(snapshots) => {
            state.contact_groups = snapshots;
            // 如果正在查看的群聊信息已不在任何群快照（被解散/被移除），退回上一个页面。
            if let Some(page) = state.group_info_page.as_ref()
                && !state
                    .contact_groups
                    .iter()
                    .any(|snapshot| snapshot.view_id == page.view_id)
                && !state
                    .conversations
                    .iter()
                    .any(|conversation| conversation.id == page.view_id)
            {
                state.group_info_page = None;
                state.group_remove_confirm = None;
            }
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
                    // U-15：清空后是「已加载的空窗口」而非未装载，标记为空已装载，
                    // 让已选会话立即显示空消息态（否则 history.state=None 会被当作加载中）。
                    state.history.reset(id, 0, false);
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
            warm_pending,
        } => {
            let mut messages = crate::view::messages(&rows);
            // H5：主窗口替换 → 清该会话 quote cache（窗口外 jump 的临时缓存不跨窗口复用）；
            // 然后按新窗口派生 quote 块（同一窗口内可解析；否则「原文不可用」）。
            state.quote_cache.retain(|(cid, _), _| *cid != view_id);
            let cache = state.quote_cache.clone();
            crate::quote::enrich_quotes(&mut messages, view_id, &cache);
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
            // U-15：空窗口可能只是 warm 前快照（warm_pending=true），显式交给 History；
            // chat gate 只认 !warm_pending 的 loaded-empty，不因 history.state 是 Some 就显示空态。
            state.history.reset_with_warm_pending(
                view_id,
                oldest,
                has_more && oldest > 0,
                warm_pending,
            );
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
                // H5：前插后新目标可能在窗口内 → 重算 quote 块派生。
                let cache = state.quote_cache.clone();
                crate::quote::enrich_quotes(&mut conversation.messages, view_id, &cache);
            }
            let _ = state
                .history
                .apply_page(view_id, before_seq, head_seq, rows.len(), has_more);
            // 本地页耗尽后仍可用显式远端回源（remote_state != Exhausted）：只在真的没有
            // 任何更早来源时才提示「已到最早消息」。
            let no_older_left = state
                .history
                .state(view_id)
                .is_some_and(|history| !history.can_load_older());
            if no_older_left && (prepended > 0 || rows.is_empty()) {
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
        WorkerEvent::OlderMessages {
            view_id,
            before_seq,
            fetched,
            head_seq,
            server_has_more,
        } => {
            let apply = state.history.apply_remote_page(
                view_id,
                before_seq,
                head_seq,
                usize::try_from(fetched).unwrap_or(usize::MAX),
                server_has_more,
            );
            if !apply.has_more && (apply.prepended || fetched == 0) {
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
        WorkerEvent::OlderMessagesFailed {
            view_id,
            before_seq,
            error,
        } => {
            state.history.fail_remote(view_id, before_seq);
            effects.push(UiEffect::Notice {
                text: format!("{error}（可再次上滑重试）"),
                at: state.frame_time,
            });
        }
        WorkerEvent::MessageContextLoaded {
            view_id,
            target_message_id,
            target_seq,
            mut messages,
            target_found,
            after_loaded,
            after_error_code,
        } => {
            // H5：窗口外引用上下文回包（只读、transient）。仅当仍停留在同一会话且 jump
            // 目标未变时应用；旧请求（切换/返回/清空后）的结果直接丢弃。
            let same_jump = state.selected == Some(view_id)
                && state.quote_jump.as_ref().is_some_and(|jump| {
                    jump.view_id == view_id
                        && jump.target_message_id == target_message_id
                        && jump.target_seq == target_seq
                });
            if same_jump {
                // task-117：remote context 的 target sender=SYSTEM 仍视为不可引用（H-4 host
                // 第二道）：不缓存、不打开 transient、不改主窗口摘要，原文不可用 + Notice。
                let system_target = messages.iter().any(|message| {
                    message.message_id.as_deref() == Some(target_message_id.as_str())
                        && message.seq == target_seq
                        && message.role == crate::demo::Role::System
                });
                if !target_found || system_target {
                    state.quote_jump = None;
                    state.highlight_message_seq = None;
                    effects.push(UiEffect::Notice {
                        text: "引用原文不可用".to_owned(),
                        at: state.frame_time,
                    });
                } else {
                    // target 进入内存 quote cache（仅目标：可重算摘要）；再派生本次临时窗口
                    // 与主窗口的 quote 块（主窗口引用块由「原文不可用」更新为摘要）。
                    if let Some(target) = messages.iter().find(|message| {
                        message.message_id.as_deref() == Some(target_message_id.as_str())
                            && message.seq == target_seq
                    }) {
                        state
                            .quote_cache
                            .insert((view_id, target_message_id.clone()), target.clone());
                    }
                    let cache = state.quote_cache.clone();
                    crate::quote::enrich_quotes(&mut messages, view_id, &cache);
                    if let Some(conversation) = state
                        .conversations
                        .iter_mut()
                        .find(|conversation| conversation.id == view_id)
                    {
                        crate::quote::enrich_quotes(&mut conversation.messages, view_id, &cache);
                    }
                    state.quote_jump = Some(crate::quote::QuoteJump {
                        view_id,
                        target_message_id,
                        target_seq,
                        loading: false,
                        messages,
                        target_found: true,
                        after_loaded,
                        after_error_code,
                        error: None,
                    });
                    state.highlight_message_seq = Some(target_seq);
                    state.highlight_until = state.frame_time + 2.0;
                }
            }
        }
        WorkerEvent::MessageContextFailed {
            view_id,
            target_message_id,
            target_seq,
            error,
        } => {
            let same_jump = state.selected == Some(view_id)
                && state.quote_jump.as_ref().is_some_and(|jump| {
                    jump.view_id == view_id
                        && jump.target_message_id == target_message_id
                        && jump.target_seq == target_seq
                });
            if same_jump {
                // before 失败/401 等整体失败：不打开 before-only jump，回主窗口 + notice。
                state.quote_jump = None;
                state.highlight_message_seq = None;
                effects.push(UiEffect::Notice {
                    text: format!("引用原文加载失败：{error}"),
                    at: state.frame_time,
                });
            }
        }
        WorkerEvent::Core(events) => {
            let mut flags = PumpFlags::default();
            for event in events {
                match event {
                    Event::MessageAppended { message, replay } => {
                        state.apply_message_row(&message);
                        // replay=true 是 warm-start/远端历史/backfill 的旧消息重放：
                        // 只更新窗口，不得当新消息触发通知或已读（历史阅读不改 read/unread）。
                        if !replay && !message.is_mine && message.state == MessageState::Synced {
                            // task-115：transient quote jump 只读，incoming/结算也不得 markRead。
                            if state.quote_jump.is_none() {
                                flags.mark_read = true;
                            }
                            effects.push(UiEffect::MaybeNotify(message));
                        }
                    }
                    Event::MessageUpdated { message, replay } => {
                        state.apply_message_row(&message);
                        if !replay
                            && !message.is_mine
                            && message.state == MessageState::Synced
                            && state.quote_jump.is_none()
                        {
                            flags.mark_read = true;
                        }
                    }
                    Event::ConversationPreferenceChanged {
                        conversation_id,
                        pinned_at,
                        muted,
                    } => {
                        // H5：pref 是 pin/mute 的唯一增量真源；先于 ConversationsChanged。
                        // 同源更新 Conversation 视图与 CoreMeta.muted（H2 gate 输入），不本地排序，
                        // 不取消已显示 toast（Q-ENH-01 Windows 降级）。
                        let view_id = crate::view::view_id(&conversation_id);
                        if let Some(conversation) = state
                            .conversations
                            .iter_mut()
                            .find(|conversation| conversation.id == view_id)
                        {
                            conversation.pinned_at = pinned_at;
                            conversation.muted = muted;
                        }
                        if let Some(meta) = state.core_meta.get_mut(&view_id) {
                            meta.muted = muted;
                        }
                    }
                    Event::ReadUpdated {
                        conversation_id,
                        read_seq,
                        unread,
                        peer,
                    } => {
                        let view_id = crate::view::view_id(&conversation_id);
                        if let Some(conversation) = state
                            .conversations
                            .iter_mut()
                            .find(|conversation| conversation.id == view_id)
                        {
                            conversation.unread = u32::try_from(unread.max(0)).unwrap_or(0);
                        }
                        // H2：所有 ReadUpdated（含 peer）都交给 gate；只有 peer=false 且
                        // read_seq>=last_notified_seq 才返回 Cancel。ReadUpdated 不清 dedupe。
                        effects.push(UiEffect::NotificationReadUpdated {
                            conversation_id,
                            read_seq,
                            peer,
                        });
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
            // 双保险：即便本批中途 quote_jump 才变 Some，也不在 transient 内 markRead。
            if flags.mark_read && state.quote_jump.is_none() {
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
        WorkerEvent::GroupConversation {
            protocol_id,
            result,
        } => match result {
            Ok(()) => {
                let view_id = crate::view::view_id(&protocol_id);
                let name = state
                    .contact_groups
                    .iter()
                    .find(|snapshot| snapshot.view_id == view_id)
                    .map(|snapshot| snapshot.view.title.clone())
                    .unwrap_or_else(|| "群聊".to_owned());
                state.screen = Screen::Shell;
                state.nav = NavSection::Conversations;
                state.selected = Some(view_id);
                effects.push(UiEffect::SelectConversation(view_id));
                effects.push(UiEffect::Notice {
                    text: format!("已打开群聊「{name}」"),
                    at: state.frame_time,
                });
            }
            Err(error) => {
                effects.push(UiEffect::Notice {
                    text: format!("{error}（可在联系人页重试）"),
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
        WorkerEvent::AttachmentUploads(uploads) => {
            state.attachment_uploads = uploads;
        }
        WorkerEvent::AttachmentCleanupPreview(result) => {
            // 只认当前弹窗 loading 时发出的那条 preview request；取消/过期/错配回包一律忽略（无副作用）。
            let expected = state.attachment_cleanup.as_ref().is_some_and(|dialog| {
                dialog.phase == AttachmentCleanupPhase::LoadingPreview
                    && dialog.preview_request == Some(request_id)
            });
            if expected {
                match result {
                    Ok(preview) => {
                        // 契约 §7：preview 的 usage 可校准设置「已用/配额」；它包含 pending，
                        // 不能与 attached-only buckets 相加对比（UI 只展示 server 数字，不计算）。
                        state.attachment_uploads.usage = preview.usage.clone();
                        state.attachment_cleanup =
                            Some(AttachmentCleanupDialog::from_preview(preview));
                    }
                    Err(error) => {
                        if let Some(dialog) = state.attachment_cleanup.as_mut() {
                            dialog.phase = AttachmentCleanupPhase::PreviewError(error);
                            dialog.preview_request = None;
                        }
                    }
                }
            }
        }
        WorkerEvent::AttachmentCleanupResult(result) => {
            // cleanup 回包只认当前 Submitting 且 request id 匹配的这次提交（无重复入队/无过期覆盖）。
            let expected = state.attachment_cleanup.as_ref().is_some_and(|dialog| {
                dialog.phase == AttachmentCleanupPhase::Submitting
                    && dialog.submit_request == Some(request_id)
            });
            if expected {
                match result {
                    Ok(cleanup) => {
                        // 成功提示必须用响应 removedFiles/removedBytes（preview→confirm 期间 cutoff 可漂移）；
                        // 用响应 usage 校准「已用/配额」，然后关闭弹窗。
                        state.attachment_uploads.usage = cleanup.usage.clone();
                        state.attachment_cleanup = None;
                        effects.push(UiEffect::Notice {
                            text: format!(
                                "已清理 {} 个附件，释放 {}",
                                cleanup.removed_files,
                                crate::attachment_send::format_bytes(cleanup.removed_bytes)
                            ),
                            at: state.frame_time,
                        });
                    }
                    Err(error) => {
                        if let Some(dialog) = state.attachment_cleanup.as_mut() {
                            dialog.phase = AttachmentCleanupPhase::SubmitError(error);
                            dialog.submit_request = None;
                        }
                    }
                }
            }
        }
        WorkerEvent::GroupActionDone {
            action,
            group_id,
            agent_id,
        } => {
            use crate::worker::GroupActionKind;
            let view_id = crate::view::view_id(&group_id);
            let clear_page = |state: &mut SessionViewState| {
                if let Some(page) = state.group_info_page.as_mut()
                    && page.view_id == view_id
                {
                    page.submitting = false;
                    page.error = None;
                }
            };
            match action {
                GroupActionKind::Create => {
                    state.group_create = None;
                    state.nav = NavSection::Conversations;
                    state.selected = Some(view_id);
                    effects.push(UiEffect::SelectConversation(view_id));
                    effects.push(UiEffect::Notice {
                        text: "群聊已创建".to_owned(),
                        at: state.frame_time,
                    });
                }
                GroupActionKind::Rename => {
                    clear_page(state);
                    effects.push(UiEffect::Notice {
                        text: "群名已更新".to_owned(),
                        at: state.frame_time,
                    });
                }
                GroupActionKind::UpdateSettings => {
                    clear_page(state);
                    effects.push(UiEffect::Notice {
                        text: "群聊设置已更新".to_owned(),
                        at: state.frame_time,
                    });
                }
                GroupActionKind::AddAgent => {
                    clear_page(state);
                    let name = agent_id
                        .as_deref()
                        .and_then(|id| {
                            state
                                .agents
                                .iter()
                                .find(|agent| agent.agent_id == id)
                                .map(|agent| agent.name.clone())
                        })
                        .unwrap_or_else(|| "agent".to_owned());
                    effects.push(UiEffect::Notice {
                        text: format!("已邀请「{name}」加入群聊"),
                        at: state.frame_time,
                    });
                }
                GroupActionKind::RemoveMember => {
                    state.group_remove_confirm = None;
                    clear_page(state);
                    let name = agent_id
                        .as_deref()
                        .and_then(|id| {
                            state
                                .agents
                                .iter()
                                .find(|agent| agent.agent_id == id)
                                .map(|agent| agent.name.clone())
                        })
                        .unwrap_or_else(|| "agent".to_owned());
                    effects.push(UiEffect::Notice {
                        text: format!("已移除「{name}」"),
                        at: state.frame_time,
                    });
                }
                GroupActionKind::Dissolve => {
                    state.group_dissolve_confirm = None;
                    if state
                        .group_info_page
                        .as_ref()
                        .is_some_and(|page| page.view_id == view_id)
                    {
                        state.group_info_page = None;
                    }
                    if state.selected == Some(view_id) {
                        // 快照稍后到达时 `apply_conversations_view` 会选第一个可见会话；
                        // 先清掉已解散群的选中，避免这一小段窗口继续画它。
                        state.selected = None;
                    }
                    effects.push(UiEffect::Notice {
                        text: "群聊已解散".to_owned(),
                        at: state.frame_time,
                    });
                }
            }
        }
        WorkerEvent::GroupActionFailed {
            action,
            group_id,
            error,
            ..
        } => {
            use crate::worker::GroupActionKind;
            if action == GroupActionKind::Create {
                if let Some(dialog) = state.group_create.as_mut() {
                    dialog.submitting = false;
                    dialog.error = Some(error);
                } else {
                    effects.push(UiEffect::Notice {
                        text: error,
                        at: state.frame_time,
                    });
                }
            } else {
                let view_id = crate::view::view_id(&group_id);
                if action == GroupActionKind::Dissolve {
                    state.group_dissolve_confirm = None;
                }
                if action == GroupActionKind::RemoveMember {
                    state.group_remove_confirm = None;
                }
                let mut shown_in_page = false;
                if let Some(page) = state.group_info_page.as_mut()
                    && page.view_id == view_id
                {
                    page.submitting = false;
                    page.error = Some(error.clone());
                    shown_in_page = true;
                }
                if !shown_in_page {
                    effects.push(UiEffect::Notice {
                        text: error,
                        at: state.frame_time,
                    });
                }
            }
        }
        WorkerEvent::Stopped => {
            state.core_available = false;
            effects.push(UiEffect::ClearWorkerHandle);
        }
    }
    effects
}
