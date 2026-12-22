//! 本地消息模型与服务端 DTO ↔ 本地行映射（core/02 §3.3、§4.1；草案 §4.2）。
//!
//! 本地行对应账号库 `messages` 表的一行（core/02 §3.3）；字段命名用 Rust snake_case，
//! 与 SQL 列名的映射见各字段文档。服务端 DTO 是协议 [`MessageDto`]（camelCase，
//! 字段见 `crate::protocol::types`）。本文件只做数据映射与轻量校验，不做合并决策
//! （合并见 `crate::messages::timeline`）。

use crate::protocol::{
    MAX_ATTACHMENTS_PER_MESSAGE, MAX_CLIENT_MSG_ID_LEN, MAX_MENTIONS_PER_MESSAGE, MAX_TEXT_CHARS,
    MESSAGE_ID_PREFIX,
    types::{MemberRef, Message as MessageDto, MessageAttachment, ReplyRef, Sender, SenderKind},
};

/// 本地行 key：`messages.id`（INTEGER PRIMARY KEY）。
///
/// 行生命周期内不变；乐观结算只 UPDATE（core/02 §4.1 I1），因此 UI 可以安全引用。
pub type LocalRowId = i64;

/// 未确认行的 `seq` 占位值（core/02 §3.3：`0=未确认`）。
pub const OPTIMISTIC_SEQ: i64 = 0;

/// 本地消息状态（`messages.state`，core/02 §3.3）。
///
/// 状态机：`pending -> synced`（结算）/ `pending -> failed`（不可重试或超限）/
/// `failed -> pending`（`RetrySend` 复用同 `clientMsgId`）/ `failed -> abandoned`
/// （超过 8 次或离线 >24h，再发须换新 `clientMsgId`）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum MessageState {
    /// 已与服务端一致（`seq > 0`，有 `message_id`）。
    Synced,
    /// 乐观行：本地已落库、等待发送/回包（`seq = 0`）。
    Pending,
    /// 发送失败但可手动重试（同 `clientMsgId`）。
    Failed,
    /// 放弃（超次数/超时）；手动重发必须换新 `clientMsgId`。
    Abandoned,
}

impl MessageState {
    /// 对应 `messages.state` 列的线上字符串（冻结：schema CHECK 约束）。
    #[must_use]
    pub const fn as_str(&self) -> &'static str {
        match self {
            Self::Synced => "synced",
            Self::Pending => "pending",
            Self::Failed => "failed",
            Self::Abandoned => "abandoned",
        }
    }

    /// 从库中字符串还原；未知值返回 `None`（不 panic，调用方按损坏数据处理）。
    #[must_use]
    pub fn from_wire(raw: &str) -> Option<Self> {
        match raw {
            "synced" => Some(Self::Synced),
            "pending" => Some(Self::Pending),
            "failed" => Some(Self::Failed),
            "abandoned" => Some(Self::Abandoned),
            _ => None,
        }
    }

    /// 是否乐观行（`pending`/`failed`/`abandoned` 均为本地未确认态）。
    #[must_use]
    pub const fn is_optimistic(&self) -> bool {
        !matches!(self, Self::Synced)
    }

    /// 是否已结算。
    #[must_use]
    pub const fn is_synced(&self) -> bool {
        matches!(self, Self::Synced)
    }
}

impl std::fmt::Display for MessageState {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

/// 乐观发送状态机事件（core/02 §4.4）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum SendEvent {
    /// 发送成功/幂等命中：写回 `seq/at/messageId`，状态转 `synced`。
    Settle,
    /// 失败（不可重试）：转 `failed`。
    Fail,
    /// 手动重试（同 `clientMsgId`）：`failed -> pending`。
    Retry,
    /// 超次数/超时放弃：转 `abandoned`。
    Abandon,
}

impl SendEvent {
    /// 稳定短名（日志/诊断用）。
    #[must_use]
    pub const fn as_str(&self) -> &'static str {
        match self {
            Self::Settle => "settle",
            Self::Fail => "fail",
            Self::Retry => "retry",
            Self::Abandon => "abandon",
        }
    }
}

