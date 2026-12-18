//! 门面内部类型 ↔ 边界 DTO 的转换（唯一允许做映射的地方）。
//!
//! 方向：内核 → 边界（事件/DTO/错误）。反向只有 [`FfiCoreConfig`] → 内核启动参数。
//! 转换函数保持**纯函数**（不读环境、不联网、不写盘），便于表驱动单测（android/05 §6.1）。
//!
//! M2 约定（ffi-contract §4）：
//! - 消息/动态事件带**完整** `FfiMessage`/`FfiMoment`（正文 ≤4000 码点、附件仅元数据）；
//! - 可扩展线上取值一律 `String` 原样透传（`as_str()`）；未知取值不 panic；
//! - 头像类字符串空串归一为 `None`（与 Kotlin bridge 模型一致）；
//! - `read_seq` 不在 `db::Conversation` 上，由调用方经 `Core::conversation_read_seq` 补齐后传入。

use std::time::Duration;

use crate::config::{CoreConfig, ServerProfile};
use crate::db::{Conversation, MessagePage, MessageRow};
use crate::moments::{Moment, MomentPage};
use crate::net::{AccountProfile, DeviceInfo, DeviceRequestStatus, SessionInfo};
use crate::protocol::frames::TypingState;
use crate::protocol::types::{MemberRef, MessageAttachment};
use crate::runtime::query::{EarlierPage, QueryOutcome};
use crate::runtime::{
    AgentAttachState, AgentSummary, AuthOutcome, BackfillOutcome, CoreIdentity,
    DeviceEnrollmentInfo, Event, LoginOutcome, SessionState, StoredIdentity,
};
use crate::sync::SyncPhase as ConnectionPhase;

use super::dto::{
    FfiAbiInfo, FfiAccountInfo, FfiAgentSummary, FfiAttachmentInfo, FfiAuthSession,
    FfiBackfillResult, FfiConversationMember, FfiConversationSummary, FfiCoreConfig, FfiDeviceInfo,
    FfiEvent, FfiLoginResult, FfiMemberRef, FfiMessage, FfiMessagePage, FfiMessageSender,
    FfiMoment, FfiMomentAuthor, FfiMomentPage, FfiNewDeviceEnrollment, FfiPendingRequest,
    FfiSessionState, FfiStoredIdentity, FfiSyncPhase,
};
use super::error::auth_reason_tag;

/// 未登录/首次启动的占位账号 id：与桌面端 `pod-app-win` 的 `LOCAL_ACCOUNT_ID` 一致。
///
/// 13 字符 Crockford base32 小写，能通过 `Core::start` 的身份格式校验；登录/注册成功后
/// 内核用真实账号覆盖（core/01 §10）。
pub const LOCAL_ACCOUNT_ID: &str = "acc0000000000";
/// 未登录/首次启动的占位设备 id：与桌面端 `pod-app-win` 的 `LOCAL_DEVICE_ID` 一致。
pub const LOCAL_DEVICE_ID: &str = "d1";

/// 空串头像归一为 `None`（bridge 模型 `avatar: String?`）。
fn avatar_opt(avatar: String) -> Option<String> {
    if avatar.is_empty() {
        None
    } else {
        Some(avatar)
    }
}

/// 可选头像归一（`db::Conversation.avatar` 已是 `Option<String>`，但可能为空串）。
fn avatar_opt_opt(avatar: Option<String>) -> Option<String> {
    avatar.filter(|value| !value.is_empty())
}

impl FfiCoreConfig {
    /// 拆成内核启动参数（`CoreConfig` + 注入身份）；URL 原样使用。
    ///
    /// 只做字段映射与默认值填充，不做校验：格式非法由 `Core::start` 统一拒绝并转
    /// `FfiError::Local { kind: Config }`（保持「校验只有一处」）。
    #[must_use]
    pub fn into_core_parts(self) -> (CoreConfig, CoreIdentity) {
        let server_base_url = self.server_base_url.clone();
        self.into_core_parts_with_url(server_base_url)
    }

