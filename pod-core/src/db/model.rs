//! 本地库行模型与状态枚举（core/02 §3、§4）。
//!
//! 这里的类型是 schema 的 Rust 镜像：**只做数据搬运与格式校验**，不做业务判断
//! （去重/排序策略在 [`super::messages`] 等仓储模块，业务语义在 `messages`/`sync`）。
//!
//! 约束：
//! - 表结构是契约（core/02 §3 DDL）；枚举取值与 DDL 的 `CHECK` 一一对应；
//! - JSON 快照列（`attachments_json`/`mentions_json`/`members_json`/`settings_json`）
//!   统一用 `serde` 编解码，解析失败视为库损坏（`DbError::Corrupt`）；
//! - 协议 DTO（[`crate::protocol::types`]）与本模型之间只做字段映射，不改写语义。

use std::fmt;

use serde::Serialize;
use serde::de::DeserializeOwned;

use crate::protocol::types::{
    AttachmentKind, ConversationMember, ConversationType, MemberRef, Message, MessageAttachment,
    ReplyRef, Sender, SenderKind,
};

use super::DbError;

/// 定义与 DDL `CHECK` 对应的本地枚举（含 `as_str` / `from_db` / `Display`）。
macro_rules! db_enum {
    (
        $(#[$enum_meta:meta])*
        $vis:vis enum $name:ident {
            $( $variant:ident => $wire:literal ),+ $(,)?
        }
    ) => {
        $(#[$enum_meta])*
        #[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
        $vis enum $name {
            $( $variant, )+
        }

        impl $name {
            /// 入库字符串（与 schema 的 `CHECK` 取值一致）。
            #[must_use]
            $vis const fn as_str(self) -> &'static str {
                match self {
                    $( Self::$variant => $wire, )+
                }
            }

            /// 由库内字符串还原；未知取值返回 `None`（调用方转 `DbError::Corrupt`）。
            #[must_use]
            $vis fn from_db(raw: &str) -> Option<Self> {
                match raw {
                    $( $wire => Some(Self::$variant), )+
                    _ => None,
                }
            }
        }

        impl fmt::Display for $name {
            fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str(self.as_str())
            }
        }
    };
}

db_enum! {
    /// 消息本地状态（core/02 §3.3）：`synced` 已确认、`pending` 发送中、
    /// `failed` 可重试失败、`abandoned` 终止（不再自动重投）。
    pub enum MessageState {
        Synced => "synced",
        Pending => "pending",
        Failed => "failed",
        Abandoned => "abandoned",
    }
}

db_enum! {
    /// outbox 发送意图状态（core/02 §3.4）。
    pub enum OutboxState {
        Queued => "queued",
        Sending => "sending",
        Retry => "retry",
        Failed => "failed",
        Done => "done",
    }
}

db_enum! {
    /// 文件字节缓存状态（core/02 §3.5）。
    pub enum FileState {
        Missing => "missing",
        Queued => "queued",
        Downloading => "downloading",
        Cached => "cached",
        Failed => "failed",
        Expired => "expired",
    }
}

db_enum! {
    /// 同步状态机阶段（core/02 §9；持久化到 `sync_state.phase`）。
    pub enum SyncPhase {
        Idle => "idle",
        Connecting => "connecting",
        Handshaking => "handshaking",
        CatchingUp => "catching_up",
        Online => "online",
        Backoff => "backoff",
        Degraded => "degraded",
        Terminal => "terminal",
    }
}

/// 把 bool 写成 SQLite INTEGER（0/1）。
#[must_use]
pub(crate) const fn bool_to_int(value: bool) -> i64 {
    if value { 1 } else { 0 }
}

/// 从 SQLite INTEGER 读 bool（非 0 即真）。
#[must_use]
pub(crate) const fn int_to_bool(value: i64) -> bool {
    value != 0
}

/// 解析库内字符串枚举；未知取值视为库损坏（本地库只写 DDL 允许值）。
fn require<T>(value: Option<T>, field: &'static str) -> Result<T, DbError> {
    value.ok_or_else(|| DbError::Corrupt(format!("{field} 含未知取值")))
}

pub(crate) fn message_state_from_db(raw: &str) -> Result<MessageState, DbError> {
    require(MessageState::from_db(raw), "messages.state")
}

