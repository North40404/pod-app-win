//! 网络层：HTTP API 客户端、可注入传输与登录/认证会话（P2 Batch 0；草案 §2/§4/§6/§10）。
//!
//! # 定位（core/01 §3/§6.6、core/02 §6.1）
//!
//! `net` 只做「协议端点 → DTO → [`crate::error::CoreError`]」：
//!
//! - **不持有领域状态**：token 只在 [`auth::AuthSession`] 的内存 [`Sensitive`] 中出现，
//!   由宿主/runtime 决定何时落平台安全存储；
//! - **不决定重试策略**：请求失败按 §1.5 映射为 `Protocol`/`Transport`/`AuthRequired`，
//!   退避由调用方（`runtime`/`sync`）决定；
//! - **不带 UI/平台类型**：`reqwest` 只出现在 [`transport`] 的生产实现里，业务代码只依赖
//!   [`transport::HttpTransport`] trait，测试可注入内存 mock（不联网）；
//! - **不启动 runtime**：全部方法为 `async fn`，由宿主在自己的 `tokio` 句柄上驱动
//!   （core/01 §5：内核不创建全局 runtime）。
//!
//! # 端点覆盖（草案 §10 冻结路径，无版本前缀）
//!
//! | 方法 | 路径 | 鉴权 | 本模块入口 |
//! |---|---|---|---|
//! | GET | `/info` | 公开 | [`client::ApiClient::get_info`] |
//! | POST | `/auth/register` | 门禁 | [`client::ApiClient::register`] |
//! | POST | `/auth/recover` | 恢复口令+限流 | [`client::ApiClient::recover`] |
//! | POST | `/auth/challenge` | 公开 | [`client::ApiClient::request_challenge`] |
//! | POST | `/auth/login` | 限流 | [`client::ApiClient::login`]（挑战→签名→token） |
//! | POST | `/auth/logout` | app/harness | [`client::ApiClient::logout`] |
//! | GET | `/sync?sinceRev=` | app/harness | [`client::ApiClient::sync`] |
//! | GET | `/conversations` | app | [`client::ApiClient::list_conversations`] |
//! | POST | `/conversations` | app | [`client::ApiClient::create_conversation_dm_agent`] |
//! | GET | `/conversations/{id}/messages` | 成员 | [`client::ApiClient::list_messages`] |
//! | POST | `/conversations/{id}/messages` | app/harness | [`client::ApiClient::send_message`] |
//! | POST | `/conversations/{id}/read` | app | [`client::ApiClient::mark_read`] |
//! | POST | `/conversations/{id}/typing` | 成员 | [`client::ApiClient::typing`] |
//! | POST | `/attachments` | app/harness | [`client::ApiClient::upload_attachment`] |
//! | GET | `/attachments/{id}` | app/harness | [`client::ApiClient::download_attachment`] |
//!
//! # 错误映射（草案 §1.2/§1.3/§1.5）
//!
//! - 非 2xx → 解析失败信封 `{ok:false,code,message,details?}` → [`CoreError::Protocol`]
//!   （保留 `status`/`code`/`message`/`details`，`retryable` 按 429/5xx 判定）；
//! - **鉴权端点** 的 401 保留细分码（`invalid_credentials`/`challenge_expired`）为
//!   `Protocol{status:401}`——登录失败是业务错误，不是「token 被拒绝」；
//! - **需要 token 的端点** 401 → [`CoreError::AuthRequired`]（由 `runtime` 清 token 并投递
//!   `Event::AuthRequired`，core/03 §5.3）；
//! - 传输/解码失败 → [`CoreError::Transport`]（`Connect`/`Timeout`/`Http`/`Decode`）；
//! - `/info.protocol != 4` → [`CoreError::VersionMismatch`]（草案 §1.1 唯一版本闸门）。
//!
//! # 子模块
//!
//! - [`transport`]：[`transport::HttpTransport`] trait、请求/响应模型、`reqwest` 生产实现与
//!   内存 mock；
//! - [`dto`]：端点请求/响应 DTO（camelCase、未知字段容忍；token 字段脱敏）；
//! - [`auth`]：`AuthSession`（`Sensitive<TokenRecord>` 内存持有）与 `sync::TokenProvider` 适配；
//! - [`client`]：`ApiClient`（端点方法 + 错误映射 + query 编码）。

pub mod auth;
pub mod client;
pub mod dto;
pub mod transport;