impl std::fmt::Display for SendEvent {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

/// 本地消息模型（对应 `messages` 表一行）。
///
/// 字段与 SQL 列（core/02 §3.3）一一对应：
///
/// | Rust 字段 | SQL 列 | 说明 |
/// |---|---|---|
/// | `id` | `id` | 本地稳定行 key |
/// | `conversation_id` | `conversation_id` | `c{n}` / `g{n}` |
/// | `message_id` | `message_id` | 服务端 `m{n}`；乐观行为 `None` |
/// | `client_msg_id` | `client_msg_id` | 幂等键；历史/他人消息为 `None` |
/// | `seq` | `seq` | 会话内序号；`0` = 未确认 |
/// | `at_ms` | `at_ms` | 服务端毫秒（乐观行先用本地时钟） |
/// | `sender_kind` | `sender_kind` | `account` / `agent` / `system` |
/// | `sender_id` | `sender_id` | 13 字符 accountId / `a{n}`；system 为 `""` |
/// | `sender_name` | `sender_name` | 发送时昵称快照 |
/// | `text` | `text` | 正文 |
/// | `attachments` | `attachments_json` | 附件有序快照（协议同形） |
/// | `mentions` | `mentions_json` | `MemberRef[]` |
/// | `reply_to_id` | `reply_to_id` | 引用消息 `messageId`（`m{n}`） |
/// | `state` | `state` | [`MessageState`] |
/// | `is_mine` | `is_mine` | 仅「本账号本人」为 true；自己的 agent 为 false |
/// | `created_at` | `created_at` | 本地落库毫秒时间戳 |
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Message {
    /// 本地行 key（UI 引用；结算不变）。
    pub id: LocalRowId,
    /// 会话 id。
    pub conversation_id: String,
    /// 服务端不可变 id（`m{n}`）；乐观行为 `None`。
    pub message_id: Option<String>,
    /// 客户端幂等键；服务端/他人消息为 `None`。
    pub client_msg_id: Option<ClientMsgId>,
    /// 会话内序号；`0` = 未确认（乐观行）。
    pub seq: i64,
    /// 消息时间（服务端毫秒；乐观行走本地时钟，结算覆盖）。
    pub at_ms: i64,
    /// 发送者类型。
    pub sender_kind: SenderKind,
    /// 发送者 id（13 字符 accountId/`a{n}`；system 为空串）。
    pub sender_id: String,
    /// 发送时昵称快照。
    pub sender_name: Option<String>,
    /// 正文，可为空串。
    pub text: String,
    /// 附件有序快照（`attachments_json`）。
    pub attachments: Vec<MessageAttachment>,
    /// 提及列表（`mentions_json`，≤32）。
    pub mentions: Vec<MemberRef>,
    /// 引用消息 `messageId`（`m{n}`）。
    pub reply_to_id: Option<String>,
    /// 引用消息本地 seq（与 reply_to_id 成对）。
    pub reply_to_seq: Option<i64>,
    /// 本地状态。
    pub state: MessageState,
    /// 是否本账号本人发出（`is_mine`；自己 agent 的消息为 `false`）。
    pub is_mine: bool,
    /// 本地创建时间（毫秒）。
    pub created_at: i64,
}

impl Message {
    /// 由服务端 DTO 构造已确认本地行（收到消息 / 拉历史页）。
    ///
    /// `is_mine` 由调用方按「`sender.kind == account` 且 `sender.id == 本账号`」计算；
    /// 自己 agent 的消息必须传 `false`（未读口径，草案 §4.6）。
    #[must_use]
    pub fn from_dto(row_id: LocalRowId, dto: &MessageDto, is_mine: bool, created_at: i64) -> Self {
        Self {
            id: row_id,
            conversation_id: dto.conversation_id.clone(),
            message_id: Some(dto.message_id.clone()),
            client_msg_id: None,
            seq: dto.seq,
            at_ms: dto.at,
            sender_kind: dto.sender.kind.clone(),
            sender_id: dto.sender.id.clone().unwrap_or_default(),
            sender_name: dto.sender.name.clone(),
            text: dto.text.clone(),
            attachments: dto.attachments.clone(),
            mentions: dto.mentions.clone(),
            reply_to_id: dto.reply_to.as_ref().map(|reply| reply.message_id.clone()),
            reply_to_seq: dto.reply_to.as_ref().map(|reply| reply.seq),
            state: MessageState::Synced,
            is_mine,
            created_at,
        }
    }