pub(crate) fn outbox_state_from_db(raw: &str) -> Result<OutboxState, DbError> {
    require(OutboxState::from_db(raw), "outbox.state")
}

pub(crate) fn file_state_from_db(raw: &str) -> Result<FileState, DbError> {
    require(FileState::from_db(raw), "files.state")
}

pub(crate) fn sync_phase_from_db(raw: &str) -> Result<SyncPhase, DbError> {
    require(SyncPhase::from_db(raw), "sync_state.phase")
}

/// 会话类型：协议容错枚举在本地库必须落在已知取值（DDL `CHECK` 3 值）。
pub(crate) fn conversation_type_from_db(raw: &str) -> Result<ConversationType, DbError> {
    let value = ConversationType::from_wire(raw);
    if value.is_known() {
        Ok(value)
    } else {
        Err(DbError::Corrupt(format!(
            "conversations.type 含未知取值：{raw}"
        )))
    }
}

/// 文件种类：`chat` / `drive`（协议附件枚举）。
pub(crate) fn attachment_kind_from_db(raw: &str) -> Result<AttachmentKind, DbError> {
    let value = AttachmentKind::from_wire(raw);
    if value.is_known() {
        Ok(value)
    } else {
        Err(DbError::Corrupt(format!("files.kind 含未知取值：{raw}")))
    }
}

/// 消息发送者 → `(sender_kind, sender_id, sender_name)` 列。
///
/// `system` 发送者协议 `id` 为 `null`，本地列 `sender_id` 是 NOT NULL，
/// 因此存空串并在还原时映射回 `None`。
pub(crate) fn sender_to_columns(
    sender: &Sender,
) -> Result<(String, String, Option<String>), DbError> {
    if !sender.kind.is_known() {
        return Err(DbError::Invariant("消息 sender.kind 为未知取值".to_owned()));
    }
    let id = if sender.kind == SenderKind::System {
        String::new()
    } else {
        sender
            .id
            .clone()
            .ok_or_else(|| DbError::Invariant("account/agent 消息缺少 sender.id".to_owned()))?
    };
    Ok((sender.kind.as_str().to_owned(), id, sender.name.clone()))
}

/// `(sender_kind, sender_id, sender_name)` 列 → 消息发送者。
pub(crate) fn sender_from_columns(
    kind: &str,
    id: &str,
    name: Option<String>,
) -> Result<Sender, DbError> {
    let kind = SenderKind::from_wire(kind);
    if !kind.is_known() {
        return Err(DbError::Corrupt(format!(
            "messages.sender_kind 含未知取值：{kind}"
        )));
    }
    let id = match kind {
        SenderKind::System => None,
        _ if id.is_empty() => {
            return Err(DbError::Corrupt(
                "messages.sender_id 不允许为空（account/agent）".to_owned(),
            ));
        }
        _ => Some(id.to_owned()),
    };
    Ok(Sender { kind, id, name })
}

