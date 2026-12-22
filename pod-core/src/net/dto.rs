//! 端点请求/响应 DTO（草案 §2/§4/§6/§10；字段一律 camelCase、未知字段容忍）。
//!
//! # 约定
//!
//! - **不使用** `deny_unknown_fields`：服务端新增字段/扩展不影响旧客户端（前向兼容）；
//! - 可选字段一律 `Option` + `skip_serializing_if`，缺省不发送；
//! - **token 字段脱敏**：[`IssuedToken`] 的 `Debug` 只输出 `<redacted>`，且只允许由
//!   `net::client` 立即转入 [`crate::crypto::Sensitive`]；DTO 不落日志/不落盘；
//! - 本模块只做数据映射，不校验业务语义（校验在服务端 + `runtime`/`messages`）。
//!
//! 消息/会话/回执等 §4 业务 DTO 复用 [`crate::protocol::types`] 的冻结类型，不重复定义。
//! harness/agent（`/harnesses`、`/agents`）为 P2-B1 桌面联调所需的最小 DTO 子集
//! （`protocol/05-harness-agent-api.md` §2/§3/§4）。

use std::fmt;

use serde::{Deserialize, Serialize};

use crate::protocol::types::{
    Conversation, ConversationMember, ConversationType, Message, MessagePage, Role,
    SendMessageResponse,
};

/// 默认登录角色（`app`；响应缺 `role` 时按 app 处理，草案 §2.4）。
fn default_app_role() -> Role {
    Role::App
}

/// 服务端一次性下发的 token 明文（`43` 字符 base64url，草案 §2.4）。
///
/// `Debug` 脱敏；转入 [`crate::crypto::TokenRecord`] 后由 `Sensitive` 持有并清零。
#[derive(Clone, PartialEq, Eq, Deserialize)]
#[serde(transparent)]
pub struct IssuedToken(String);

impl IssuedToken {
    /// 明文字符串视图（仅构造 `TokenRecord` 时短暂使用）。
    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.0
    }

    /// 取走明文（交给 `TokenRecord::new`；此后本值不再使用）。
    #[must_use]
    pub fn into_string(self) -> String {
        self.0
    }
}

impl fmt::Debug for IssuedToken {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("IssuedToken(<redacted>)")
    }
}

/// 账号公开资料（`/auth/register`、`/auth/login`、`/sync` 的 `account` 字段）。
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AccountProfile {
    /// 13 字符 Crockford base32 accountId（S4 §2.1）。
    #[serde(default)]
    pub account_id: String,
    /// 昵称（1–32；展示名，非唯一；缺省由服务端回填 `Pod 用户`）。
    #[serde(default)]
    pub nickname: String,
    /// 头像（可为空串）。
    #[serde(default)]
    pub avatar: String,
    /// 创建时间（毫秒；0 = 服务端未返回）。
    #[serde(default)]
    pub created_at: i64,
}

/// `PATCH /auth/me` 请求体（更新本人昵称/头像；`None` = 该字段不改，至少一项）。
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct UpdateProfileRequest {
    /// 新昵称（服务端 trim / 空值回退 `Pod 用户`；`None` = 不改）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub nickname: Option<String>,
    /// 新头像（空串 = 清空；`None` = 不改）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub avatar: Option<String>,
}

/// `PATCH /auth/me` 成功响应：`{ ok: true, account: AccountProfile }`。
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct UpdateProfileResponse {
    /// 成功信封固定 `true`。
    #[serde(default)]
    pub ok: bool,
    /// 更新后的本人账号资料（服务端权威）。
    #[serde(default)]
    pub account: AccountProfile,
}

/// 设备注册快照（`/auth/register`、`/auth/recover`、`/auth/device-requests` 请求体的 `device`）。
///
/// **不上送设备名**：服务端按 `platform` 分配默认名；本地只保留服务端回填的显示缓存，
/// 改名走 `PATCH /auth/devices/{deviceId}`（`rename_device`）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DeviceRegistration {
    /// 公钥：base64url（无填充）的 32 字节 Ed25519 原始公钥（43 字符，草案 §2.1）。
    pub pubkey: String,
    /// 平台标签（`windows` / `android` / 其它，可选；服务端据此分配默认名）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub platform: Option<String>,
}

