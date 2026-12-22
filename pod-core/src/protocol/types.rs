//! 协议 v4 §4（会话与消息）及相邻 DTO 的 serde 类型。
//!
//! 字段名与 `protocol-v4-草案.md` §4 一一对应（camelCase）；可选字段用 `Option`，
//! 缺省不序列化；未知字段一律忽略（前向兼容）。本模块只做数据映射，不做校验逻辑。

use serde::{Deserialize, Serialize};

use super::tolerant_str_enum;

tolerant_str_enum! {
    /// 认证角色（草案 §2.4）：`app` / `harness`。
    pub enum Role {
        App => "app",
        Harness => "harness",
    }
}

tolerant_str_enum! {
    /// 消息发送者类型（草案 §4.2）：`account` / `agent` / `system`。
    pub enum SenderKind {
        Account => "account",
        Agent => "agent",
        System => "system",
    }
}

tolerant_str_enum! {
    /// 会话成员/提及对象类型（草案 §4.1、§4.2）。
    pub enum MemberKind {
        Account => "account",
        Agent => "agent",
    }
}

tolerant_str_enum! {
    /// 会话类型（草案 §4.1）：客户端必须读 `type` 字段，**禁止**用 `^g` 推断类型。
    pub enum ConversationType {
        DmUser => "dm_user",
        DmAgent => "dm_agent",
        Group => "group",
    }
}

tolerant_str_enum! {
    /// 会话成员角色（草案 §4.1）。
    pub enum MemberRole {
        Owner => "owner",
        Admin => "admin",
        Member => "member",
    }
}

tolerant_str_enum! {
    /// 附件种类（草案 §9.2）：聊天附件 `chat` / 网盘文件 `drive`。
    pub enum AttachmentKind {
        Chat => "chat",
        Drive => "drive",
    }
}

/// 消息发送者快照（草案 §4.2）。
///
/// `id` 对 `system` 可为 `null`；`name` 为发送时快照（A6），可缺省/为 `null`。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Sender {
    /// 发送者类型。
    pub kind: SenderKind,
    /// 13 字符 accountId（account）/ `a{n}`（agent）/ `null`（system）。
    #[serde(default)]
    pub id: Option<String>,
    /// 发送时昵称快照（可空）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
}

/// 成员/提及引用（草案 §4.2：`{kind, id, name?}`，`mentions` ≤32）。
///
/// `name` 是**发送时昵称快照**（S4 §5）：消息发送时账号取 `nickname`、agent 取 `name`；
/// 服务端以当前昵称覆盖客户端提交值，历史 @ 显示发送时昵称。缺省/`None` 不序列化，
/// 旧客户端与旧 fixtures 回环不受影响。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct MemberRef {
    /// `account` / `agent`。
    pub kind: MemberKind,
    /// 13 字符 accountId / `a{n}`。
    pub id: String,
    /// 发送时昵称快照（可空；不参与身份判定）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
}

/// 引用消息锚点（草案 §4.2：`replyTo` 只存 `messageId + seq`，不存引文快照）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ReplyRef {
    /// 被引用消息 `m{n}`。
    pub message_id: String,
    /// 被引用消息在会话内的 `seq`。
    pub seq: i64,
}

/// 消息附件快照（草案 §9.2：`{kind, id, name, size, mime, durationMs?}`，单条 ≤10）。
///
/// 该类型同时用于消息 DTO 与本地 `attachments_json` 快照；`id` 是协议文件 id
/// （32 位小写 hex），`kind` 区分聊天附件与网盘文件。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct MessageAttachment {
    /// `chat` / `drive`。
    pub kind: AttachmentKind,
    /// 协议文件 id（32 位小写 hex）。
    pub id: String,
    /// 文件名（服务端回填）。
    #[serde(default)]
    pub name: String,
    /// 字节数（服务端回填）。
    #[serde(default)]
    pub size: i64,
    /// MIME（服务端回填）。
    #[serde(default)]
    pub mime: String,
    /// 语音时长（毫秒，仅语音附件可能携带）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub duration_ms: Option<i64>,
}