/// JSON 列编码；失败视为本地数据/入参非法（不吞错）。
pub(crate) fn encode_json<T>(value: &T, field: &'static str) -> Result<String, DbError>
where
    T: Serialize + ?Sized,
{
    serde_json::to_string(value)
        .map_err(|error| DbError::Corrupt(format!("{field} 序列化失败：{error}")))
}

/// JSON 列解码；失败视为库损坏（快照是本进程写进去的）。
pub(crate) fn decode_json<T>(raw: &str, field: &'static str) -> Result<T, DbError>
where
    T: DeserializeOwned,
{
    serde_json::from_str(raw)
        .map_err(|error| DbError::Corrupt(format!("{field} JSON 非法：{error}")))
}

/// 本账号本人发出的消息判定（草案 §4.2：`kind='account'` 且 `id` 为本账号）。
#[must_use]
pub fn sender_is_me(sender: &Sender, account_id: &str) -> bool {
    sender.kind == SenderKind::Account && sender.id.as_deref() == Some(account_id)
}

/// 会话行（core/02 §3.2；`members`/`settings` 为 JSON 快照解码结果）。
#[derive(Debug, Clone, PartialEq)]
pub struct Conversation {
    /// 会话 id：`c{n}` / `g{n}`。
    pub conversation_id: String,
    /// 会话类型（读 `type` 字段判定，禁止按 id 前缀猜）。
    pub conversation_type: ConversationType,
    /// 标题快照。
    pub title: String,
    /// 头像快照。
    pub avatar: Option<String>,
    /// 已见服务端最大 `seq`（本地高水位）。
    pub last_seq: i64,
    /// 本地可提供的最小连续 `seq`；更早需回源（core/02 §4.5）。
    pub local_floor_seq: i64,
    /// 派生未读缓存（服务端值为权威，core/02 §7）。
    pub unread_count: i64,
    /// 最后消息时间（毫秒；本地排序依据）。
    pub last_message_at: i64,
    /// 最后消息预览文本。
    pub last_preview: Option<String>,
    /// 草稿（仅本地）。
    pub draft_text: String,
    /// 免打扰标记（仅本地）。
    pub muted: bool,
    /// 置顶时间（`None` = 未置顶）。
    pub pinned_at: Option<i64>,
    /// 软隐藏时间（退群/服务端不存在；core/02 §3.2）。
    pub hidden_at: Option<i64>,
    /// 成员快照（仅展示与 @ 补全；权限判定永远在服务端）。
    pub members: Vec<ConversationMember>,
    /// 群设置/授权快照（仅展示，解码为 JSON 对象）。
    pub settings: serde_json::Value,
    /// 本地行更新时间（毫秒）。
    pub updated_at: i64,
}

impl Conversation {
    /// 未读条数（`unread_count` 的小值投影；UI 的 `99+` 由 UI 格式化）。
    #[must_use]
    pub fn unread(&self) -> u32 {
        u32::try_from(self.unread_count).unwrap_or(u32::MAX)
    }

    /// 是否已软隐藏。
    #[must_use]
    pub fn is_hidden(&self) -> bool {
        self.hidden_at.is_some()
    }
}

/// 会话 upsert 入参（`/sync` 文档或 `GET /conversations` 的应用结果）。
///
/// **不包含** `read_seq`/`unread_count`/`draft_text`/`pinned_at`/`muted`/`hidden_at`：
/// 这些是本地状态，结构同步不得覆盖（core/02 §10.2 应用规则③）。
#[derive(Debug, Clone, PartialEq)]
pub struct ConversationUpsert {
    /// 会话 id。
    pub conversation_id: String,
    /// 会话类型。
    pub conversation_type: ConversationType,
    /// 标题快照。
    pub title: String,
    /// 头像快照。
    pub avatar: Option<String>,
    /// 服务端 `lastSeq`。
    pub last_seq: i64,
    /// 成员快照。
    pub members: Vec<ConversationMember>,
    /// 群设置/授权快照。
    pub settings: serde_json::Value,
    /// 服务端 `updatedAt`（毫秒）。
    pub updated_at: i64,
}

impl ConversationUpsert {
    /// 构造最小 upsert（标题空、无成员、无设置）。
    #[must_use]
    pub fn new(conversation_id: impl Into<String>, conversation_type: ConversationType) -> Self {
        Self {
            conversation_id: conversation_id.into(),
            conversation_type,
            title: String::new(),
            avatar: None,
            last_seq: 0,
            members: Vec::new(),
            settings: serde_json::Value::Object(serde_json::Map::new()),
            updated_at: 0,
        }
    }
}

/// 每设备游标行（core/02 §3.2）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Cursor {
    /// 会话 id。
    pub conversation_id: String,
    /// 本设备已读 `seq`（服务端权威回调值覆盖，只进不退）。
    pub read_seq: i64,
    /// 已成功上报的 `read_seq`。
    pub reported_seq: i64,
    /// 同账号其它设备已读最大值（仅展示）。
    pub peer_read_seq: i64,
    /// 本地最大连续已接收 `seq`（缺口判定）。
    pub recv_seq: i64,
    /// 已从服务端感知到的最大 seq（SSE since 水位；task-4 持久化）。
    pub synced_seq: i64,
    /// 本地行更新时间（毫秒）。
    pub updated_at: i64,
}

/// 本地消息缺口候选（D-BF10 本地对账，`docs/pod-app-android/14-M4契约.md` §1.2）。
///
/// 由 [`LocalDb::backfill_gaps`](crate::db::LocalDb::backfill_gaps) 产出；仅包含
/// `until_seq > after_seq` 的会话：
///
/// - `after_seq` = 该会话游标 `recv_seq`（无游标行按 `0`）；
/// - `until_seq` = `max(conversations.last_seq, 该会话 messages 的 MAX(seq))`。
///
/// 纯本地只读快照，不发网络、不写库；宿主/`Core` 据此合成 `BackfillNeeded`。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ConversationGap {
    /// 会话 id。
    pub conversation_id: String,
    /// 本地最大连续已接收 `seq`（`recv_seq`；缺失按 0）。
    pub after_seq: i64,
    /// 缺口目标（含该 `seq`）：会话高水位与本地最大消息 `seq` 的较大者。
    pub until_seq: i64,
}