/// 恢复公钥持有证明（v0.4 §3.2）：恢复私钥签 `pod-v4-recovery-proof\n<pubkey>\n<at>`。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RecoveryProof {
    /// 客户端毫秒时间（服务端 ±120s）。
    pub at: i64,
    /// Ed25519 签名（base64url 无填充 86 字符）。
    pub signature: String,
}

/// `POST /auth/register` 请求体（S4 §3.1；**无 username**）。
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RegisterRequest {
    /// 密码（8–128 码点；只在本次请求内存中出现，不落盘）。
    pub password: String,
    /// 昵称（可选，1–32；缺省由服务端回填默认昵称 `Pod 用户`）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub nickname: Option<String>,
    /// 邀请码（`registration.mode=code` 时必填，S4 §3.1）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub invite_code: Option<String>,
    /// 首设备注册信息。
    pub device: DeviceRegistration,
    /// 客户端生成的恢复公钥（base64url 无填充 43 字符；种子不上传）。
    pub recovery_pubkey: String,
    /// 恢复公钥持有证明。
    pub recovery_proof: RecoveryProof,
}

impl fmt::Debug for RegisterRequest {
    /// 密码脱敏：`Debug` 只输出是否存在，不泄露明文（S4 §7.2 密码不落日志）。
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("RegisterRequest")
            .field("password", &"<redacted>")
            .field("nickname", &self.nickname)
            .field(
                "invite_code",
                &self.invite_code.as_ref().map(|_| "<redacted>"),
            )
            .field("device", &self.device)
            .field("recovery_pubkey", &self.recovery_pubkey)
            .field("recovery_proof", &"<redacted>")
            .finish()
    }
}

/// `POST /auth/register` 成功响应（S4 §3.1；成功 200）。
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RegisterResponse {
    /// 成功信封固定 `true`。
    #[serde(default)]
    pub ok: bool,
    /// 新账号：13 字符 Crockford base32（S4 §2.1）。
    pub account_id: String,
    /// 首设备 `d{n}`。
    pub device_id: String,
    /// token 角色（`app`）。
    #[serde(default = "default_app_role")]
    pub role: Role,
    /// 一次性 token（`Debug` 脱敏）。
    pub token: IssuedToken,
    /// 账号资料。
    #[serde(default)]
    pub account: AccountProfile,
    /// 服务端时间（毫秒；客户端据此算 offset）。
    #[serde(default)]
    pub server_time: i64,
}

/// `POST /auth/recover/challenge` 请求体（v0.4 §3.3）。
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RecoverChallengeRequest {
    /// 13 字符 accountId（种子找回时不传）。
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub account_id: String,
    /// 旧恢复公钥（种子找回用；与 accountId 二选一）。
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub recovery_pubkey: String,
    /// 新设备公钥（base64url 43）。
    pub new_device_pubkey: String,
    /// 新恢复公钥（base64url 43）。
    pub new_recovery_pubkey: String,
    /// SHA-256(UTF-8 原样 newPassword) 小写 hex 64。
    pub new_password_hash: String,
}

/// `POST /auth/recover/challenge` 响应。
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RecoverChallengeResponse {
    #[serde(default)]
    pub ok: bool,
    /// 服务端按恢复公钥解析出的 accountId（种子找回必填）。
    #[serde(default)]
    pub account_id: String,
    pub nonce: String,
    pub at: i64,
    #[serde(default)]
    pub expires_at: i64,
}

/// `POST /auth/recover` 请求体（v0.4 §3.3；响应与注册同构，但不含恢复种子）。
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RecoverRequest {
    /// 归一化后的 13 字符 accountId（core 负责 trim+小写；格式非法本地失败）。
    pub account_id: String,
    /// challenge nonce / at。
    pub nonce: String,
    pub at: i64,
    /// 旧恢复私钥签名（base64url 86）。
    pub signature: String,
    /// 新密码（8–128 码点；只在本次请求内存中出现，不落盘）。
    pub new_password: String,
    /// 新恢复公钥（必须与 challenge 绑定一致）。
    pub new_recovery_pubkey: String,
    /// 新首设备注册信息（找回会吊销全部旧设备并以此设备替换）。
    pub device: DeviceRegistration,
}

