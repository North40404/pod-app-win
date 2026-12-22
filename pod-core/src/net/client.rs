//! 协议 v4 HTTP API 客户端（草案 §2/§4/§6/§10 的 App 侧可达端点子集）。
//!
//! # 用法
//!
//! ```no_run
//! use pod_core::config::HttpSettings;
//! use pod_core::error::CoreError;
//! use pod_core::net::{ApiClient, ReqwestTransport};
//! # async fn demo() -> Result<(), CoreError> {
//! // 生产：reqwest + rustls；测试：MemoryTransport（不联网）
//! let transport = std::sync::Arc::new(ReqwestTransport::new(&HttpSettings::default())?);
//! let client = ApiClient::new("https://pod.example.com", transport)?;
//! let info = client.get_info().await?;
//! assert_eq!(info.protocol, pod_core::protocol::PROTOCOL_VERSION);
//! # Ok(()) }
//! ```
//!
//! # 错误语义（与本模块 `ensure_success` 一一对应）
//!
//! | 场景 | `CoreError` |
//! |---|---|
//! | 鉴权端点（register/challenge/login/recover）返回 401 | `Protocol{status:401, code}`（保留 `invalid_credentials`/`challenge_expired`，登录/找回失败是业务错误） |
//! | 需要 token 的端点返回 401 | `AuthRequired{TokenRejected}`（runtime 清 token 并发事件） |
//! | 其它非 2xx | `Protocol{status, code, message, details, retryable}`（429/5xx 可重试） |
//! | 网络/超时/响应非法 | `Transport{kind, retryable}` |
//! | `/info.protocol != 4` | `VersionMismatch{expected:4, got}` |
//! | 调用需要 token 的端点但本地无 token | `AuthRequired{LoginRequired}`（不发请求） |
//!
//! # 不变量
//!
//! - 请求构造是纯函数式的：同一输入产生同一 URL/头/体（测试用 [`MemoryTransport`] 断言）；
//! - `Authorization` 只在真正发请求时从 [`AuthSession`] 展开，**不缓存**在客户端字段里；
//! - 不重试、不调度：重试/退避属于 `sync`/`runtime` 的职责（core/02 §6.4）。

use std::fmt;
use std::path::Path;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use serde::Serialize;
use serde::de::DeserializeOwned;

use crate::crypto::{DeviceKey, build_password_login_message, sign_login_with_role};
use crate::error::{AuthRequiredReason, CoreError, TransportKind};
use crate::protocol::PROTOCOL_VERSION;
use crate::protocol::types::{
    Conversation, ConversationListResponse, ConversationType, CreateConversationRequest,
    CreateConversationResponse, MessagePage, ReadRequest, ReadResponse, Role, SendMessageRequest,
    SendMessageResponse,
};
use crate::sync::CancelToken;

use super::auth::AuthSession;
use super::dto::{
    AccountProfile, AckResponse, AddGroupMemberRequest, Agent, AgentListResponse, AgentResponse,
    ChallengeRequest, ChallengeResponse, CreateAgentRequest, CreateGroupRequest, DeviceInfo,
    DeviceListResponse, DeviceRegistration, DeviceRenameRequest, DeviceRequestApproveRequest,
    DeviceRequestApproveResponse, DeviceRequestCreateRequest, DeviceRequestCreateResponse,
    DeviceRequestListResponse, DeviceRequestRejectRequest, DeviceRequestStatus,
    DissolveGroupResponse, GroupConversationResponse, GroupSettings, GroupSettingsPatch,
    GroupSettingsResponse, Harness, InfoResponse, IssuedToken, LoginRequest, LoginResponse,
    PasswordLoginRequest, RecoverChallengeRequest, RecoverChallengeResponse, RecoverRequest,
    RegisterHarnessRequest, RegisterHarnessResponse, RegisterRequest, RegisterResponse,
    RenameGroupRequest, SyncResponse, TypingRequest, UpdateAgentRequest, UpdateProfileRequest,
    UpdateProfileResponse, UploadAttachmentResponse,
};
use super::dto::{
    AttachmentCleanupPreview, AttachmentCleanupRequest, AttachmentCleanupResult, AttachmentUsage,
    AttachmentUsageResponse,
};
use super::transport::{HttpMethod, HttpRequest, HttpResponse, HttpTransport};
use super::{parse_server_error, percent_encode_utf8};

/// 认证端点错误映射模式（见模块文档表格）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ErrorMode {
    /// 登录/注册类端点：401 保留细分码为 `Protocol{status:401}`。
    Auth,
    /// 需要 token 的端点：401 → `AuthRequired`。
    Api,
}

/// 上传专用超时：连续无进展 60s（attachment-send-contract §4.7）。
pub const UPLOAD_IDLE_TIMEOUT: Duration = Duration::from_secs(60);
/// 上传专用超时：单次 attempt 总上限 30min；不沿用 HTTP 全局 request_timeout（30s）。
pub const UPLOAD_TOTAL_TIMEOUT: Duration = Duration::from_secs(30 * 60);

fn upload_timeout_error(message: &str) -> CoreError {
    CoreError::Transport {
        kind: TransportKind::Timeout,
        message: message.to_owned(),
        retryable: true,
    }
}

/// 登录/注册成功后的会话快照（**不含 token 明文**；token 已写入 [`AuthSession`]）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SessionInfo {
    /// 账号 id（13 字符 Crockford base32，S4 §2.1）。
    pub account_id: String,
    /// 设备 id（`d{n}`）。
    pub device_id: String,
    /// token 角色。
    pub role: Role,
    /// 账号资料。
    pub account: AccountProfile,
    /// 服务端时间（毫秒；客户端据此算 offset）。
    pub server_time: i64,
}

/// `POST /auth/register` 结果：会话快照 + 一次性 token 载体 + 恢复口令。
///
/// `token` 由调用方立即转入 [`TokenRecord`]（`runtime::Core` 负责），本结构不应长期持有。
pub struct RegisterOutcome {
    /// 会话快照。
    pub session: SessionInfo,
    /// 一次性 token（`Debug` 脱敏）。
    pub token: IssuedToken,
}

impl fmt::Debug for RegisterOutcome {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("RegisterOutcome")
            .field("session", &self.session)
            .field("token", &"<redacted>")
            .finish()
    }
}

/// `POST /auth/login`（挑战→签名→token）结果。
pub struct LoginSession {
    /// 会话快照。
    pub session: SessionInfo,
    /// 一次性 token（`Debug` 脱敏）。
    pub token: IssuedToken,
}