/// 消息 DTO（草案 §4.2 冻结）：服务端分配 `messageId`/`seq`/`at`，写入后不可变。
///
/// **排序唯一权威是 `seq`**；`messageId`（`m{n}`）只用于引用与跨设备定位。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Message {
    /// 服务端不可变 id：`m{n}`（不用于排序）。
    pub message_id: String,
    /// 所属会话：`c{n}` / `g{n}`。
    pub conversation_id: String,
    /// 会话内严格递增序号（int64 ≥1）。
    pub seq: i64,
    /// 发送者（由认证身份推导，不采信请求体）。
    pub sender: Sender,
    /// 正文，可为空串；与 `attachments` 至少一个非空；≤4000 Unicode 码点。
    #[serde(default)]
    pub text: String,
    /// 服务端时钟毫秒（不保证单调，仅展示）。
    pub at: i64,
    /// 附件快照（0..=10）。
    #[serde(default)]
    pub attachments: Vec<MessageAttachment>,
    /// 提及（0..=32；`dm_user` 恒为空数组）。
    #[serde(default)]
    pub mentions: Vec<MemberRef>,
    /// 引用消息锚点（可选，须同会话）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reply_to: Option<ReplyRef>,
}

/// 会话成员（草案 §4.1）：`role` 仅用于展示，权限判定永远在服务端。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ConversationMember {
    /// `account` / `agent`。
    pub kind: MemberKind,
    /// 13 字符 accountId / `a{n}`。
    pub id: String,
    /// `owner` / `admin` / `member`。
    pub role: MemberRole,
    /// 展示名。
    #[serde(default)]
    pub display_name: String,
    /// 头像（可为空串）。
    #[serde(default)]
    pub avatar: String,
    /// 加入时间（毫秒）。
    #[serde(default)]
    pub joined_at: i64,
}

/// 会话列表项 / 会话详情的最后一条消息预览（草案 §4.7）。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct LastMessagePreview {
    /// 最后一条消息 id。
    pub message_id: String,
    /// 最后一条消息 `seq`。
    pub seq: i64,
    /// 发送者快照。
    pub sender: Sender,
    /// 消息时间（毫秒）。
    #[serde(default)]
    pub at: i64,
    /// 预览文本（正文截断，由服务端生成）。
    #[serde(default)]
    pub preview: String,
    /// 附件数量。
    #[serde(default)]
    pub attachment_count: i64,
}

/// 会话 DTO（草案 §4.1 / §4.7）。
///
/// `GET /conversations` 的 `conversations[]` 与 `GET /conversations/{id}`、
/// `POST /conversations` 的 `conversation` 使用同一形状（[`ConversationSummary`] 别名）。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Conversation {
    /// 会话 id：`c{n}`（dm）/ `g{n}`（group）。
    pub conversation_id: String,
    /// 会话类型（读此字段，禁止猜 id 前缀）。
    #[serde(rename = "type")]
    pub conversation_type: ConversationType,
    /// 标题。
    #[serde(default)]
    pub title: String,
    /// 头像（可为空串）。
    #[serde(default)]
    pub avatar: String,
    /// 成员快照（展示与 @ 补全用）。
    #[serde(default)]
    pub members: Vec<ConversationMember>,
    /// 创建时间（毫秒）。
    #[serde(default)]
    pub created_at: i64,
    /// 更新时间（毫秒，单调）。
    #[serde(default)]
    pub updated_at: i64,
    /// 会话当前最大 `seq`。
    #[serde(default)]
    pub last_seq: i64,
    /// 最后一条消息预览（空会话为 `null`）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_message: Option<LastMessagePreview>,
    /// 本设备未读数（服务端唯一权威，草案 §4.6）。
    #[serde(default)]
    pub unread: i64,
    /// 本设备已读游标。
    #[serde(default)]
    pub read_seq: i64,
    /// 群设置快照（仅 group；字段由协议 §7 定义）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub settings: Option<serde_json::Value>,
    /// 群规则版本（仅 group；`state{rev_changed}` 后重拉）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rules_version: Option<i64>,
}

/// `GET /conversations` 列表项：与 [`Conversation`] 同形（草案 §4.7 的 `ConversationSummary`）。
pub type ConversationSummary = Conversation;

/// 发送消息请求体（草案 §4.3）。
///
/// 客户端只提交附件引用（`kind + id`），元信息由服务端回填（§9.2）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SendMessageRequest {
    /// 幂等键：1–64 个 `[A-Za-z0-9_-]`，不透明。
    pub client_msg_id: String,
    /// 正文（可为空串）。
    #[serde(default)]
    pub text: String,
    /// 附件引用（0..=10）。
    #[serde(default)]
    pub attachments: Vec<AttachmentRef>,
    /// 提及（0..=32）。
    #[serde(default)]
    pub mentions: Vec<MemberRef>,
    /// 引用消息锚点（可选）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reply_to: Option<ReplyRef>,
    /// 仅 harness 可带：以已 attach 的 agent 身份发送（app 携带 → 403 `forbidden_role`）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub as_agent_id: Option<String>,
}