impl fmt::Debug for RecoverRequest {
    /// 恢复口令/新密码脱敏：两者都是机密，`Debug` 不输出明文。
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("RecoverRequest")
            .field("account_id", &self.account_id)
            .field("nonce", &self.nonce)
            .field("signature", &"<redacted>")
            .field("new_password", &"<redacted>")
            .field("new_recovery_pubkey", &self.new_recovery_pubkey)
            .field("device", &self.device)
            .finish()
    }
}

/// `POST /auth/login/password` 请求体（v0.4 §5）。
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PasswordLoginRequest {
    pub account_id: String,
    pub device_id: String,
    pub nonce: String,
    pub at: i64,
    /// 设备私钥签名（canonical 固定 role=app）。
    pub signature: String,
    /// 账号密码（只在请求内存中出现）。
    pub password: String,
}

impl fmt::Debug for PasswordLoginRequest {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("PasswordLoginRequest")
            .field("account_id", &self.account_id)
            .field("device_id", &self.device_id)
            .field("signature", &"<redacted>")
            .field("password", &"<redacted>")
            .finish()
    }
}

/// `POST /auth/device-requests` 请求体（v0.4 §6.1，新设备侧创建）。
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DeviceRequestCreateRequest {
    pub account_id: String,
    /// roles 含 app 时必填；含 harness 时可缺。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub password: Option<String>,
    pub roles: Vec<Role>,
    /// 新设备身份（与 `/auth/register` 的 `device{}` 同形，v0.4 §6.1）。
    pub device: DeviceRegistration,
    pub proof: RecoveryProof,
}

impl fmt::Debug for DeviceRequestCreateRequest {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("DeviceRequestCreateRequest")
            .field("account_id", &self.account_id)
            .field("password", &self.password.as_ref().map(|_| "<redacted>"))
            .field("roles", &self.roles)
            .field("device", &self.device)
            .finish()
    }
}

/// 新设备 pending 创建响应。
#[derive(Clone, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DeviceRequestCreateResponse {
    #[serde(default)]
    pub ok: bool,
    pub request_id: String,
    pub request_token: String,
    pub device_id: String,
    pub fingerprint: String,
    pub roles: Vec<Role>,
    pub expires_at: i64,
    #[serde(default)]
    pub server_time: i64,
}

impl fmt::Debug for DeviceRequestCreateResponse {
    /// `requestToken` 只由 core 内存持有、**永不进日志/事件/FFI**（ffi-contract §2.5.1）：
    /// `Debug` 只输出是否存在，不打印明文。
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("DeviceRequestCreateResponse")
            .field("request_id", &self.request_id)
            .field("request_token", &"<redacted>")
            .field("device_id", &self.device_id)
            .field("fingerprint", &self.fingerprint)
            .field("roles", &self.roles)
            .field("expires_at", &self.expires_at)
            .field("server_time", &self.server_time)
            .finish()
    }
}

/// 单条 pending 状态（轮询/列表）。
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DeviceRequestStatus {
    pub request_id: String,
    pub state: String,
    pub device_id: String,
    pub new_device_pubkey: String,
    #[serde(default)]
    pub device_name: String,
    #[serde(default)]
    pub platform: Option<String>,
    pub fingerprint: String,
    pub roles: Vec<Role>,
    pub expires_at: i64,
    pub created_at: i64,
}

/// pending 列表响应。
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DeviceRequestListResponse {
    #[serde(default)]
    pub ok: bool,
    #[serde(default)]
    pub requests: Vec<DeviceRequestStatus>,
}

/// `POST /auth/device-requests/{id}/approve` 请求体。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DeviceRequestApproveRequest {
    pub at: i64,
    pub signature: String,
}

/// 批准响应。
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DeviceRequestApproveResponse {
    #[serde(default)]
    pub ok: bool,
    pub request_id: String,
    pub device_id: String,
    pub state: String,
}

/// `POST /auth/device-requests/{id}/reject` 请求体。
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DeviceRequestRejectRequest {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
}

/// 设备列表项（v0.4 §7：含 roles/fingerprint，不回显 pubkey）。
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DeviceInfo {
    pub device_id: String,
    pub name: String,
    #[serde(default)]
    pub platform: Option<String>,
    #[serde(default)]
    pub created_at: i64,
    #[serde(default)]
    pub last_seen_at: Option<i64>,
    #[serde(default)]
    pub current: bool,
    #[serde(default)]
    pub revoked_at: Option<i64>,
    #[serde(default)]
    pub roles: Vec<Role>,
    #[serde(default)]
    pub fingerprint: String,
}

