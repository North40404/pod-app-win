//! 协议 v4 §1.2 失败信封、`details` 与 §1.5 全量错误码矩阵。
//!
//! 客户端只做「解析 + 分类」，不翻译中文文案（core/01 §8：中文字面量只在 host/UI）。
//! 错误码权威为草案 §1.5 的 `(status, code, 场景)` 矩阵；`unauthorized` / `forbidden`
//! 已降级为分类标签，**线上不出现**（草案 §1.4、A10/A13）。

use serde::{Deserialize, Serialize};

use super::tolerant_str_enum;

tolerant_str_enum! {
    /// `details.resource`（草案 §1.2 白名单）。
    pub enum ErrorResource {
        Account => "account",
        Conversation => "conversation",
        Message => "message",
        Attachment => "attachment",
        DriveFile => "drive_file",
        Folder => "folder",
        Agent => "agent",
        Harness => "harness",
    }
}

tolerant_str_enum! {
    /// `details.scope`（草案 §1.2 白名单）。
    pub enum ErrorScope {
        Attachments => "attachments",
        Drive => "drive",
        Login => "login",
        Upload => "upload",
    }
}

/// 失败信封的 `details`（草案 §1.2）：全部字段可选，未知键必须容忍。
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ErrorDetails {
    /// `invalid_*` 等：触发的字段/头名。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub field: Option<String>,
    /// 机读原因（snake_case，如 `expired` / `deleted`）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
    /// 资源种类。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub resource: Option<ErrorResource>,
    /// 配额/限流作用域。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub scope: Option<ErrorScope>,
    /// 单文件/请求体上限（字节）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub limit_bytes: Option<i64>,
    /// 已用字节。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub used_bytes: Option<i64>,
    /// 配额字节。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub quota_bytes: Option<i64>,
    /// 仅 429/503：建议退避毫秒数（同时带 `Retry-After` 头）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub retry_after_ms: Option<i64>,
}

/// 失败信封 `{ok:false, code, message, details?}` 的 serde 视图（草案 §1.2）。
///
/// `status` 不在响应体内，由调用方从 HTTP 响应行填入（[`ServerError::from_json`]
/// 会覆盖）；单独反序列化时保持 0，表示「未知状态」。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ServerError {
    /// HTTP 状态码（不由响应体反序列化；0 = 未填）。
    #[serde(skip)]
    pub status: u16,
    /// snake_case 机读错误码（权威见草案 §1.5）。
    pub code: String,
    /// 中文用户文案（可能为空；UI 负责展示，内核不解析）。
    #[serde(default)]
    pub message: String,
    /// 可选 `details` 对象。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub details: Option<ErrorDetails>,
}

impl ServerError {
    /// 构造一个失败信封视图（一般用于测试与错误映射）。
    #[must_use]
    pub fn new(status: u16, code: impl Into<String>, message: impl Into<String>) -> Self {
        Self {
            status,
            code: code.into(),
            message: message.into(),
            details: None,
        }
    }

    /// 从 `{ok:false, ...}` JSON 文本解析，并注入 HTTP 状态码。
    ///
    /// 未知字段（含信封的 `ok`）忽略；`details` 缺失合法。
    pub fn from_json(status: u16, body: &str) -> Result<Self, serde_json::Error> {
        let mut error: Self = serde_json::from_str(body)?;
        error.status = status;
        Ok(error)
    }

    /// 从响应体字节解析，并注入 HTTP 状态码。
    pub fn from_bytes(status: u16, body: &[u8]) -> Result<Self, serde_json::Error> {
        let mut error: Self = serde_json::from_slice(body)?;
        error.status = status;
        Ok(error)
    }

    /// 错误码是否为草案 §1.5 已定义的已知码。
    #[must_use]
    pub fn is_known_code(&self) -> bool {
        is_known_code(&self.code)
    }

    /// 是否值得退避重试（4xx 业务错误不重试；429/5xx 按策略重试）。
    #[must_use]
    pub fn is_retryable(&self) -> bool {
        matches!(self.status, 429 | 500 | 502 | 503 | 504)
    }
}

