//! 乐观发送状态机、结算/失败/重试与失败码分类（core/02 §4.4；草案 §4.3/§1.5）。
//!
//! # 状态机
//!
//! ```text
//! (发送) pending ──Settle──▶ synced
//!              ├──Fail────▶ failed ──Retry──▶ pending
//!              └──Abandon─▶ abandoned      （再发须换新 clientMsgId）
//! failed ──Abandon──▶ abandoned
//! failed/abandoned ──Settle（幂等命中）──▶ synced
//! synced ──(任何发送事件)──▶ 拒绝（已结算）
//! ```
//!
//! 状态迁移是纯函数 [`next_message_state`]；`db` 在同一事务里同时写 `messages` 与
//! `outbox`（core/02 §3.4：「messages 是展示事实，outbox 是发送意图」）。
//!
//! # 失败分类与退避
//!
//! 失败码分类以草案 §1.5 的 `code` 为准（[`classify_code`]），`CoreError` 只做入口
//! 适配（[`classify_core_error`]）；处置见 [`decide_failure`]：
//!
//! - 网络/5xx/`internal`/`unavailable`/`rate_limited` → 重试，退避 1s→2s→…→60s
//!   （±20% 确定性抖动），`attempts ≤ 8`；
//! - 权限/内容/幂等冲突/会话失效 → `failed`（用户可见「重试/删除」）；
//! - 超过 8 次或离线 >24h → `abandoned`（再发须新 `clientMsgId`）；
//! - 认证失效/未就绪/取消 → 暂停发送队列（不消耗重试次数）。

use crate::error::{CoreError, TransportKind};
use crate::protocol::errors::codes;
use crate::protocol::types::Message as MessageDto;

use super::model::{
    ClientMsgId, Message, MessageError, MessageState, SendEvent, is_valid_message_id, splitmix64,
};

/// 单条发送的最大尝试次数（core/02 §4.4：`attempts ≤ 8`）。
pub const MAX_ATTEMPTS: u32 = 8;

/// 离线超过该时长后放弃发送（core/02 §4.4：离线 >24h → `abandoned`）。
pub const MAX_OFFLINE_MS: i64 = 24 * 60 * 60 * 1000;

/// 首次退避基数（1s）。
pub const BACKOFF_BASE_MS: i64 = 1_000;

/// 退避上限（60s）。
pub const BACKOFF_CAP_MS: i64 = 60_000;

/// 退避抖动比例（±20%）。
const JITTER_PERCENT: i64 = 20;

/// 发送失败大类（core/02 §4.4 失败表；判定依据是草案 §1.5 的 `code`）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum FailureCategory {
    /// 网络/超时/断流（可重试）。
    Network,
    /// 服务端忙：5xx、`internal`、`unavailable`、`rate_limited`、`storage_full`（可重试）。
    ServerBusy,
    /// 认证失效（401/`invalid_token`/`device_revoked`）：暂停队列等待重登。
    AuthRequired,
    /// 会话未就绪（未登录/切换中）：暂停队列。
    NotReady,
    /// 已取消：不重试也不置失败。
    Cancelled,
    /// 权限不足（`not_member`/`forbidden_role`/`conversation_read_only`）。
    Permission,
    /// 内容非法（`text_too_long`/`empty_message`/`invalid_*`/`too_many_mentions` 等）。
    Content,
    /// 会话失效（`conversation_not_found`/`agent_not_attached`）。
    ConversationGone,
    /// 幂等冲突（409 `idempotency_conflict`）：同 `clientMsgId` 不同会话/体。
    IdempotencyConflict,
    /// 其它不可重试错误（协议/存储/内部等）。
    Terminal,
}

impl FailureCategory {
    /// 是否值得退避重试。
    #[must_use]
    pub const fn is_retryable(&self) -> bool {
        matches!(self, Self::Network | Self::ServerBusy)
    }

    /// 是否应暂停发送队列（不消耗重试次数，等待外部恢复）。
    #[must_use]
    pub const fn is_pause(&self) -> bool {
        matches!(self, Self::AuthRequired | Self::NotReady | Self::Cancelled)
    }