/// `ApiClient::recover` 的参数束（避免长参数列表）。
pub struct RecoverParams<'a> {
    /// 13 字符 accountId。
    pub account_id: &'a str,
    /// challenge nonce / at。
    pub nonce: &'a str,
    pub at: i64,
    /// 旧恢复私钥签名（base64url 86）。
    pub signature: &'a str,
    /// 新密码。
    pub new_password: &'a str,
    /// 新恢复公钥（必须与 challenge 一致）。
    pub new_recovery_pubkey: &'a str,
    /// 新设备注册信息。
    pub device: &'a DeviceRegistration,
}

impl fmt::Debug for LoginSession {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("LoginSession")
            .field("session", &self.session)
            .field("token", &"<redacted>")
            .finish()
    }
}

/// `GET /conversations/{id}/messages` 的分页锚点（草案 §4.5：三选一）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MessageAnchor {
    /// 最新一页（向旧）。
    Latest,
    /// `seq < beforeSeq` 的最近一页（上滑加载更早）。
    Before(i64),
    /// `seq > afterSeq` 的最早一页（重连/缺口补拉）。
    After(i64),
}

impl MessageAnchor {
    /// 转 query 参数（`beforeSeq`/`afterSeq` 互斥，草案 §4.5）。
    fn query(self) -> Vec<(&'static str, String)> {
        match self {
            Self::Latest => Vec::new(),
            Self::Before(seq) => vec![("beforeSeq", seq.to_string())],
            Self::After(seq) => vec![("afterSeq", seq.to_string())],
        }
    }
}

/// 协议 v4 客户端（`Clone` 廉价：共享传输与认证会话）。
#[derive(Clone)]
pub struct ApiClient {
    base_url: String,
    role: Role,
    transport: Arc<dyn HttpTransport>,
    session: AuthSession,
}

impl ApiClient {
    /// 构造客户端（只校验/规范化 base URL，不联网）。
    ///
    /// `base_url` 形如 `https://pod.example.com`（末尾 `/` 可有可无）；不允许带 path 前缀
    /// 之外的 query/fragment。
    pub fn new(
        base_url: impl Into<String>,
        transport: Arc<dyn HttpTransport>,
    ) -> Result<Self, CoreError> {
        let base_url = normalize_base_url(&base_url.into())?;
        let session = AuthSession::new();
        Ok(Self {
            base_url,
            role: Role::App,
            transport,
            session,
        })
    }

    /// 指定登录角色（默认 `app`；harness 由桥接进程使用）。
    #[must_use]
    pub fn with_role(mut self, role: Role) -> Self {
        self.role = role;
        self
    }

    /// 注入共享认证会话（`runtime` 用同一个会话做 token 生命周期管理）。
    #[must_use]
    pub fn with_session(mut self, session: AuthSession) -> Self {
        self.session = session;
        self
    }

    /// 规范化后的服务端 base URL（无末尾 `/`）。
    #[must_use]
    pub fn base_url(&self) -> &str {
        &self.base_url
    }

    /// 认证会话（token 状态/身份快照）。
    #[must_use]
    pub fn session(&self) -> &AuthSession {
        &self.session
    }

    /// 登录角色。
    #[must_use]
    pub fn role(&self) -> &Role {
        &self.role
    }

    // -----------------------------------------------------------------
    // 公开端点
    // -----------------------------------------------------------------

    /// `GET /info`（公开；`protocol=4` 是唯一版本闸门，草案 §1.1/§10.1）。
    pub async fn get_info(&self) -> Result<InfoResponse, CoreError> {
        let request = HttpRequest::new(HttpMethod::Get, self.url("/info", &[]))
            .with_header("Accept", "application/json");
        let info: InfoResponse = self.call(request, ErrorMode::Api).await?;
        if info.protocol != PROTOCOL_VERSION {
            return Err(CoreError::VersionMismatch {
                expected: PROTOCOL_VERSION,
                got: info.protocol,
            });
        }
        Ok(info)
    }

    /// `POST /auth/register`（成功 200；一次性 token/恢复口令只在响应里出现一次，S4 §3.1）。
    ///
    /// 本方法**不**写入 [`AuthSession`]：调用方拿到 [`RegisterOutcome`] 后自行构造
    /// [`TokenRecord`] 并调用 [`AuthSession::set`]（保证 `keyId` 绑定由持有密钥的一方完成）。
    pub async fn register(&self, request: &RegisterRequest) -> Result<RegisterOutcome, CoreError> {
        let http_request = self.json_request(HttpMethod::Post, "/auth/register", request)?;
        let response: RegisterResponse = self.call(http_request, ErrorMode::Auth).await?;
        register_outcome(response)
    }

    /// `POST /auth/recover/challenge`（v0.4 §3.3）。
    pub async fn recover_challenge(
        &self,
        account_id: &str,
        recovery_pubkey: &str,
        new_device_pubkey: &str,
        new_recovery_pubkey: &str,
        new_password_hash: &str,
    ) -> Result<RecoverChallengeResponse, CoreError> {
        let body = RecoverChallengeRequest {
            account_id: account_id.to_owned(),
            recovery_pubkey: recovery_pubkey.to_owned(),
            new_device_pubkey: new_device_pubkey.to_owned(),
            new_recovery_pubkey: new_recovery_pubkey.to_owned(),
            new_password_hash: new_password_hash.to_owned(),
        };
        let request = self.json_request(HttpMethod::Post, "/auth/recover/challenge", &body)?;
        self.call(request, ErrorMode::Auth).await
    }

    /// `POST /auth/recover`（v0.4 §3.3；响应与注册同构：新设备/新 token，无恢复种子）。
    pub async fn recover(&self, params: &RecoverParams<'_>) -> Result<RegisterOutcome, CoreError> {
        let body = RecoverRequest {
            account_id: params.account_id.to_owned(),
            nonce: params.nonce.to_owned(),
            at: params.at,
            signature: params.signature.to_owned(),
            new_password: params.new_password.to_owned(),
            new_recovery_pubkey: params.new_recovery_pubkey.to_owned(),
            device: params.device.clone(),
        };
        let http_request = self.json_request(HttpMethod::Post, "/auth/recover", &body)?;
        let response: RegisterResponse = self.call(http_request, ErrorMode::Auth).await?;
        register_outcome(response)
    }

    /// `POST /auth/challenge`（对格式合法的组合恒 200，不暴露账号/设备存在性）。
    pub async fn request_challenge(
        &self,
        account_id: &str,
        device_id: &str,
    ) -> Result<ChallengeResponse, CoreError> {
        let body = ChallengeRequest {
            account_id: account_id.to_owned(),
            device_id: device_id.to_owned(),
        };
        let request = self.json_request(HttpMethod::Post, "/auth/challenge", &body)?;
        self.call(request, ErrorMode::Auth).await
    }