pub use auth::{AuthIdentity, AuthSession};
pub use client::{ApiClient, MessageAnchor, RecoverParams, SessionInfo, normalize_base_url};
pub use dto::{
    ATTACHMENT_CLEANUP_SCOPES, AccountProfile, AddGroupMemberRequest, Agent, AgentAttachment,
    AgentListResponse, AgentResponse, AttachmentCleanupBucket, AttachmentCleanupPreview,
    AttachmentCleanupRequest, AttachmentCleanupResult, AttachmentFile, AttachmentUsage,
    AttachmentUsageResponse, AttachmentUsageSnapshot, ChallengeResponse, CreateAgentRequest,
    CreateGroupRequest, DeviceInfo, DeviceListResponse, DeviceRegistration, DeviceRenameRequest,
    DeviceRequestApproveRequest, DeviceRequestApproveResponse, DeviceRequestCreateRequest,
    DeviceRequestCreateResponse, DeviceRequestListResponse, DeviceRequestRejectRequest,
    DeviceRequestStatus, DissolveGroupResponse, GroupConversationResponse, GroupSettings,
    GroupSettingsPatch, GroupSettingsResponse, Harness, HarnessAgentRef, InfoLimits, InfoResponse,
    IssuedToken, LoginResponse, RecoverRequest, RecoveryProof, RegisterHarnessRequest,
    RegisterHarnessResponse, RegisterRequest, RegisterResponse, RenameGroupRequest, SyncDoc,
    SyncResponse, UpdateAgentRequest, UpdateProfileRequest, UpdateProfileResponse,
    UploadAttachmentResponse,
};
pub use transport::{
    BoxFuture, HttpMethod, HttpRequest, HttpResponse, HttpTransport, MemoryTransport,
    ReqwestTransport, UploadFileBody,
};

/// 网络层 User-Agent（不含账号/token 等敏感信息；与 `sync` 一致）。
pub const NET_USER_AGENT: &str = concat!("pod-core/", env!("CARGO_PKG_VERSION"));

/// `/info.limits` 缺省值：聊天附件单文件上限（100 MiB，草案 §9.4）。
pub const DEFAULT_FILE_MAX_BYTES: i64 = 100 * 1024 * 1024;
/// `/info.limits` 缺省值：账号聊天附件配额（1 GiB）。
pub const DEFAULT_ATTACHMENT_QUOTA_BYTES: i64 = 1024 * 1024 * 1024;
/// `/info.limits` 缺省值：pending 附件 TTL（60 min）。
pub const DEFAULT_ATTACHMENT_PENDING_TTL_MS: i64 = 60 * 60 * 1000;
/// `/info.limits` 缺省值：网盘单文件上限（100 MiB）。
pub const DEFAULT_DRIVE_FILE_MAX_BYTES: i64 = 100 * 1024 * 1024;
/// `/info.limits` 缺省值：账号网盘配额（1 GiB）。
pub const DEFAULT_DRIVE_QUOTA_BYTES: i64 = 1024 * 1024 * 1024;
/// `/info.limits` 缺省值：单条消息附件数上限（草案 §4.2/§9.4）。
pub const DEFAULT_MAX_ATTACHMENTS_PER_MESSAGE: u32 = 10;

/// 解析失败信封（未知字段容忍）。
///
/// 失败体不是合法 JSON 时退化为「状态码 + 空码」，不吞掉原始 HTTP 状态。
#[must_use]
pub fn parse_server_error(status: u16, body: &[u8]) -> crate::protocol::errors::ServerError {
    crate::protocol::errors::ServerError::from_bytes(status, body).unwrap_or_else(|_| {
        crate::protocol::errors::ServerError::new(status, "internal", String::new())
    })
}

/// UTF-8 percent-encoding（`X-File-Name` 头用；草案 §9.1）。
///
/// 只保留 RFC 3986 unreserved 字符（`A-Za-z0-9-._~`），其余按字节 `%XX` 大写；
/// 输出恒为 ASCII，可直接放进 HTTP 头。
#[must_use]
pub fn percent_encode_utf8(value: &str) -> String {
    let mut out = String::with_capacity(value.len());
    for byte in value.as_bytes() {
        let byte = *byte;
        let unreserved = byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'.' | b'_' | b'~');
        if unreserved {
            out.push(char::from(byte));
        } else {
            out.push('%');
            out.push(char::from(HEX_UPPER[usize::from(byte >> 4)]));
            out.push(char::from(HEX_UPPER[usize::from(byte & 0x0f)]));
        }
    }
    out
}

/// 大写十六进制表（percent-encoding 用）。
const HEX_UPPER: [u8; 16] = *b"0123456789ABCDEF";

#[cfg(test)]
mod tests;