/// 消息行（core/02 §3.3）。
#[derive(Debug, Clone, PartialEq)]
pub struct MessageRow {
    /// 本地稳定行 key（UI 引用；乐观结算不变，I1）。
    pub id: i64,
    /// 会话 id。
    pub conversation_id: String,
    /// 服务端不可变 id：`m{n}`（不用于排序）。
    pub message_id: Option<String>,
    /// 客户端幂等键（乐观行身份）。
    pub client_msg_id: Option<String>,
    /// `0` = 未确认；`>0` = 服务端序号。
    pub seq: i64,
    /// 服务端 `at`（毫秒）；乐观行结算前为本地时钟。
    pub at_ms: i64,
    /// 发送者快照。
    pub sender: Sender,
    /// 正文。
    pub text: String,
    /// 附件快照（协议同形，≤10）。
    pub attachments: Vec<MessageAttachment>,
    /// mention 快照（≤32）。
    pub mentions: Vec<MemberRef>,
    /// 引用消息 `messageId`（`m{n}`，可选）。
    pub reply_to_id: Option<String>,
    /// 引用消息本地 seq（与 reply_to_id 成对；旧行可为 NULL）。
    pub reply_to_seq: Option<i64>,
    /// 本地状态。
    pub state: MessageState,
    /// 是否本账号本人发出（自己 agent 的消息为 `false`，计入未读）。
    pub is_mine: bool,
    /// 本地入库时间（毫秒）。
    pub created_at: i64,
}

impl MessageRow {
    /// 是否尚未结算的乐观行。
    #[must_use]
    pub fn is_pending(&self) -> bool {
        self.state == MessageState::Pending
    }

    /// 转协议 DTO（用于通知/诊断等只读消费）。
    ///
    /// 仅 `synced` 行有 `messageId`/`seq`；`replyTo` 的 `seq` 本地未存，返回 `None`。
    #[must_use]
    pub fn to_protocol_message(&self) -> Option<Message> {
        let message_id = self.message_id.clone()?;
        if self.seq <= 0 {
            return None;
        }
        Some(Message {
            message_id,
            conversation_id: self.conversation_id.clone(),
            seq: self.seq,
            sender: self.sender.clone(),
            text: self.text.clone(),
            at: self.at_ms,
            attachments: self.attachments.clone(),
            mentions: self.mentions.clone(),
            reply_to: match (&self.reply_to_id, self.reply_to_seq) {
                (Some(message_id), Some(seq)) => Some(ReplyRef {
                    message_id: message_id.clone(),
                    seq,
                }),
                _ => None,
            },
        })
    }
}

/// 已确认消息的插入入参（SSE `message` 帧 / 分页回源 → 本地库）。
#[derive(Debug, Clone, PartialEq)]
pub struct MessageInsert {
    /// 会话 id。
    pub conversation_id: String,
    /// 服务端消息 id（`m{n}`）。
    pub message_id: String,
    /// 客户端幂等键（服务端回显或本地乐观行）。
    pub client_msg_id: Option<String>,
    /// 会话内序号（≥1）。
    pub seq: i64,
    /// 服务端 `at`（毫秒）。
    pub at_ms: i64,
    /// 发送者快照。
    pub sender: Sender,
    /// 正文。
    pub text: String,
    /// 附件快照。
    pub attachments: Vec<MessageAttachment>,
    /// mention 快照。
    pub mentions: Vec<MemberRef>,
    /// 引用消息 id。
    pub reply_to_id: Option<String>,
    /// 引用消息本地 seq。
    pub reply_to_seq: Option<i64>,
    /// 是否本账号本人发出。
    pub is_mine: bool,
    /// 本地入库时间（毫秒）。
    pub created_at: i64,
}