    /// 完整挑战登录：`/auth/challenge` → 设备密钥签 canonical → `/auth/login`。
    ///
    /// canonical 与签名由 [`crate::crypto::sign_login`] 生成（草案 §2.3 冻结）；
    /// 本方法不改会话状态，返回一次性 token 由调用方写入 [`AuthSession`]。
    pub async fn login(
        &self,
        key: &DeviceKey,
        account_id: &str,
        device_id: &str,
    ) -> Result<LoginSession, CoreError> {
        let challenge = self.request_challenge(account_id, device_id).await?;
        let signed = sign_login_with_role(
            key,
            account_id,
            device_id,
            self.role.as_str(),
            &challenge.nonce,
            challenge.at,
        )?;
        let body = LoginRequest {
            account_id: account_id.to_owned(),
            device_id: device_id.to_owned(),
            nonce: challenge.nonce,
            at: challenge.at,
            signature: signed.signature_base64url(),
            role: Some(self.role.clone()),
        };
        let request = self.json_request(HttpMethod::Post, "/auth/login", &body)?;
        let response: LoginResponse = self.call(request, ErrorMode::Auth).await?;
        ensure_known_role(&response.role)?;
        // 部分服务端实现只在 `account.accountId` 内嵌账号 id（协议允许），这里统一回填。
        let response_account_id = if response.account_id.is_empty() {
            response.account.account_id.clone()
        } else {
            response.account_id.clone()
        };
        if response_account_id != account_id || response.device_id != device_id {
            return Err(protocol_violation(
                "登录响应的 accountId/deviceId 与请求不一致（草案 §2.2）",
            ));
        }
        Ok(LoginSession {
            session: SessionInfo {
                account_id: response_account_id,
                device_id: response.device_id,
                role: response.role,
                account: response.account,
                server_time: response.server_time,
            },
            token: response.token,
        })
    }

    /// 密码 + 设备签名登录（v0.4 §5；已信任 app 设备）。
    pub async fn login_password(
        &self,
        key: &DeviceKey,
        account_id: &str,
        device_id: &str,
        password: &str,
    ) -> Result<LoginSession, CoreError> {
        let challenge = self.request_challenge(account_id, device_id).await?;
        let canonical =
            build_password_login_message(account_id, device_id, &challenge.nonce, challenge.at);
        let signature = key.sign(canonical.as_bytes()).to_base64url();
        let body = PasswordLoginRequest {
            account_id: account_id.to_owned(),
            device_id: device_id.to_owned(),
            nonce: challenge.nonce,
            at: challenge.at,
            signature,
            password: password.to_owned(),
        };
        let request = self.json_request(HttpMethod::Post, "/auth/login/password", &body)?;
        let response: LoginResponse = self.call(request, ErrorMode::Auth).await?;
        ensure_known_role(&response.role)?;
        let response_account_id = if response.account_id.is_empty() {
            response.account.account_id.clone()
        } else {
            response.account_id.clone()
        };
        if response_account_id != account_id
            || response.device_id != device_id
            || response.role != Role::App
        {
            return Err(protocol_violation("密码登录响应与请求不一致"));
        }
        Ok(LoginSession {
            session: SessionInfo {
                account_id: response_account_id,
                device_id: response.device_id,
                role: response.role,
                account: response.account,
                server_time: response.server_time,
            },
            token: response.token,
        })
    }

    /// `PATCH /auth/me`（本人账号资料：只发送 `Some` 字段，`None` = 不改）。
    ///
    /// 成功返回更新后的 `AccountProfile`（服务端权威：昵称已归一、头像原样/空串清空）。
    /// 至少一个字段由调用方/服务端校验；这里原样透传错误（400 `invalid_request` /
    /// `invalid_nickname` / `invalid_avatar` 等），401 按 API 端点映射为 `AuthRequired`。
    pub async fn update_profile(
        &self,
        request: &UpdateProfileRequest,
    ) -> Result<AccountProfile, CoreError> {
        let http_request =
            self.authorized(self.json_request(HttpMethod::Patch, "/auth/me", request)?)?;
        let response: UpdateProfileResponse = self.call(http_request, ErrorMode::Api).await?;
        Ok(response.account)
    }

    /// `POST /auth/device-requests`（新设备创建 pending）。
    pub async fn create_device_request(
        &self,
        request: &DeviceRequestCreateRequest,
    ) -> Result<DeviceRequestCreateResponse, CoreError> {
        let http_request = self.json_request(HttpMethod::Post, "/auth/device-requests", request)?;
        self.call(http_request, ErrorMode::Auth).await
    }

    /// `GET /auth/device-requests/{requestId}`（requestToken 轮询）。
    pub async fn poll_device_request(
        &self,
        request_id: &str,
        request_token: &str,
    ) -> Result<DeviceRequestStatus, CoreError> {
        let url = self.url(&format!("/auth/device-requests/{request_id}"), &[]);
        let request = HttpRequest::new(HttpMethod::Get, url)
            .with_header("Accept", "application/json")
            .with_header("X-Device-Request-Token", request_token);
        self.call(request, ErrorMode::Auth).await
    }

    /// `GET /auth/device-requests`（app token，pending 列表）。
    ///
    /// M2（D7/§3.3.1）：需要 token 的端点统一 `ErrorMode::Api`——401 → `AuthRequired`
    /// （由 `runtime::Core` 清 token、停同步并发 `Event::AuthRequired`），不再落成
    /// `Protocol{401, invalid_token}`；无 token 时 `authorized()` 先返回
    /// `AuthRequired{LoginRequired}`（不发请求）。
    pub async fn list_device_requests(&self) -> Result<DeviceRequestListResponse, CoreError> {
        let request = self.authorized(
            HttpRequest::new(HttpMethod::Get, self.url("/auth/device-requests", &[]))
                .with_header("Accept", "application/json"),
        )?;
        self.call(request, ErrorMode::Api).await
    }

    /// `POST /auth/device-requests/{requestId}/approve`（app token）。
    pub async fn approve_device_request(
        &self,
        request_id: &str,
        body: &DeviceRequestApproveRequest,
    ) -> Result<DeviceRequestApproveResponse, CoreError> {
        let request = self.authorized(self.json_request(
            HttpMethod::Post,
            &format!("/auth/device-requests/{request_id}/approve"),
            body,
        )?)?;
        self.call(request, ErrorMode::Api).await
    }

    /// `POST /auth/device-requests/{requestId}/reject`（app token）。
    pub async fn reject_device_request(
        &self,
        request_id: &str,
        body: &DeviceRequestRejectRequest,
    ) -> Result<(), CoreError> {
        let request = self.authorized(self.json_request(
            HttpMethod::Post,
            &format!("/auth/device-requests/{request_id}/reject"),
            body,
        )?)?;
        let response = self.transport.execute(request).await?;
        ensure_success(response, ErrorMode::Api)?;
        Ok(())
    }