    /// 同 [`Self::into_core_parts`]，但以 `server_base_url` 覆盖配置里的 URL
    /// （`startWithStores` 在空串时传占位 `https://pod.invalid`，不联网）。
    #[must_use]
    pub fn into_core_parts_with_url(self, server_base_url: String) -> (CoreConfig, CoreIdentity) {
        let mut config = CoreConfig::new(ServerProfile::new(server_base_url), self.data_dir);
        if let Some(log_filter) = self.log_filter {
            config.log_filter = log_filter;
        }
        config.worker_threads = self.worker_threads.map(|threads| threads as usize);
        let account_id = self
            .account_id
            .unwrap_or_else(|| LOCAL_ACCOUNT_ID.to_owned());
        let device_id = self.device_id.unwrap_or_else(|| LOCAL_DEVICE_ID.to_owned());
        (config, CoreIdentity::new(account_id, device_id))
    }
}

impl From<SessionState> for FfiSessionState {
    fn from(state: SessionState) -> Self {
        match state {
            SessionState::Authenticated => Self::Authenticated,
            SessionState::LoggedOut => Self::LoggedOut,
        }
    }
}

impl From<ConnectionPhase> for FfiSyncPhase {
    fn from(phase: ConnectionPhase) -> Self {
        match phase {
            ConnectionPhase::Offline => Self::Offline,
            ConnectionPhase::Connecting => Self::Connecting,
            ConnectionPhase::Handshaking => Self::Handshaking,
            ConnectionPhase::CatchingUp => Self::CatchingUp,
            ConnectionPhase::Online => Self::Online,
            ConnectionPhase::Backoff => Self::Backoff,
            ConnectionPhase::Degraded => Self::Degraded,
            ConnectionPhase::Terminal => Self::Terminal,
        }
    }
}

// ---------------------------------------------------------------------------
// 认证 / 设备 / 入网
// ---------------------------------------------------------------------------

impl From<AccountProfile> for FfiAccountInfo {
    fn from(profile: AccountProfile) -> Self {
        Self {
            account_id: profile.account_id,
            nickname: profile.nickname,
            avatar: avatar_opt(profile.avatar),
        }
    }
}

/// 会话快照 + 可选恢复种子 → `FfiAuthSession`（登录/入网时 seed 恒 `None`）。
#[must_use]
pub fn auth_session_from(session: SessionInfo, recovery_seed: Option<String>) -> FfiAuthSession {
    FfiAuthSession {
        account: FfiAccountInfo::from(session.account),
        device_id: session.device_id,
        recovery_seed,
    }
}

/// `AuthOutcome`（注册/找回/入网完成）→ `FfiAuthSession`（种子编码为 26 字符小写 Crockford）。
#[must_use]
pub fn auth_outcome_to_ffi(outcome: AuthOutcome) -> FfiAuthSession {
    let AuthOutcome {
        session,
        recovery_seed,
    } = outcome;
    auth_session_from(session, recovery_seed.map(|seed| seed.encode()))
}

/// `LoginOutcome`（密码/自动登录）→ `FfiLoginResult`（永不产生 `PendingApproval`）。
#[must_use]
pub fn login_outcome_to_ffi(outcome: LoginOutcome) -> FfiLoginResult {
    match outcome {
        LoginOutcome::Authenticated(session) => FfiLoginResult::Authenticated {
            session: auth_session_from(session, None),
        },
        LoginOutcome::DeviceNotRegistered => FfiLoginResult::DeviceNotRegistered,
    }
}

impl From<DeviceRequestStatus> for FfiPendingRequest {
    fn from(status: DeviceRequestStatus) -> Self {
        Self {
            request_id: status.request_id,
            state: status.state,
            device_id: status.device_id,
            device_name: status.device_name,
            platform: status.platform,
            fingerprint: status.fingerprint,
            roles: status
                .roles
                .into_iter()
                .map(|role| role.as_str().to_owned())
                .collect(),
            created_at: status.created_at,
            expires_at: status.expires_at,
        }
    }
}

impl From<DeviceInfo> for FfiDeviceInfo {
    fn from(device: DeviceInfo) -> Self {
        Self {
            device_id: device.device_id,
            name: device.name,
            platform: device.platform,
            roles: device
                .roles
                .into_iter()
                .map(|role| role.as_str().to_owned())
                .collect(),
            fingerprint: device.fingerprint,
            created_at: device.created_at,
            last_seen_at: device.last_seen_at,
            revoked_at: device.revoked_at,
            current: device.current,
        }
    }
}