/// `GET /auth/devices` 响应。
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DeviceListResponse {
    #[serde(default)]
    pub ok: bool,
    #[serde(default)]
    pub devices: Vec<DeviceInfo>,
    #[serde(default)]
    pub limit: u32,
}

/// `PATCH /auth/devices/{id}` 请求体。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DeviceRenameRequest {
    pub name: String,
}

/// `POST /auth/recover` 成功响应：与注册同构（S4 §3.3「响应与注册同构」）。
pub type RecoverResponse = RegisterResponse;

/// `POST /auth/challenge` 请求体（草案 §2.2：对格式合法的组合恒 200，不暴露存在性）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ChallengeRequest {
    /// 13 字符 accountId。
    pub account_id: String,
    /// `d{n}`。
    pub device_id: String,
}

/// `POST /auth/challenge` 响应（nonce + 服务端 `at`，草案 §2.3）。
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ChallengeResponse {
    /// 成功信封固定 `true`。
    #[serde(default)]
    pub ok: bool,
    /// 32 字节 CSPRNG → base64url（43 字符）。
    pub nonce: String,
    /// 服务端毫秒时间（canonical 回显，不采信请求体）。
    pub at: i64,
    /// nonce 过期时间（`at + 120000`）。
    #[serde(default)]
    pub expires_at: i64,
}

/// `POST /auth/login` 请求体（草案 §2.3：签名结构非法先于 nonce 校验）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct LoginRequest {
    /// 13 字符 accountId。
    pub account_id: String,
    /// `d{n}`。
    pub device_id: String,
    /// 挑战 nonce。
    pub nonce: String,
    /// 挑战 `at`（毫秒十进制）。
    pub at: i64,
    /// Ed25519 签名（base64url 无填充，86 字符）。
    pub signature: String,
    /// 登录角色（`app` 默认 / `harness`）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub role: Option<Role>,
}

/// `POST /auth/login` 成功响应（草案 §10）。
///
/// `accountId` 在部分服务端实现里只内嵌在 `account.accountId`（协议允许）；
/// 缺省时由 [`crate::net::ApiClient::login`] 从 `account` 回填。
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct LoginResponse {
    /// 成功信封固定 `true`。
    #[serde(default)]
    pub ok: bool,
    /// 账号 id（缺省时取 `account.accountId`）。
    #[serde(default)]
    pub account_id: String,
    /// 设备 id。
    #[serde(default)]
    pub device_id: String,
    /// token 角色。
    #[serde(default = "default_app_role")]
    pub role: Role,
    /// 一次性 token（`Debug` 脱敏）。
    pub token: IssuedToken,
    /// 账号资料。
    #[serde(default)]
    pub account: AccountProfile,
    /// 服务端时间（毫秒）。
    #[serde(default)]
    pub server_time: i64,
}

/// `/info.limits`（草案 §9.4；只供客户端预校验，服务端判定为权威）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct InfoLimits {
    /// 聊天附件单文件上限（字节）。
    #[serde(default)]
    pub file_max_bytes: i64,
    /// 账号聊天附件配额（字节）。
    #[serde(default)]
    pub attachment_quota_bytes: i64,
    /// pending 附件 TTL（毫秒）。
    #[serde(default)]
    pub attachment_pending_ttl_ms: i64,
    /// 网盘单文件上限（字节）。
    #[serde(default)]
    pub drive_file_max_bytes: i64,
    /// 账号网盘配额（字节）。
    #[serde(default)]
    pub drive_quota_bytes: i64,
    /// 单条消息附件数上限。
    #[serde(default)]
    pub max_attachments_per_message: u32,
    /// 网盘列表分页（默认/上限）。
    #[serde(default)]
    pub drive_list_limit: Option<LimitRange>,
}