    /// `GET /auth/devices`（app token）。
    pub async fn list_devices(&self) -> Result<DeviceListResponse, CoreError> {
        let request = self.authorized(
            HttpRequest::new(HttpMethod::Get, self.url("/auth/devices", &[]))
                .with_header("Accept", "application/json"),
        )?;
        self.call(request, ErrorMode::Api).await
    }

    /// `PATCH /auth/devices/{deviceId}`。
    pub async fn rename_device(
        &self,
        device_id: &str,
        name: &str,
    ) -> Result<DeviceInfo, CoreError> {
        let body = DeviceRenameRequest {
            name: name.to_owned(),
        };
        let request = self.authorized(self.json_request(
            HttpMethod::Patch,
            &format!("/auth/devices/{device_id}"),
            &body,
        )?)?;
        let response = self.transport.execute(request).await?;
        ensure_success(response, ErrorMode::Api)?;
        // 服务端返回 {ok,device}；为保持最小 DTO，重新拉列表取该设备。
        let devices = self.list_devices().await?.devices;
        devices
            .into_iter()
            .find(|device| device.device_id == device_id)
            .ok_or_else(|| protocol_violation("重命名后设备列表缺少该设备"))
    }

    /// `DELETE /auth/devices/{deviceId}`（吊销单设备）。
    pub async fn revoke_device(&self, device_id: &str) -> Result<(), CoreError> {
        let request = self.authorized(
            HttpRequest::new(
                HttpMethod::Delete,
                self.url(&format!("/auth/devices/{device_id}"), &[]),
            )
            .with_header("Accept", "application/json"),
        )?;
        let response = self.transport.execute(request).await?;
        ensure_success(response, ErrorMode::Api)?;
        Ok(())
    }

    /// `POST /auth/devices/{deviceId}/purge`（app token；硬删已吊销设备，M4 §3.1）。
    ///
    /// - 请求体为空对象 `{}`（该端点无业务字段）；
    /// - 仅本账号、已吊销且非当前设备的设备可删；未吊销/当前设备 →
    ///   `409 device_not_revoked`，不存在/跨账号 → `404 device_not_found`（错误原样映射）；
    /// - 成功响应 `{ok:true, deviceId}`（可含 `deletedAt`）或空体均接受：2xx 即成功，
    ///   不解析响应体（对服务端增补字段/空响应前向兼容）。
    pub async fn purge_device(&self, device_id: &str) -> Result<(), CoreError> {
        let path = format!(
            "/auth/devices/{}/purge",
            path_segment(device_id, "deviceId")?
        );
        let http_request =
            self.authorized(self.json_request(HttpMethod::Post, &path, &serde_json::json!({}))?)?;
        let response = self.transport.execute(http_request).await?;
        ensure_success(response, ErrorMode::Api)?;
        Ok(())
    }

    /// `POST /auth/logout`（本地已无 token 时视为已登出；401 也视为成功）。
    ///
    /// 服务端会推送 `closed{logout}`；调用方负责清空 [`AuthSession`]。
    pub async fn logout(&self) -> Result<(), CoreError> {
        if !self.session.has_token() {
            return Ok(());
        }
        let request = self.authorized(
            HttpRequest::new(HttpMethod::Post, self.url("/auth/logout", &[]))
                .with_header("Accept", "application/json"),
        )?;
        let response = self.transport.execute(request).await?;
        match ensure_success(response, ErrorMode::Api) {
            Ok(response) => {
                // 响应体 `{ok:true}` 无业务字段；解析失败（空体/204）不算错误。
                let _: Option<AckResponse> = decode_json(&response).ok();
                Ok(())
            }
            Err(CoreError::AuthRequired { .. }) => Ok(()),
            Err(error) => Err(error),
        }
    }

    // -----------------------------------------------------------------
    // 结构同步
    // -----------------------------------------------------------------