/// 草案 §1.5 全量错误码常量（机器可读镜像；`(code, status)` 见 [`CODE_STATUS`]）。
///
/// 命名去掉点号、全大写；与线上 `code` 一一对应。新增 code 必须先改草案 §1.5
/// 与 fixtures（草案 §1.6），再补此表。
pub mod codes {
    /// JSON 解析失败。
    pub const INVALID_JSON: &str = "invalid_json";
    /// 密码不合法（8–128）。
    pub const INVALID_PASSWORD: &str = "invalid_password";
    /// 昵称不合法（1–32）。
    pub const INVALID_NICKNAME: &str = "invalid_nickname";
    /// 公钥非 32 字节。
    pub const INVALID_PUBKEY: &str = "invalid_pubkey";
    /// 签名结构非法。
    pub const INVALID_SIGNATURE: &str = "invalid_signature";
    /// 设备名不合法（1–32）。
    pub const INVALID_DEVICE_NAME: &str = "invalid_device_name";
    /// roles 非法/为空/越权（v0.4 §6.1）。
    pub const INVALID_ROLES: &str = "invalid_roles";
    /// 恢复公钥格式非法（v0.4 §3）。
    pub const INVALID_RECOVERY_PUBKEY: &str = "invalid_recovery_pubkey";
    /// 恢复公钥/新设备 proof 验签失败（v0.4 §3/§6）。
    pub const INVALID_PROOF: &str = "invalid_proof";
    /// 配对码不存在/过期/已用。
    pub const INVALID_PAIRING_CODE: &str = "invalid_pairing_code";
    /// 注销缺 `confirmText:"DELETE"`。
    pub const INVALID_CONFIRM: &str = "invalid_confirm";
    /// 验签失败/账号不存在/密码错（401）。
    pub const INVALID_CREDENTIALS: &str = "invalid_credentials";
    /// 挑战 nonce 未知/过期/已用/`at` 不符。
    pub const CHALLENGE_EXPIRED: &str = "challenge_expired";
    /// token 缺失/失效/被替换/过期。
    pub const INVALID_TOKEN: &str = "invalid_token";
    /// `X-Device-Id` 与 token 绑定不符。
    pub const DEVICE_MISMATCH: &str = "device_mismatch";
    /// role 与端点不匹配（app/harness 互斥）。
    pub const FORBIDDEN_ROLE: &str = "forbidden_role";
    /// 账号封禁（登录）。
    pub const ACCOUNT_BANNED: &str = "account_banned";
    /// 设备吊销（登录）。
    pub const DEVICE_REVOKED: &str = "device_revoked";
    /// 注册关闭或达账号上限。
    pub const REGISTRATION_CLOSED: &str = "registration_closed";
    /// 邀请码错误。
    pub const INVALID_INVITE_CODE: &str = "invalid_invite_code";
    /// 目标设备非本账号或不存在。
    pub const DEVICE_NOT_FOUND: &str = "device_not_found";
    /// 目标设备尚未吊销，不能删除（M4 §3.1；409）。
    pub const DEVICE_NOT_REVOKED: &str = "device_not_revoked";
    /// 不能删除当前正在使用的设备（M4 §3.1；400）。
    pub const CANNOT_PURGE_CURRENT_DEVICE: &str = "cannot_purge_current_device";
    /// 设备满 10。
    pub const DEVICE_LIMIT_REACHED: &str = "device_limit_reached";
    /// 同账号公钥重复。
    pub const DEVICE_ALREADY_REGISTERED: &str = "device_already_registered";
    /// 非受信任 app 设备（v0.4 §6）。
    pub const FORBIDDEN_DEVICE: &str = "forbidden_device";
    /// pending 请求不存在（v0.4 §6）。
    pub const DEVICE_REQUEST_NOT_FOUND: &str = "device_request_not_found";
    /// pending 已处于终态（v0.4 §6.4）。
    pub const DEVICE_REQUEST_ALREADY_RESOLVED: &str = "device_request_already_resolved";
    /// 同账号+公钥已有 pending（v0.4 §6.1）。
    pub const DEVICE_REQUEST_EXISTS: &str = "device_request_exists";
    /// 认证类限流。
    pub const TOO_MANY_ATTEMPTS: &str = "too_many_attempts";
    /// accountId 格式非法。
    pub const INVALID_ACCOUNT_ID: &str = "invalid_account_id";
    /// 自指关系。
    pub const SELF_RELATION: &str = "self_relation";
    /// 申请留言 >200 字。
    pub const INVALID_MESSAGE: &str = "invalid_message";
    /// 方向非法。
    pub const INVALID_DIRECTION: &str = "invalid_direction";
    /// 隐私取值非法。
    pub const INVALID_PRIVACY_SETTING: &str = "invalid_privacy_setting";
    /// 分页游标非法。
    pub const INVALID_CURSOR: &str = "invalid_cursor";
    /// 分页条数非法。
    pub const INVALID_LIMIT: &str = "invalid_limit";
    /// `dm_user` 准入失败（统一，防枚举）。
    pub const DM_NOT_ALLOWED: &str = "dm_not_allowed";
    /// 目标不可达（统一）。
    pub const TARGET_UNAVAILABLE: &str = "target_unavailable";
    /// 申请不存在。
    pub const REQUEST_NOT_FOUND: &str = "request_not_found";
    /// 非好友。
    pub const NOT_FRIENDS: &str = "not_friends";
    /// 已是好友。
    pub const ALREADY_FRIENDS: &str = "already_friends";
    /// 关系被拉黑。
    pub const RELATION_BLOCKED: &str = "relation_blocked";
    /// 好友申请已存在。
    pub const FRIEND_REQUEST_EXISTS: &str = "friend_request_exists";
    /// 申请已处于终态。
    pub const REQUEST_NOT_PENDING: &str = "request_not_pending";
    /// 好友数达上限（500）。
    pub const FRIEND_LIMIT_REACHED: &str = "friend_limit_reached";
    /// 拉黑数达上限（500）。
    pub const BLOCKED_LIMIT_REACHED: &str = "blocked_limit_reached";
    /// 好友申请频率超限。
    pub const TOO_MANY_FRIEND_REQUESTS: &str = "too_many_friend_requests";
    /// 同一对关系冷却中。
    pub const REQUEST_COOLDOWN: &str = "request_cooldown";
    /// 会话 id 路径参数非法。
    pub const INVALID_CONVERSATION_ID: &str = "invalid_conversation_id";
    /// 会话类型非法。
    pub const INVALID_TYPE: &str = "invalid_type";
    /// `peerAccountId` 非法。
    pub const INVALID_PEER: &str = "invalid_peer";
    /// 空消息。
    pub const EMPTY_MESSAGE: &str = "empty_message";
    /// 正文 >4000 Unicode 码点。
    pub const TEXT_TOO_LONG: &str = "text_too_long";
    /// 消息体附件引用非法。
    pub const INVALID_ATTACHMENTS: &str = "invalid_attachments";
    /// 提及结构非法。
    pub const INVALID_MENTIONS: &str = "invalid_mentions";
    /// 引用消息非法。
    pub const INVALID_REPLY: &str = "invalid_reply";
    /// 缺幂等键。
    pub const MISSING_CLIENT_MSG_ID: &str = "missing_client_msg_id";
    /// 幂等键格式非法。
    pub const INVALID_CLIENT_MSG_ID: &str = "invalid_client_msg_id";
    /// `beforeSeq/afterSeq/read.seq` 非法。
    pub const INVALID_SEQ: &str = "invalid_seq";
    /// `since` 格式非法。
    pub const INVALID_SINCE: &str = "invalid_since";
    /// harness 指定了未 attach/非成员的 agent（403 `not_member` 唯一场景）。
    pub const NOT_MEMBER: &str = "not_member";
    /// 会话只读。
    pub const CONVERSATION_READ_ONLY: &str = "conversation_read_only";
    /// 建 `dm_agent` 的可见性门失败。
    pub const AGENT_VISIBILITY_DENIED: &str = "agent_visibility_denied";
    /// 建 `dm_agent` 的 grant 门失败。
    pub const AGENT_GRANT_DENIED: &str = "agent_grant_denied";
    /// 会话不存在或不可见（统一 404，防枚举）。
    pub const CONVERSATION_NOT_FOUND: &str = "conversation_not_found";
    /// agent 不存在、已删或不可见。
    pub const AGENT_NOT_FOUND: &str = "agent_not_found";
    /// 同 `clientMsgId` 不同会话或体摘要。
    pub const IDEMPOTENCY_CONFLICT: &str = "idempotency_conflict";
    /// JSON body 超上限。
    pub const PAYLOAD_TOO_LARGE: &str = "payload_too_large";
    /// 发送/typing 超频。
    pub const RATE_LIMITED: &str = "rate_limited";
    /// SSE 连接超上限。
    pub const TOO_MANY_CONNECTIONS: &str = "too_many_connections";
    /// 群名非法。
    pub const INVALID_GROUP_NAME: &str = "invalid_group_name";
    /// 头像非法。
    pub const INVALID_AVATAR: &str = "invalid_avatar";
    /// 成员目标非法。
    pub const INVALID_MEMBER: &str = "invalid_member";
    /// 邀请对象非法。
    pub const INVALID_INVITEE: &str = "invalid_invitee";
    /// 角色非法。
    pub const INVALID_ROLE: &str = "invalid_role";
    /// 群规则非法。
    pub const INVALID_RULES: &str = "invalid_rules";
    /// 加入策略非法。
    pub const INVALID_JOIN_POLICY: &str = "invalid_join_policy";
    /// 可见性取值非法。
    pub const INVALID_VISIBILITY: &str = "invalid_visibility";
    /// grant 组合非法。
    pub const INVALID_GRANT: &str = "invalid_grant";
    /// 提及超过 32 个。
    pub const TOO_MANY_MENTIONS: &str = "too_many_mentions";
    /// 非群主。
    pub const NOT_GROUP_OWNER: &str = "not_group_owner";
    /// 非群 admin。
    pub const NOT_GROUP_ADMIN: &str = "not_group_admin";
    /// 不能移除群主。
    pub const CANNOT_REMOVE_OWNER: &str = "cannot_remove_owner";
    /// 成员邀请开关关闭。
    pub const INVITE_NOT_ALLOWED: &str = "invite_not_allowed";
    /// 加入策略关闭。
    pub const JOIN_POLICY_CLOSED: &str = "join_policy_closed";
    /// private agent 与非 owner 同群。
    pub const FORBIDDEN_VISIBILITY: &str = "forbidden_visibility";
    /// 资源非本人。
    pub const FORBIDDEN_OWNER: &str = "forbidden_owner";
    /// 群不存在、已解散或非成员。
    pub const GROUP_NOT_FOUND: &str = "group_not_found";
    /// 目标成员不在群内。
    pub const MEMBER_NOT_FOUND: &str = "member_not_found";
    /// 邀请不存在或已过期。
    pub const INVITE_NOT_FOUND: &str = "invite_not_found";
    /// 已入群。
    pub const ALREADY_MEMBER: &str = "already_member";
    /// 人数超限。
    pub const MEMBER_LIMIT_EXCEEDED: &str = "member_limit_exceeded";
    /// agent 超限。
    pub const AGENT_LIMIT_EXCEEDED: &str = "agent_limit_exceeded";
    /// 下调上限低于现值。
    pub const LIMIT_BELOW_CURRENT: &str = "limit_below_current";
    /// 群主退群。
    pub const OWNER_CANNOT_LEAVE: &str = "owner_cannot_leave";
    /// 邀请终态后再次决定。
    pub const INVITE_ALREADY_DECIDED: &str = "invite_already_decided";
    /// harness type 非法。
    pub const INVALID_HARNESS_TYPE: &str = "invalid_harness_type";
    /// harness 名称非法（1–64）。
    pub const INVALID_HARNESS_NAME: &str = "invalid_harness_name";
    /// 能力对象非法。
    pub const INVALID_CAPABILITIES: &str = "invalid_capabilities";
    /// agent 名非法（1–32）。
    pub const INVALID_AGENT_NAME: &str = "invalid_agent_name";
    /// harness 发送缺 `agentId`。
    pub const MISSING_AGENT: &str = "missing_agent";
    /// 设备无 harness。
    pub const HARNESS_NOT_REGISTERED: &str = "harness_not_registered";
    /// harnessId 不存在（含已删）。
    pub const HARNESS_NOT_FOUND: &str = "harness_not_found";
    /// 被其它 harness 独占。
    pub const AGENT_ALREADY_ATTACHED: &str = "agent_already_attached";
    /// 向 detached agent 发送或私聊。
    pub const AGENT_NOT_ATTACHED: &str = "agent_not_attached";
    /// 账号 harness >10。
    pub const TOO_MANY_HARNESSES: &str = "too_many_harnesses";
    /// 账号 agent >20。
    pub const AGENT_LIMIT_REACHED: &str = "agent_limit_reached";
    /// harness 心跳过频。
    pub const TOO_MANY_REQUESTS: &str = "too_many_requests";
    /// 文件域：缺字段/类型/枚举/头非法等。
    pub const INVALID_REQUEST: &str = "invalid_request";
    /// 附件/网盘/文件/文件夹不存在或不可见。
    pub const NOT_FOUND: &str = "not_found";
    /// 文件域状态冲突（绑定/删除等，`details.reason`）。
    pub const CONFLICT: &str = "conflict";
    /// 单文件或 JSON body 超上限。
    pub const TOO_LARGE: &str = "too_large";
    /// 账号配额不足。
    pub const QUOTA_EXCEEDED: &str = "quota_exceeded";
    /// 维护中/DB 忙/只读模式。
    pub const UNAVAILABLE: &str = "unavailable";
    /// 全局磁盘水位超限。
    pub const STORAGE_FULL: &str = "storage_full";
    /// 未预期异常（对外不暴露细节）。
    pub const INTERNAL: &str = "internal";
}