impl Default for InfoLimits {
    fn default() -> Self {
        Self {
            file_max_bytes: super::DEFAULT_FILE_MAX_BYTES,
            attachment_quota_bytes: super::DEFAULT_ATTACHMENT_QUOTA_BYTES,
            attachment_pending_ttl_ms: super::DEFAULT_ATTACHMENT_PENDING_TTL_MS,
            drive_file_max_bytes: super::DEFAULT_DRIVE_FILE_MAX_BYTES,
            drive_quota_bytes: super::DEFAULT_DRIVE_QUOTA_BYTES,
            max_attachments_per_message: super::DEFAULT_MAX_ATTACHMENTS_PER_MESSAGE,
            drive_list_limit: Some(LimitRange::default()),
        }
    }
}

/// 分页范围（`{default, max}`）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct LimitRange {
    /// 默认条数。
    #[serde(default)]
    pub default: u32,
    /// 上限条数。
    #[serde(default)]
    pub max: u32,
}

impl Default for LimitRange {
    fn default() -> Self {
        Self {
            default: 50,
            max: 200,
        }
    }
}

/// `GET /info` 响应（结构 P1 冻结，草案 §10.1）。
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct InfoResponse {
    /// 成功信封固定 `true`。
    #[serde(default)]
    pub ok: bool,
    /// 协议版本（唯一版本闸门，必须为 4）。
    pub protocol: u32,
    /// 服务端名称（展示用）。
    #[serde(default)]
    pub name: String,
    /// 服务端版本（展示用，不参与协议判定）。
    #[serde(default)]
    pub version: String,
    /// 注册门禁（`open`/`code`/`closed`）。
    #[serde(default)]
    pub registration_mode: String,
    /// 服务端时间（毫秒；客户端据此算 offset）。
    #[serde(default)]
    pub server_time: i64,
    /// 账号设备数上限（默认 10）。
    #[serde(default)]
    pub max_devices_per_account: u32,
    /// 文件域限制（缺省取协议默认值）。
    #[serde(default)]
    pub limits: InfoLimits,
}

/// `GET /sync` 的本设备游标（草案 §6）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CursorSync {
    /// 会话 id。
    pub conversation_id: String,
    /// 本设备已读 `seq`。
    #[serde(default)]
    pub read_seq: i64,
}

/// `/sync` 文档中的会话结构（草案 §6：`ConversationSync`）。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ConversationSync {
    /// 会话 id：`c{n}` / `g{n}`。
    pub conversation_id: String,
    /// 会话类型（读 `type`，禁止猜 id 前缀）。
    #[serde(rename = "type")]
    pub conversation_type: ConversationType,
    /// 标题快照。
    #[serde(default)]
    pub title: String,
    /// 头像快照。
    #[serde(default)]
    pub avatar: String,
    /// 创建时间（毫秒）。
    #[serde(default)]
    pub created_at: i64,
    /// 更新时间（毫秒，单调）。
    #[serde(default)]
    pub updated_at: i64,
    /// 会话当前最大 `seq`。
    #[serde(default)]
    pub last_seq: i64,
    /// 成员快照。
    #[serde(default)]
    pub members: Vec<ConversationMember>,
    /// 群设置（仅 group；字段由协议 §7 定义，本模块原样保留）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub settings: Option<serde_json::Value>,
    /// 群规则版本（仅 group）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rules_version: Option<i64>,
}

/// `/sync` 文档（草案 §6：`SyncDoc`）。
///
/// 本批次只消费 `conversations`/`cursors`/`account`/`devices`；社交/agent/harness 快照
/// 原样保留（`serde_json::Value`），由 P3 社交任务接管，**不丢弃**未知结构。
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SyncDoc {
    /// 文档版本（与服务端 `rev` 同源）。
    #[serde(default)]
    pub rev: i64,
    /// 账号资料。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub account: Option<AccountProfile>,
    /// 设备列表（不含公钥）。
    #[serde(default)]
    pub devices: Vec<serde_json::Value>,
    /// 会话结构。
    #[serde(default)]
    pub conversations: Vec<ConversationSync>,
    /// 本设备游标。
    #[serde(default)]
    pub cursors: Vec<CursorSync>,
    /// 好友快照（P3）。
    #[serde(default)]
    pub friends: Vec<serde_json::Value>,
    /// 好友申请快照（P3）。
    #[serde(default)]
    pub friend_requests: Vec<serde_json::Value>,
    /// agent 快照（P3）。
    #[serde(default)]
    pub agents: Vec<serde_json::Value>,
    /// harness 快照（P3）。
    #[serde(default)]
    pub harnesses: Vec<serde_json::Value>,
}