    /// `GET /sync?sinceRev=`（`since_rev=None`/0 = 全量拉取，草案 §6）。
    pub async fn sync(&self, since_rev: Option<i64>) -> Result<SyncResponse, CoreError> {
        let mut query: Vec<(&'static str, String)> = Vec::new();
        if let Some(rev) = since_rev.filter(|rev| *rev > 0) {
            query.push(("sinceRev", rev.to_string()));
        }
        let request = self.authorized(
            HttpRequest::new(HttpMethod::Get, self.url("/sync", &query))
                .with_header("Accept", "application/json"),
        )?;
        self.call(request, ErrorMode::Api).await
    }

    // -----------------------------------------------------------------
    // 会话与消息
    // -----------------------------------------------------------------

    /// `GET /conversations?limit&cursor`（摘要 + 本设备 unread，草案 §4.7）。
    pub async fn list_conversations(
        &self,
        limit: u32,
        cursor: Option<&str>,
    ) -> Result<ConversationListResponse, CoreError> {
        let mut query: Vec<(&'static str, String)> = vec![("limit", limit.to_string())];
        if let Some(cursor) = cursor {
            query.push(("cursor", cursor.to_owned()));
        }
        let request = self.authorized(
            HttpRequest::new(HttpMethod::Get, self.url("/conversations", &query))
                .with_header("Accept", "application/json"),
        )?;
        self.call(request, ErrorMode::Api).await
    }

    /// `POST /conversations` 创建 `dm_agent`（成功与幂等命中均 200，`created` 区分）。
    pub async fn create_conversation_dm_agent(
        &self,
        agent_id: &str,
    ) -> Result<CreateConversationResponse, CoreError> {
        let body = CreateConversationRequest {
            conversation_type: ConversationType::DmAgent,
            peer_account_id: None,
            agent_id: Some(agent_id.to_owned()),
        };
        let request =
            self.authorized(self.json_request(HttpMethod::Post, "/conversations", &body)?)?;
        self.call(request, ErrorMode::Api).await
    }

    // -----------------------------------------------------------------
    // 群聊一期管理端点（group-chat-contract v1 §4；只 app token；权限/校验在 server）
    // -----------------------------------------------------------------

    /// POST /groups：建群（请求者 account 自动成为唯一 owner）。
    pub async fn create_group(
        &self,
        request: &CreateGroupRequest,
    ) -> Result<Conversation, CoreError> {
        let request =
            self.authorized(self.json_request(HttpMethod::Post, "/groups", request)?)?;
        let response: GroupConversationResponse = self.call(request, ErrorMode::Api).await?;
        Ok(response.group)
    }

    /// PATCH /groups/{gid}：改群名（owner 判定在 server）。
    pub async fn rename_group(
        &self,
        group_id: &str,
        request: &RenameGroupRequest,
    ) -> Result<Conversation, CoreError> {
        let path = format!("/groups/{}", path_segment(group_id, "groupId")?);
        let request = self.authorized(self.json_request(HttpMethod::Patch, &path, request)?)?;
        let response: GroupConversationResponse = self.call(request, ErrorMode::Api).await?;
        Ok(response.group)
    }

    /// PATCH /groups/{gid}/settings：改两项占位开关；返回服务端三字段 settings 快照。
    pub async fn update_group_settings(
        &self,
        group_id: &str,
        patch: &GroupSettingsPatch,
    ) -> Result<GroupSettings, CoreError> {
        let path = format!("/groups/{}/settings", path_segment(group_id, "groupId")?);
        let request = self.authorized(self.json_request(HttpMethod::Patch, &path, patch)?)?;
        let response: GroupSettingsResponse = self.call(request, ErrorMode::Api).await?;
        Ok(response.settings)
    }

    /// POST /groups/{gid}/members：加自己的 agent（重复/开关/上限等由 server 判定）。
    pub async fn add_group_agent(
        &self,
        group_id: &str,
        request: &AddGroupMemberRequest,
    ) -> Result<Conversation, CoreError> {
        let path = format!("/groups/{}/members", path_segment(group_id, "groupId")?);
        let request = self.authorized(self.json_request(HttpMethod::Post, &path, request)?)?;
        let response: GroupConversationResponse = self.call(request, ErrorMode::Api).await?;
        Ok(response.group)
    }

    /// DELETE /groups/{gid}/members/{memberKind}/{memberId}：移除成员（一期仅 agent）。
    pub async fn remove_group_member(
        &self,
        group_id: &str,
        member_kind: &str,
        member_id: &str,
    ) -> Result<Conversation, CoreError> {
        let path = format!(
            "/groups/{}/members/{}/{}",
            path_segment(group_id, "groupId")?,
            path_segment(member_kind, "memberKind")?,
            path_segment(member_id, "memberId")?
        );
        let request = self.authorized(
            HttpRequest::new(HttpMethod::Delete, self.url(&path, &[]))
                .with_header("Accept", "application/json"),
        )?;
        let response: GroupConversationResponse = self.call(request, ErrorMode::Api).await?;
        Ok(response.group)
    }

    /// POST /groups/{gid}/dissolve：解散（owner；无 body；之后 server 不再返回该群）。
    pub async fn dissolve_group(&self, group_id: &str) -> Result<(), CoreError> {
        let path = format!("/groups/{}/dissolve", path_segment(group_id, "groupId")?);
        let request = self.authorized(
            HttpRequest::new(HttpMethod::Post, self.url(&path, &[]))
                .with_header("Accept", "application/json"),
        )?;
        let response: DissolveGroupResponse = self.call(request, ErrorMode::Api).await?;
        let _ = response.ok;
        Ok(())
    }

    /// `GET /conversations/{id}/messages?limit&beforeSeq|afterSeq`（始终按 `seq` 升序）。
    pub async fn list_messages(
        &self,
        conversation_id: &str,
        anchor: MessageAnchor,
        limit: u32,
    ) -> Result<MessagePage, CoreError> {
        let path = format!(
            "/conversations/{}/messages",
            path_segment(conversation_id, "conversationId")?
        );
        let mut query: Vec<(&'static str, String)> = vec![("limit", limit.to_string())];
        query.extend(anchor.query());
        let request = self.authorized(
            HttpRequest::new(HttpMethod::Get, self.url(&path, &query))
                .with_header("Accept", "application/json"),
        )?;
        self.call(request, ErrorMode::Api).await
    }

    /// `POST /conversations/{id}/messages`（幂等由 `clientMsgId` 保证，草案 §4.3）。
    pub async fn send_message(
        &self,
        conversation_id: &str,
        request: &SendMessageRequest,
    ) -> Result<SendMessageResponse, CoreError> {
        let path = format!(
            "/conversations/{}/messages",
            path_segment(conversation_id, "conversationId")?
        );
        let http_request =
            self.authorized(self.json_request(HttpMethod::Post, &path, request)?)?;
        self.call(http_request, ErrorMode::Api).await
    }

    /// `POST /conversations/{id}/read`（仅 app token；`seq` 只进不退，草案 §4.6）。
    pub async fn mark_read(
        &self,
        conversation_id: &str,
        seq: i64,
    ) -> Result<ReadResponse, CoreError> {
        if seq < 0 {
            return Err(protocol_bad_argument("read.seq 不能为负（草案 §4.6）"));
        }
        let path = format!(
            "/conversations/{}/read",
            path_segment(conversation_id, "conversationId")?
        );
        let body = ReadRequest { seq };
        let request = self.authorized(self.json_request(HttpMethod::Post, &path, &body)?)?;
        self.call(request, ErrorMode::Api).await
    }

    /// `POST /conversations/{id}/typing`（内存 TTL，不持久化、不 bump rev，草案 §4.7）。
    pub async fn typing(&self, conversation_id: &str, start: bool) -> Result<(), CoreError> {
        let path = format!(
            "/conversations/{}/typing",
            path_segment(conversation_id, "conversationId")?
        );
        let body = TypingRequest {
            state: if start { "start" } else { "stop" }.to_owned(),
        };
        let request = self.authorized(self.json_request(HttpMethod::Post, &path, &body)?)?;
        let _: AckResponse = self.call(request, ErrorMode::Api).await?;
        Ok(())
    }

    // -----------------------------------------------------------------
    // harness / agent（协议 05 分册；P2-B1 桌面联调最小子集）
    // -----------------------------------------------------------------

    /// `POST /agents`（app token；创建归属自己账号的 agent，attachment 初始 `null`）。
    ///
    /// 幂等由服务端按业务唯一性保证（同名可重复创建，各自 `a{n}`）；本方法不缓存结果。
    pub async fn create_agent(&self, request: &CreateAgentRequest) -> Result<Agent, CoreError> {
        let http_request =
            self.authorized(self.json_request(HttpMethod::Post, "/agents", request)?)?;
        let response: AgentResponse = self.call(http_request, ErrorMode::Api).await?;
        Ok(response.agent)
    }

    /// `GET /agents`（app token；只返回自己是 owner 的 agent，含 attachment/online）。
    pub async fn list_agents(&self) -> Result<Vec<Agent>, CoreError> {
        let request = self.authorized(
            HttpRequest::new(HttpMethod::Get, self.url("/agents", &[]))
                .with_header("Accept", "application/json"),
        )?;
        let response: AgentListResponse = self.call(request, ErrorMode::Api).await?;
        Ok(response.agents)
    }

    /// `PATCH /agents/{id}`（app token + owner；改名/头像/可见性，协议 05 §3.3）。
    ///
    /// 只发送 `Some` 字段（`None` = 不改）；错误码与创建一致（`invalid_*`），非 owner →
    /// 403 `forbidden_owner`，不存在/已软删 → 404 `agent_not_found`（05 §3.3/§10）。
    pub async fn update_agent(
        &self,
        agent_id: &str,
        request: &UpdateAgentRequest,
    ) -> Result<Agent, CoreError> {
        let path = format!("/agents/{}", path_segment(agent_id, "agentId")?);
        let http_request =
            self.authorized(self.json_request(HttpMethod::Patch, &path, request)?)?;
        let response: AgentResponse = self.call(http_request, ErrorMode::Api).await?;
        Ok(response.agent)
    }

    /// `DELETE /agents/{id}`（app token + owner；软删 agent，M4 §3.2 修订口径）。
    ///
    /// 只做服务端软删（不 detach、不通知 harness、不删历史消息）；
    /// 成功响应 `{ok, agentId, deletedAt}`（或空体）不解析：2xx 即成功。
    /// 业务错误原样映射（`403 forbidden_owner` / `404 agent_not_found` 等）。
    pub async fn delete_agent(&self, agent_id: &str) -> Result<(), CoreError> {
        let path = format!("/agents/{}", path_segment(agent_id, "agentId")?);
        let request = self.authorized(
            HttpRequest::new(HttpMethod::Delete, self.url(&path, &[]))
                .with_header("Accept", "application/json"),
        )?;
        let response = self.transport.execute(request).await?;
        ensure_success(response, ErrorMode::Api)?;
        Ok(())
    }

    /// `POST /harnesses`（harness token；按 `deviceId` 幂等注册桥接实例）。
    ///
    /// 同设备重复调用返回已有 harness（`created=false`），不修改字段（05 §2.2）。
    pub async fn register_harness(
        &self,
        request: &RegisterHarnessRequest,
    ) -> Result<Harness, CoreError> {
        let http_request =
            self.authorized(self.json_request(HttpMethod::Post, "/harnesses", request)?)?;
        let response: RegisterHarnessResponse = self.call(http_request, ErrorMode::Api).await?;
        Ok(response.harness)
    }

    /// `POST /agents/{id}/attach`（harness token；独占承载，重复 attach 幂等）。
    ///
    /// 返回 attach 后的 agent（`attachment.status=attached`）；已被其它 harness 承载时
    /// 服务端返回 409 `agent_already_attached`（`Protocol` 错误，`details` 带当前 harnessId）。
    pub async fn attach_agent(&self, agent_id: &str) -> Result<Agent, CoreError> {
        let path = format!("/agents/{}/attach", path_segment(agent_id, "agentId")?);
        let http_request =
            self.authorized(self.json_request(HttpMethod::Post, &path, &serde_json::json!({}))?)?;
        let response: AgentResponse = self.call(http_request, ErrorMode::Api).await?;
        Ok(response.agent)
    }

    // -----------------------------------------------------------------
    // 附件（最小可用：裸字节 + 头鉴权，草案 §9.1/§9.2）
    // -----------------------------------------------------------------

    /// `POST /attachments`（裸字节 body + `X-File-Name`；返回 `pending` 附件元信息）。
    pub async fn upload_attachment(
        &self,
        file_name: &str,
        mime: &str,
        bytes: Vec<u8>,
    ) -> Result<UploadAttachmentResponse, CoreError> {
        if file_name.is_empty() {
            return Err(protocol_bad_argument("X-File-Name 不能为空（草案 §9.1）"));
        }
        let request = HttpRequest::new(HttpMethod::Post, self.url("/attachments", &[]))
            .with_header("X-File-Name", percent_encode_utf8(file_name))
            .with_header("Content-Type", mime)
            .with_header("Accept", "application/json")
            .with_body(bytes);
        let request = self.authorized(request)?;
        self.call(request, ErrorMode::Api).await
    }

    /// 流式上传文件（POST /attachments；不把整文件读入 Vec）。
    ///
    /// - X-File-Name 使用与旧 upload_attachment 相同的 UTF-8 percent 编码一次；
    /// - Content-Length 精确 = 实际文件大小；body 由 transport 按 64KiB 流式发送；
    /// - 无进展 60s / 总 30min（UPLOAD_IDLE_TIMEOUT/UPLOAD_TOTAL_TIMEOUT），不用全局 30s；
    /// - progress 仅 10Hz/5%/末次回调（0..=total），但每次实际字节都会刷新无进展计时；
    /// - cancel token 触发或 drop 本 future 都中止请求；上传成功必须等 200 解析完成；
    /// - upload_id 可选（X-Upload-Id，1–64 [A-Za-z0-9_-]），同一次 logical upload 的重试复用。
    pub async fn upload_attachment_file(
        &self,
        file_name: &str,
        file_path: &Path,
        upload_id: Option<&str>,
        progress: &(dyn Fn(u64, u64) + Send + Sync),
        cancel: &CancelToken,
    ) -> Result<UploadAttachmentResponse, CoreError> {
        if file_name.is_empty() {
            return Err(protocol_bad_argument("X-File-Name 不能为空（草案 §9.1）"));
        }
        if let Some(upload_id) = upload_id {
            let valid = !upload_id.is_empty()
                && upload_id.len() <= 64
                && upload_id
                    .bytes()
                    .all(|byte| byte.is_ascii_alphanumeric() || byte == b'_' || byte == b'-');
            if !valid {
                return Err(protocol_bad_argument(
                    "X-Upload-Id 须为 1–64 个 [A-Za-z0-9_-]",
                ));
            }
        }
        let metadata =
            tokio::fs::metadata(file_path)
                .await
                .map_err(|error| CoreError::Transport {
                    kind: TransportKind::Http,
                    message: format!("读取上传文件失败：{error}"),
                    retryable: false,
                })?;
        if !metadata.is_file() {
            return Err(CoreError::Transport {
                kind: TransportKind::Http,
                message: "上传路径不是普通文件".to_owned(),
                retryable: false,
            });
        }
        let total = metadata.len();
        let mut request = HttpRequest::new(HttpMethod::Post, self.url("/attachments", &[]))
            .with_header("X-File-Name", percent_encode_utf8(file_name))
            .with_header("Content-Type", "application/octet-stream")
            .with_header("Accept", "application/json")
            .with_header("Content-Length", total.to_string())
            .with_file_body(file_path.to_path_buf(), total);
        if let Some(upload_id) = upload_id {
            request = request.with_header("X-Upload-Id", upload_id);
        }
        let request = self.authorized(request)?;

        let started = Instant::now();
        let last_activity = Arc::new(Mutex::new(Instant::now()));
        let last_activity_cb = Arc::clone(&last_activity);
        let last_report = Arc::new(Mutex::new((Instant::now(), 0_u64)));
        let last_report_cb = Arc::clone(&last_report);
        // 首帧 0：UI 立即看到 0/total；末次 100% 仅表示请求体写完，不代表 Ready。
        progress(0, total);
        let on_progress = move |sent: u64, total_bytes: u64| {
            *last_activity_cb
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner()) = Instant::now();
            let mut last = last_report_cb
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            let percentage_step = total_bytes / 20;
            let due = sent >= total_bytes
                || sent.saturating_sub(last.1) >= percentage_step
                || last.0.elapsed() >= Duration::from_millis(100);
            if due {
                *last = (Instant::now(), sent);
                drop(last);
                progress(sent, total_bytes);
            }
        };

        let upload_future = self
            .transport
            .execute_upload_with_progress(request, &on_progress);
        tokio::pin!(upload_future);
        loop {
            if cancel.is_cancelled() {
                return Err(CoreError::Cancelled);
            }
            let now = Instant::now();
            let total_elapsed = now.saturating_duration_since(started);
            if total_elapsed >= UPLOAD_TOTAL_TIMEOUT {
                return Err(upload_timeout_error(
                    "上传超过总时限 30min（attachment-send contract §4.7）",
                ));
            }
            let idle_elapsed = now.saturating_duration_since(
                *last_activity
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner()),
            );
            if idle_elapsed >= UPLOAD_IDLE_TIMEOUT {
                return Err(upload_timeout_error(
                    "上传连续 60s 无进展（attachment-send contract §4.7）",
                ));
            }
            let wait = UPLOAD_IDLE_TIMEOUT
                .saturating_sub(idle_elapsed)
                .min(UPLOAD_TOTAL_TIMEOUT.saturating_sub(total_elapsed));
            tokio::select! {
                biased;
                _ = cancel.cancelled() => return Err(CoreError::Cancelled),
                response = &mut upload_future => {
                    let response = response?;
                    let response = ensure_success(response, ErrorMode::Api)?;
                    // 末次进度：可能小文件在任何 tick 之前就完成；100% 仍只是 uploaded body。
                    {
                        let mut last = last_report
                            .lock()
                            .unwrap_or_else(|poisoned| poisoned.into_inner());
                        if last.1 < total {
                            *last = (Instant::now(), total);
                            drop(last);
                            progress(total, total);
                        }
                    }
                    return decode_json::<UploadAttachmentResponse>(&response);
                }
                _ = tokio::time::sleep(wait) => {
                    // 回到循环顶部重新检查 idle/total（progress 回调可刷新 last_activity）。
                }
            }
        }
    }

    /// GET /attachments/usage：账号聊天附件配额用量（响应 usage 三字段）。
    pub async fn get_attachment_usage(&self) -> Result<AttachmentUsage, CoreError> {
        let request = self.authorized(
            HttpRequest::new(HttpMethod::Get, self.url("/attachments/usage", &[]))
                .with_header("Accept", "application/json"),
        )?;
        let response: AttachmentUsageResponse = self.call(request, ErrorMode::Api).await?;
        Ok(response.usage)
    }

    /// DELETE /attachments/{id}：取消 pending 上传（attached → 409 attachment_in_use）。
    /// GET /attachments/cleanup-preview：只读预览清理分桶 + 最新 usage（app token）。
    pub async fn attachment_cleanup_preview(&self) -> Result<AttachmentCleanupPreview, CoreError> {
        let request = self.authorized(
            HttpRequest::new(
                HttpMethod::Get,
                self.url("/attachments/cleanup-preview", &[]),
            )
            .with_header("Accept", "application/json"),
        )?;
        self.call(request, ErrorMode::Api).await
    }

    /// POST /attachments/cleanup：按 scope 清理 attached 附件并返回 removed + 最新 usage。
    /// scope 由 Core 严格校验；此处只发送原样 token（不 trim/不改大小写）。
    pub async fn cleanup_attachments(
        &self,
        scope: &str,
    ) -> Result<AttachmentCleanupResult, CoreError> {
        let body = AttachmentCleanupRequest {
            scope: scope.to_owned(),
        };
        let request =
            self.authorized(self.json_request(HttpMethod::Post, "/attachments/cleanup", &body)?)?;
        self.call(request, ErrorMode::Api).await
    }

    pub async fn delete_attachment(&self, file_id: &str) -> Result<(), CoreError> {
        let path = format!("/attachments/{}", path_segment(file_id, "attachmentId")?);
        let request = self.authorized(
            HttpRequest::new(HttpMethod::Delete, self.url(&path, &[]))
                .with_header("Accept", "application/json"),
        )?;
        let _: AckResponse = self.call(request, ErrorMode::Api).await?;
        Ok(())
    }

    /// `GET /attachments/{id}`（**只认 Authorization 头**；无 Range，草案 §9.1）。
    pub async fn download_attachment(&self, file_id: &str) -> Result<Vec<u8>, CoreError> {
        self.download_attachment_with_progress(file_id, &|_, _| {})
            .await
    }

    /// 同 [`Self::download_attachment`]，但通过流式传输回报下载进度。
    ///
    /// `progress(received, total)` 在开始时收到 `(0, total)`，之后按收到的字节块前进；
    /// 服务端未提供 `Content-Length` 时 `total=None`。调用方 drop future 可中止请求。
    pub async fn download_attachment_with_progress(
        &self,
        file_id: &str,
        progress: &(dyn Fn(u64, Option<u64>) + Send + Sync),
    ) -> Result<Vec<u8>, CoreError> {
        let path = format!("/attachments/{}", path_segment(file_id, "attachmentId")?);
        let request = self.authorized(
            HttpRequest::new(HttpMethod::Get, self.url(&path, &[])).with_header("Accept", "*/*"),
        )?;
        let response = self
            .transport
            .execute_with_download_progress(request, progress)
            .await?;
        let response = ensure_success(response, ErrorMode::Api)?;
        if let Some(expected) = response
            .header("content-length")
            .and_then(|value| value.parse::<usize>().ok())
            && expected != response.body.len()
        {
            return Err(CoreError::Transport {
                kind: TransportKind::Http,
                message: "下载响应长度与 Content-Length 不一致（core/02 §11）".to_owned(),
                retryable: true,
            });
        }
        Ok(response.body)
    }

    // -----------------------------------------------------------------
    // 内部实现
    // -----------------------------------------------------------------

    /// 拼接 URL（path 必须以 `/` 开头）。
    fn url(&self, path: &str, query: &[(&str, String)]) -> String {
        if query.is_empty() {
            return format!("{}{path}", self.base_url);
        }
        let mut out = format!("{}{path}?", self.base_url);
        for (index, (key, value)) in query.iter().enumerate() {
            if index > 0 {
                out.push('&');
            }
            out.push_str(key);
            out.push('=');
            out.push_str(&percent_encode_utf8(value));
        }
        out
    }

    /// 构造 JSON 请求（`Content-Type: application/json` + camelCase 体）。
    fn json_request<T: Serialize>(
        &self,
        method: HttpMethod,
        path: &str,
        body: &T,
    ) -> Result<HttpRequest, CoreError> {
        let encoded = serde_json::to_vec(body).map_err(|error| CoreError::Internal {
            incident_id: format!("net-serialize:{error}"),
        })?;
        Ok(HttpRequest::new(method, self.url(path, &[]))
            .with_header("Content-Type", "application/json")
            .with_header("Accept", "application/json")
            .with_body(encoded))
    }

    /// 注入 `Authorization: Bearer <token>`（无 token → `AuthRequired{LoginRequired}`，
    /// 且**不发请求**）。
    fn authorized(&self, request: HttpRequest) -> Result<HttpRequest, CoreError> {
        let token = self.session.token().ok_or(CoreError::AuthRequired {
            reason: AuthRequiredReason::LoginRequired,
        })?;
        Ok(request.with_header("Authorization", format!("Bearer {token}")))
    }

    /// 发送请求 → 状态校验 → JSON 解码。
    async fn call<T: DeserializeOwned>(
        &self,
        request: HttpRequest,
        mode: ErrorMode,
    ) -> Result<T, CoreError> {
        let response = self.transport.execute(request).await?;
        let response = ensure_success(response, mode)?;
        decode_json(&response)
    }
}

impl fmt::Debug for ApiClient {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ApiClient")
            .field("base_url", &self.base_url)
            .field("role", &self.role)
            .field("has_token", &self.session.has_token())
            .finish()
    }
}