/// 草案 §1.5 的 `(code, status)` 全量映射；同一 code 只允许一个 status。
///
/// 顺序：按 status 升序、同 status 内按 code 字典序（便于人工核对）。
pub const CODE_STATUS: &[(&str, u16)] = &[
    (codes::EMPTY_MESSAGE, 400),
    (codes::HARNESS_NOT_REGISTERED, 400),
    (codes::INVALID_ACCOUNT_ID, 400),
    (codes::INVALID_AGENT_NAME, 400),
    (codes::INVALID_ATTACHMENTS, 400),
    (codes::INVALID_AVATAR, 400),
    (codes::INVALID_CAPABILITIES, 400),
    (codes::INVALID_CLIENT_MSG_ID, 400),
    (codes::INVALID_CONFIRM, 400),
    (codes::INVALID_CONVERSATION_ID, 400),
    (codes::INVALID_CURSOR, 400),
    (codes::INVALID_DEVICE_NAME, 400),
    (codes::INVALID_PROOF, 400),
    (codes::INVALID_RECOVERY_PUBKEY, 400),
    (codes::INVALID_ROLES, 400),
    (codes::INVALID_DIRECTION, 400),
    (codes::INVALID_GRANT, 400),
    (codes::INVALID_GROUP_NAME, 400),
    (codes::INVALID_HARNESS_NAME, 400),
    (codes::INVALID_HARNESS_TYPE, 400),
    (codes::INVALID_INVITEE, 400),
    (codes::INVALID_JOIN_POLICY, 400),
    (codes::INVALID_JSON, 400),
    (codes::INVALID_LIMIT, 400),
    (codes::INVALID_MEMBER, 400),
    (codes::INVALID_MENTIONS, 400),
    (codes::INVALID_MESSAGE, 400),
    (codes::INVALID_NICKNAME, 400),
    (codes::INVALID_PAIRING_CODE, 400),
    (codes::INVALID_PASSWORD, 400),
    (codes::INVALID_PEER, 400),
    (codes::INVALID_PRIVACY_SETTING, 400),
    (codes::INVALID_PUBKEY, 400),
    (codes::INVALID_REPLY, 400),
    (codes::INVALID_REQUEST, 400),
    (codes::INVALID_ROLE, 400),
    (codes::INVALID_RULES, 400),
    (codes::INVALID_SEQ, 400),
    (codes::INVALID_SIGNATURE, 400),
    (codes::INVALID_SINCE, 400),
    (codes::INVALID_TYPE, 400),
    (codes::INVALID_VISIBILITY, 400),
    (codes::MISSING_AGENT, 400),
    (codes::MISSING_CLIENT_MSG_ID, 400),
    (codes::SELF_RELATION, 400),
    (codes::TEXT_TOO_LONG, 400),
    (codes::TOO_MANY_MENTIONS, 400),
    (codes::CHALLENGE_EXPIRED, 401),
    (codes::DEVICE_MISMATCH, 401),
    (codes::INVALID_CREDENTIALS, 401),
    (codes::INVALID_TOKEN, 401),
    (codes::ACCOUNT_BANNED, 403),
    (codes::AGENT_GRANT_DENIED, 403),
    (codes::AGENT_VISIBILITY_DENIED, 403),
    (codes::CANNOT_REMOVE_OWNER, 403),
    (codes::CONVERSATION_READ_ONLY, 403),
    (codes::DEVICE_REVOKED, 403),
    (codes::DM_NOT_ALLOWED, 403),
    (codes::FORBIDDEN_OWNER, 403),
    (codes::FORBIDDEN_DEVICE, 403),
    (codes::FORBIDDEN_ROLE, 403),
    (codes::FORBIDDEN_VISIBILITY, 403),
    (codes::INVALID_INVITE_CODE, 403),
    (codes::INVITE_NOT_ALLOWED, 403),
    (codes::JOIN_POLICY_CLOSED, 403),
    (codes::NOT_GROUP_ADMIN, 403),
    (codes::NOT_GROUP_OWNER, 403),
    (codes::NOT_MEMBER, 403),
    (codes::REGISTRATION_CLOSED, 403),
    (codes::AGENT_NOT_FOUND, 404),
    (codes::CONVERSATION_NOT_FOUND, 404),
    (codes::DEVICE_NOT_FOUND, 404),
    (codes::DEVICE_REQUEST_NOT_FOUND, 404),
    (codes::GROUP_NOT_FOUND, 404),
    (codes::HARNESS_NOT_FOUND, 404),
    (codes::INVITE_NOT_FOUND, 404),
    (codes::MEMBER_NOT_FOUND, 404),
    (codes::NOT_FOUND, 404),
    (codes::NOT_FRIENDS, 404),
    (codes::REQUEST_NOT_FOUND, 404),
    (codes::TARGET_UNAVAILABLE, 404),
    (codes::AGENT_ALREADY_ATTACHED, 409),
    (codes::AGENT_LIMIT_EXCEEDED, 409),
    (codes::AGENT_LIMIT_REACHED, 409),
    (codes::AGENT_NOT_ATTACHED, 409),
    (codes::ALREADY_FRIENDS, 409),
    (codes::ALREADY_MEMBER, 409),
    (codes::BLOCKED_LIMIT_REACHED, 409),
    (codes::CONFLICT, 409),
    (codes::DEVICE_ALREADY_REGISTERED, 409),
    (codes::DEVICE_REQUEST_ALREADY_RESOLVED, 409),
    (codes::DEVICE_REQUEST_EXISTS, 409),
    (codes::DEVICE_LIMIT_REACHED, 409),
    (codes::FRIEND_LIMIT_REACHED, 409),
    (codes::FRIEND_REQUEST_EXISTS, 409),
    (codes::IDEMPOTENCY_CONFLICT, 409),
    (codes::INVITE_ALREADY_DECIDED, 409),
    (codes::LIMIT_BELOW_CURRENT, 409),
    (codes::MEMBER_LIMIT_EXCEEDED, 409),
    (codes::OWNER_CANNOT_LEAVE, 409),
    (codes::RELATION_BLOCKED, 409),
    (codes::REQUEST_NOT_PENDING, 409),
    (codes::TOO_MANY_HARNESSES, 409),
    (codes::PAYLOAD_TOO_LARGE, 413),
    (codes::QUOTA_EXCEEDED, 413),
    (codes::TOO_LARGE, 413),
    (codes::RATE_LIMITED, 429),
    (codes::REQUEST_COOLDOWN, 429),
    (codes::TOO_MANY_ATTEMPTS, 429),
    (codes::TOO_MANY_CONNECTIONS, 429),
    (codes::TOO_MANY_FRIEND_REQUESTS, 429),
    (codes::TOO_MANY_REQUESTS, 429),
    (codes::INTERNAL, 500),
    (codes::UNAVAILABLE, 503),
    (codes::STORAGE_FULL, 507),
];

/// 按错误码查 HTTP 状态（草案 §1.5）；未知码返回 `None`（前向兼容，不失败）。
#[must_use]
pub fn status_for_code(code: &str) -> Option<u16> {
    CODE_STATUS
        .iter()
        .find(|(known, _)| *known == code)
        .map(|(_, status)| *status)
}

/// 错误码是否为草案 §1.5 已定义。
#[must_use]
pub fn is_known_code(code: &str) -> bool {
    status_for_code(code).is_some()
}

/// 遍历全部已知错误码（调试/对拍用）。
pub fn all_codes() -> impl Iterator<Item = &'static str> {
    CODE_STATUS.iter().map(|(code, _)| *code)
}