/// `GET /sync?sinceRev=` 响应（草案 §6）。
#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SyncResponse {
    /// 成功信封固定 `true`。
    #[serde(default)]
    pub ok: bool,
    /// 账号共享的结构版本（int64 单调）。
    pub rev: i64,
    /// `true` = 版本未变（不带 `doc`）。
    #[serde(default)]
    pub unchanged: bool,
    /// `true` = `doc` 结构被服务端截断（客户端不得据此删除本地会话）。
    #[serde(default)]
    pub truncated: bool,
    /// 结构文档（`unchanged:true` 时缺省）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub doc: Option<SyncDoc>,
}

/// 聊天附件元信息（草案 §9.2：`AttachmentFile`）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AttachmentFile {
    /// 文件 id（32 位小写 hex）。
    pub id: String,
    /// 服务端清洗后的文件名。
    #[serde(default)]
    pub name: String,
    /// 字节数。
    #[serde(default)]
    pub size: i64,
    /// MIME（服务端按扩展名白名单回填）。
    #[serde(default)]
    pub mime: String,
    /// `pending` / `attached`（未知取值原样保留）。
    #[serde(default)]
    pub status: String,
    /// 创建时间（毫秒）。
    #[serde(default)]
    pub created_at: i64,
    /// pending 过期时间（毫秒；`null` = 已绑定/非 pending）。
    #[serde(default)]
    pub expires_at: Option<i64>,
}

/// 配额用量（草案 §9.2：`Usage`）。
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AttachmentUsage {
    /// 已用字节。
    #[serde(default)]
    pub used_bytes: i64,
    /// 配额字节。
    #[serde(default)]
    pub quota_bytes: i64,
    /// 文件数。
    #[serde(default)]
    pub file_count: i64,
}

/// `POST /attachments` 成功响应（草案 §9.2：内联 `file` + `usage`）。
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct UploadAttachmentResponse {
    /// 成功信封固定 `true`。
    #[serde(default)]
    pub ok: bool,
    /// 附件元信息（`pending`）。
    pub file: AttachmentFile,
    /// 账号配额用量。
    #[serde(default)]
    pub usage: AttachmentUsage,
}

/// `GET /attachments/usage` 成功响应（`{ok:true, usage}`）。
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AttachmentUsageResponse {
    #[serde(default)]
    pub ok: bool,
    #[serde(default)]
    pub usage: AttachmentUsage,
}

/// 附件清理分桶范围 token（契约 attachment-cleanup-contract-v0 §2/§3）。**严格**三选一。
pub const ATTACHMENT_CLEANUP_SCOPES: [&str; 3] = ["older_than_7d", "within_7d", "all"];

/// 清理预览分桶（wire camelCase；counts/bytes 为 server 权威）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AttachmentCleanupBucket {
    /// older_than_7d / within_7d / all。
    pub scope: String,
    /// 该 bucket 的可清理文件数。
    #[serde(default)]
    pub file_count: u64,
    /// 该 bucket 的可清理字节数。
    #[serde(default)]
    pub bytes: u64,
}

/// 契约中的 AttachmentUsageSnapshot 即现有 AttachmentUsage（同字段/同口径）。
pub type AttachmentUsageSnapshot = AttachmentUsage;

/// GET /attachments/cleanup-preview 响应（无缓存，每次弹窗取 server 权威）。
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AttachmentCleanupPreview {
    /// serverNowMs - 7d；只透传，core/UI 不做日期计算。
    pub cutoff_at: i64,
    /// 固定顺序：older_than_7d, within_7d, all。
    #[serde(default)]
    pub buckets: Vec<AttachmentCleanupBucket>,
    /// 最新 usage（回写 core attachment usage cache）。
    pub usage: AttachmentUsageSnapshot,
}

/// POST /attachments/cleanup 请求体。
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct AttachmentCleanupRequest {
    /// 严格 token：older_than_7d / within_7d / all。
    pub scope: String,
}

/// POST /attachments/cleanup 成功响应（重复调用幂等：removed=0 + 当前 usage）。
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AttachmentCleanupResult {
    /// 本次实际执行的范围 token。
    pub scope: String,
    /// 本次标删的文件数（重复清理为 0）。
    #[serde(default)]
    pub removed_files: u64,
    /// 本次释放字节（重复清理为 0）。
    #[serde(default)]
    pub removed_bytes: u64,
    /// 最新 usage（回写 core attachment usage cache）。
    pub usage: AttachmentUsageSnapshot,
}