    /// 构造乐观行（`pending`，`seq = 0`、无 `message_id`）。
    ///
    /// 幂等键必须合法（[`ClientMsgId`] 已校验）；本函数只做类型层组装，不校验
    /// 正文/附件上限（那是发送命令入口的职责，见 [`validate_outgoing`]）。
    #[must_use]
    #[allow(clippy::too_many_arguments)]
    pub fn optimistic(
        row_id: LocalRowId,
        client_msg_id: ClientMsgId,
        conversation_id: impl Into<String>,
        at_ms: i64,
        sender_id: impl Into<String>,
        sender_name: Option<String>,
        text: impl Into<String>,
        attachments: Vec<MessageAttachment>,
        mentions: Vec<MemberRef>,
        reply_to_id: Option<String>,
        reply_to_seq: Option<i64>,
        created_at: i64,
    ) -> Self {
        Self {
            id: row_id,
            conversation_id: conversation_id.into(),
            message_id: None,
            client_msg_id: Some(client_msg_id),
            seq: OPTIMISTIC_SEQ,
            at_ms,
            sender_kind: SenderKind::Account,
            sender_id: sender_id.into(),
            sender_name,
            text: text.into(),
            attachments,
            mentions,
            reply_to_id,
            reply_to_seq,
            state: MessageState::Pending,
            is_mine: true,
            created_at,
        }
    }

    /// 是否乐观行（`seq == 0`）。
    #[must_use]
    pub const fn is_optimistic(&self) -> bool {
        self.seq == OPTIMISTIC_SEQ
    }

    /// 是否已确认（`seq > 0`）。
    #[must_use]
    pub const fn is_confirmed(&self) -> bool {
        self.seq > 0
    }

    /// 幂等键（`client_msg_id`）引用。
    #[must_use]
    pub fn client_msg_id(&self) -> Option<&ClientMsgId> {
        self.client_msg_id.as_ref()
    }

    /// 用服务端权威 DTO 覆盖可变字段，**不动 `id/seq/at`**（core/02 §4.3 第 1 步）。
    ///
    /// 用于 `messageId` 命中时更新正文/附件/提及/昵称等可变字段（v4 消息写入后不可变，
    /// 该分支主要防御旧数据与服务端快照修正）。
    pub fn apply_authoritative(&mut self, dto: &MessageDto) {
        self.sender_kind = dto.sender.kind.clone();
        self.sender_id = dto.sender.id.clone().unwrap_or_default();
        self.sender_name = dto.sender.name.clone();
        self.text = dto.text.clone();
        self.attachments = dto.attachments.clone();
        self.mentions = dto.mentions.clone();
        self.reply_to_id = dto.reply_to.as_ref().map(|reply| reply.message_id.clone());
        self.reply_to_seq = dto.reply_to.as_ref().map(|reply| reply.seq);
    }

    /// 转为协议 DTO（仅已确认行）。
    ///
    /// 本地只存 `reply_to_id`（`messageId`），协议 `replyTo` 还需要 `seq`；调用方
    /// 若知道被引用消息的 seq 一并传入，否则 `replyTo` 置空（UI 展示引用需另行查询）。
    #[must_use]
    pub fn to_dto(&self) -> Option<MessageDto> {
        if !self.is_confirmed() {
            return None;
        }
        let message_id = self.message_id.clone()?;
        let reply_to = match (&self.reply_to_id, self.reply_to_seq) {
            (Some(target), Some(seq)) => Some(ReplyRef {
                message_id: target.clone(),
                seq,
            }),
            _ => None,
        };
        let sender = Sender {
            kind: self.sender_kind.clone(),
            id: match self.sender_kind {
                SenderKind::System => None,
                _ => Some(self.sender_id.clone()),
            },
            name: self.sender_name.clone(),
        };
        Some(MessageDto {
            message_id,
            conversation_id: self.conversation_id.clone(),
            seq: self.seq,
            sender,
            text: self.text.clone(),
            at: self.at_ms,
            attachments: self.attachments.clone(),
            mentions: self.mentions.clone(),
            reply_to,
        })
    }

    /// 序列化附件快照为 `attachments_json`（core/02 §3.3）。
    pub fn attachments_json(&self) -> Result<String, MessageError> {
        serde_json::to_string(&self.attachments).map_err(|err| MessageError::Json(err.to_string()))
    }

    /// 序列化提及为 `mentions_json`。
    pub fn mentions_json(&self) -> Result<String, MessageError> {
        serde_json::to_string(&self.mentions).map_err(|err| MessageError::Json(err.to_string()))
    }

    /// 从 `attachments_json` 还原附件快照。
    pub fn attachments_from_json(raw: &str) -> Result<Vec<MessageAttachment>, MessageError> {
        serde_json::from_str(raw).map_err(|err| MessageError::Json(err.to_string()))
    }