impl MessageInsert {
    /// 构造一条 `synced` 消息（其余字段取空）。
    #[must_use]
    pub fn synced(
        message_id: impl Into<String>,
        conversation_id: impl Into<String>,
        seq: i64,
        at_ms: i64,
        sender: Sender,
        text: impl Into<String>,
    ) -> Self {
        Self {
            conversation_id: conversation_id.into(),
            message_id: message_id.into(),
            client_msg_id: None,
            seq,
            at_ms,
            sender,
            text: text.into(),
            attachments: Vec::new(),
            mentions: Vec::new(),
            reply_to_id: None,
            reply_to_seq: None,
            is_mine: false,
            created_at: at_ms,
        }
    }

    /// 协议 DTO → 插入入参（`is_mine` 由调用方按本账号判定）。
    #[must_use]
    pub fn from_protocol(message: &Message, is_mine: bool, created_at: i64) -> Self {
        Self {
            conversation_id: message.conversation_id.clone(),
            message_id: message.message_id.clone(),
            client_msg_id: None,
            seq: message.seq,
            at_ms: message.at,
            sender: message.sender.clone(),
            text: message.text.clone(),
            attachments: message.attachments.clone(),
            mentions: message.mentions.clone(),
            reply_to_id: message
                .reply_to
                .as_ref()
                .map(|reply| reply.message_id.clone()),
            reply_to_seq: message
                .reply_to
                .as_ref()
                .filter(|reply| reply.seq > 0)
                .map(|reply| reply.seq),
            is_mine,
            created_at,
        }
    }

    /// 设置幂等键（乐观结算回放时使用）。
    #[must_use]
    pub fn with_client_msg_id(mut self, client_msg_id: impl Into<String>) -> Self {
        self.client_msg_id = Some(client_msg_id.into());
        self
    }

    /// 设置 `is_mine`。
    #[must_use]
    pub fn with_is_mine(mut self, is_mine: bool) -> Self {
        self.is_mine = is_mine;
        self
    }

    /// 设置附件快照。
    #[must_use]
    pub fn with_attachments(mut self, attachments: Vec<MessageAttachment>) -> Self {
        self.attachments = attachments;
        self
    }

    /// 设置 mention 快照。
    #[must_use]
    pub fn with_mentions(mut self, mentions: Vec<MemberRef>) -> Self {
        self.mentions = mentions;
        self
    }

    /// 设置引用消息 id。
    #[must_use]
    pub fn with_reply_to(mut self, reply_to_id: impl Into<String>) -> Self {
        self.reply_to_id = Some(reply_to_id.into());
        self
    }

    /// 设置引用锚点（id + seq 成对）。
    #[must_use]
    pub fn with_reply_pointer(mut self, reply_to_id: impl Into<String>, reply_to_seq: i64) -> Self {
        self.reply_to_id = Some(reply_to_id.into());
        self.reply_to_seq = Some(reply_to_seq);
        self
    }
}

/// 单条插入的结果分类（core/02 §4.3 五种判定）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum InsertKind {
    /// 新消息。
    Inserted,
    /// `message_id` 命中：只更新可变字段（不新建行）。
    UpdatedExisting,
    /// `client_msg_id` 命中：乐观/失败行原地结算。
    SettledOptimistic,
    /// 完全重复：忽略。
    DuplicateIgnored,
    /// `(conversation_id, seq)` 冲突且身份不同：丢弃（疑似服务端不变量破坏）。
    ReplayConflict,
}

/// 单条插入结果。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InsertOutcome {
    /// 判定分类。
    pub kind: InsertKind,
    /// 受影响/命中行的本地 `messages.id`。
    pub row_id: i64,
    /// 本次对 `conversations.unread_count` 的增量（0/1）。
    pub unread_delta: i64,
}

/// 批量应用协议消息的汇总（SSE 批处理 / 分页回源）。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ApplySummary {
    /// 新增条数。
    pub inserted: usize,
    /// 更新条数。
    pub updated: usize,
    /// 结算乐观行条数。
    pub settled: usize,
    /// 重复忽略条数。
    pub duplicated: usize,
    /// 冲突丢弃条数（触发全量重同步）。
    pub conflicts: usize,
    /// 未读净增量。
    pub unread_delta: i64,
}