/// `{ok:true}` 最小确认响应（`/typing`、`/auth/logout` 等无业务负载的端点）。
#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AckResponse {
    /// 成功信封固定 `true`。
    #[serde(default)]
    pub ok: bool,
}

/// `POST /conversations/{id}/typing` 请求体（草案 §4.7）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TypingRequest {
    /// `start` / `stop`。
    pub state: String,
}

// ---------------------------------------------------------------------------
// harness / agent（协议 `protocol/05-harness-agent-api.md`；P2-B1 联调最小子集）
// ---------------------------------------------------------------------------

/// agent 承载关系摘要（05 §3.5；`slot` R1 恒 `null`）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AgentAttachment {
    /// 承载 harness `h{n}`。
    #[serde(default)]
    pub harness_id: String,
    /// `attached` / `detached`。
    #[serde(default)]
    pub status: String,
    /// 建立承载的时间（毫秒）。
    #[serde(default)]
    pub attached_at: i64,
    /// 解除承载的时间（毫秒）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub detached_at: Option<i64>,
    /// 多实例槽位（R1 恒 `null`；保留字段）。
    #[serde(default)]
    pub slot: Option<String>,
}

/// `Agent` DTO（05 §3.5；非 owner 视图字段可能缺省，故一律 `default`）。
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Agent {
    /// `a{n}`。
    #[serde(default)]
    pub agent_id: String,
    /// owner 账号（13 字符 Crockford base32）。
    #[serde(default)]
    pub owner_account_id: String,
    /// 展示名（1–32）。
    #[serde(default)]
    pub name: String,
    /// 头像（可为空串）。
    #[serde(default)]
    pub avatar: String,
    /// `private` / `friends` / `group`。
    #[serde(default)]
    pub visibility: String,
    /// 创建时间（毫秒）。
    #[serde(default)]
    pub created_at: i64,
    /// 软删时间（未删为 `null`）。
    #[serde(default)]
    pub deleted_at: Option<i64>,
    /// 在线（= attached 且承载 harness 在线）。
    #[serde(default)]
    pub online: bool,
    /// 承载关系（无承载为 `null`）。
    #[serde(default)]
    pub attachment: Option<AgentAttachment>,
}

/// `POST /agents` 请求体（05 §3.1；`visibility` 缺省 `private`）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CreateAgentRequest {
    /// 1–32 码点。
    pub name: String,
    /// 头像（当前不传）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub avatar: Option<String>,
    /// `private` / `friends` / `group`。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub visibility: Option<String>,
}

/// `PATCH /agents/{id}` 请求体（05 §3.3；只带要改的字段，`None` = 不改）。
///
/// owner app 可改 `name`/`avatar`/`visibility`；服务端忽略其它字段。R1 客户端此前只用
/// `name`（改名）与 `visibility=private`；2026-12-19 起头像入口也使用本请求的 avatar。
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct UpdateAgentRequest {
    /// 1–32 码点（`None` = 不改）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    /// 头像（`None` = 不改；`Some("")` = 清空；trim/长度≤65535 字节由服务端校验）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub avatar: Option<String>,
    /// `private` / `friends` / `group`（`None` = 不改；R1 只允许 `private`）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub visibility: Option<String>,
}

/// `POST /agents`、`POST /agents/{id}/attach`、`POST /agents/{id}/detach` 响应（05 §3.1/§4.2）。
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AgentResponse {
    /// 成功信封固定 `true`。
    #[serde(default)]
    pub ok: bool,
    /// 幂等命中（attach/detach 重复调用；新状态不变）。
    #[serde(default)]
    pub duplicate: bool,
    /// 变更后的 agent。
    pub agent: Agent,
}

/// `GET /agents` 响应（05 §3.2；只含自己 owner 的 agent）。
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AgentListResponse {
    /// 成功信封固定 `true`。
    #[serde(default)]
    pub ok: bool,
    /// agent 列表。
    #[serde(default)]
    pub agents: Vec<Agent>,
}