    /// 稳定短名（日志/诊断用，不面向用户）。
    #[must_use]
    pub const fn as_str(&self) -> &'static str {
        match self {
            Self::Network => "network",
            Self::ServerBusy => "server_busy",
            Self::AuthRequired => "auth_required",
            Self::NotReady => "not_ready",
            Self::Cancelled => "cancelled",
            Self::Permission => "permission",
            Self::Content => "content",
            Self::ConversationGone => "conversation_gone",
            Self::IdempotencyConflict => "idempotency_conflict",
            Self::Terminal => "terminal",
        }
    }
}

/// 发送失败的纯数据描述（不携带 `CoreError`，便于跨模块/FFI 传递）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SendFailure {
    /// 失败大类。
    pub category: FailureCategory,
    /// 服务端错误码（草案 §1.5）；网络错误为 `None`。
    pub code: Option<String>,
    /// HTTP 状态码（网络错误为 `None`）。
    pub status: Option<u16>,
    /// 服务端建议退避（`details.retryAfterMs`/`Retry-After`）；有则优先于本地退避。
    pub retry_after_ms: Option<i64>,
    /// 诊断信息（网络层描述或服务端 `message` 原样）；**不生成用户文案**。
    pub detail: Option<String>,
}

impl SendFailure {
    /// 网络失败（可重试）。
    #[must_use]
    pub fn network(detail: impl Into<String>) -> Self {
        Self {
            category: FailureCategory::Network,
            code: None,
            status: None,
            retry_after_ms: None,
            detail: Some(detail.into()),
        }
    }

    /// 取消（不重试、不置失败）。
    #[must_use]
    pub fn cancelled() -> Self {
        Self {
            category: FailureCategory::Cancelled,
            code: None,
            status: None,
            retry_after_ms: None,
            detail: None,
        }
    }

    /// 由服务端失败信封构造；分类以 `code` 为准（草案 §1.5）。
    #[must_use]
    pub fn from_server(status: u16, code: impl Into<String>, detail: Option<String>) -> Self {
        let code = code.into();
        Self {
            category: classify_code(status, &code),
            code: Some(code),
            status: Some(status),
            retry_after_ms: None,
            detail,
        }
    }

    /// 是否值得退避重试。
    #[must_use]
    pub fn is_retryable(&self) -> bool {
        self.category.is_retryable()
    }

    /// 是否暂停队列。
    #[must_use]
    pub fn is_pause(&self) -> bool {
        self.category.is_pause()
    }
}

/// 失败处置（纯决策；`db`/`sync` 按此更新 `messages` 与 `outbox`）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FailureAction {
    /// 重排重试：`outbox.state = retry`、`attempts += 1`、`next_attempt_at = now + delay`；
    /// `messages.state` 保持 `pending`。
    Retry {
        /// 本次重试对应的尝试序号（1 起）。
        attempt: u32,
        /// 退避毫秒数。
        delay_ms: i64,
        /// 下次可发送的绝对毫秒时间。
        next_attempt_at: i64,
    },
    /// 终态失败：`messages.state = failed`、`outbox.state = failed`（保留错误码供 UI）。
    Fail,
    /// 放弃：`messages.state = abandoned`、`outbox.state = failed`；手动重发须新键。
    Abandon,
    /// 视为成功（幂等命中 `duplicate:true`）：结算原行。
    Settle,
    /// 暂停队列（认证失效/未就绪/取消）：不改状态、不消耗次数，等待外部恢复。
    Pause,
}

impl FailureAction {
    /// 是否需要重试。
    #[must_use]
    pub const fn is_retry(&self) -> bool {
        matches!(self, Self::Retry { .. })
    }

    /// 是否终态（不再自动发送）。
    #[must_use]
    pub const fn is_terminal(&self) -> bool {
        matches!(self, Self::Fail | Self::Abandon | Self::Settle)
    }
}

/// 手动重试时的幂等键决策（core/02 §4.4：同 `clientMsgId`；放弃态须新键）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RetryDecision {
    /// 复用同一 `clientMsgId`（`failed -> pending`）。
    ReuseClientMsgId,
    /// 必须生成新 `clientMsgId`（`abandoned` 后手动重发）。
    NewClientMsgId,
}

/// 手动重试的幂等键决策。
#[must_use]
pub fn retry_decision(state: MessageState) -> RetryDecision {
    match state {
        MessageState::Abandoned => RetryDecision::NewClientMsgId,
        MessageState::Synced | MessageState::Pending | MessageState::Failed => {
            RetryDecision::ReuseClientMsgId
        }
    }
}