    /// 从 `mentions_json` 还原提及。
    pub fn mentions_from_json(raw: &str) -> Result<Vec<MemberRef>, MessageError> {
        serde_json::from_str(raw).map_err(|err| MessageError::Json(err.to_string()))
    }

    /// 轻量一致性检查：本地行不变量（构造/调试用，失败说明调用方 bug）。
    pub fn validate(&self) -> Result<(), MessageError> {
        if self.is_confirmed() {
            let message_id = self
                .message_id
                .as_deref()
                .ok_or(MessageError::MissingMessageId)?;
            if !is_valid_message_id(message_id) {
                return Err(MessageError::InvalidMessageId(message_id.to_owned()));
            }
        } else if self.message_id.is_some() {
            return Err(MessageError::OptimisticWithMessageId);
        }
        if self.attachments.len() > MAX_ATTACHMENTS_PER_MESSAGE {
            return Err(MessageError::TooManyAttachments {
                count: self.attachments.len(),
                max: MAX_ATTACHMENTS_PER_MESSAGE,
            });
        }
        if self.mentions.len() > MAX_MENTIONS_PER_MESSAGE {
            return Err(MessageError::TooManyMentions {
                count: self.mentions.len(),
                max: MAX_MENTIONS_PER_MESSAGE,
            });
        }
        Ok(())
    }
}

/// 客户端幂等键（`clientMsgId`，草案 §4.3 冻结格式：1–64 个 `[A-Za-z0-9_-]`）。
///
/// 生成后不变，重投复用同值；服务端幂等域是 `(principal, clientMsgId)`。
/// 本地库以唯一索引兜底（core/02 §3.3 `ux_msg_client`）。
#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct ClientMsgId(String);

impl ClientMsgId {
    /// 校验并构造；空串、超长或含非法字符返回 [`MessageError::InvalidClientMsgId`]。
    pub fn parse(raw: impl Into<String>) -> Result<Self, MessageError> {
        let raw = raw.into();
        if is_valid_client_msg_id(&raw) {
            Ok(Self(raw))
        } else {
            Err(MessageError::InvalidClientMsgId(raw))
        }
    }

    /// 线上字符串。
    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.0
    }

    /// 生成一个本地幂等键（确定性，无外部随机源）。
    ///
    /// 协议只要求「不透明、1–64 个 `[A-Za-z0-9_-]`」（草案 §4.3），建议 UUIDv7 只是
    /// 建议。本函数用调用方提供的熵（`seed`，如启动随机数/设备密钥摘要）、当前毫秒
    /// 与单调计数混合出 26 字符的稳定串；接入 `uuid` crate 后可在集成层替换，不影响
    /// 本模块语义（仍应满足 [`ClientMsgId::parse`]）。
    #[must_use]
    pub fn generate(seed: u64, now_ms: i64, counter: u64) -> Self {
        const ALPHABET: &[u8; 32] = b"0123456789abcdefghjkmnpqrstvwxyz";
        let mut state =
            seed ^ (now_ms as u64).rotate_left(17) ^ counter.wrapping_mul(0x9E37_79B9_7F4A_7C15);
        let mut out = String::with_capacity(26);
        for _ in 0..26 {
            let value = splitmix64(&mut state);
            let index = ((value >> 59) & 0x1F) as usize;
            out.push(ALPHABET[index] as char);
        }
        Self(out)
    }
}

impl std::fmt::Display for ClientMsgId {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl AsRef<str> for ClientMsgId {
    fn as_ref(&self) -> &str {
        &self.0
    }
}

impl std::str::FromStr for ClientMsgId {
    type Err = MessageError;