/// harness 详情里的承载 agent 摘要（05 §2.2）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct HarnessAgentRef {
    /// `a{n}`。
    #[serde(default)]
    pub agent_id: String,
    /// `attached`（仅列当前承载）。
    #[serde(default)]
    pub status: String,
}

/// `Harness` DTO（05 §2.2）。
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Harness {
    /// `h{n}`。
    #[serde(default)]
    pub harness_id: String,
    /// owner 账号（13 字符 Crockford base32）。
    #[serde(default)]
    pub owner_account_id: String,
    /// `dsh` / `other`。
    #[serde(rename = "type", default)]
    pub harness_type: String,
    /// 展示名（1–64）。
    #[serde(default)]
    pub name: String,
    /// 版本串（自由格式，仅展示）。
    #[serde(default)]
    pub version: String,
    /// 能力声明（原样 JSON）。
    #[serde(default)]
    pub capabilities: serde_json::Value,
    /// 在线（活 SSE + 心跳新鲜度推导）。
    #[serde(default)]
    pub online: bool,
    /// 最近活跃时间（毫秒）。
    #[serde(default)]
    pub last_seen_at: Option<i64>,
    /// 创建时间（毫秒）。
    #[serde(default)]
    pub created_at: i64,
    /// 承载 agent（仅详情返回）。
    #[serde(default)]
    pub agents: Vec<HarnessAgentRef>,
}

/// `POST /harnesses` 请求体（05 §2.2）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RegisterHarnessRequest {
    /// `dsh` / `other`。
    #[serde(rename = "type")]
    pub harness_type: String,
    /// 1–64 码点。
    pub name: String,
    /// 1–64 码点自由串。
    pub version: String,
    /// 能力声明（对象；未知字段原样保存）。
    #[serde(default)]
    pub capabilities: serde_json::Value,
}

/// `POST /harnesses` 响应（05 §2.2）。
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RegisterHarnessResponse {
    /// 成功信封固定 `true`。
    #[serde(default)]
    pub ok: bool,
    /// 是否新建（同设备幂等命中为 `false`）。
    #[serde(default)]
    pub created: bool,
    /// 注册后的 harness。
    pub harness: Harness,
}

/// `POST /conversations/{id}/messages` 成功响应别名（§4.3 冻结类型）。
pub type SendMessageResult = SendMessageResponse;

/// `GET /conversations/{id}/messages` 成功响应别名（§4.5 冻结类型）。
pub type MessagePageResult = MessagePage;

/// 单条消息别名（减少调用方 import 噪音）。
pub type MessageDto = Message;

// ---------------------------------------------------------------------
// 群聊一期管理端点 DTO（group-chat-contract v1 §4；2026-12-20）
// ---------------------------------------------------------------------

/// Conversation.settings 的群聊三期字段（server domain.GroupSettings 同形）。
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct GroupSettings {
    /// owner_only | all_members（一期只存，无账号邀请 API）。
    #[serde(default)]
    pub user_invite_policy: String,
    /// 是否允许加自己的 agent（默认 true）。
    #[serde(default)]
    pub agent_invite_enabled: bool,
    /// 群级人数上限（一期固定 50；不是服务端硬上限）。
    #[serde(default)]
    pub max_members: i64,
}

/// PATCH /groups/{gid}/settings 的补丁（只能这两项；None=未提供，不发送该字段）。
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct GroupSettingsPatch {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub user_invite_policy: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub agent_invite_enabled: Option<bool>,
}

/// POST /groups 请求体（name 必须；agentIds 可选；settings 可选）。
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CreateGroupRequest {
    pub name: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub agent_ids: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub settings: Option<GroupSettingsPatch>,
}

/// PATCH /groups/{gid} 请求体。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RenameGroupRequest {
    pub name: String,
}

/// POST /groups/{gid}/members 请求体。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AddGroupMemberRequest {
    pub agent_id: String,
}

/// group 管理端点（建群/改名/设置/加成员/移除/解散）的 Conversation 响应。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct GroupConversationResponse {
    pub ok: bool,
    pub group: Conversation,
}

/// PATCH /groups/{gid}/settings 响应（settings 为完整三字段快照）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct GroupSettingsResponse {
    pub ok: bool,
    pub settings: GroupSettings,
}

/// POST /groups/{gid}/dissolve 成功响应（无 group）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DissolveGroupResponse {
    pub ok: bool,
}