impl ApplySummary {
    /// 累积单条结果。
    pub(crate) fn record(&mut self, outcome: &InsertOutcome) {
        match outcome.kind {
            InsertKind::Inserted => self.inserted += 1,
            InsertKind::UpdatedExisting => self.updated += 1,
            InsertKind::SettledOptimistic => self.settled += 1,
            InsertKind::DuplicateIgnored => self.duplicated += 1,
            InsertKind::ReplayConflict => self.conflicts += 1,
        }
        self.unread_delta += outcome.unread_delta;
    }
}

/// 乐观发送入参（core/02 §4.4 步骤 2：消息行 + outbox 行同事务写入）。
#[derive(Debug, Clone, PartialEq)]
pub struct OptimisticMessage {
    /// 会话 id。
    pub conversation_id: String,
    /// 客户端幂等键（1–64 个 `[A-Za-z0-9_-]`；重投复用同值）。
    pub client_msg_id: String,
    /// 正文。
    pub text: String,
    /// 附件快照（须已上传拿到协议 id）。
    pub attachments: Vec<MessageAttachment>,
    /// mention 快照。
    pub mentions: Vec<MemberRef>,
    /// 引用消息 id。
    pub reply_to_id: Option<String>,
    /// 引用消息本地 seq。
    pub reply_to_seq: Option<i64>,
    /// 发送者（本账号本人）。
    pub sender: Sender,
    /// 本地时钟（结算后覆盖为服务端 `at`）。
    pub at_ms: i64,
}

impl OptimisticMessage {
    /// 构造一条纯文本乐观消息。
    #[must_use]
    pub fn new(
        conversation_id: impl Into<String>,
        client_msg_id: impl Into<String>,
        sender: Sender,
        at_ms: i64,
    ) -> Self {
        Self {
            conversation_id: conversation_id.into(),
            client_msg_id: client_msg_id.into(),
            text: String::new(),
            attachments: Vec::new(),
            mentions: Vec::new(),
            reply_to_id: None,
            reply_to_seq: None,
            sender,
            at_ms,
        }
    }

    /// 设置正文。
    #[must_use]
    pub fn with_text(mut self, text: impl Into<String>) -> Self {
        self.text = text.into();
        self
    }

    /// 设置附件快照。
    #[must_use]
    pub fn with_attachments(mut self, attachments: Vec<MessageAttachment>) -> Self {
        self.attachments = attachments;
        self
    }

    /// 设置 mention 快照。
    #[must_use]
    pub fn with_mentions(mut self, mentions: Vec<MemberRef>) -> Self {
        self.mentions = mentions;
        self
    }

    /// 设置引用消息 id。
    #[must_use]
    pub fn with_reply_to(mut self, reply_to_id: impl Into<String>) -> Self {
        self.reply_to_id = Some(reply_to_id.into());
        self
    }

    /// 设置引用锚点（id + seq 成对）。
    #[must_use]
    pub fn with_reply_pointer(mut self, reply_to_id: impl Into<String>, reply_to_seq: i64) -> Self {
        self.reply_to_id = Some(reply_to_id.into());
        self.reply_to_seq = Some(reply_to_seq);
        self
    }
}

/// 乐观发送落库结果（消息行 + outbox 行，同事务提交）。
#[derive(Debug, Clone, PartialEq)]
pub struct PendingMessage {
    /// `messages.id`（UI 引用；结算不变）。
    pub message_row_id: i64,
    /// `outbox.id`。
    pub outbox_id: i64,
    /// 提交后的 pending 行快照。
    pub message: MessageRow,
}

/// 乐观结算入参（发送成功响应里的 `messageId/seq/at`）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Settlement {
    /// 客户端幂等键（定位原行）。
    pub client_msg_id: String,
    /// 服务端消息 id（`m{n}`）。
    pub message_id: String,
    /// 服务端分配的会话内 `seq`。
    pub seq: i64,
    /// 服务端 `at`（毫秒）。
    pub at_ms: i64,
    /// 服务端发送响应中的权威引用锚点（`replyTo`；无引用 = None）。
    pub reply_to: Option<ReplyRef>,
}