/// 发送请求中的附件引用（草案 §9.2：`{kind:"chat", id, durationMs?}` / `{kind:"drive", id}`）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AttachmentRef {
    /// `chat` / `drive`。
    pub kind: AttachmentKind,
    /// 协议文件 id。
    pub id: String,
    /// 语音时长（毫秒，仅 `chat` 语音可能携带）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub duration_ms: Option<i64>,
}

/// `POST /conversations/{id}/messages` 成功响应（草案 §4.3）。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SendMessageResponse {
    /// 成功信封固定 `true`。
    pub ok: bool,
    /// 首次写入或幂等命中返回的同一条消息。
    pub message: Message,
    /// 幂等命中标记：`true` 表示服务端已有该 `clientMsgId`（不得新增行）。
    #[serde(default)]
    pub duplicate: bool,
}

/// `GET /conversations/{id}/messages` 分页响应（草案 §4.5）。
///
/// `messages` 始终按 `seq` 升序；拉历史不推进 `readSeq`、不影响未读、不 bump `rev`。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct MessagePage {
    /// 成功信封固定 `true`。
    pub ok: bool,
    /// 会话 id。
    pub conversation_id: String,
    /// 本页消息（升序）。
    #[serde(default)]
    pub messages: Vec<Message>,
    /// 本请求方向是否还有更多。
    #[serde(default)]
    pub has_more: bool,
    /// 本页最小 `seq`（空页可为 `null`）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub head_seq: Option<i64>,
    /// 本页最大 `seq`（空页可为 `null`）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tail_seq: Option<i64>,
    /// 会话当前最大 `seq`。
    #[serde(default)]
    pub last_seq: i64,
    /// 服务端当前最小可取 seq（task-2 wire 字段；旧 server 缺省 = None/未知）。
    /// 只进入 Core 的 remote/window policy；绝不写 local_floor_seq。
    #[serde(default)]
    pub retained_from_seq: Option<i64>,
}

/// `POST /conversations/{id}/read` 请求体（草案 §4.6；仅 app token）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ReadRequest {
    /// 上报的已读 `seq`（非负整数；服务端夹取且不回退）。
    pub seq: i64,
}

/// `POST /conversations/{id}/read` 成功响应（草案 §4.6）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ReadResponse {
    /// 成功信封固定 `true`。
    pub ok: bool,
    /// 会话 id。
    pub conversation_id: String,
    /// 服务端权威已读游标（`max(旧值, min(seq, lastSeq))`）。
    pub read_seq: i64,
    /// 会话当前最大 `seq`。
    #[serde(default)]
    pub last_seq: i64,
    /// 本设备未读数（精确 count）。
    #[serde(default)]
    pub unread: i64,
}

/// `POST /conversations` 请求体（草案 §4.1）。
///
/// `dm_user` 传 `peerAccountId`；`dm_agent` 传 `agentId`；`group` 走协议 §7 的群端点。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CreateConversationRequest {
    /// 会话类型。
    #[serde(rename = "type")]
    pub conversation_type: ConversationType,
    /// `dm_user` 的对端账号（13 字符 accountId）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub peer_account_id: Option<String>,
    /// `dm_agent` 的 agent（`a{n}`）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub agent_id: Option<String>,
}

/// `POST /conversations` 成功响应（草案 §4.1：`created` 区分新建/幂等命中）。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CreateConversationResponse {
    /// 成功信封固定 `true`。
    pub ok: bool,
    /// `true` = 本次新建；`false` = 已存在（幂等命中，仍 200）。
    pub created: bool,
    /// 会话详情。
    pub conversation: Conversation,
}

/// `GET /conversations` 成功响应（草案 §4.7）。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ConversationListResponse {
    /// 成功信封固定 `true`。
    pub ok: bool,
    /// 会话摘要列表（按 `updatedAt` 降序）。
    #[serde(default)]
    pub conversations: Vec<ConversationSummary>,
    /// 下一页游标（`null` = 没有更多）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub next_cursor: Option<String>,
}