impl From<DeviceEnrollmentInfo> for FfiNewDeviceEnrollment {
    fn from(info: DeviceEnrollmentInfo) -> Self {
        Self {
            request_id: info.request_id,
            device_id: info.device_id,
            device_name: info.device_name,
            fingerprint: info.fingerprint,
            state: info.state,
            created_at: info.created_at,
            expires_at: info.expires_at,
        }
    }
}

/// `StoredIdentity` + 服务器 origin → `FfiStoredIdentity`。
#[must_use]
pub fn stored_identity_to_ffi(
    identity: StoredIdentity,
    server_origin: Option<String>,
) -> FfiStoredIdentity {
    FfiStoredIdentity {
        account_id: identity.account_id,
        device_id: identity.device_id,
        key_id: identity.key_id,
        server_origin,
    }
}

// ---------------------------------------------------------------------------
// 消息 / 会话
// ---------------------------------------------------------------------------

impl From<MessageAttachment> for FfiAttachmentInfo {
    fn from(attachment: MessageAttachment) -> Self {
        Self {
            file_id: attachment.id,
            kind: attachment.kind.as_str().to_owned(),
            name: attachment.name,
            mime: attachment.mime,
            size: attachment.size,
            duration_ms: attachment.duration_ms,
        }
    }
}

impl From<MemberRef> for FfiMemberRef {
    fn from(member: MemberRef) -> Self {
        Self {
            kind: member.kind.as_str().to_owned(),
            id: member.id,
            name: member.name,
        }
    }
}

impl From<MessageRow> for FfiMessage {
    /// 消息行 → 完整 `FfiMessage`（正文/附件元数据/mentions/引用；不含附件字节）。
    fn from(row: MessageRow) -> Self {
        let MessageRow {
            id,
            conversation_id,
            message_id,
            client_msg_id,
            seq,
            at_ms,
            sender,
            text,
            attachments,
            mentions,
            reply_to_id,
            state,
            is_mine,
            created_at: _,
        } = row;
        Self {
            row_id: id,
            conversation_id,
            message_id,
            client_msg_id,
            seq,
            at_ms,
            sender: FfiMessageSender {
                kind: sender.kind.as_str().to_owned(),
                id: sender.id,
                name: sender.name,
            },
            text,
            state: state.as_str().to_owned(),
            is_mine,
            attachments: attachments
                .into_iter()
                .map(FfiAttachmentInfo::from)
                .collect(),
            mentions: mentions.into_iter().map(FfiMemberRef::from).collect(),
            reply_to_id,
        }
    }
}

impl From<MessagePage> for FfiMessagePage {
    fn from(page: MessagePage) -> Self {
        Self {
            messages: page.messages.into_iter().map(FfiMessage::from).collect(),
            has_more: page.has_more,
            head_seq: page.head_seq,
            tail_seq: page.tail_seq,
            last_seq: page.last_seq,
            local_floor_seq: page.local_floor_seq,
        }
    }
}

/// `messagesBefore` 的收敛页（`EarlierPage`；`last_seq` 由 core 新字段透传）→ `FfiMessagePage`。
#[must_use]
pub fn earlier_page_to_ffi(page: EarlierPage) -> FfiMessagePage {
    message_page_from_parts(
        page.messages,
        page.has_more,
        page.head_seq,
        page.tail_seq,
        page.last_seq,
        page.local_floor_seq,
    )
}

/// 辅助：组装 `FfiMessagePage`（避免两处重复）。
#[allow(clippy::too_many_arguments)]
fn message_page_from_parts(
    messages: Vec<MessageRow>,
    has_more: bool,
    head_seq: Option<i64>,
    tail_seq: Option<i64>,
    last_seq: i64,
    local_floor_seq: i64,
) -> FfiMessagePage {
    FfiMessagePage {
        messages: messages.into_iter().map(FfiMessage::from).collect(),
        has_more,
        head_seq,
        tail_seq,
        last_seq,
        local_floor_seq,
    }
}