/// 按草案 §1.5 的 `(status, code)` 分类失败；未知码按 `status` 保守兜底。
///
/// 「先权限后查重」由服务端保证（草案 §4.3）；本函数只决定客户端处置。
#[must_use]
pub fn classify_code(status: u16, code: &str) -> FailureCategory {
    const IDEMPOTENCY: &[&str] = &[codes::IDEMPOTENCY_CONFLICT];
    const PERMISSION: &[&str] = &[
        codes::NOT_MEMBER,
        codes::FORBIDDEN_ROLE,
        codes::CONVERSATION_READ_ONLY,
    ];
    const CONTENT: &[&str] = &[
        codes::TEXT_TOO_LONG,
        codes::EMPTY_MESSAGE,
        codes::INVALID_ATTACHMENTS,
        codes::INVALID_MENTIONS,
        codes::TOO_MANY_MENTIONS,
        codes::INVALID_REPLY,
        codes::MISSING_CLIENT_MSG_ID,
        codes::INVALID_CLIENT_MSG_ID,
        codes::INVALID_CONVERSATION_ID,
        codes::PAYLOAD_TOO_LARGE,
        codes::TOO_LARGE,
        codes::INVALID_SEQ,
    ];
    const CONVERSATION_GONE: &[&str] = &[codes::CONVERSATION_NOT_FOUND, codes::AGENT_NOT_ATTACHED];
    const SERVER_BUSY: &[&str] = &[
        codes::INTERNAL,
        codes::UNAVAILABLE,
        codes::RATE_LIMITED,
        codes::STORAGE_FULL,
    ];

    if IDEMPOTENCY.contains(&code) {
        return FailureCategory::IdempotencyConflict;
    }
    if PERMISSION.contains(&code) {
        return FailureCategory::Permission;
    }
    if CONTENT.contains(&code) {
        return FailureCategory::Content;
    }
    if CONVERSATION_GONE.contains(&code) {
        return FailureCategory::ConversationGone;
    }
    if SERVER_BUSY.contains(&code) {
        return FailureCategory::ServerBusy;
    }
    match status {
        401 => FailureCategory::AuthRequired,
        403 => FailureCategory::Permission,
        429 => FailureCategory::ServerBusy,
        status if status >= 500 => FailureCategory::ServerBusy,
        _ => FailureCategory::Terminal,
    }
}

/// 把内核错误适配为发送失败描述（发送路径统一入口）。
#[must_use]
pub fn classify_core_error(error: &CoreError) -> SendFailure {
    match error {
        CoreError::NotReady { reason } => SendFailure {
            category: FailureCategory::NotReady,
            code: None,
            status: None,
            retry_after_ms: None,
            detail: Some(reason.clone()),
        },
        CoreError::Cancelled => SendFailure::cancelled(),
        CoreError::Backpressure(detail) => SendFailure {
            category: FailureCategory::ServerBusy,
            code: None,
            status: None,
            retry_after_ms: None,
            detail: Some(detail.clone()),
        },
        CoreError::Transport {
            kind,
            message,
            retryable,
        } => SendFailure {
            category: if *kind == TransportKind::Cancelled {
                FailureCategory::Cancelled
            } else if *retryable {
                FailureCategory::Network
            } else {
                FailureCategory::Terminal
            },
            code: None,
            status: None,
            retry_after_ms: None,
            detail: Some(message.clone()),
        },
        CoreError::Protocol {
            status,
            code,
            message,
            details,
            ..
        } => SendFailure {
            category: classify_code(*status, code),
            code: Some(code.clone()),
            status: Some(*status),
            retry_after_ms: details.as_ref().and_then(|detail| detail.retry_after_ms),
            detail: Some(message.clone()),
        },
        CoreError::AuthRequired { .. } => SendFailure {
            category: FailureCategory::AuthRequired,
            code: None,
            status: None,
            retry_after_ms: None,
            detail: None,
        },
        CoreError::VersionMismatch { .. }
        | CoreError::Config(_)
        | CoreError::Storage(_)
        | CoreError::Crypto(_)
        | CoreError::Internal { .. } => SendFailure {
            category: FailureCategory::Terminal,
            code: None,
            status: None,
            retry_after_ms: None,
            detail: Some(error.to_string()),
        },
    }
}