/// 规范化并校验 base URL：只允许 `http(s)://`，去掉末尾 `/`，拒绝空白/query/fragment。
///
/// 成功时返回 `scheme://host[:port][/prefix]`；失败 [`CoreError::Config`]。
pub fn normalize_base_url(raw: &str) -> Result<String, CoreError> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err(CoreError::Config("server.baseUrl 不能为空".to_owned()));
    }
    if trimmed.chars().any(char::is_whitespace) {
        return Err(CoreError::Config(
            "server.baseUrl 不能包含空白字符".to_owned(),
        ));
    }
    if !(trimmed.starts_with("http://") || trimmed.starts_with("https://")) {
        return Err(CoreError::Config(format!(
            "server.baseUrl 只支持 http/https：{trimmed}"
        )));
    }
    let rest = trimmed
        .strip_prefix("http://")
        .or_else(|| trimmed.strip_prefix("https://"))
        .unwrap_or_default();
    if rest.is_empty() || rest.starts_with('/') {
        return Err(CoreError::Config(format!(
            "server.baseUrl 缺少主机名：{trimmed}"
        )));
    }
    if rest.contains('?') || rest.contains('#') {
        return Err(CoreError::Config(
            "server.baseUrl 不能包含 query/fragment".to_owned(),
        ));
    }
    Ok(trimmed.trim_end_matches('/').to_owned())
}