/// `db::Conversation` + 本机已读游标 → `FfiConversationSummary`（`read_seq` 由调用方补齐）。
#[must_use]
pub fn conversation_to_ffi(conversation: &Conversation, read_seq: i64) -> FfiConversationSummary {
    FfiConversationSummary {
        conversation_id: conversation.conversation_id.clone(),
        conversation_type: conversation.conversation_type.as_str().to_owned(),
        title: conversation.title.clone(),
        avatar: avatar_opt_opt(conversation.avatar.clone()),
        last_seq: conversation.last_seq,
        read_seq,
        unread_count: conversation.unread_count,
        last_preview: conversation.last_preview.clone(),
        last_message_at: conversation.last_message_at,
        draft_text: conversation.draft_text.clone(),
        muted: conversation.muted,
        pinned_at: conversation.pinned_at,
        updated_at: conversation.updated_at,
        members: conversation
            .members
            .iter()
            .map(|member| FfiConversationMember {
                kind: member.kind.as_str().to_owned(),
                id: member.id.clone(),
                role: member.role.as_str().to_owned(),
                display_name: member.display_name.clone(),
                avatar: avatar_opt(member.avatar.clone()),
            })
            .collect(),
    }
}

// ---------------------------------------------------------------------------
// 联系人 / 动态
// ---------------------------------------------------------------------------

impl From<AgentSummary> for FfiAgentSummary {
    fn from(agent: AgentSummary) -> Self {
        let attach_state = match &agent.attach {
            AgentAttachState::AttachedOnline => "attached_online",
            AgentAttachState::AttachedOffline => "attached_offline",
            AgentAttachState::Detached => "detached",
        };
        Self {
            agent_id: agent.agent_id,
            name: agent.name,
            avatar: avatar_opt(agent.avatar),
            visibility: agent.visibility,
            attach_state: attach_state.to_owned(),
            harness_id: agent.harness_id,
            conversation_id: agent.conversation_id,
        }
    }
}

impl From<Moment> for FfiMoment {
    fn from(moment: Moment) -> Self {
        let Moment {
            id,
            author,
            text,
            attachments,
            created_at,
            visibility,
        } = moment;
        Self {
            moment_id: id,
            author: FfiMomentAuthor {
                kind: author.kind.as_str().to_owned(),
                id: author.id,
                name: author.name,
                avatar: avatar_opt(author.avatar),
            },
            text,
            created_at,
            visibility: visibility.as_str().to_owned(),
            attachments: attachments
                .into_iter()
                .map(FfiAttachmentInfo::from)
                .collect(),
        }
    }
}

impl From<MomentPage> for FfiMomentPage {
    fn from(page: MomentPage) -> Self {
        Self {
            items: page.items.into_iter().map(FfiMoment::from).collect(),
            has_more: page.has_more,
            cursor: page.cursor,
        }
    }
}

// ---------------------------------------------------------------------------
// Backfill（消息缺口补拉；docs/pod-app-android/10-Backfill契约与记录.md）
// ---------------------------------------------------------------------------

impl From<BackfillOutcome> for FfiBackfillResult {
    /// 补拉结果 1:1 投影：`fetched`/`applied`/`last_seq`/`complete` 语义见 core 契约 §3。
    fn from(outcome: BackfillOutcome) -> Self {
        Self {
            fetched: outcome.fetched,
            applied: outcome.applied,
            last_seq: outcome.last_seq,
            complete: outcome.complete,
        }
    }
}

// ---------------------------------------------------------------------------
// 事件 v2（ffi-contract §4.4.1）
// ---------------------------------------------------------------------------