/// 确定性抖动退避：1s→2s→4s→8s→16s→32s→60s（封顶），带 ±20% 抖动。
///
/// `attempt` 为 1 起的尝试序号；`seed` 通常取 [`stable_seed`]（按 `clientMsgId` 派生），
/// 保证同一消息的退避可复现、测试无需真实随机源（core/02 §4.4「±20% 抖动」）。
#[must_use]
pub fn backoff_delay_ms(attempt: u32, seed: u64) -> i64 {
    let exponent = attempt.saturating_sub(1).min(6);
    let base = BACKOFF_BASE_MS
        .saturating_mul(1_i64 << exponent)
        .min(BACKOFF_CAP_MS);
    let low = base * (100 - JITTER_PERCENT) / 100;
    let high = base * (100 + JITTER_PERCENT) / 100;
    let span = u64::try_from(high - low + 1).unwrap_or(1);
    let mut state = seed ^ u64::from(attempt).wrapping_mul(0x9E37_79B9_7F4A_7C15);
    let value = splitmix64(&mut state);
    low + i64::try_from(value % span).unwrap_or(0)
}

/// 由客户端幂等键派生稳定种子（FNV-1a 64；非密码学用途）。
#[must_use]
pub fn stable_seed(text: &str) -> u64 {
    let mut hash: u64 = 0xCBF2_9CE4_8422_2325;
    for byte in text.as_bytes() {
        hash ^= u64::from(*byte);
        hash = hash.wrapping_mul(0x0000_0100_0000_01B3);
    }
    hash
}

/// 根据失败与尝试次数/离线时长决定处置（core/02 §4.4 失败表）。
///
/// `attempts` 是该条目**已失败次数**（`outbox.attempts`）；`offline_ms` 是本地判定
/// 的离线时长（在线发送传 0）；`now_ms` 为当前毫秒时间。
#[must_use]
pub fn decide_failure(
    failure: &SendFailure,
    attempts: u32,
    offline_ms: i64,
    now_ms: i64,
    seed: u64,
) -> FailureAction {
    if failure.category.is_pause() {
        return FailureAction::Pause;
    }

    if !failure.is_retryable() {
        return FailureAction::Fail;
    }

    let attempt = attempts.saturating_add(1);
    if attempt > MAX_ATTEMPTS || offline_ms > MAX_OFFLINE_MS {
        return FailureAction::Abandon;
    }

    let server_delay = failure
        .retry_after_ms
        .filter(|delay| *delay > 0)
        .map(|delay| delay.clamp(BACKOFF_BASE_MS, BACKOFF_CAP_MS));
    let delay_ms = server_delay.unwrap_or_else(|| backoff_delay_ms(attempt, seed));

    FailureAction::Retry {
        attempt,
        delay_ms,
        next_attempt_at: now_ms.saturating_add(delay_ms),
    }
}

/// 乐观发送状态迁移表（纯函数）。
///
/// # Errors
///
/// 迁移非法（如已结算后再重试、放弃态复用旧 `clientMsgId`）返回
/// [`MessageError::InvalidTransition`]/[`MessageError::NeedsNewClientMsgId`]。
pub fn next_message_state(
    current: MessageState,
    event: SendEvent,
) -> Result<MessageState, MessageError> {
    let next = match (current, event) {
        // 已结算：只有幂等结算可重复（其余拒绝，避免回退）。
        (MessageState::Synced, SendEvent::Settle) => MessageState::Synced,
        (MessageState::Synced, _) => {
            return Err(MessageError::InvalidTransition {
                from: current,
                event,
            });
        }
        // 乐观行：正常发送生命周期。
        (MessageState::Pending, SendEvent::Settle) => MessageState::Synced,
        (MessageState::Pending, SendEvent::Fail) => MessageState::Failed,
        (MessageState::Pending, SendEvent::Abandon) => MessageState::Abandoned,
        (MessageState::Pending, SendEvent::Retry) => MessageState::Pending,
        // 失败行：可重试，也可被服务端幂等命中结算。
        (MessageState::Failed, SendEvent::Retry) => MessageState::Pending,
        (MessageState::Failed, SendEvent::Settle) => MessageState::Synced,
        (MessageState::Failed, SendEvent::Fail) => MessageState::Failed,
        (MessageState::Failed, SendEvent::Abandon) => MessageState::Abandoned,
        // 放弃行：同 clientMsgId 不再重试，但服务端若已有该消息仍可结算。
        (MessageState::Abandoned, SendEvent::Retry) => {
            return Err(MessageError::NeedsNewClientMsgId);
        }
        (MessageState::Abandoned, SendEvent::Settle) => MessageState::Synced,
        (MessageState::Abandoned, SendEvent::Fail | SendEvent::Abandon) => MessageState::Abandoned,
    };
    Ok(next)
}