    fn from_str(raw: &str) -> Result<Self, Self::Err> {
        Self::parse(raw)
    }
}

/// 消息/发送相关的纯逻辑错误（不携带用户文案，UI 文案由宿主决定）。
#[derive(Debug, thiserror::Error, PartialEq, Eq)]
pub enum MessageError {
    /// `clientMsgId` 非法（空/超长/字符集不符）。
    #[error("clientMsgId 非法：{0}")]
    InvalidClientMsgId(String),
    /// `messageId` 非法（冻结格式 `m{n}`）。
    #[error("messageId 非法：{0}")]
    InvalidMessageId(String),
    /// 已确认行缺 `message_id`。
    #[error("已确认行缺少 messageId")]
    MissingMessageId,
    /// 乐观行不允许带 `message_id`。
    #[error("乐观行不应带 messageId")]
    OptimisticWithMessageId,
    /// 正文与附件同时为空（草案 §4.2：至少一个非空）。
    #[error("消息正文与附件同时为空")]
    EmptyMessage,
    /// 正文超过 4000 Unicode 码点。
    #[error("正文超长：{len} > {max}")]
    TextTooLong {
        /// 实际码点数。
        len: usize,
        /// 上限。
        max: usize,
    },
    /// 附件超过 10 个。
    #[error("附件过多：{count} > {max}")]
    TooManyAttachments {
        /// 实际数量。
        count: usize,
        /// 上限。
        max: usize,
    },
    /// 提及超过 32 个。
    #[error("提及过多：{count} > {max}")]
    TooManyMentions {
        /// 实际数量。
        count: usize,
        /// 上限。
        max: usize,
    },
    /// 会话不匹配（结算/更新跨会话消息）。
    #[error("会话不匹配：期望 {expected}，实际 {got}")]
    ConversationMismatch {
        /// 期望会话。
        expected: String,
        /// 实际会话。
        got: String,
    },
    /// 目标行不是乐观行。
    #[error("目标行不是乐观行")]
    NotOptimistic,
    /// 乐观行已结算，不能再结算。
    #[error("乐观行已结算")]
    AlreadySettled,
    /// 时间线中不存在该 `clientMsgId` 的乐观行。
    #[error("未知 clientMsgId：{0}")]
    UnknownClientMsgId(String),
    /// 放弃态消息不能用同 `clientMsgId` 重试（须新键重发）。
    #[error("放弃态消息需新的 clientMsgId")]
    NeedsNewClientMsgId,
    /// 状态迁移非法。
    #[error("状态迁移非法：{from} -> {event}")]
    InvalidTransition {
        /// 迁移前状态。
        from: MessageState,
        /// 触发事件。
        event: SendEvent,
    },
    /// 时间线中已存在同 key 消息。
    #[error("消息 key 重复：conversation {conversation_id} seq {seq}")]
    DuplicateKey {
        /// 会话 id。
        conversation_id: String,
        /// 冲突 seq。
        seq: i64,
    },
    /// JSON 序列化/反序列化失败（仅防御性，正常不可达）。
    #[error("JSON 处理失败：{0}")]
    Json(String),
}

/// 校验 `messageId` 是否满足冻结格式 `m{n}`（草案 §4.2；**不用于排序**）。
#[must_use]
pub fn is_valid_message_id(raw: &str) -> bool {
    match raw.strip_prefix(MESSAGE_ID_PREFIX) {
        Some(digits) => !digits.is_empty() && digits.bytes().all(|byte| byte.is_ascii_digit()),
        None => false,
    }
}

/// 校验 `clientMsgId` 格式（1–64 个 `[A-Za-z0-9_-]`，草案 §4.3 冻结）。
#[must_use]
pub fn is_valid_client_msg_id(raw: &str) -> bool {
    !raw.is_empty()
        && raw.len() <= MAX_CLIENT_MSG_ID_LEN
        && raw
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || byte == b'_' || byte == b'-')
}

/// 发送前校验正文与附件（草案 §4.2 冻结上限）。
///
/// 纯逻辑只负责本地快速失败；服务端仍会按 §1.5 返回 `empty_message`/
/// `text_too_long`/`invalid_attachments` 等错误码，二者不冲突。
pub fn validate_outgoing(
    text: &str,
    attachments: &[MessageAttachment],
) -> Result<(), MessageError> {
    let len = text.chars().count();
    if len > MAX_TEXT_CHARS {
        return Err(MessageError::TextTooLong {
            len,
            max: MAX_TEXT_CHARS,
        });
    }
    if attachments.len() > MAX_ATTACHMENTS_PER_MESSAGE {
        return Err(MessageError::TooManyAttachments {
            count: attachments.len(),
            max: MAX_ATTACHMENTS_PER_MESSAGE,
        });
    }
    if text.is_empty() && attachments.is_empty() {
        return Err(MessageError::EmptyMessage);
    }
    Ok(())
}

/// splitmix64：确定性混合（仅用于本地幂等键/抖动，不作密码学用途）。
pub(crate) fn splitmix64(state: &mut u64) -> u64 {
    *state = state.wrapping_add(0x9E37_79B9_7F4A_7C15);
    let mut value = *state;
    value = (value ^ (value >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
    value = (value ^ (value >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
    value ^ (value >> 31)
}