/// outbox 入参（发送意图）。
#[derive(Debug, Clone, PartialEq)]
pub struct OutboxInput {
    /// 客户端幂等键。
    pub client_msg_id: String,
    /// 会话 id。
    pub conversation_id: String,
    /// 正文。
    pub text: String,
    /// 附件快照（已上传完成）。
    pub attachments: Vec<MessageAttachment>,
    /// mention 快照。
    pub mentions: Vec<MemberRef>,
    /// 引用消息 id。
    pub reply_to_id: Option<String>,
    /// 引用消息本地 seq。
    pub reply_to_seq: Option<i64>,
    /// 本地创建时间（毫秒）。
    pub local_at: i64,
    /// 最早可尝试时间（毫秒；0 = 立即）。
    pub next_attempt_at: i64,
    /// 本地入库时间（毫秒）。
    pub created_at: i64,
}

impl OutboxInput {
    /// 由乐观消息派生（展示事实与发送意图同源）。
    #[must_use]
    pub fn from_optimistic(message: &OptimisticMessage) -> Self {
        Self {
            client_msg_id: message.client_msg_id.clone(),
            conversation_id: message.conversation_id.clone(),
            text: message.text.clone(),
            attachments: message.attachments.clone(),
            mentions: message.mentions.clone(),
            reply_to_id: message.reply_to_id.clone(),
            reply_to_seq: message.reply_to_seq,
            local_at: message.at_ms,
            next_attempt_at: 0,
            created_at: message.at_ms,
        }
    }
}

/// outbox 行（core/02 §3.4）。
#[derive(Debug, Clone, PartialEq)]
pub struct OutboxRecord {
    /// 自增主键。
    pub id: i64,
    /// 客户端幂等键。
    pub client_msg_id: String,
    /// 会话 id。
    pub conversation_id: String,
    /// 正文。
    pub text: String,
    /// 附件快照。
    pub attachments: Vec<MessageAttachment>,
    /// mention 快照。
    pub mentions: Vec<MemberRef>,
    /// 引用消息 id。
    pub reply_to_id: Option<String>,
    /// 引用消息本地 seq。
    pub reply_to_seq: Option<i64>,
    /// 本地创建时间（毫秒）。
    pub local_at: i64,
    /// 已尝试次数。
    pub attempts: u32,
    /// 最早可尝试时间（毫秒）。
    pub next_attempt_at: i64,
    /// 发送意图状态。
    pub state: OutboxState,
    /// 最近错误码（草案 §1.5；不含正文）。
    pub last_error_code: Option<String>,
    /// 最近错误文案（给用户看，不含正文）。
    pub last_error_text: Option<String>,
    /// 本地入库时间（毫秒）。
    pub created_at: i64,
}

/// 文件元数据行（core/02 §3.5；字节缓存目录由 files 层管理）。
#[derive(Debug, Clone, PartialEq)]
pub struct FileRecord {
    /// 协议文件 id（32 位小写 hex；chat/drive 不共享命名空间）。
    pub file_id: String,
    /// `chat` / `drive`。
    pub kind: AttachmentKind,
    /// 文件名（服务端回填）。
    pub name: String,
    /// MIME。
    pub mime: String,
    /// 字节数。
    pub size: i64,
    /// 语音时长（毫秒）。
    pub duration_ms: Option<i64>,
    /// 相对缓存路径；`None` = 未缓存。
    pub rel_path: Option<String>,
    /// 缓存状态。
    pub state: FileState,
    /// 已下载字节（进度）。
    pub bytes_done: i64,
    /// 摘要（协议未定义；仅在服务端给出时校验）。
    pub sha256: Option<String>,
    /// 正在显示/播放，禁止 LRU 淘汰。
    pub pinned: bool,
    /// 最近使用时间（LRU 依据）。
    pub last_used_at: i64,
    /// 完成下载时间。
    pub fetched_at: Option<i64>,
}