/// 结算乐观行（core/02 §4.4 第 5 步 / 幂等命中 `duplicate:true`）。
///
/// 写回 `seq/at/messageId`、状态转 `synced`；同步服务端权威可变字段；**本地
/// `id/client_msg_id/is_mine/created_at` 不变**（I1）。
///
/// # Errors
///
/// - 入参不是乐观行（已结算）→ [`MessageError::AlreadySettled`]；
/// - 会话不一致 → [`MessageError::ConversationMismatch`]；
/// - 服务端 `messageId`/`seq` 非法 → [`MessageError::InvalidMessageId`]。
pub fn settle_optimistic(optimistic: &Message, dto: &MessageDto) -> Result<Message, MessageError> {
    if !optimistic.is_optimistic() {
        return Err(MessageError::AlreadySettled);
    }
    if optimistic.conversation_id != dto.conversation_id {
        return Err(MessageError::ConversationMismatch {
            expected: optimistic.conversation_id.clone(),
            got: dto.conversation_id.clone(),
        });
    }
    if dto.seq <= 0 {
        return Err(MessageError::InvalidMessageId(dto.message_id.clone()));
    }
    if !is_valid_message_id(&dto.message_id) {
        return Err(MessageError::InvalidMessageId(dto.message_id.clone()));
    }

    let mut settled = optimistic.clone();
    // 服务端权威可变字段（text/attachments/mentions/sender_*）。
    settled.apply_authoritative(dto);
    settled.seq = dto.seq;
    settled.message_id = Some(dto.message_id.clone());
    settled.at_ms = dto.at;
    settled.state = MessageState::Synced;
    Ok(settled)
}

/// 失败置态：`pending -> failed/abandoned`（core/02 §4.4 失败表）。
///
/// # Errors
///
/// 目标状态必须是 `failed`/`abandoned`，且入参必须是乐观行。
pub fn fail_optimistic(message: &Message, target: MessageState) -> Result<Message, MessageError> {
    if !message.is_optimistic() {
        return Err(MessageError::AlreadySettled);
    }
    let event = match target {
        MessageState::Failed => SendEvent::Fail,
        MessageState::Abandoned => SendEvent::Abandon,
        MessageState::Pending | MessageState::Synced => {
            return Err(MessageError::InvalidTransition {
                from: message.state,
                event: SendEvent::Fail,
            });
        }
    };
    let next = next_message_state(message.state, event)?;
    let mut failed = message.clone();
    failed.state = next;
    Ok(failed)
}

/// 手动重试（`RetrySend`）：`failed -> pending`，复用同 `clientMsgId`。
///
/// # Errors
///
/// - 已结算 → [`MessageError::AlreadySettled`]；
/// - 已放弃 → [`MessageError::NeedsNewClientMsgId`]（手动重发须换新键）。
pub fn retry_optimistic(message: &Message) -> Result<Message, MessageError> {
    let next = next_message_state(message.state, SendEvent::Retry)?;
    let mut retried = message.clone();
    retried.state = next;
    Ok(retried)
}

/// 幂等命中（`duplicate:true`）是否应视为发送成功（core/02 §4.4）。
#[must_use]
pub const fn duplicate_is_success(duplicate: bool) -> bool {
    duplicate
}

/// 便利：由 `clientMsgId` 派生退避种子（`sync`/db 侧统一用该函数，勿另造随机源）。
#[must_use]
pub fn jitter_seed(client_msg_id: &ClientMsgId) -> u64 {
    stable_seed(client_msg_id.as_str())
}