/// 路径参数校验（只放行协议 id 字符集，防路径注入）。
fn path_segment<'a>(value: &'a str, label: &str) -> Result<&'a str, CoreError> {
    if value.is_empty() || value.len() > 64 {
        return Err(protocol_bad_argument(format!("{label} 长度非法")));
    }
    if !value
        .bytes()
        .all(|byte| byte.is_ascii_alphanumeric() || byte == b'_' || byte == b'-')
    {
        return Err(protocol_bad_argument(format!("{label} 含非法字符")));
    }
    Ok(value)
}

/// 状态码 → `Result`（见模块文档错误表）。
fn ensure_success(response: HttpResponse, mode: ErrorMode) -> Result<HttpResponse, CoreError> {
    if response.is_success() {
        return Ok(response);
    }
    let status = response.status;
    let server = parse_server_error(status, &response.body);
    if status == 401 && mode == ErrorMode::Api {
        return Err(CoreError::AuthRequired {
            reason: AuthRequiredReason::TokenRejected,
        });
    }
    Err(CoreError::Protocol {
        status,
        code: server.code,
        message: server.message,
        retryable: matches!(status, 429 | 500 | 502 | 503 | 504),
        details: server.details.map(Box::new),
    })
}

/// 响应体 JSON 解码（未知字段容忍；错误文本不含响应内容）。
fn decode_json<T: DeserializeOwned>(response: &HttpResponse) -> Result<T, CoreError> {
    serde_json::from_slice(&response.body).map_err(|error| CoreError::Transport {
        kind: TransportKind::Decode,
        message: format!("响应 JSON 解析失败：{error}"),
        retryable: false,
    })
}