impl From<Event> for FfiEvent {
    /// 事件穷尽映射：内核新增 `Event` 变体时编译期强制同步（不静默丢事件）。
    fn from(event: Event) -> Self {
        match event {
            Event::SessionStarted {
                account_id,
                device_id,
            } => Self::SessionStarted {
                account_id,
                device_id,
            },
            Event::SessionStateChanged {
                state,
                account_id,
                device_id,
            } => Self::SessionStateChanged {
                state: state.into(),
                account_id,
                device_id,
            },
            Event::ConversationsChanged { count } => Self::ConversationsChanged {
                count: count_i64(count),
            },
            Event::MessageAppended { message, replay } => Self::MessageAppended {
                message: FfiMessage::from(*message),
                replay,
            },
            Event::MessageUpdated { message, replay } => Self::MessageUpdated {
                message: FfiMessage::from(*message),
                replay,
            },
            Event::ReadUpdated {
                conversation_id,
                read_seq,
                unread,
                peer,
            } => Self::ReadUpdated {
                conversation_id,
                read_seq,
                unread,
                peer,
            },
            Event::TypingChanged {
                conversation_id,
                member,
                state,
                expires_at,
            } => {
                // 先把 `typing` 算出来再消耗 `state`（`TypingState` 未知线上值按 `false`）。
                let typing = matches!(&state, TypingState::Start);
                Self::TypingChanged {
                    conversation_id,
                    member: FfiMemberRef::from(member),
                    typing,
                    state: state.as_str().to_owned(),
                    expires_at,
                }
            }
            Event::ConnectionChanged {
                phase,
                reconnect_attempt,
            } => Self::ConnectionChanged {
                phase: phase.into(),
                reconnect_attempt,
            },
            Event::SyncStateChanged { rev, reason } => Self::SyncStateChanged {
                rev,
                reason: reason.as_str().to_owned(),
            },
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
            } => Self::DeviceRequest {
                event: event.as_str().to_owned(),
                request_id,
                state,
                device_id,
                new_device_pubkey,
                fingerprint,
                roles: roles
                    .into_iter()
                    .map(|role| role.as_str().to_owned())
                    .collect(),
                expires_at,
                server_time,
            },
            Event::BackfillNeeded(request) => Self::BackfillNeeded {
                conversation_id: request.conversation_id,
                after_seq: request.after_seq,
                until_seq: request.until_seq,
                reason: request.reason.as_str().to_owned(),
            },
            Event::AuthRequired { reason } => Self::AuthRequired {
                reason: auth_reason_tag(reason),
            },
            Event::Closed {
                reason,
                retry_after,
            } => Self::Closed {
                reason: reason.as_str().to_owned(),
                retry_after_ms: retry_after.map(duration_ms),
            },
            Event::QueryResult { request_id, result } => Self::QueryResult {
                request_id,
                kind: query_outcome_tag(&result).to_owned(),
            },
            Event::MomentCreated { moment } => Self::MomentCreated {
                moment: FfiMoment::from(*moment),
            },
            Event::MomentUpdated { moment } => Self::MomentUpdated {
                moment: FfiMoment::from(*moment),
            },
            Event::MomentDeleted { moment_id } => Self::MomentDeleted { moment_id },
            Event::Error { scope, message } => Self::Error {
                scope: scope.to_owned(),
                message,
            },
            Event::Shutdown => Self::Shutdown,
        }
    }
}

/// `usize` 计数 → `i64`（跨边界计数统一 `i64`，core/03 §6.2）。
fn count_i64(count: usize) -> i64 {
    i64::try_from(count).unwrap_or(i64::MAX)
}

/// `Duration` → 毫秒（`i64`；跨边界时间统一毫秒）。
fn duration_ms(duration: Duration) -> i64 {
    i64::try_from(duration.as_millis()).unwrap_or(i64::MAX)
}

/// `QueryOutcome` → 线上标签（负载不跨边界；结果由后续分页接口按需拉取）。
fn query_outcome_tag(outcome: &QueryOutcome) -> &'static str {
    match outcome {
        QueryOutcome::Conversations(_) => "conversations",
        QueryOutcome::MessagesPage(_) => "messages_page",
        QueryOutcome::FileMeta(_) => "file_meta",
        QueryOutcome::SyncStatus(_) => "sync_status",
        QueryOutcome::Diagnostics(_) => "diagnostics",
    }
}

/// 供 `FfiAbiInfo` 构造（集中版本号，避免散落）。
#[must_use]
pub fn abi_info(interface_version: u32) -> FfiAbiInfo {
    FfiAbiInfo {
        core_version: crate::VERSION.to_owned(),
        protocol_version: crate::protocol::PROTOCOL_VERSION,
        interface_version,
    }
}