impl FileRecord {
    /// 构造一条未缓存文件元数据。
    #[must_use]
    pub fn new(file_id: impl Into<String>, kind: AttachmentKind, name: impl Into<String>) -> Self {
        Self {
            file_id: file_id.into(),
            kind,
            name: name.into(),
            mime: "application/octet-stream".to_owned(),
            size: 0,
            duration_ms: None,
            rel_path: None,
            state: FileState::Missing,
            bytes_done: 0,
            sha256: None,
            pinned: false,
            last_used_at: 0,
            fetched_at: None,
        }
    }
}

/// 附件引用行（消息 ↔ 文件，core/02 §3.5）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AttachmentRecord {
    /// 自增主键。
    pub id: i64,
    /// 协议文件 id。
    pub file_id: String,
    /// 所属消息本地行 id（可为空：预留）。
    pub message_row_id: Option<i64>,
    /// 会话 id。
    pub conversation_id: String,
    /// 文件名快照。
    pub name: String,
    /// MIME 快照。
    pub mime: String,
    /// 字节数快照。
    pub size: i64,
    /// 语音时长。
    pub duration_ms: Option<i64>,
    /// 消息内顺序（0 起）。
    pub position: i64,
}

/// 同步状态行（单行 `id = 1`，core/02 §3.6）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SyncState {
    /// 已应用的服务器全局 `rev`。
    pub rev: i64,
    /// 同步状态机阶段。
    pub phase: SyncPhase,
    /// 上次 `/stream?since=` 游标（`conversationId:seq,...` ≤100 项）。
    pub since_cursor: Option<String>,
    /// 最近一次 `hello` 时间（毫秒）。
    pub last_hello_at: Option<i64>,
    /// 最近一次 `/sync` 应用时间（毫秒）。
    pub last_sync_at: Option<i64>,
    /// 最近一次同步错误码。
    pub last_error_code: Option<String>,
    /// 是否需要全量重同步（库损坏/不变量破坏/清空本地数据后置 1）。
    pub full_resync_needed: bool,
}

impl Default for SyncState {
    fn default() -> Self {
        Self {
            rev: 0,
            phase: SyncPhase::Idle,
            since_cursor: None,
            last_hello_at: None,
            last_sync_at: None,
            last_error_code: None,
            full_resync_needed: false,
        }
    }
}

/// 分页锚（草案 §4.5：`beforeSeq` / `afterSeq` / 无锚三选一互斥）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MessageAnchor {
    /// 最新一页（向旧）。
    Latest,
    /// `seq < beforeSeq` 的最近一页（上滑加载）。
    Before(i64),
    /// `seq > afterSeq` 的最早一页（重连/缺口补拉）。
    After(i64),
}

/// 分页结果（字段对齐草案 §4.5 响应 + 本地 floor）。
#[derive(Debug, Clone, PartialEq)]
pub struct MessagePage {
    /// 本页消息，始终按展示顺序（`seq` 升序、乐观行末尾）。
    pub messages: Vec<MessageRow>,
    /// 本请求方向上是否还有更多（草案 §4.5，N2 #4 冻结语义）。
    pub has_more: bool,
    /// 本页最小已确认 `seq`（空页为 `None`）。
    pub head_seq: Option<i64>,
    /// 本页最大已确认 `seq`（空页为 `None`）。
    pub tail_seq: Option<i64>,
    /// 会话本地高水位 `seq`（服务端 `lastSeq` 的本地镜像）。
    pub last_seq: i64,
    /// 本地可提供的最小连续 `seq`（更早需回源，core/02 §5）。
    pub local_floor_seq: i64,
}

/// 生成最后消息预览（截断到 120 个字符，不保留换行）。
#[must_use]
pub(crate) fn preview_of(text: &str) -> String {
    let mut preview = String::new();
    for ch in text.chars().take(120) {
        if ch == '\n' || ch == '\r' {
            preview.push(' ');
        } else {
            preview.push(ch);
        }
    }
    preview
}

/// `MessageState` 是否允许作为「失败结算」目标。
#[must_use]
pub(crate) fn is_failure_state(state: MessageState) -> bool {
    matches!(state, MessageState::Failed | MessageState::Abandoned)
}

/// 供测试/调用方构造 `Sender` 的便捷函数。
#[must_use]
pub fn sender(kind: SenderKind, id: Option<&str>, name: Option<&str>) -> Sender {
    Sender {
        kind,
        id: id.map(str::to_owned),
        name: name.map(str::to_owned),
    }
}