/// 注册/找回同构响应 → [`RegisterOutcome`]（唯一转换点，避免两条链路各写一份）。
fn register_outcome(response: RegisterResponse) -> Result<RegisterOutcome, CoreError> {
    ensure_known_role(&response.role)?;
    Ok(RegisterOutcome {
        session: SessionInfo {
            account_id: response.account_id,
            device_id: response.device_id,
            role: response.role,
            account: response.account,
            server_time: response.server_time,
        },
        token: response.token,
    })
}

/// 校验服务端返回的角色是已知取值（`app`/`harness`）。
fn ensure_known_role(role: &Role) -> Result<(), CoreError> {
    if role.is_known() {
        Ok(())
    } else {
        Err(protocol_violation("登录响应 role 为未知取值（草案 §2.4）"))
    }
}

/// 服务端响应违反协议（200 但字段自相矛盾）；不是重试类错误。
fn protocol_violation(message: &str) -> CoreError {
    CoreError::Protocol {
        status: 200,
        code: "internal".to_owned(),
        message: message.to_owned(),
        retryable: false,
        details: None,
    }
}

/// 客户端入参非法（发送前快速失败，服务端仍会校验；400 语义）。
fn protocol_bad_argument(message: impl Into<String>) -> CoreError {
    CoreError::Protocol {
        status: 400,
        code: crate::protocol::errors::codes::INVALID_REQUEST.to_owned(),
        message: message.into(),
        retryable: false,
        details: None,
    }
}
