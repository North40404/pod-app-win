//! `runtime` 网络/登录接线：`CoreNetwork`、登录结果与会话身份持久化约定（P2 Batch 0）。
//!
//! # 职责
//!
//! - 把 [`crate::net::ApiClient`] 与 [`AuthSession`] 组装成 `Core` 的一层网络依赖；
//! - 保存**网络身份**到本地库 `meta`（`net.serverOrigin` / `net.accountId` /
//!   `net.deviceId` / `net.keyId`），使重启后仍能用设备密钥挑战登录
//!   （core/03 §5.3：主动退出保留设备密钥，下次免密登录）；
//! - 定义 [`LoginOutcome`]：R1 无本地设备密钥时**明确返回「需注册/配对」**
//!   而不是猜测账号（core/01 §11）。
//!
//! # 与 `Core` 的分工
//!
//! 本模块只放辅助类型/纯映射；真正的命令入口（`configure_server` / `register` /
//! `login` / `logout` / `send_message` / `refresh_conversations` / `start_sync_authenticated`）
//! 定义在 [`crate::runtime::Core`] 上，因为它们需要 `LocalDb` 与事件队列（单写者）。
//!
//! # 事件
//!
//! 网络命令最终只通过两类事件对外：会话身份变化 [`Event::SessionStateChanged`] 与
//! 通用/认证错误 [`Event::AuthRequired`]/[`Event::Error`]；消息/结构同步事件仍走既有
//! `MessageAppended`/`MessageUpdated`/`ConversationsChanged`（core/01 §6.5）。

use std::sync::Arc;

use crate::crypto::{KeyId, RecoverySeed};
use crate::db;
use crate::error::CoreError;
use crate::net::{AccountProfile, ApiClient, AuthSession, HttpTransport, SessionInfo};
use crate::protocol::types::{AttachmentRef, Conversation, SendMessageRequest};

/// 本地 `meta` 键：服务端 origin（`scheme://host[:port]`，草案 §2.1）。
pub const META_SERVER_ORIGIN: &str = "net.serverOrigin";
/// 本地 `meta` 键：账号 id（13 字符 Crockford base32，S4 §2.1）。
pub const META_ACCOUNT_ID: &str = "net.accountId";
/// 本地 `meta` 键：设备 id（`d{n}`）。
pub const META_DEVICE_ID: &str = "net.deviceId";
/// 本地 `meta` 键：设备密钥 `keyId`（`KeyStore` 查找键，core/03 §5.2）。
pub const META_KEY_ID: &str = "net.keyId";
/// 本地 `meta` 键：本人 `AccountProfile` JSON（登录/资料更新/同步文档回填；不含凭证）。
pub const META_ACCOUNT_PROFILE: &str = "account_profile_json";

/// `Core` 持有的网络依赖（`Clone` 廉价：共享传输与认证会话）。
#[derive(Clone)]
pub(crate) struct CoreNetwork {
    /// 协议 v4 客户端。
    pub(crate) client: ApiClient,
}

impl CoreNetwork {
    /// 以 base URL + 传输 + 认证会话构造客户端。
    pub(crate) fn new(
        base_url: impl Into<String>,
        transport: Arc<dyn HttpTransport>,
        session: AuthSession,
    ) -> Result<Self, CoreError> {
        let client = ApiClient::new(base_url, transport)?.with_session(session);
        Ok(Self { client })
    }
}

impl std::fmt::Debug for CoreNetwork {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("CoreNetwork")
            .field("client", &self.client)
            .finish()
    }
}

/// 登录结果（R1：无本地设备密钥时返回 [`Self::DeviceNotRegistered`]，核心不猜测账号）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LoginOutcome {
    /// 挑战登录成功，token 已写入内存会话。
    Authenticated(SessionInfo),
    /// 本机没有已注册设备密钥（新安装/密钥丢失/旧格式绑定）：先 `register` 或走设备配对。
    DeviceNotRegistered,
}

/// 注册/找回成功结果（S4 §3.1/§3.3：两条链路响应同构）。
///
/// 恢复种子只在本次调用返回；内核不落盘/不写日志/不进事件，宿主用完即弃。
pub struct AuthOutcome {
    /// 会话快照。
    pub session: SessionInfo,
    /// 客户端恢复种子（`Debug` 脱敏；只在一次性弹窗中展示）。
    pub recovery_seed: Option<RecoverySeed>,
}

impl std::fmt::Debug for AuthOutcome {
    /// 恢复种子脱敏：`Debug` 只输出是否存在；会话快照本身不含 token。
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("AuthOutcome")
            .field("session", &self.session)
            .field(
                "recovery_seed",
                &self.recovery_seed.as_ref().map(|_| "<redacted>"),
            )
            .finish()
    }
}

/// 会话身份（从本地 `meta` 还原，供挑战登录使用）。
///
/// 宿主可经 [`crate::runtime::Core::stored_identity`] 读取：重启后据此把平台
/// `KeyStore`（如 Windows DPAPI）绑定到账号，再做设备密钥挑战登录（core/03 §5.3）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StoredIdentity {
    /// 账号 id（13 字符 Crockford base32）。
    pub account_id: String,
    /// 设备 id（`d{n}`）。
    pub device_id: String,
    /// 设备密钥 `keyId`（`KeyStore` 查找键）。
    pub key_id: String,
}

/// 从本地 `meta` 读取网络身份；三项缺一即视为「未注册」。
pub(crate) fn load_stored_identity(db: &db::LocalDb) -> Result<Option<StoredIdentity>, CoreError> {
    let account_id = db.meta_get(META_ACCOUNT_ID)?;
    let device_id = db.meta_get(META_DEVICE_ID)?;
    let key_id = db.meta_get(META_KEY_ID)?;
    match (account_id, device_id, key_id) {
        (Some(account_id), Some(device_id), Some(key_id)) => Ok(Some(StoredIdentity {
            account_id,
            device_id,
            key_id,
        })),
        _ => Ok(None),
    }
}

/// 本地 meta 绑定是否可用于挑战登录（S4 §4.7：旧顺序 ID/损坏字段视为「本机无可用身份」）。
///
/// 只做格式判定，不改任何状态：旧格式绑定由宿主清库处理（部署 runbook）；
/// `keyId` 非法同样视为不可用（`KeyStore` 无法定位）。
#[must_use]
pub(crate) fn is_usable_stored_identity(identity: &StoredIdentity) -> bool {
    crate::crypto::is_valid_account_id(&identity.account_id)
        && crate::crypto::is_valid_device_id(&identity.device_id)
        && KeyId::parse(identity.key_id.clone()).is_ok()
}

/// 读取本地缓存的本人 `AccountProfile`；缺失 → `None`；损坏 → 告警并 `None`（不让启动失败）。
pub(crate) fn load_account_profile(db: &db::LocalDb) -> Result<Option<AccountProfile>, CoreError> {
    let Some(raw) = db.meta_get(META_ACCOUNT_PROFILE)? else {
        return Ok(None);
    };
    match serde_json::from_str::<AccountProfile>(&raw) {
        Ok(profile) => Ok(Some(profile)),
        Err(error) => {
            tracing::warn!(%error, "本地 account_profile_json 损坏，忽略");
            Ok(None)
        }
    }
}

/// `GET /conversations` 会话摘要 → 本地结构 upsert（**不**覆盖本地已读/未读/草稿；
/// core/02 §10.2 应用规则）。
pub(crate) fn upsert_from_conversation(dto: &Conversation) -> db::ConversationUpsert {
    db::ConversationUpsert {
        conversation_id: dto.conversation_id.clone(),
        conversation_type: dto.conversation_type.clone(),
        title: dto.title.clone(),
        avatar: Some(dto.avatar.clone()).filter(|avatar| !avatar.is_empty()),
        last_seq: dto.last_seq,
        members: dto.members.clone(),
        settings: dto
            .settings
            .clone()
            .unwrap_or_else(|| serde_json::Value::Object(serde_json::Map::new())),
        updated_at: dto.updated_at,
    }
}

/// `GET /sync` 文档会话 → 本地结构 upsert（同上，`settings` 原样保留）。
pub(crate) fn upsert_from_sync(dto: &crate::net::dto::ConversationSync) -> db::ConversationUpsert {
    db::ConversationUpsert {
        conversation_id: dto.conversation_id.clone(),
        conversation_type: dto.conversation_type.clone(),
        title: dto.title.clone(),
        avatar: Some(dto.avatar.clone()).filter(|avatar| !avatar.is_empty()),
        last_seq: dto.last_seq,
        members: dto.members.clone(),
        settings: dto
            .settings
            .clone()
            .unwrap_or_else(|| serde_json::Value::Object(serde_json::Map::new())),
        updated_at: dto.updated_at,
    }
}

/// 本地消息行 → 发送请求（重试/新发复用行内正文/附件/引用快照；replyTo 只来自 row pair）。
pub(crate) fn send_request_from_row(row: &db::MessageRow) -> SendMessageRequest {
    let reply_to = match (&row.reply_to_id, row.reply_to_seq) {
        (Some(message_id), Some(seq)) => Some(crate::protocol::types::ReplyRef {
            message_id: message_id.clone(),
            seq,
        }),
        _ => None,
    };
    let attachments = row
        .attachments
        .iter()
        .map(|attachment| AttachmentRef {
            kind: attachment.kind.clone(),
            id: attachment.id.clone(),
            duration_ms: attachment.duration_ms,
        })
        .collect();
    SendMessageRequest {
        client_msg_id: row.client_msg_id.clone().unwrap_or_default(),
        text: row.text.clone(),
        attachments,
        mentions: row.mentions.clone(),
        reply_to,
        as_agent_id: None,
    }
}

/// 归一设备平台展示字段（与服务端 `NormalizePlatform` 一致）：trim + lowercase；
/// 空 → `None`；已知值原样；未知值 → `Some("other")`。
pub(crate) fn normalize_device_platform(raw: Option<&str>) -> Option<String> {
    let normalized = raw?.trim().to_ascii_lowercase();
    if normalized.is_empty() {
        return None;
    }
    match normalized.as_str() {
        "windows" | "android" | "linux" | "macos" | "other" => Some(normalized),
        _ => Some("other".to_owned()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stored_identity_requires_v2_formats() {
        let identity = StoredIdentity {
            account_id: "acc0000000001".to_owned(),
            device_id: "d1".to_owned(),
            key_id: "AAAAAAAAAAAAAAAAAAAAAA".to_owned(),
        };
        assert!(is_usable_stored_identity(&identity));

        // 旧 u{n} 顺序 ID / 大写 / 长度不符 → 不可用于挑战登录（S4 §4.7）。
        for account in ["u1", "ACC0000000001", "acc000000000", "acc00000000012"] {
            let stale = StoredIdentity {
                account_id: account.to_owned(),
                ..identity.clone()
            };
            assert!(!is_usable_stored_identity(&stale), "account={account}");
        }
        for device in ["d", "x1", "d1234567890123"] {
            let stale = StoredIdentity {
                device_id: device.to_owned(),
                ..identity.clone()
            };
            assert!(!is_usable_stored_identity(&stale), "device={device}");
        }
        let stale = StoredIdentity {
            key_id: "short".to_owned(),
            ..identity
        };
        assert!(!is_usable_stored_identity(&stale), "keyId 非法视为不可用");
    }

    #[test]
    fn device_platform_normalization_matches_server_rule() {
        assert_eq!(normalize_device_platform(None), None);
        assert_eq!(normalize_device_platform(Some("   ")), None);
        assert_eq!(
            normalize_device_platform(Some(" Android ")),
            Some("android".to_owned())
        );
        assert_eq!(
            normalize_device_platform(Some("WINDOWS")),
            Some("windows".to_owned())
        );
        assert_eq!(
            normalize_device_platform(Some("plan9")),
            Some("other".to_owned())
        );
    }

    #[test]
    fn conversation_mapping_keeps_protocol_snapshot() {
        let dto: Conversation = serde_json::from_value(serde_json::json!({
            "conversationId": "c3",
            "type": "dm_agent",
            "title": "备用助手",
            "avatar": "",
            "lastSeq": 4,
            "updatedAt": 1_766_580_000_000_i64,
            "members": [{"kind": "account", "id": "acc0000000001", "role": "member", "displayName": "阿岚"}],
            "unread": 1,
            "readSeq": 0
        }))
        .expect("会话 DTO");
        let upsert = upsert_from_conversation(&dto);
        assert_eq!(upsert.conversation_id, "c3");
        assert_eq!(upsert.last_seq, 4);
        assert!(upsert.avatar.is_none(), "空头像归一为 None");
        assert_eq!(upsert.members.len(), 1);
        // 本地状态字段不来自服务端摘要。
        assert!(upsert.settings.is_object());
    }

    // -----------------------------------------------------------------
    // Core 端到端（mock transport；不联网）
    // -----------------------------------------------------------------

    use std::path::PathBuf;
    use std::sync::Arc;

    use zeroize::Zeroizing;

    use crate::config::{CoreConfig, ServerProfile};
    use crate::crypto::{
        InMemoryKeyStore, InMemorySecretStore, KeyId, KeyStore, KeyStoreError, RECOVERY_SEED_CHARS,
        RecoverySeed, SecretNamespace, SecretStore, build_approve_device_message,
        build_password_login_message, build_recover_message, build_recovery_proof_message,
        canonical_roles, load_token, parse_public_key_base64url, password_sha256_hex,
        verify_recovery_signature,
    };
    use crate::db::ConversationUpsert;
    use crate::error::{AuthRequiredReason, CoreError};
    use crate::net::MemoryTransport;
    use crate::protocol::errors::codes;
    use crate::protocol::frames::ClosedReason;
    use crate::protocol::types::{ConversationType, MemberKind, MemberRef};
    use crate::runtime::{Command, Core, CoreIdentity, Event, SessionState};

    const TOKEN_1: &str = "AAECAwQFBgcICQoLDA0ODxAREhMUFRYXGBkaGxwdHh8";
    const TOKEN_2: &str = "AQIDBAUGBwgJCgsMDQ4PEBESExQVFhcYGRobHB0eHyA";
    const NONCE: &str = "AQIDBAUGBwgJCgsMDQ4PEBESExQVFhcYGRobHB0eHyA";
    const SERVER_TIME: i64 = 1_766_580_000_000;
    const ORIGIN: &str = "https://pod.example.com";
    const ACCOUNT: &str = "acc0000000001";
    /// 旧恢复种子（黄金向量；找回签名用旧恢复私钥）。
    const OLD_SEED: &str = "000g4-0r40m-30e20-9185g-r38e1w";
    /// 密码登录 canonical 测试用密码。
    const PASSWORD: &str = "correct-horse-9";

    fn config() -> CoreConfig {
        CoreConfig::new(
            ServerProfile::new(ORIGIN),
            PathBuf::from("unused-in-memory"),
        )
    }

    fn start_core() -> Core {
        Core::start_in_memory(config(), CoreIdentity::new(ACCOUNT, "d1")).expect("启动内核")
    }

    /// 注册后的 Core + 三个可断言的依赖（密钥库/token 库/传输）。
    async fn start_registered_with_stores() -> (
        Core,
        Arc<MemoryTransport>,
        Arc<InMemoryKeyStore>,
        Arc<InMemorySecretStore>,
    ) {
        let mut core = start_core();
        let transport = Arc::new(MemoryTransport::new());
        let key_store = Arc::new(InMemoryKeyStore::new());
        let secret_store = Arc::new(InMemorySecretStore::new());
        core.install_key_store(key_store.clone());
        core.install_secret_store(secret_store.clone());
        core.install_transport(transport.clone() as Arc<dyn HttpTransport>)
            .expect("注入传输");
        transport.respond_ok(register_response());
        core.register("correct-horse-9", Some("新用户"), None)
            .await
            .expect("注册");
        let _ = core.drain_events();
        (core, transport, key_store, secret_store)
    }

    async fn start_registered() -> (Core, Arc<MemoryTransport>, Arc<InMemoryKeyStore>) {
        let (core, transport, key_store, _secret_store) = start_registered_with_stores().await;
        (core, transport, key_store)
    }

    fn register_response() -> serde_json::Value {
        serde_json::json!({
            "accountId": ACCOUNT,
            "deviceId": "d1",
            "role": "app",
            "token": TOKEN_1,
            "account": {"accountId": ACCOUNT, "nickname": "新用户"},
            "serverTime": SERVER_TIME
        })
    }

    /// 找回成功响应（v0.4：与注册同构，不返回种子；新设备 d2/新 token）。
    fn recover_response() -> serde_json::Value {
        serde_json::json!({
            "accountId": ACCOUNT,
            "deviceId": "d2",
            "role": "app",
            "token": TOKEN_2,
            "account": {"accountId": ACCOUNT, "nickname": "新用户"},
            "serverTime": SERVER_TIME
        })
    }

    /// 挑战响应（登录/密码登录/找回共用）。
    fn challenge_response() -> serde_json::Value {
        serde_json::json!({
            "accountId": ACCOUNT,
            "nonce": NONCE,
            "at": SERVER_TIME,
            "expiresAt": SERVER_TIME + 120_000
        })
    }

    /// 解析请求体 JSON（mock 传输已记录）。
    fn request_body(request: &crate::net::HttpRequest) -> serde_json::Value {
        serde_json::from_slice(request.body.as_deref().expect("请求体")).expect("请求体 JSON")
    }

    /// 校验注册请求的恢复公钥持有证明（v0.4 §3.2）。
    fn assert_register_proof(body: &serde_json::Value, expected_pubkey: &str) {
        assert_eq!(body["recoveryPubkey"], expected_pubkey);
        let proof = &body["recoveryProof"];
        let at = proof["at"].as_i64().expect("proof.at");
        let signature = proof["signature"].as_str().expect("proof.signature");
        let public_key = parse_public_key_base64url(expected_pubkey).expect("恢复公钥格式");
        let canonical = build_recovery_proof_message(expected_pubkey, at);
        assert!(
            verify_recovery_signature(&public_key, &canonical, signature),
            "恢复公钥持有证明必须可验签"
        );
    }

    /// token 安全存储故障替身：`put` 永远不可用（验证「token 落盘 best-effort」与提交顺序）。
    struct FailingSecretStore;

    impl SecretStore for FailingSecretStore {
        fn get(
            &self,
            _namespace: SecretNamespace,
            _name: &str,
        ) -> Result<Option<Zeroizing<Vec<u8>>>, KeyStoreError> {
            Ok(None)
        }

        fn put(
            &self,
            _namespace: SecretNamespace,
            _name: &str,
            _value: &[u8],
        ) -> Result<(), KeyStoreError> {
            Err(KeyStoreError::Unavailable)
        }

        fn delete(&self, _namespace: SecretNamespace, _name: &str) -> Result<bool, KeyStoreError> {
            Ok(false)
        }
    }

    #[tokio::test]
    async fn register_persists_device_key_and_emits_session_state() {
        let mut core = start_core();
        let transport = Arc::new(MemoryTransport::new());
        let key_store = Arc::new(InMemoryKeyStore::new());
        core.install_key_store(key_store.clone());
        core.install_transport(transport.clone() as Arc<dyn HttpTransport>)
            .expect("注入传输");
        core.set_device_platform(Some("android"));
        let _ = core.drain_events();
        transport.respond_ok(register_response());

        let outcome = core
            .register("correct-horse-9", Some("新用户"), None)
            .await
            .expect("注册");
        let session = &outcome.session;
        assert_eq!(session.account_id, "acc0000000001");
        assert_eq!(session.device_id, "d1");
        // v0.4 §3.2：种子由客户端生成、只在本次调用返回；服务端只收恢复公钥+proof。
        let seed = outcome
            .recovery_seed
            .as_ref()
            .expect("注册成功必须返回客户端生成的恢复种子");
        assert_eq!(seed.encode().chars().count(), RECOVERY_SEED_CHARS);
        assert!(
            !format!("{outcome:?}").contains(&seed.encode()),
            "AuthOutcome Debug 不得泄露恢复种子"
        );
        let body = request_body(&transport.requests()[0]);
        assert!(
            body.get("recoverySeed").is_none() && body.get("recoveryCode").is_none(),
            "注册请求不得上传恢复种子/恢复码：{body}"
        );
        assert!(
            body["device"].get("name").is_none(),
            "注册请求不得上送设备名（服务端按 platform 分配默认名）：{body}"
        );
        assert_eq!(
            body["device"]["platform"], "android",
            "平台字段仍正确上送（服务端据此分配默认名）"
        );
        assert_register_proof(&body, &seed.derive_key().public_key_base64url());
        assert_eq!(core.identity().account_id, "acc0000000001");
        // 宿主重启后据此把平台 KeyStore 绑定到账号（免密登录/自动登录）。
        let stored = core
            .stored_identity()
            .expect("读取本地身份")
            .expect("注册后应有本地身份");
        assert_eq!(stored.account_id, "acc0000000001");
        assert_eq!(stored.device_id, "d1");
        assert_eq!(stored.key_id.len(), 22, "keyId 为 22 字符 base64url");
        assert!(core.session().has_token());
        assert_eq!(core.session().token().as_deref(), Some(TOKEN_1));
        assert_eq!(key_store.len(), 1, "设备密钥必须写入 KeyStore");
        assert_eq!(transport.request_count(), 1);
        assert!(
            !format!("{core:?}").contains(TOKEN_1),
            "Core Debug 不得泄露 token"
        );

        let events = core.drain_events();
        assert!(
            events.iter().any(|event| matches!(
                event,
                Event::SessionStateChanged {
                    state: SessionState::Authenticated,
                    account_id: Some(account_id),
                    ..
                } if account_id == "acc0000000001"
            )),
            "应投递 SessionStateChanged{{Authenticated}}：{events:?}"
        );
    }

    #[tokio::test]
    async fn login_without_device_key_returns_device_not_registered() {
        let mut core = start_core();
        let transport = Arc::new(MemoryTransport::new());
        core.install_transport(transport.clone() as Arc<dyn HttpTransport>)
            .expect("注入传输");
        let outcome = core.login().await.expect("登录结果");
        assert_eq!(outcome, LoginOutcome::DeviceNotRegistered);
        assert_eq!(transport.request_count(), 0, "无设备密钥不得发请求");
    }

    #[tokio::test]
    async fn login_after_register_reuses_device_key_and_replaces_token() {
        let (mut core, transport, _) = start_registered().await;
        assert_eq!(core.session().token().as_deref(), Some(TOKEN_1));

        transport.respond_ok(serde_json::json!({
            "nonce": NONCE,
            "at": SERVER_TIME,
            "expiresAt": SERVER_TIME + 120_000
        }));
        transport.respond_ok(serde_json::json!({
            "accountId": "acc0000000001",
            "deviceId": "d1",
            "role": "app",
            "token": TOKEN_2,
            "account": {"accountId": "acc0000000001", "nickname": "新用户"},
            "serverTime": SERVER_TIME
        }));
        let outcome = core.login().await.expect("挑战登录");
        let LoginOutcome::Authenticated(session) = outcome else {
            panic!("设备密钥已存在时应登录成功");
        };
        assert_eq!(session.account_id, "acc0000000001");
        assert_eq!(
            core.session().token().as_deref(),
            Some(TOKEN_2),
            "token 被替换"
        );
        let requests = transport.requests();
        assert_eq!(requests.len(), 3, "注册 + 挑战 + 登录");
        assert_eq!(requests[1].url, "https://pod.example.com/auth/challenge");
        assert_eq!(requests[2].url, "https://pod.example.com/auth/login");
        assert!(requests[2].header("authorization").is_none());
    }

    #[tokio::test]
    async fn logout_clears_token_but_keeps_device_key_for_relogin() {
        let (mut core, transport, key_store) = start_registered().await;
        transport.respond_ok(serde_json::json!({}));
        core.logout().await.expect("登出");
        assert!(!core.session().has_token());
        let events = core.drain_events();
        assert!(events.iter().any(|event| matches!(
            event,
            Event::SessionStateChanged {
                state: SessionState::LoggedOut,
                ..
            }
        )));
        assert_eq!(key_store.len(), 1, "主动登出保留设备密钥（core/03 §5.3）");

        transport.respond_ok(serde_json::json!({
            "nonce": NONCE,
            "at": SERVER_TIME,
            "expiresAt": SERVER_TIME + 120_000
        }));
        transport.respond_ok(register_response());
        let outcome = core.login().await.expect("重新登录");
        assert!(matches!(outcome, LoginOutcome::Authenticated(_)));
        assert!(core.session().has_token());
    }

    // -----------------------------------------------------------------
    // 账号 v2：注册恢复码 / register 守卫 / recover / 提交顺序（S4 §3）
    // -----------------------------------------------------------------

    /// 启动身份校验：旧 `u{n}` accountId 在 `Core::start*` 即被拒绝（S4 §2.1/§4.7）。
    #[test]
    fn start_rejects_legacy_account_id() {
        match Core::start_in_memory(config(), CoreIdentity::new("u1", "d1")) {
            Err(CoreError::Config(_)) => {}
            Err(other) => panic!("期望 Config，得到 {other:?}"),
            Ok(_) => panic!("旧 u{{n}} accountId 不得通过启动校验"),
        }
    }

    /// `login()` 遇到旧格式/损坏 meta 绑定：按「本机无可用身份」返回，不发请求、不硬错。
    #[tokio::test]
    async fn login_with_legacy_stored_identity_returns_device_not_registered() {
        let dir =
            std::env::temp_dir().join(format!("pod-core-legacy-login-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("建临时目录");
        let config = CoreConfig::new(ServerProfile::new(ORIGIN), dir.clone());
        {
            // 直接写旧 u1 绑定（模拟升级残留；服务端数据已作废，不做迁移）。
            let mut db = crate::db::LocalDb::open_with_options(
                config.profile_db_path(),
                &crate::db::DbOptions::from_config(&config),
            )
            .expect("预置本地库");
            db.meta_set(META_ACCOUNT_ID, "u1").expect("meta account");
            db.meta_set(META_DEVICE_ID, "d1").expect("meta device");
            db.meta_set(META_KEY_ID, "AAAAAAAAAAAAAAAAAAAAAA")
                .expect("meta key");
        }
        let mut core = Core::start(config, CoreIdentity::new(ACCOUNT, "d1")).expect("启动");
        let transport = Arc::new(MemoryTransport::new());
        core.install_transport(transport.clone() as Arc<dyn HttpTransport>)
            .expect("注入传输");
        let outcome = core.login().await.expect("登录结果");
        assert_eq!(outcome, LoginOutcome::DeviceNotRegistered);
        assert_eq!(transport.request_count(), 0, "旧格式身份不得发请求");
        core.stop().expect("停止");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 注册成功必须把**客户端生成**的恢复种子透传给调用方（v0.4 §3.2），
    /// 服务端只收恢复公钥+proof，`Debug` 不泄露种子。
    #[tokio::test]
    async fn register_returns_client_generated_recovery_seed() {
        let mut core = start_core();
        let transport = Arc::new(MemoryTransport::new());
        core.install_transport(transport.clone() as Arc<dyn HttpTransport>)
            .expect("注入传输");
        let _ = core.drain_events();
        transport.respond_ok(register_response());

        let outcome = core
            .register("correct-horse-9", Some("新用户"), None)
            .await
            .expect("注册");
        let seed = outcome
            .recovery_seed
            .as_ref()
            .expect("注册成功必须返回客户端生成的恢复种子");
        assert_eq!(seed.encode().chars().count(), RECOVERY_SEED_CHARS);
        let groups: Vec<usize> = seed.display().split('-').map(str::len).collect();
        assert_eq!(groups, vec![5, 5, 5, 5, 6], "展示形 5+5+5+5+6");
        assert!(
            !format!("{outcome:?}").contains(&seed.encode()),
            "AuthOutcome Debug 不得泄露恢复种子"
        );

        let body = request_body(&transport.requests()[0]);
        assert!(
            body.get("username").is_none(),
            "注册请求不得含 username：{body}"
        );
        assert!(
            body["device"].get("name").is_none(),
            "注册请求不得上送设备名（服务端按 platform 分配默认名）：{body}"
        );
        assert_eq!(body["password"], "correct-horse-9");
        assert_eq!(body["nickname"], "新用户");
        assert!(body.get("inviteCode").is_none(), "未传邀请码时不发送");
        // 种子永不上传；上送的是由种子派生的恢复公钥 + 持有证明。
        assert!(
            body.get("recoverySeed").is_none() && body.get("recoveryCode").is_none(),
            "注册请求不得上传恢复种子/恢复码：{body}"
        );
        assert_register_proof(&body, &seed.derive_key().public_key_base64url());
    }

    /// register 守卫（裁决 B）：已有本地绑定 → `NotReady`、不发网络、不覆盖 meta/key。
    #[tokio::test]
    async fn register_rejected_when_local_identity_already_bound() {
        let (mut core, transport, key_store) = start_registered().await;
        let before_identity = core.identity().clone();
        let before_stored = core.stored_identity().expect("读身份").expect("有身份");
        let before_token = core.session().token();
        let requests_before = transport.request_count();

        let error = core
            .register("another-horse-9", Some("另一个账号"), None)
            .await
            .expect_err("已有绑定必须拒绝");
        assert!(
            matches!(error, CoreError::NotReady { .. }),
            "期望 NotReady，实际 {error:?}"
        );
        assert_eq!(
            transport.request_count(),
            requests_before,
            "守卫不得发网络请求"
        );
        assert_eq!(core.identity(), &before_identity, "内存身份不变");
        assert_eq!(
            core.stored_identity().expect("读身份").expect("仍有身份"),
            before_stored,
            "meta 绑定不变"
        );
        assert_eq!(core.session().token(), before_token, "token 不变");
        assert_eq!(key_store.len(), 1, "不得写入新设备密钥");
        let events = core.drain_events();
        assert!(
            !events.iter().any(|event| matches!(
                event,
                Event::SessionStateChanged {
                    state: SessionState::Authenticated,
                    ..
                }
            )),
            "守卫失败不得投递认证事件：{events:?}"
        );
    }

    /// 找回成功（v0.4 §3.3）：accountId 不变、deviceId/密钥/token/恢复种子换新、旧密钥删除、
    /// 旧 token 记录被同名覆盖；challenge 绑定 + 旧恢复私钥签名 canonical 正确。
    #[tokio::test]
    async fn recover_rotates_device_token_and_deletes_old_key() {
        let (mut core, transport, key_store, secret_store) = start_registered_with_stores().await;
        let old_stored = core.stored_identity().expect("读身份").expect("有身份");
        let old_key_id = KeyId::parse(old_stored.key_id.clone()).expect("旧 keyId");
        let old_token = core.session().token();
        let old_record = load_token(&*secret_store, ORIGIN, ACCOUNT)
            .expect("读旧 token")
            .expect("旧 token 记录");
        assert_eq!(old_record.device_id, "d1");
        assert_eq!(old_record.token(), TOKEN_1);
        let _ = core.drain_events();

        core.set_device_platform(Some("android"));
        transport.respond_ok(challenge_response());
        transport.respond_ok(recover_response());
        let outcome = core
            .recover(OLD_SEED, "recovered-horse-9")
            .await
            .expect("找回成功");

        assert_eq!(outcome.session.account_id, ACCOUNT, "accountId 不变");
        assert_eq!(outcome.session.device_id, "d2", "deviceId 换新");
        // v0.4 §3.3：客户端本地生成**新**种子，成功后由调用方一次性展示。
        let new_seed = outcome
            .recovery_seed
            .as_ref()
            .expect("找回成功必须返回新恢复种子");
        assert_eq!(new_seed.encode().chars().count(), RECOVERY_SEED_CHARS);
        assert_ne!(
            new_seed.encode(),
            "000g40r40m30e209185gr38e1w",
            "找回必须换新恢复种子（旧种子立即失效）"
        );
        assert!(
            !format!("{outcome:?}").contains(&new_seed.encode()),
            "AuthOutcome Debug 不得泄露恢复种子"
        );
        let new_recovery_pubkey = new_seed.derive_key().public_key_base64url();

        assert_eq!(core.identity().account_id, ACCOUNT);
        assert_eq!(core.identity().device_id, "d2", "内存身份换新");
        let stored = core.stored_identity().expect("读身份").expect("有身份");
        assert_eq!(stored.account_id, ACCOUNT);
        assert_eq!(stored.device_id, "d2", "meta 换新");
        assert_ne!(stored.key_id, old_stored.key_id, "keyId 换新");
        assert_eq!(core.session().token(), Some(TOKEN_2.to_owned()));
        assert_ne!(core.session().token(), old_token);

        assert!(
            key_store.load(&old_key_id).expect("读旧密钥").is_none(),
            "旧设备密钥必须删除"
        );
        let new_key_id = KeyId::parse(stored.key_id.clone()).expect("新 keyId");
        assert!(key_store.load(&new_key_id).expect("读新密钥").is_some());
        assert_eq!(key_store.len(), 1, "只保留新设备密钥");

        let new_record = load_token(&*secret_store, ORIGIN, ACCOUNT)
            .expect("读新 token")
            .expect("新 token 记录");
        assert_eq!(new_record.device_id, "d2");
        assert_eq!(new_record.token(), TOKEN_2);

        let events = core.drain_events();
        assert!(
            matches!(
                events.as_slice(),
                [Event::SessionStateChanged {
                    state: SessionState::Authenticated,
                    account_id: Some(account_id),
                    device_id: Some(device_id),
                }] if account_id == ACCOUNT && device_id == "d2"
            ),
            "找回成功后只应投递一条 Authenticated：{events:?}"
        );

        let requests = transport.requests();
        assert_eq!(requests.len(), 3, "注册 + 找回 challenge + 找回");
        assert_eq!(requests[0].url, format!("{ORIGIN}/auth/register"));
        assert_eq!(requests[1].url, format!("{ORIGIN}/auth/recover/challenge"));
        let challenge = request_body(&requests[1]);
        assert!(
            challenge.get("accountId").is_none(),
            "种子找回不传 accountId：{challenge}"
        );
        let old_recovery_pubkey = RecoverySeed::parse(OLD_SEED)
            .expect("旧种子解析")
            .derive_key()
            .public_key_base64url();
        assert_eq!(challenge["recoveryPubkey"], old_recovery_pubkey);
        let new_device_pubkey = challenge["newDevicePubkey"]
            .as_str()
            .expect("newDevicePubkey");
        assert_eq!(new_device_pubkey.len(), 43, "新设备公钥 base64url 43");
        assert_eq!(
            challenge["newRecoveryPubkey"], new_recovery_pubkey,
            "challenge 的新恢复公钥必须由返回的新种子派生"
        );
        let password_hash = challenge["newPasswordHash"]
            .as_str()
            .expect("newPasswordHash");
        assert_eq!(password_hash, password_sha256_hex("recovered-horse-9"));
        assert_eq!(password_hash.len(), 64, "SHA-256 小写 hex");
        assert!(
            requests[1].header("authorization").is_none(),
            "找回 challenge 是公开端点"
        );

        let recover = &requests[2];
        assert_eq!(recover.url, format!("{ORIGIN}/auth/recover"));
        assert!(
            recover.header("authorization").is_none(),
            "找回是公开端点，不带旧 token"
        );
        let body = request_body(recover);
        assert_eq!(body["accountId"], ACCOUNT, "accountId 已 trim+小写");
        assert_eq!(body["nonce"], NONCE);
        assert_eq!(body["at"], SERVER_TIME);
        assert_eq!(body["newPassword"], "recovered-horse-9");
        assert_eq!(body["newRecoveryPubkey"], new_recovery_pubkey);
        assert_eq!(
            body["device"]["pubkey"], new_device_pubkey,
            "challenge 与 recover 同一新设备公钥"
        );
        assert!(
            body["device"].get("name").is_none(),
            "找回请求不得上送设备名（服务端按 platform 分配默认名）：{body}"
        );
        assert_eq!(
            body["device"]["platform"], "android",
            "平台字段仍正确上送（服务端据此分配默认名）"
        );
        assert!(
            body.get("username").is_none(),
            "找回请求不得含 username：{body}"
        );
        assert!(
            body.get("recoveryCode").is_none() && body.get("recoverySeed").is_none(),
            "找回请求不得携带旧/新种子：{body}"
        );
        // 服务端用旧恢复公钥重建 canonical 验签。
        let canonical = build_recover_message(
            ACCOUNT,
            new_device_pubkey,
            &new_recovery_pubkey,
            password_hash,
            NONCE,
            SERVER_TIME,
        );
        let old_recovery_key = RecoverySeed::parse(OLD_SEED)
            .expect("旧种子解析")
            .derive_key();
        assert!(
            verify_recovery_signature(
                &old_recovery_key.public_key_bytes(),
                &canonical,
                body["signature"].as_str().expect("signature"),
            ),
            "找回签名必须用旧恢复私钥对 challenge 绑定 canonical 生成"
        );
    }

    /// 找回失败：本地 session/token/meta/旧密钥完全不变，暂存密钥回滚。
    #[tokio::test]
    async fn recover_failure_leaves_local_state_unchanged() {
        let (mut core, transport, key_store, secret_store) = start_registered_with_stores().await;
        let before_identity = core.identity().clone();
        let before_stored = core.stored_identity().expect("读身份").expect("有身份");
        let before_token = core.session().token();
        let _ = core.drain_events();

        transport.respond_ok(challenge_response());
        transport.respond_error(401, "invalid_credentials", "账号或恢复签名错误");
        let error = core
            .recover(OLD_SEED, "recovered-horse-9")
            .await
            .expect_err("找回失败");
        assert_eq!(error.code(), Some("invalid_credentials"));

        assert_eq!(core.identity(), &before_identity, "内存身份不变");
        assert_eq!(
            core.stored_identity().expect("读身份").expect("仍有身份"),
            before_stored,
            "meta 不变"
        );
        assert_eq!(core.session().token(), before_token, "旧 token 仍可用");
        assert_eq!(key_store.len(), 1, "暂存密钥已删除（不残留孤儿）");
        let record = load_token(&*secret_store, ORIGIN, ACCOUNT)
            .expect("读旧 token")
            .expect("旧 token 记录");
        assert_eq!(record.device_id, "d1");
        let events = core.drain_events();
        assert!(
            !events.iter().any(|event| matches!(
                event,
                Event::SessionStateChanged {
                    state: SessionState::Authenticated,
                    ..
                }
            )),
            "失败不得投递 Authenticated：{events:?}"
        );
        assert!(
            events.iter().any(|event| matches!(
                event,
                Event::Error {
                    scope: "net.recover",
                    ..
                }
            )),
            "失败应投递 net.recover 错误事件：{events:?}"
        );
        assert_eq!(
            transport.request_count(),
            3,
            "注册 + challenge + recover（失败后不再重试）"
        );
    }

    /// 非法 accountId/恢复种子/空密码本地失败（裁决 A），不发网络。
    #[tokio::test]
    async fn recover_rejects_invalid_input_before_network() {
        let mut core = start_core();
        let transport = Arc::new(MemoryTransport::new());
        core.install_transport(transport.clone() as Arc<dyn HttpTransport>)
            .expect("注入传输");

        // 非法恢复种子/空密码 → invalid_request（26 字符 Crockford，v3 找回码已废弃）。
        for (seed_input, password) in [
            ("", "recovered-horse-9"),
            ("short", "recovered-horse-9"),
            ("ABCDEFGHJKMNPQRSTVWX", "recovered-horse-9"),
            (OLD_SEED, ""),
        ] {
            let error = core
                .recover(seed_input, password)
                .await
                .expect_err("非法恢复种子/空密码");
            assert!(
                matches!(
                    &error,
                    CoreError::Protocol { status: 400, code, .. } if code == "invalid_request"
                ),
                "期望 400 invalid_request，实际 {error:?}（输入 {seed_input:?}）"
            );
        }
        assert_eq!(transport.request_count(), 0, "本地失败不得发网络");
    }

    /// 跨账号找回守卫：本地绑定其它账号 → `NotReady`、不发网络、状态不变。
    #[tokio::test]
    async fn recover_rejects_other_account_without_network() {
        let (mut core, transport, _key_store) = start_registered().await;
        let before_identity = core.identity().clone();
        let requests_before = transport.request_count();

        transport.respond_ok(serde_json::json!({
            "accountId": "acc0000000002",
            "nonce": NONCE,
            "at": SERVER_TIME,
            "expiresAt": SERVER_TIME + 120_000
        }));
        let error = core
            .recover(OLD_SEED, "recovered-horse-9")
            .await
            .expect_err("跨账号找回必须拒绝");
        assert!(
            matches!(error, CoreError::NotReady { .. }),
            "期望 NotReady，实际 {error:?}"
        );
        assert_eq!(
            transport.request_count(),
            requests_before + 1,
            "跨账号守卫发生在 challenge 之后，只允许一次 challenge"
        );
        assert_eq!(core.identity(), &before_identity, "本地状态不变");
    }

    // -----------------------------------------------------------------
    // 密码登录 / 设备管理 / 新设备批准（v0.4 §5–§7）
    // -----------------------------------------------------------------

    /// 无本地设备密钥 → 密码登录也返回 DeviceNotRegistered（不发网络）。
    #[tokio::test]
    async fn login_password_without_device_key_returns_device_not_registered() {
        let mut core = start_core();
        let transport = Arc::new(MemoryTransport::new());
        core.install_transport(transport.clone() as Arc<dyn HttpTransport>)
            .expect("注入传输");
        let outcome = core
            .login_password(ACCOUNT, PASSWORD)
            .await
            .expect("登录结果");
        assert_eq!(outcome, LoginOutcome::DeviceNotRegistered);
        assert_eq!(transport.request_count(), 0, "无设备密钥不得发请求");
    }

    /// 密码登录成功：challenge → 设备签名（`pod-v4-password-login`）→ `/auth/login/password`。
    #[tokio::test]
    async fn login_password_signs_request_and_replaces_token() {
        let (mut core, transport, key_store) = start_registered().await;
        let stored = core.stored_identity().expect("读身份").expect("有身份");
        let key_id = KeyId::parse(stored.key_id.clone()).expect("keyId");
        let record = key_store.load(&key_id).expect("读密钥").expect("设备密钥");
        let device_key = crate::crypto::DeviceKey::from_record(&record).expect("解析设备密钥");
        let _ = core.drain_events();

        transport.respond_ok(challenge_response());
        transport.respond_ok(register_response());
        let outcome = core
            .login_password(ACCOUNT, PASSWORD)
            .await
            .expect("密码登录");
        let LoginOutcome::Authenticated(session) = outcome else {
            panic!("已注册设备应密码登录成功");
        };
        assert_eq!(session.account_id, ACCOUNT);
        assert_eq!(session.device_id, "d1");
        assert_eq!(session.role, crate::protocol::types::Role::App);
        assert!(core.session().has_token());

        let requests = transport.requests();
        assert_eq!(requests.len(), 3, "注册 + challenge + password login");
        assert_eq!(requests[1].url, format!("{ORIGIN}/auth/challenge"));
        assert_eq!(requests[2].url, format!("{ORIGIN}/auth/login/password"));
        assert!(requests[2].header("authorization").is_none());
        let body = request_body(&requests[2]);
        assert_eq!(body["accountId"], ACCOUNT);
        assert_eq!(body["deviceId"], "d1");
        assert_eq!(body["nonce"], NONCE);
        assert_eq!(body["at"], SERVER_TIME);
        assert_eq!(body["password"], PASSWORD);
        let canonical = build_password_login_message(ACCOUNT, "d1", NONCE, SERVER_TIME);
        let signature = crate::crypto::Ed25519Signature::from_base64url(
            body["signature"].as_str().expect("signature"),
        )
        .expect("签名格式");
        crate::crypto::verify(device_key.public_key(), canonical.as_bytes(), &signature)
            .expect("密码登录 canonical 签名可验（v0.4 §5）");
    }

    /// 密码错误 401：保留业务码、设备密钥不删、投递 net.login.password 错误事件。
    #[tokio::test]
    async fn login_password_failure_keeps_device_key_and_reports_error() {
        let (mut core, transport, key_store) = start_registered().await;
        let before_identity = core.identity().clone();
        let _ = core.drain_events();
        transport.respond_ok(challenge_response());
        transport.respond_error(401, "invalid_credentials", "密码错误");
        let error = core
            .login_password(ACCOUNT, "wrong-horse-9")
            .await
            .expect_err("密码错误");
        assert_eq!(error.code(), Some("invalid_credentials"));
        assert_eq!(core.identity(), &before_identity, "身份不变");
        assert_eq!(key_store.len(), 1, "设备密钥保留（密码登录失败不注销设备）");
        let events = core.drain_events();
        assert!(
            events.iter().any(|event| matches!(
                event,
                Event::Error {
                    scope: "net.login.password",
                    ..
                }
            )),
            "失败应投递 net.login.password 错误事件：{events:?}"
        );
    }

    /// 设备管理：列表 / 改名（PATCH + 重拉列表）/ 吊销（DELETE），全部带 app token。
    #[tokio::test]
    async fn device_management_lists_renames_and_revokes() {
        let (mut core, transport, _) = start_registered().await;
        let _ = core.drain_events();
        transport.respond_ok(serde_json::json!({
            "devices": [{
                "deviceId": "d1",
                "name": "Windows 台式机",
                "platform": "windows",
                "createdAt": SERVER_TIME - 1_000,
                "lastSeenAt": SERVER_TIME,
                "current": true,
                "revokedAt": null,
                "roles": ["app", "harness"],
                "fingerprint": "a1b2c3d4e5f67890"
            }],
            "limit": 10
        }));
        let devices = core.list_devices().await.expect("设备列表");
        assert_eq!(devices.len(), 1);
        assert_eq!(devices[0].device_id, "d1");
        assert_eq!(
            devices[0].roles,
            vec![
                crate::protocol::types::Role::App,
                crate::protocol::types::Role::Harness
            ],
            "同一设备可同时有 app/harness 角色（v0.4 §9.2）"
        );
        assert_eq!(devices[0].fingerprint.len(), 16);

        transport.respond_ok(serde_json::json!({}));
        transport.respond_ok(serde_json::json!({
            "devices": [{
                "deviceId": "d1",
                "name": "新名字",
                "roles": ["app"],
                "fingerprint": "a1b2c3d4e5f67890"
            }],
            "limit": 10
        }));
        let renamed = core.rename_device("d1", "新名字").await.expect("改名");
        assert_eq!(renamed.name, "新名字");

        transport.respond_ok(serde_json::json!({}));
        core.revoke_device("d1").await.expect("吊销");

        let requests = transport.requests();
        assert_eq!(requests.len(), 5, "注册 + 列表 + PATCH + 列表 + DELETE");
        assert_eq!(requests[1].url, format!("{ORIGIN}/auth/devices"));
        assert_eq!(requests[2].method, crate::net::HttpMethod::Patch);
        assert_eq!(requests[2].url, format!("{ORIGIN}/auth/devices/d1"));
        assert_eq!(requests[4].method, crate::net::HttpMethod::Delete);
        assert!(requests[2].has_bearer_auth() && requests[4].has_bearer_auth());
    }

    /// 新设备 pending：老设备列表 + 用本机设备私钥签 canonical 批准（v0.4 §6.2/§6.4）。
    #[tokio::test]
    async fn approve_device_request_lists_pending_and_signs_with_device_key() {
        let (mut core, transport, key_store) = start_registered().await;
        let stored = core.stored_identity().expect("读身份").expect("有身份");
        let record = key_store
            .load(&KeyId::parse(stored.key_id.clone()).expect("keyId"))
            .expect("读密钥")
            .expect("设备密钥");
        let device_key = crate::crypto::DeviceKey::from_record(&record).expect("解析设备密钥");
        let pending_pubkey =
            crate::crypto::DeviceKey::from_seed([22_u8; 32]).public_key_base64url();
        let fingerprint = "a1b2c3d4e5f67890";
        let pending_response = serde_json::json!({
            "requests": [{
                "requestId": "dr1",
                "state": "pending",
                "deviceId": "d2",
                "newDevicePubkey": pending_pubkey,
                "fingerprint": fingerprint,
                "roles": ["app", "harness"],
                "expiresAt": SERVER_TIME + 600_000,
                "createdAt": SERVER_TIME
            }]
        });
        transport.respond_ok(pending_response.clone());
        let pending = core.list_device_requests().await.expect("pending 列表");
        assert_eq!(pending.len(), 1);
        assert_eq!(pending[0].request_id, "dr1");
        assert_eq!(pending[0].fingerprint, fingerprint);
        assert_eq!(
            pending[0].roles,
            vec![
                crate::protocol::types::Role::App,
                crate::protocol::types::Role::Harness
            ]
        );

        transport.respond_ok(pending_response);
        transport.respond_ok(serde_json::json!({
            "requestId": "dr1",
            "deviceId": "d2",
            "state": "approved"
        }));
        let approved = core.approve_device_request("dr1").await.expect("批准");
        assert_eq!(approved.state, "approved");
        assert_eq!(approved.device_id, "d2");

        let requests = transport.requests();
        assert_eq!(requests.len(), 4, "注册 + 列表 + 批准内部列表 + 批准");
        assert_eq!(requests[2].url, format!("{ORIGIN}/auth/device-requests"));
        assert_eq!(
            requests[3].url,
            format!("{ORIGIN}/auth/device-requests/dr1/approve")
        );
        let body = request_body(&requests[3]);
        let roles = canonical_roles(&["app".to_owned(), "harness".to_owned()]).expect("roles");
        let canonical = build_approve_device_message(
            ACCOUNT,
            "dr1",
            &pending_pubkey,
            fingerprint,
            &roles,
            body["at"].as_i64().expect("at"),
        );
        let signature = crate::crypto::Ed25519Signature::from_base64url(
            body["signature"].as_str().expect("signature"),
        )
        .expect("签名格式");
        crate::crypto::verify(device_key.public_key(), canonical.as_bytes(), &signature)
            .expect("批准签名由本机 app 设备私钥生成（v0.4 §6.4）");
    }

    /// 拒绝 pending：app token + 默认不发送 reason。
    #[tokio::test]
    async fn reject_device_request_uses_app_token() {
        let (mut core, transport, _) = start_registered().await;
        let _ = core.drain_events();
        transport.respond_ok(serde_json::json!({}));
        core.reject_device_request("dr1").await.expect("拒绝");
        let requests = transport.requests();
        assert_eq!(requests.len(), 2);
        assert_eq!(
            requests[1].url,
            format!("{ORIGIN}/auth/device-requests/dr1/reject")
        );
        assert!(requests[1].has_bearer_auth());
        let body = request_body(&requests[1]);
        assert!(body.get("reason").is_none(), "默认拒绝不发送 reason");
    }

    /// 提交顺序锁定：meta 先于 token（token 落盘失败不阻断），认证事件最后。
    #[tokio::test]
    async fn commit_auth_writes_meta_before_token_and_emits_event_last() {
        let mut core = start_core();
        let transport = Arc::new(MemoryTransport::new());
        let key_store = Arc::new(InMemoryKeyStore::new());
        core.install_key_store(key_store.clone());
        core.install_secret_store(Arc::new(FailingSecretStore));
        core.install_transport(transport.clone() as Arc<dyn HttpTransport>)
            .expect("注入传输");
        let _ = core.drain_events();
        transport.respond_ok(register_response());

        core.register("correct-horse-9", Some("新用户"), None)
            .await
            .expect("token 落盘失败不应阻断注册");
        assert!(
            core.stored_identity().expect("读身份").is_some(),
            "meta 必须先于 token 写入"
        );
        assert!(core.session().has_token(), "内存会话已建立");
        assert_eq!(key_store.len(), 1, "设备密钥已写入");
        let events = core.drain_events();
        let Some(last) = events.last() else {
            panic!("注册成功应有事件：{events:?}");
        };
        assert!(
            matches!(
                last,
                Event::SessionStateChanged {
                    state: SessionState::Authenticated,
                    ..
                }
            ),
            "Authenticated 必须是最后一条事件（事件在提交最后）：{events:?}"
        );
        assert_eq!(transport.request_count(), 1, "提交顺序测试不应产生额外请求");
    }

    /// mention name：本地乐观行 → 重发请求体全链路保留（裁决 G：只透传）。
    #[tokio::test]
    async fn mention_name_roundtrips_through_local_row_and_send_request() {
        let (mut core, transport, _) = start_registered().await;
        core.upsert_conversation(&ConversationUpsert::new("c3", ConversationType::DmAgent))
            .expect("登记会话");
        let _ = core.drain_events();
        core.send(Command::SendText {
            client_msg_id: "cmid-mention-1".to_owned(),
            conversation_id: "c3".to_owned(),
            text: "@小助 你好".to_owned(),
            attachments: Vec::new(),
            mentions: vec![MemberRef {
                kind: MemberKind::Agent,
                id: "a2".to_owned(),
                name: Some("小助".to_owned()),
            }],
            reply_to_id: None,
            at_ms: SERVER_TIME,
        })
        .expect("本地乐观落库");
        let local = core
            .messages_page("c3", crate::db::MessageAnchor::Latest, 10)
            .expect("本地分页");
        assert_eq!(
            local.messages[0].mentions[0].name.as_deref(),
            Some("小助"),
            "本地行必须保留 mention name 快照"
        );

        transport.respond_ok(serde_json::json!({
            "duplicate": false,
            "message": {
                "messageId": "m20",
                "conversationId": "c3",
                "seq": 1,
                "sender": {"kind": "account", "id": ACCOUNT, "name": "新用户"},
                "text": "@小助 你好",
                "at": SERVER_TIME,
                "attachments": [],
                "mentions": [{"kind": "agent", "id": "a2", "name": "小助"}]
            }
        }));
        let settled = core
            .send_message("c3", "@小助 你好", "cmid-mention-1")
            .await
            .expect("结算");
        assert_eq!(settled.mentions[0].name.as_deref(), Some("小助"));
        let body: serde_json::Value = serde_json::from_slice(
            transport
                .requests()
                .last()
                .and_then(|request| request.body.as_deref())
                .expect("发送请求体"),
        )
        .unwrap();
        assert_eq!(body["mentions"][0]["name"], "小助", "发送请求保留 name");
    }

    #[tokio::test]
    async fn send_message_is_optimistic_then_settled() {
        let (mut core, transport, _) = start_registered().await;
        core.upsert_conversation(&ConversationUpsert::new("c3", ConversationType::DmAgent))
            .expect("登记会话");
        let _ = core.drain_events();
        transport.respond_ok(serde_json::json!({
            "duplicate": false,
            "message": {
                "messageId": "m8",
                "conversationId": "c3",
                "seq": 1,
                "sender": {"kind": "account", "id": "acc0000000001", "name": "新用户"},
                "text": "你好",
                "at": SERVER_TIME,
                "attachments": [],
                "mentions": []
            }
        }));
        let settled = core
            .send_message("c3", "你好", "cmid-0001")
            .await
            .expect("发送并结算");
        assert_eq!(settled.message_id.as_deref(), Some("m8"));
        assert_eq!(settled.seq, 1);
        assert_eq!(settled.state, db::MessageState::Synced);

        let requests = transport.requests();
        let send = requests.last().expect("发送请求");
        assert_eq!(
            send.url,
            "https://pod.example.com/conversations/c3/messages"
        );
        let body: serde_json::Value =
            serde_json::from_slice(send.body.as_deref().unwrap()).unwrap();
        assert_eq!(body["clientMsgId"], "cmid-0001");
        assert_eq!(body["text"], "你好");

        let events = core.drain_events();
        let appended = events
            .iter()
            .position(|event| matches!(event, Event::MessageAppended { .. }))
            .expect("乐观落库事件");
        let updated = events
            .iter()
            .position(|event| matches!(event, Event::MessageUpdated { .. }))
            .expect("结算事件");
        assert!(
            appended < updated,
            "MessageAppended 必须先于 MessageUpdated"
        );
        let (pending, settled_events) = events.split_at(updated);
        assert!(
            pending.iter().any(|event| matches!(
                event,
                Event::MessageAppended { message, .. }
                    if message.state == db::MessageState::Pending
            )),
            "乐观行必须是 pending"
        );
        assert!(settled_events.iter().any(|event| matches!(
            event,
            Event::MessageUpdated { message, .. } if message.state == db::MessageState::Synced
        )));
    }

    #[tokio::test]
    async fn send_message_failure_marks_failed_and_retry_reuses_client_msg_id() {
        let (mut core, transport, _) = start_registered().await;
        core.upsert_conversation(&ConversationUpsert::new("c3", ConversationType::DmAgent))
            .expect("登记会话");
        let _ = core.drain_events();

        transport.respond_error(409, "idempotency_conflict", "幂等键冲突");
        let error = core
            .send_message("c3", "你好", "cmid-0002")
            .await
            .expect_err("409");
        assert!(matches!(error, CoreError::Protocol { status: 409, .. }));
        let events = core.drain_events();
        assert!(events.iter().any(|event| matches!(
            event,
            Event::MessageUpdated { message, .. } if message.state == db::MessageState::Failed
        )));
        assert!(events.iter().any(|event| matches!(
            event,
            Event::Error {
                scope: "net.send",
                ..
            }
        )));

        transport.respond_ok(serde_json::json!({
            "duplicate": false,
            "message": {
                "messageId": "m9",
                "conversationId": "c3",
                "seq": 2,
                "sender": {"kind": "account", "id": "acc0000000001"},
                "text": "你好",
                "at": SERVER_TIME,
                "attachments": [],
                "mentions": []
            }
        }));
        let settled = core
            .send_message("c3", "你好", "cmid-0002")
            .await
            .expect("重试成功");
        assert_eq!(settled.state, db::MessageState::Synced);
        let requests = transport.requests();
        let retried: serde_json::Value =
            serde_json::from_slice(requests.last().unwrap().body.as_deref().unwrap()).unwrap();
        assert_eq!(retried["clientMsgId"], "cmid-0002", "重试必须复用同幂等键");
    }

    #[tokio::test]
    async fn send_message_401_clears_token_and_emits_auth_required() {
        let (mut core, transport, _) = start_registered().await;
        core.upsert_conversation(&ConversationUpsert::new("c3", ConversationType::DmAgent))
            .expect("登记会话");
        let _ = core.drain_events();
        transport.respond_error(401, "invalid_token", "token 已失效");
        let error = core
            .send_message("c3", "你好", "cmid-0003")
            .await
            .expect_err("401");
        assert!(matches!(
            error,
            CoreError::AuthRequired {
                reason: AuthRequiredReason::TokenRejected
            }
        ));
        assert!(!core.session().has_token(), "401 必须清空内存 token");
        let events = core.drain_events();
        assert!(
            events.iter().any(|event| matches!(
                event,
                Event::AuthRequired {
                    reason: AuthRequiredReason::TokenRejected
                }
            )),
            "401 必须投递 AuthRequired 事件：{events:?}"
        );
    }

    #[tokio::test]
    async fn refresh_conversations_applies_summary_and_emits_event() {
        let (mut core, transport, _) = start_registered().await;
        let _ = core.drain_events();
        transport.respond_ok(serde_json::json!({
            "conversations": [{
                "conversationId": "c3",
                "type": "dm_agent",
                "title": "备用助手",
                "avatar": "",
                "lastSeq": 4,
                "lastMessage": null,
                "unread": 1,
                "readSeq": 0,
                "updatedAt": SERVER_TIME,
                "createdAt": SERVER_TIME,
                "members": [
                    {"kind": "account", "id": "acc0000000001", "role": "member", "displayName": "阿岚"},
                    {"kind": "agent", "id": "a2", "role": "member", "displayName": "备用助手"}
                ]
            }],
            "nextCursor": null
        }));
        let conversations = core.refresh_conversations(50).await.expect("刷新列表");
        assert_eq!(conversations.len(), 1);
        assert_eq!(conversations[0].conversation_id, "c3");
        assert_eq!(conversations[0].unread_count, 1, "服务端 unread 是权威");
        let events = core.drain_events();
        assert!(
            events
                .iter()
                .any(|event| matches!(event, Event::ConversationsChanged { count: 1 }))
        );
    }

    #[tokio::test]
    async fn refresh_conversations_server_unread_survives_read_seq_update() {
        let (mut core, transport, _) = start_registered().await;
        let _ = core.drain_events();
        transport.respond_ok(serde_json::json!({
            "conversations": [{
                "conversationId": "c9",
                "type": "dm_agent",
                "title": "离线会话",
                "lastSeq": 4,
                "unread": 2,
                "readSeq": 1,
                "updatedAt": SERVER_TIME,
                "members": []
            }],
            "nextCursor": null
        }));
        // 本地无任何消息（离线漏收/Backfill 未完成），服务端 unread 必须最终生效。
        let conversations = core.refresh_conversations(50).await.expect("刷新列表");
        assert_eq!(conversations.len(), 1);
        assert_eq!(
            conversations[0].unread_count, 2,
            "readSeq 推进后的本地 recompute 不得覆盖服务端 unread"
        );
        assert_eq!(core.conversation_read_seq("c9").expect("读游标"), 1);
    }

    #[tokio::test]
    async fn refresh_sync_applies_document_and_advances_rev() {
        let (mut core, transport, _) = start_registered().await;
        let _ = core.drain_events();
        transport.respond_ok(serde_json::json!({
            "rev": 322,
            "doc": {
                "rev": 322,
                "conversations": [{
                    "conversationId": "c3",
                    "type": "dm_agent",
                    "title": "备用助手",
                    "lastSeq": 4,
                    "updatedAt": SERVER_TIME,
                    "members": [{"kind": "account", "id": "acc0000000001", "role": "member", "displayName": "阿岚"}]
                }],
                "cursors": [{"conversationId": "c3", "readSeq": 3}]
            }
        }));
        let rev = core.refresh_sync().await.expect("拉结构");
        assert_eq!(rev, 322);
        let events = core.drain_events();
        assert!(
            events
                .iter()
                .any(|event| matches!(event, Event::ConversationsChanged { count: 1 }))
        );
    }

    #[tokio::test]
    async fn refresh_sync_cursor_update_preserves_server_unread() {
        let (mut core, transport, _) = start_registered().await;
        let _ = core.drain_events();
        // 先由 /conversations 取得服务端权威 unread=2（本地还没有消息）。
        transport.respond_ok(serde_json::json!({
            "conversations": [{
                "conversationId": "c3",
                "type": "dm_agent",
                "title": "离线会话",
                "lastSeq": 4,
                "unread": 2,
                "readSeq": 0,
                "updatedAt": SERVER_TIME,
                "members": []
            }],
            "nextCursor": null
        }));
        core.refresh_conversations(50)
            .await
            .expect("取服务端 unread");
        // /sync 的 cursor 只推进 readSeq；不得用本地不全消息 recompute 覆盖 unread。
        transport.respond_ok(serde_json::json!({
            "rev": 322,
            "doc": {
                "rev": 322,
                "conversations": [{
                    "conversationId": "c3",
                    "type": "dm_agent",
                    "title": "离线会话",
                    "lastSeq": 4,
                    "updatedAt": SERVER_TIME
                }],
                "cursors": [{"conversationId": "c3", "readSeq": 3}]
            }
        }));
        core.refresh_sync().await.expect("拉结构");
        assert_eq!(
            core.conversation_read_seq("c3").expect("读游标"),
            3,
            "/sync 游标应推进"
        );
        let conversations = core.conversations(false, 10).expect("读本地会话");
        assert_eq!(
            conversations[0].unread_count, 2,
            "/sync 的读游标更新不得把服务端 unread 重算为 0"
        );
    }

    #[tokio::test]
    async fn sync_events_flow_into_events_after_login() {
        let (mut core, _transport, _) = start_registered().await;
        let _ = core.drain_events();
        // 认证会话可直接交给同步监督器（token provider 读取内存会话）。
        let token_provider: Arc<dyn crate::sync::TokenProvider> = Arc::new(core.session().clone());
        assert_eq!(
            token_provider.current_token().as_deref(),
            Some(TOKEN_1),
            "同步监督器必须能读到当前 token"
        );
        core.apply_sync_event(crate::sync::SyncEvent::Closed {
            reason: ClosedReason::ServerShutdown,
            retry_after: None,
        })
        .expect("应用同步事件");
        let events = core.drain_events();
        assert!(events.iter().any(|event| matches!(
            event,
            Event::Closed {
                reason: ClosedReason::ServerShutdown,
                ..
            }
        )));
    }

    #[tokio::test]
    async fn configure_server_switches_origin_and_clears_token() {
        let (mut core, _transport, _) = start_registered().await;
        assert!(core.session().has_token());
        let _ = core.drain_events();
        core.configure_server("http://127.0.0.1:8800/")
            .expect("配置服务器");
        assert_eq!(core.config().server.base_url, "http://127.0.0.1:8800");
        assert!(!core.session().has_token(), "换服务器必须清 token");
        assert!(core.is_network_configured());
        let events = core.drain_events();
        assert!(events.iter().any(|event| matches!(
            event,
            Event::SessionStateChanged {
                state: SessionState::LoggedOut,
                ..
            }
        )));
    }

    #[tokio::test]
    async fn send_message_before_login_returns_auth_required_without_request() {
        let mut core = start_core();
        let transport = Arc::new(MemoryTransport::new());
        core.install_transport(transport.clone() as Arc<dyn HttpTransport>)
            .expect("注入传输");
        let error = core
            .send_message("c3", "你好", "cmid-0004")
            .await
            .expect_err("未登录");
        assert!(matches!(
            error,
            CoreError::AuthRequired {
                reason: AuthRequiredReason::LoginRequired
            }
        ));
        assert_eq!(transport.request_count(), 0);
    }

    // -----------------------------------------------------------------
    // 新建 agent（1.0.0-rc2；`POST /agents`，协议 05 §3.1）
    // -----------------------------------------------------------------

    /// 创建成功：POST /agents + 私有可见性 + 返回「未接入」摘要（attachment=null）。
    #[tokio::test]
    async fn create_agent_posts_private_agent_and_returns_detached_summary() {
        use crate::protocol::errors::codes;

        let (mut core, transport, _) = start_registered().await;
        let _ = core.drain_events();
        transport.respond_ok(serde_json::json!({
            "ok": true,
            "agent": {
                "agentId": "a1",
                "ownerAccountId": "acc0000000001",
                "name": "我的助手",
                "avatar": "",
                "visibility": "private",
                "createdAt": SERVER_TIME,
                "deletedAt": null,
                "online": false,
                "attachment": null
            }
        }));
        let summary = core
            .create_agent("  我的助手  ", None)
            .await
            .expect("创建 agent");
        assert_eq!(summary.agent_id, "a1");
        assert_eq!(summary.name, "我的助手", "名字在本地 trim 后上送");
        assert_eq!(summary.visibility, "private", "缺省可见性 = private");
        assert_eq!(
            summary.attach,
            crate::runtime::AgentAttachState::Detached,
            "新建 agent 没有 attachment：等待桥接 attach"
        );
        assert_eq!(summary.conversation_id, None, "新 agent 无 dm_agent 会话");
        assert!(summary.harness_id.is_none());

        let requests = transport.requests();
        let create = requests.last().expect("创建请求");
        assert_eq!(create.method, crate::net::HttpMethod::Post);
        assert_eq!(create.url, "https://pod.example.com/agents");
        let body: serde_json::Value =
            serde_json::from_slice(create.body.as_deref().unwrap()).expect("请求体 JSON");
        assert_eq!(body["name"], "我的助手");
        assert_eq!(body["visibility"], "private");
        assert!(
            body.get("avatar").is_none(),
            "不传 avatar（当前无头像入口）"
        );
        // 业务错误不影响已发出的请求；此处确认 400 码表被本地校验引用。
        assert_eq!(codes::INVALID_AGENT_NAME, "invalid_agent_name");
    }

    /// 本地校验失败不联网（空名/超长/控制字符/非 private 可见性）。
    #[tokio::test]
    async fn create_agent_rejects_invalid_input_before_network() {
        use crate::protocol::errors::codes;

        let (mut core, transport, _) = start_registered().await;
        let requests_before = transport.request_count();

        for (name, visibility, expected) in [
            ("", None, codes::INVALID_AGENT_NAME),
            ("   ", None, codes::INVALID_AGENT_NAME),
            ("助手", Some("friends"), codes::INVALID_VISIBILITY),
            ("助手", Some("group"), codes::INVALID_VISIBILITY),
        ] {
            let error = core
                .create_agent(name, visibility)
                .await
                .expect_err("非法输入必须本地失败");
            match error {
                CoreError::Protocol { status, code, .. } => {
                    assert_eq!(status, 400);
                    assert_eq!(code, expected);
                }
                other => panic!("期望 Protocol 400 {expected}，实际 {other:?}"),
            }
        }
        let long = "名".repeat(crate::runtime::AGENT_NAME_MAX_CHARS + 1);
        let error = core.create_agent(&long, None).await.expect_err("超长");
        assert_eq!(
            error.code(),
            Some(codes::INVALID_AGENT_NAME),
            "33 码点 → invalid_agent_name"
        );
        let error = core
            .create_agent("好\n助手", None)
            .await
            .expect_err("控制字符");
        assert_eq!(error.code(), Some(codes::INVALID_AGENT_NAME));
        assert_eq!(
            transport.request_count(),
            requests_before,
            "本地校验失败不得发网络请求"
        );
    }

    /// 服务端错误映射：409 保留 code（UI 展示），401 转 AuthRequired 并清 token。
    #[tokio::test]
    async fn create_agent_maps_server_errors() {
        use crate::protocol::errors::codes;

        let (mut core, transport, _) = start_registered().await;
        let _ = core.drain_events();
        transport.respond_error(409, codes::AGENT_LIMIT_REACHED, "agent 数量已达上限");
        let error = core.create_agent("我的助手", None).await.expect_err("409");
        match &error {
            CoreError::Protocol {
                status,
                code,
                message,
                ..
            } => {
                assert_eq!(*status, 409);
                assert_eq!(code, codes::AGENT_LIMIT_REACHED);
                assert_eq!(message, "agent 数量已达上限", "服务端文案原样保留");
            }
            other => panic!("期望 Protocol 409，实际 {other:?}"),
        }
        // 401 → 统一 AuthRequired（清 token + 事件），不当作业务错误。
        transport.respond_error(401, codes::INVALID_TOKEN, "token 已失效");
        let error = core.create_agent("我的助手", None).await.expect_err("401");
        assert!(matches!(
            error,
            CoreError::AuthRequired {
                reason: AuthRequiredReason::TokenRejected
            }
        ));
        assert!(!core.session().has_token());
        let events = core.drain_events();
        assert!(
            events.iter().any(|event| matches!(
                event,
                Event::AuthRequired {
                    reason: AuthRequiredReason::TokenRejected
                }
            )),
            "401 必须投递 AuthRequired：{events:?}"
        );
    }

    // -----------------------------------------------------------------
    // 编辑 agent（1.0.0-rc3；`PATCH /agents/{id}`，协议 05 §3.3）
    // -----------------------------------------------------------------

    /// 改名字成功：`PATCH /agents/a1` + 返回更新后的摘要（名字 trim；未改字段不上送）。
    #[tokio::test]
    async fn update_agent_patches_name_and_returns_updated_summary() {
        let (mut core, transport, _) = start_registered().await;
        let _ = core.drain_events();
        transport.respond_ok(serde_json::json!({
            "ok": true,
            "agent": {
                "agentId": "a1",
                "ownerAccountId": "acc0000000001",
                "name": "新名字",
                "avatar": "",
                "visibility": "private",
                "createdAt": SERVER_TIME,
                "deletedAt": null,
                "online": false,
                "attachment": null
            }
        }));
        let summary = core
            .update_agent("a1", Some("  新名字  "), None, None)
            .await
            .expect("更新 agent");
        assert_eq!(summary.agent_id, "a1");
        assert_eq!(summary.name, "新名字", "名字在本地 trim 后上送");
        assert_eq!(summary.visibility, "private");
        assert_eq!(summary.conversation_id, None, "本地无 dm_agent 会话");

        let requests = transport.requests();
        let patch = requests.last().expect("更新请求");
        assert_eq!(patch.method, crate::net::HttpMethod::Patch);
        assert_eq!(patch.url, "https://pod.example.com/agents/a1");
        let body: serde_json::Value =
            serde_json::from_slice(patch.body.as_deref().unwrap()).expect("请求体 JSON");
        assert_eq!(body["name"], "新名字");
        assert!(
            body.get("visibility").is_none(),
            "未改动可见性时 PATCH 不带该字段：{body}"
        );
        assert!(body.get("avatar").is_none(), "avatar=None 不上送 avatar");
    }

    /// 可见性收紧为 private（旧数据）：PATCH 同时带 name + visibility。
    #[tokio::test]
    async fn update_agent_sends_visibility_only_when_requested() {
        let (mut core, transport, _) = start_registered().await;
        let _ = core.drain_events();
        transport.respond_ok(serde_json::json!({
            "ok": true,
            "agent": {
                "agentId": "a2",
                "ownerAccountId": "acc0000000001",
                "name": "旧助手",
                "avatar": "",
                "visibility": "private",
                "createdAt": SERVER_TIME,
                "deletedAt": null,
                "online": true,
                "attachment": {"harnessId": "h1", "status": "attached", "attachedAt": SERVER_TIME}
            }
        }));
        let summary = core
            .update_agent("a2", None, None, Some("private"))
            .await
            .expect("只改可见性");
        assert_eq!(summary.agent_id, "a2");
        assert!(summary.is_attached(), "attachment 字段沿用服务端返回");
        let requests = transport.requests();
        let patch = requests.last().expect("更新请求");
        assert_eq!(patch.url, "https://pod.example.com/agents/a2");
        let body: serde_json::Value =
            serde_json::from_slice(patch.body.as_deref().unwrap()).expect("请求体 JSON");
        assert!(body.get("name").is_none(), "只改可见性时不带 name：{body}");
        assert_eq!(body["visibility"], "private");
    }

    /// 本地入参校验失败不联网（空 id / 无字段 / 非法名字 / 非 private 可见性）。
    #[tokio::test]
    async fn update_agent_rejects_invalid_input_before_network() {
        use crate::protocol::errors::codes;

        let (mut core, transport, _) = start_registered().await;
        let requests_before = transport.request_count();

        for (agent_id, name, visibility, expected) in [
            ("", Some("新名字"), None, codes::INVALID_REQUEST),
            ("a1", None, None, codes::INVALID_REQUEST),
            ("a1", Some("   "), None, codes::INVALID_AGENT_NAME),
            ("a1", Some("好\n助手"), None, codes::INVALID_AGENT_NAME),
            (
                "a1",
                Some("新名字"),
                Some("friends"),
                codes::INVALID_VISIBILITY,
            ),
        ] {
            let error = core
                .update_agent(agent_id, name, None, visibility)
                .await
                .expect_err("非法入参必须本地失败");
            match error {
                CoreError::Protocol { status, code, .. } => {
                    assert_eq!(status, 400);
                    assert_eq!(code, expected, "入参 {agent_id:?}/{name:?}/{visibility:?}");
                }
                other => panic!("期望 Protocol 400 {expected}，实际 {other:?}"),
            }
        }
        let long = "名".repeat(crate::runtime::AGENT_NAME_MAX_CHARS + 1);
        let error = core
            .update_agent("a1", Some(&long), None, None)
            .await
            .expect_err("超长");
        assert_eq!(error.code(), Some(codes::INVALID_AGENT_NAME));
        assert_eq!(
            transport.request_count(),
            requests_before,
            "本地校验失败不得发网络请求"
        );
    }

    /// 服务端错误映射：403 `forbidden_owner` 保留 code/文案；401 转 AuthRequired 并清 token。
    #[tokio::test]
    async fn update_agent_maps_server_errors() {
        use crate::protocol::errors::codes;

        let (mut core, transport, _) = start_registered().await;
        let _ = core.drain_events();
        transport.respond_error(403, codes::FORBIDDEN_OWNER, "只有 owner 能修改该 agent");
        let error = core
            .update_agent("a1", Some("新名字"), None, None)
            .await
            .expect_err("403");
        match &error {
            CoreError::Protocol {
                status,
                code,
                message,
                ..
            } => {
                assert_eq!(*status, 403);
                assert_eq!(code, codes::FORBIDDEN_OWNER);
                assert_eq!(message, "只有 owner 能修改该 agent", "服务端文案原样保留");
            }
            other => panic!("期望 Protocol 403，实际 {other:?}"),
        }
        // 404 agent_not_found：UI 据此提示「不存在/已删除」。
        transport.respond_error(404, codes::AGENT_NOT_FOUND, "agent 不存在");
        let error = core
            .update_agent("a9", Some("新名字"), None, None)
            .await
            .expect_err("404");
        assert_eq!(error.code(), Some(codes::AGENT_NOT_FOUND));
        // 401 → 统一 AuthRequired（清 token + 事件），不当作业务错误。
        transport.respond_error(401, codes::INVALID_TOKEN, "token 已失效");
        let error = core
            .update_agent("a1", Some("新名字"), None, None)
            .await
            .expect_err("401");
        assert!(matches!(
            error,
            CoreError::AuthRequired {
                reason: AuthRequiredReason::TokenRejected
            }
        ));
        assert!(!core.session().has_token());
    }

    // -----------------------------------------------------------------
    // M2-a/b 小改：设备管理 401、typing、retry、reply、read_seq、last_seq、换服登录
    // -----------------------------------------------------------------

    /// 设备管理端点 401 → `AuthRequired`（清 token + 停同步 + 事件）；403 仍 `Protocol` + `Error`。
    ///
    /// 对应 ffi-contract §3.3.1（D7）：6 个设备管理方法由 `ErrorMode::Auth` 改 `Api` +
    /// `&mut self` + `note_net_error("net.devices", …)`。
    #[tokio::test]
    async fn device_management_401_clears_token_and_emits_auth_required_while_403_stays_protocol() {
        let (mut core, transport, _) = start_registered().await;
        let _ = core.drain_events();

        // 403 forbidden_device（如吊销当前设备）：已认证资源权限不足 → Protocol + Error 事件，不清 token。
        transport.respond_error(403, codes::FORBIDDEN_DEVICE, "不能吊销当前设备");
        let error = core.revoke_device("d1").await.expect_err("403");
        match error {
            CoreError::Protocol { status, code, .. } => {
                assert_eq!((status, code.as_str()), (403, codes::FORBIDDEN_DEVICE));
            }
            other => panic!("期望 Protocol 403，实际 {other:?}"),
        }
        assert!(core.session().has_token(), "非 401 不得清 token");
        let events = core.drain_events();
        assert!(
            events.iter().any(|event| matches!(
                event,
                Event::Error {
                    scope: "net.devices",
                    ..
                }
            )),
            "403 应发 Error 事件：{events:?}"
        );
        assert!(
            !events
                .iter()
                .any(|event| matches!(event, Event::AuthRequired { .. })),
            "403 不得发 AuthRequired"
        );

        // 401 invalid_token → AuthRequired（清 token + 停同步 + 事件）。
        transport.respond_error(401, codes::INVALID_TOKEN, "token 已失效");
        let error = core.list_devices().await.expect_err("401");
        assert!(matches!(
            error,
            CoreError::AuthRequired {
                reason: AuthRequiredReason::TokenRejected
            }
        ));
        assert!(!core.session().has_token(), "401 必须清空内存 token");
        assert_eq!(
            core.sync_status(),
            crate::sync::SyncStatus::offline(),
            "401 后同步状态为 offline（note_net_error 停同步）"
        );
        let events = core.drain_events();
        assert!(
            events.iter().any(|event| matches!(
                event,
                Event::AuthRequired {
                    reason: AuthRequiredReason::TokenRejected
                }
            )),
            "401 必须投递 AuthRequired 事件：{events:?}"
        );
        // 其余设备管理端点同属一条出口：无 token 时本地快速失败（不发网络）。
        let before = transport.request_count();
        for error in [
            core.list_device_requests().await.expect_err("pending"),
            core.approve_device_request("dr1")
                .await
                .expect_err("approve"),
            core.reject_device_request("dr1").await.expect_err("reject"),
            core.rename_device("d1", "x").await.expect_err("rename"),
        ] {
            assert!(matches!(
                error,
                CoreError::AuthRequired {
                    reason: AuthRequiredReason::LoginRequired
                }
            ));
        }
        assert_eq!(transport.request_count(), before, "无 token 不发请求");
    }

    /// `send_typing`：body `{state:"start"|"stop"}`；无网络/无 token → Ok 不发请求；401 → AuthRequired。
    #[tokio::test]
    async fn send_typing_posts_state_and_is_best_effort() {
        // 未配置网络 → Ok 且不报错（typing 尽力而为）。
        let mut bare = start_core();
        bare.send_typing("c3", true)
            .await
            .expect("无网络 typing 不报错");

        // 已配置网络但未登录 → Ok 且不发请求。
        let mut anonymous = start_core();
        let transport = Arc::new(MemoryTransport::new());
        anonymous
            .install_transport(transport.clone() as Arc<dyn HttpTransport>)
            .expect("注入传输");
        anonymous
            .send_typing("c3", true)
            .await
            .expect("未登录 typing 不报错");
        assert_eq!(transport.request_count(), 0);

        let (mut core, transport, _) = start_registered().await;
        transport.respond_ok(serde_json::json!({}));
        core.send_typing("c3", true).await.expect("typing start");
        transport.respond_ok(serde_json::json!({}));
        core.send_typing("c3", false).await.expect("typing stop");
        let requests = transport.requests();
        let start = &requests[requests.len() - 2];
        let stop = &requests[requests.len() - 1];
        assert_eq!(start.url, format!("{ORIGIN}/conversations/c3/typing"));
        assert_eq!(
            request_body(start)["state"],
            "start",
            "协议 §4.7 / 服务端 typingPayload：body 为 {{state:\"start\"|\"stop\"}}"
        );
        assert_eq!(request_body(stop)["state"], "stop");
        assert!(start.has_bearer_auth());

        // 401 → 清 token + AuthRequired + Error 事件（UI 当非致命提示）。
        let _ = core.drain_events();
        transport.respond_error(401, codes::INVALID_TOKEN, "token 已失效");
        let error = core.send_typing("c3", true).await.expect_err("401");
        assert!(matches!(
            error,
            CoreError::AuthRequired {
                reason: AuthRequiredReason::TokenRejected
            }
        ));
        assert!(!core.session().has_token());
        let events = core.drain_events();
        assert!(events.iter().any(|event| matches!(
            event,
            Event::AuthRequired {
                reason: AuthRequiredReason::TokenRejected
            }
        )));
    }

    /// `retry_send`：failed 行重发同 `clientMsgId`（不新增行）；synced 行不联网；未知/非法 key 的本地错误。
    #[tokio::test]
    async fn retry_send_resends_failed_row_and_is_idempotent_after_settle() {
        let (mut core, transport, _) = start_registered().await;
        let mut upsert = ConversationUpsert::new("c3", ConversationType::DmAgent);
        upsert.last_seq = 1;
        core.upsert_conversation(&upsert).expect("登记会话");
        let _ = core.drain_events();

        // 第一次发送失败 → failed 行（clientMsgId=cmid-r1）。
        transport.respond_error(409, codes::IDEMPOTENCY_CONFLICT, "幂等键冲突");
        let error = core
            .send_message("c3", "你好", "cmid-r1")
            .await
            .expect_err("409");
        assert!(matches!(error, CoreError::Protocol { status: 409, .. }));
        let _ = core.drain_events();

        // retry_send 复用同键重发并结算（行数仍为 1，不新增行）。
        transport.respond_ok(serde_json::json!({
            "duplicate": false,
            "message": {
                "messageId": "m1",
                "conversationId": "c3",
                "seq": 1,
                "sender": {"kind": "account", "id": ACCOUNT},
                "text": "你好",
                "at": SERVER_TIME,
                "attachments": [],
                "mentions": []
            }
        }));
        let settled = core.retry_send("cmid-r1").await.expect("重试结算");
        assert_eq!(settled.state, crate::db::MessageState::Synced);
        assert_eq!(settled.message_id.as_deref(), Some("m1"));
        assert_eq!(settled.seq, 1);
        let requests = transport.requests();
        let retried = request_body(requests.last().expect("重试请求"));
        assert_eq!(retried["clientMsgId"], "cmid-r1", "重试必须复用同幂等键");
        assert_eq!(
            core.messages_page("c3", crate::db::MessageAnchor::Latest, 50)
                .expect("消息页")
                .messages
                .len(),
            1,
            "重试不得新增行"
        );

        // synced 行：不联网，直接返回本地行。
        let before = transport.request_count();
        let again = core.retry_send("cmid-r1").await.expect("已结算幂等");
        assert_eq!(again.state, crate::db::MessageState::Synced);
        assert_eq!(
            transport.request_count(),
            before,
            "synced 行 retry_send 不得联网"
        );

        // 未知 key → 404 not_found（不联网）；非法 key → 400 invalid_client_msg_id。
        let error = core.retry_send("cmid-missing").await.expect_err("未知 key");
        match error {
            CoreError::Protocol { status, code, .. } => {
                assert_eq!((status, code.as_str()), (404, codes::NOT_FOUND))
            }
            other => panic!("期望 404 not_found，实际 {other:?}"),
        }
        let error = core.retry_send("bad id!").await.expect_err("非法 key");
        assert!(matches!(
            error,
            CoreError::Protocol {
                status: 400,
                ref code,
                ..
            } if code == codes::INVALID_CLIENT_MSG_ID
        ));
        assert_eq!(transport.request_count(), before, "本地错误不得联网");
    }

    /// `send_message_with_reply`：本地存在且同会话 → 请求带 `replyTo{messageId,seq}`；
    /// 不存在/跨会话 → 400 `invalid_reply`（不发网络、不落乐观行）；`send_message` 仍不带 `replyTo`。
    #[tokio::test]
    async fn send_message_with_reply_attaches_reply_to_or_rejects_locally() {
        let (mut core, transport, _) = start_registered().await;
        for (id, last_seq) in [("c3", 1_i64), ("c4", 1_i64)] {
            let mut upsert = ConversationUpsert::new(id, ConversationType::DmAgent);
            upsert.last_seq = last_seq;
            core.upsert_conversation(&upsert).expect("登记会话");
        }
        let _ = core.drain_events();
        let message: crate::protocol::types::Message = serde_json::from_value(serde_json::json!({
            "messageId": "m1",
            "conversationId": "c3",
            "seq": 1,
            "sender": {"kind": "account", "id": ACCOUNT},
            "text": "第一条",
            "at": SERVER_TIME,
            "attachments": [],
            "mentions": []
        }))
        .expect("消息 DTO");
        core.apply_sync_event(crate::sync::SyncEvent::MessageAppended {
            conversation_id: "c3".to_owned(),
            message,
            replay: false,
        })
        .expect("落库 m1");
        let _ = core.drain_events();

        // 1) 本地存在且同会话 → 请求体带 replyTo{messageId:"m1", seq:1}。
        transport.respond_ok(serde_json::json!({
            "duplicate": false,
            "message": {
                "messageId": "m2",
                "conversationId": "c3",
                "seq": 2,
                "sender": {"kind": "account", "id": ACCOUNT},
                "text": "回复你",
                "at": SERVER_TIME,
                "attachments": [],
                "mentions": [],
                "replyTo": {"messageId": "m1", "seq": 1}
            }
        }));
        let settled = core
            .send_message_with_reply("c3", "回复你", "cmid-reply-1", Some("m1"))
            .await
            .expect("带引用发送");
        assert_eq!(settled.message_id.as_deref(), Some("m2"));
        assert_eq!(settled.reply_to_id.as_deref(), Some("m1"));
        let sent = request_body(transport.last_request().as_ref().expect("请求"));
        assert_eq!(sent["replyTo"]["messageId"], "m1");
        assert_eq!(sent["replyTo"]["seq"], 1);

        // 2) 目标不存在 → 本地 400 invalid_reply（不联网、不建乐观行）。
        let before = transport.request_count();
        let rows_before = core
            .messages_page("c3", crate::db::MessageAnchor::Latest, 50)
            .expect("消息页")
            .messages
            .len();
        let error = core
            .send_message_with_reply("c3", "引用不存在", "cmid-reply-2", Some("m999"))
            .await
            .expect_err("目标不存在");
        match error {
            CoreError::Protocol { status, code, .. } => {
                assert_eq!((status, code.as_str()), (400, codes::INVALID_REPLY))
            }
            other => panic!("期望 400 invalid_reply，实际 {other:?}"),
        }
        assert_eq!(transport.request_count(), before, "invalid_reply 不得联网");
        assert_eq!(
            core.messages_page("c3", crate::db::MessageAnchor::Latest, 50)
                .expect("消息页")
                .messages
                .len(),
            rows_before,
            "invalid_reply 不得落乐观行"
        );

        // 3) 目标在别的会话 → 同样 400 invalid_reply（草案 §4.2：须同会话）。
        let cross: crate::protocol::types::Message = serde_json::from_value(serde_json::json!({
            "messageId": "m9",
            "conversationId": "c4",
            "seq": 1,
            "sender": {"kind": "account", "id": ACCOUNT},
            "text": "别的会话",
            "at": SERVER_TIME,
            "attachments": [],
            "mentions": []
        }))
        .expect("消息 DTO");
        core.apply_sync_event(crate::sync::SyncEvent::MessageAppended {
            conversation_id: "c4".to_owned(),
            message: cross,
            replay: false,
        })
        .expect("落库 m9");
        let error = core
            .send_message_with_reply("c3", "跨会话引用", "cmid-reply-3", Some("m9"))
            .await
            .expect_err("跨会话");
        assert!(matches!(
            error,
            CoreError::Protocol {
                status: 400,
                ref code,
                ..
            } if code == codes::INVALID_REPLY
        ));

        // 4) 普通 send_message 仍不带 replyTo（签名/语义不变）。
        transport.respond_ok(serde_json::json!({
            "duplicate": false,
            "message": {
                "messageId": "m3",
                "conversationId": "c3",
                "seq": 3,
                "sender": {"kind": "account", "id": ACCOUNT},
                "text": "普通消息",
                "at": SERVER_TIME,
                "attachments": [],
                "mentions": []
            }
        }));
        core.send_message("c3", "普通消息", "cmid-plain-1")
            .await
            .expect("普通发送");
        let plain = request_body(transport.last_request().as_ref().expect("请求"));
        assert!(
            plain.get("replyTo").is_none(),
            "send_message 不得携带 replyTo"
        );
    }

    /// `conversation_read_seq`：无游标 → 0；`report_read` 推进后可见；未登记会话 → 0。
    #[tokio::test]
    async fn conversation_read_seq_tracks_local_cursor() {
        let (mut core, transport, _) = start_registered().await;
        let mut upsert = ConversationUpsert::new("c3", ConversationType::DmAgent);
        upsert.last_seq = 10;
        core.upsert_conversation(&upsert).expect("登记会话");
        assert_eq!(
            core.conversation_read_seq("c3").expect("读游标"),
            0,
            "无游标记录 → 0"
        );
        transport.respond_ok(serde_json::json!({
            "conversationId": "c3",
            "readSeq": 7,
            "lastSeq": 10,
            "unread": 3
        }));
        core.report_read("c3", 7).await.expect("上报已读");
        assert_eq!(
            core.conversation_read_seq("c3").expect("读游标"),
            7,
            "report_read 后 read_seq 可见（M2-b ConversationSummary.readSeq）"
        );
        assert_eq!(
            core.conversation_read_seq("c404").expect("未知会话"),
            0,
            "未登记会话按 0 返回（不报错）"
        );
    }

    /// `login_password` 换服：meta `serverOrigin` 与当前 base_url 不一致 → `DeviceNotRegistered`
    /// （不联网、不删 meta/密钥）；同 origin 行为不变（ffi-contract §3.3.5）。
    #[tokio::test]
    async fn login_password_on_other_origin_returns_device_not_registered() {
        let (mut core, transport, key_store) = start_registered().await;
        let _ = core.drain_events();
        assert!(core.stored_identity().expect("读身份").is_some());

        // 换服：清 token，meta 仍记录旧 origin；注入同一 mock 传输以免真实联网。
        core.configure_server("http://127.0.0.1:8800")
            .expect("切服");
        core.install_transport(transport.clone() as Arc<dyn HttpTransport>)
            .expect("注入传输");
        assert_eq!(
            core.stored_server_origin().expect("origin").as_deref(),
            Some(ORIGIN),
            "meta.serverOrigin 仍是旧服"
        );
        let before = transport.request_count();
        let outcome = core
            .login_password(ACCOUNT, PASSWORD)
            .await
            .expect("换服密码登录结果");
        assert_eq!(
            outcome,
            LoginOutcome::DeviceNotRegistered,
            "换服后旧身份不适用：应得 DeviceNotRegistered 而非 invalid_credentials"
        );
        assert_eq!(transport.request_count(), before, "换服短路不得联网");
        assert_eq!(key_store.len(), 1, "换服不删设备密钥");
        assert!(
            core.stored_identity().expect("读身份").is_some(),
            "换服不删 meta（切回原服仍可用）"
        );

        // 切回原 origin + 重新登录：与现状一致（挑战 + 密码登录）。
        core.configure_server(ORIGIN).expect("切回原服");
        core.install_transport(transport.clone() as Arc<dyn HttpTransport>)
            .expect("注入传输");
        transport.respond_ok(challenge_response());
        transport.respond_ok(serde_json::json!({
            "accountId": ACCOUNT,
            "deviceId": "d1",
            "role": "app",
            "token": TOKEN_2,
            "account": {"accountId": ACCOUNT, "nickname": "新用户"},
            "serverTime": SERVER_TIME
        }));
        let outcome = core
            .login_password(ACCOUNT, PASSWORD)
            .await
            .expect("同源密码登录");
        assert!(matches!(outcome, LoginOutcome::Authenticated(_)));
        assert_eq!(core.session().token().as_deref(), Some(TOKEN_2));
    }

    /// `stored_server_origin`：注册后 = `serverOrigin`；未注册/wipe 后为 `None`。
    #[tokio::test]
    async fn stored_server_origin_reports_persisted_origin() {
        let fresh = start_core();
        assert_eq!(fresh.stored_server_origin().expect("origin"), None);

        let (mut core, _transport, _) = start_registered().await;
        assert_eq!(
            core.stored_server_origin().expect("origin").as_deref(),
            Some(ORIGIN)
        );
        // 切换服务端只改 config/清 token，不改 meta（换服短路由 meta 与当前 base_url 比较）。
        core.configure_server("http://127.0.0.1:8800")
            .expect("切服");
        assert_eq!(
            core.stored_server_origin().expect("origin").as_deref(),
            Some(ORIGIN)
        );
    }
    // -----------------------------------------------------------------
    // 本人资料更新（PATCH /auth/me；2026-12-19）
    // -----------------------------------------------------------------

    #[tokio::test]
    async fn update_profile_patches_nickname_and_avatar_then_caches_response() {
        let (mut core, transport, _) = start_registered().await;
        let _ = core.drain_events();
        let initial = core
            .account_profile()
            .cloned()
            .expect("注册成功后缓存本人资料");
        assert_eq!(initial.account_id, ACCOUNT);
        assert_eq!(initial.nickname, "新用户");
        assert_eq!(initial.avatar, "");

        transport.respond_ok(serde_json::json!({
            "ok": true,
            "account": {
                "accountId": ACCOUNT,
                "nickname": "阿岚新名",
                "avatar": "data:image/png;base64,AAAA",
                "createdAt": SERVER_TIME,
            }
        }));
        let profile = core
            .update_profile(Some("阿岚新名"), Some("data:image/png;base64,AAAA"))
            .await
            .expect("更新本人资料");
        assert_eq!(profile.account_id, ACCOUNT);
        assert_eq!(profile.nickname, "阿岚新名");
        assert_eq!(profile.avatar, "data:image/png;base64,AAAA");
        assert_eq!(profile.created_at, SERVER_TIME);
        assert_eq!(
            core.account_profile(),
            Some(&profile),
            "成功即更新本地内存 AccountProfile"
        );

        let request = transport.last_request().expect("update profile request");
        assert_eq!(request.method, crate::net::HttpMethod::Patch);
        assert_eq!(request.url, format!("{ORIGIN}/auth/me"));
        assert!(request.has_bearer_auth());
        let body: serde_json::Value =
            serde_json::from_slice(request.body.as_deref().expect("body")).expect("json");
        assert_eq!(body["nickname"], "阿岚新名");
        assert_eq!(body["avatar"], "data:image/png;base64,AAAA");
        assert_eq!(body.as_object().expect("object").len(), 2);

        // 只改头像（空串 = 清空）：body 不带 nickname 键；返回资料以服务端为准。
        transport.respond_ok(serde_json::json!({
            "ok": true,
            "account": {
                "accountId": ACCOUNT,
                "nickname": "阿岚新名",
                "avatar": "",
                "createdAt": SERVER_TIME,
            }
        }));
        let cleared = core.update_profile(None, Some("")).await.expect("清空头像");
        assert_eq!(cleared.nickname, "阿岚新名");
        assert_eq!(cleared.avatar, "");
        assert_eq!(core.account_profile(), Some(&cleared));
        let request = transport.last_request().expect("clear avatar request");
        let body: serde_json::Value =
            serde_json::from_slice(request.body.as_deref().expect("body")).expect("json");
        assert_eq!(body["avatar"], "");
        assert!(
            body.get("nickname").is_none(),
            "只改 avatar 时不得发送 nickname：{body}"
        );
    }

    #[tokio::test]
    async fn update_profile_errors_and_empty_patch_leave_cached_profile_unchanged() {
        let (mut core, transport, _) = start_registered().await;
        let _ = core.drain_events();
        let before = core.account_profile().cloned().expect("初始资料");

        // 两字段都没给：本地 invalid_request，不联网、不改缓存。
        let requests_before = transport.request_count();
        let error = core.update_profile(None, None).await.expect_err("空 patch");
        assert_eq!(error.code(), Some(codes::INVALID_REQUEST));
        assert_eq!(
            transport.request_count(),
            requests_before,
            "本地校验失败不得联网"
        );
        assert_eq!(core.account_profile().cloned(), Some(before.clone()));

        // 服务端 400：透传 code/message，不更改本地资料。
        transport.respond_error(400, codes::INVALID_NICKNAME, "昵称不合法");
        let error = core
            .update_profile(Some("x"), Some("data:image/png;base64,AAAA"))
            .await
            .expect_err("400");
        match error {
            CoreError::Protocol {
                status,
                code,
                message,
                ..
            } => {
                assert_eq!(status, 400);
                assert_eq!(code, codes::INVALID_NICKNAME);
                assert_eq!(message, "昵称不合法");
            }
            other => panic!("期望 Protocol 400，实际 {other:?}"),
        }
        assert_eq!(
            core.account_profile().cloned(),
            Some(before.clone()),
            "失败不得改本地 AccountProfile"
        );

        // 401 走统一 AuthRequired 出口（清 token），但同样不得改写已缓存的本人资料。
        transport.respond_error(401, codes::INVALID_TOKEN, "token 已失效");
        let error = core
            .update_profile(Some("仍未成功"), None)
            .await
            .expect_err("401");
        assert!(matches!(
            error,
            CoreError::AuthRequired {
                reason: AuthRequiredReason::TokenRejected
            }
        ));
        assert!(!core.session().has_token());
        assert_eq!(core.account_profile().cloned(), Some(before));
    }

    #[tokio::test]
    async fn refresh_sync_doc_account_updates_cached_profile() {
        let (mut core, transport, _) = start_registered().await;
        let _ = core.drain_events();
        transport.respond_ok(serde_json::json!({
            "rev": 601,
            "doc": {
                "rev": 601,
                "account": {
                    "accountId": ACCOUNT,
                    "nickname": "另一台设备改的名",
                    "avatar": "data:image/png;base64,BBBB",
                    "createdAt": SERVER_TIME,
                },
                "conversations": [],
                "cursors": []
            }
        }));
        assert_eq!(core.refresh_sync().await.expect("refresh sync"), 601);
        let profile = core.account_profile().expect("sync doc 带 account");
        assert_eq!(profile.nickname, "另一台设备改的名");
        assert_eq!(profile.avatar, "data:image/png;base64,BBBB");
        assert_eq!(profile.created_at, SERVER_TIME);
    }

    #[tokio::test]
    async fn refresh_sync_ignores_account_snapshot_for_another_account() {
        let (mut core, transport, _) = start_registered().await;
        let _ = core.drain_events();
        let before = core.account_profile().cloned();
        transport.respond_ok(serde_json::json!({
            "rev": 602,
            "doc": {
                "rev": 602,
                "account": {
                    "accountId": "acc0000000002",
                    "nickname": "别的账号",
                    "avatar": "",
                    "createdAt": SERVER_TIME,
                },
                "conversations": [],
                "cursors": []
            }
        }));
        assert_eq!(core.refresh_sync().await.expect("refresh sync"), 602);
        assert_eq!(
            core.account_profile().cloned(),
            before,
            "不匹配当前 accountId 的快照必须忽略"
        );
    }
    // -----------------------------------------------------------------
    // 自有 agent 头像（PATCH /agents/{id} 的 avatar；2026-12-19）
    // -----------------------------------------------------------------

    #[tokio::test]
    async fn update_agent_avatar_only_patches_avatar_and_returns_updated_summary() {
        let (mut core, transport, _) = start_registered().await;
        let _ = core.drain_events();
        transport.respond_ok(serde_json::json!({
            "ok": true,
            "agent": {
                "agentId": "a1",
                "ownerAccountId": "acc0000000001",
                "name": "旧助手",
                "avatar": "data:image/png;base64,AAAA",
                "visibility": "private",
                "createdAt": SERVER_TIME,
                "deletedAt": null,
                "online": false,
                "attachment": null
            }
        }));
        let summary = core
            .update_agent("a1", None, Some("data:image/png;base64,AAAA"), None)
            .await
            .expect("只改头像");
        assert_eq!(summary.agent_id, "a1");
        assert_eq!(summary.name, "旧助手");
        assert_eq!(summary.avatar, "data:image/png;base64,AAAA");
        let request = transport.last_request().expect("avatar request");
        assert_eq!(request.method, crate::net::HttpMethod::Patch);
        assert_eq!(request.url, format!("{ORIGIN}/agents/a1"));
        assert!(request.has_bearer_auth());
        let body: serde_json::Value =
            serde_json::from_slice(request.body.as_deref().expect("body")).expect("json");
        assert_eq!(body["avatar"], "data:image/png;base64,AAAA");
        assert!(
            body.get("name").is_none(),
            "avatar-only 不得带 name：{body}"
        );
        assert!(
            body.get("visibility").is_none(),
            "avatar-only 不得带 visibility：{body}"
        );

        // Some("") = 清空，原样上送空串（不在本地拦截）；摘要使用服务端返回。
        transport.respond_ok(serde_json::json!({
            "ok": true,
            "agent": {
                "agentId": "a1",
                "ownerAccountId": "acc0000000001",
                "name": "旧助手",
                "avatar": "",
                "visibility": "private",
                "createdAt": SERVER_TIME,
                "deletedAt": null,
                "online": false,
                "attachment": null
            }
        }));
        let cleared = core
            .update_agent("a1", None, Some(""), None)
            .await
            .expect("清空头像");
        assert_eq!(cleared.avatar, "");
        let request = transport.last_request().expect("clear avatar request");
        let body: serde_json::Value =
            serde_json::from_slice(request.body.as_deref().expect("body")).expect("json");
        assert_eq!(body["avatar"], "");
        assert!(body.get("name").is_none());
        assert!(body.get("visibility").is_none());

        // avatar=None 且 name/visibility 也 None：仍按“至少一项”本地 400，不联网。
        let count = transport.request_count();
        let error = core
            .update_agent("a1", None, None, None)
            .await
            .expect_err("nothing to update");
        assert_eq!(error.code(), Some(codes::INVALID_REQUEST));
        assert_eq!(transport.request_count(), count);
    }
    fn context_message(
        id: &str,
        seq: i64,
        sender_kind: &str,
        reply: Option<(&str, i64)>,
    ) -> serde_json::Value {
        let mut value = serde_json::json!({
            "messageId": id,
            "conversationId": "c1",
            "seq": seq,
            "sender": if sender_kind == "system" { serde_json::json!({"kind":"system"}) } else { serde_json::json!({"kind": sender_kind, "id": ACCOUNT}) },
            "text": format!("text-{id}"),
            "at": SERVER_TIME + seq,
            "attachments": [],
            "mentions": []
        });
        if let Some((target, target_seq)) = reply {
            value["replyTo"] = serde_json::json!({"messageId": target, "seq": target_seq});
        }
        value
    }

    fn context_page(messages: Vec<serde_json::Value>) -> serde_json::Value {
        serde_json::json!({
            "conversationId": "c1",
            "messages": messages,
            "hasMore": false,
            "lastSeq": 3,
        })
    }

    #[tokio::test]
    async fn conversation_preference_pin_mute_events_and_semantics() {
        let (mut core, _transport, _) = start_registered().await;
        for id in ["c1", "c2", "c3"] {
            core.upsert_conversation(&ConversationUpsert::new(id, ConversationType::DmAgent))
                .expect("登记会话");
        }
        let _ = core.drain_events();

        core.set_conversation_pinned("c1", true, 100)
            .expect("pin c1");
        let events = core.drain_events();
        assert!(
            matches!(events.first(), Some(Event::ConversationPreferenceChanged { conversation_id, pinned_at: Some(100), muted: false, .. }) if conversation_id == "c1")
        );
        assert!(matches!(
            events.get(1),
            Some(Event::ConversationsChanged { count: 3 })
        ));
        // 幂等 pin：不 bump，仍发 pref→changed。
        core.set_conversation_pinned("c1", true, 999)
            .expect("idempotent pin");
        let events = core.drain_events();
        assert!(matches!(
            events.first(),
            Some(Event::ConversationPreferenceChanged {
                pinned_at: Some(100),
                ..
            })
        ));
        assert_eq!(
            core.conversations(false, 10)
                .unwrap()
                .iter()
                .find(|c| c.conversation_id == "c1")
                .unwrap()
                .pinned_at,
            Some(100)
        );
        // 新 pin：max+1（即使 at_ms 更小）严格最前。
        core.set_conversation_pinned("c2", true, 1).expect("pin c2");
        assert_eq!(
            core.conversations(false, 10)
                .unwrap()
                .iter()
                .find(|c| c.conversation_id == "c2")
                .unwrap()
                .pinned_at,
            Some(101)
        );
        let order: Vec<String> = core
            .conversations(false, 10)
            .unwrap()
            .into_iter()
            .map(|c| c.conversation_id)
            .collect();
        assert_eq!(order, vec!["c2", "c1", "c3"]);
        let _ = core.drain_events();
        // hidden 的 pinned 也参与全局 max。
        core.hide_conversation("c1", 777).expect("hide c1");
        let _ = core.drain_events();
        core.set_conversation_pinned("c3", true, 1).expect("pin c3");
        assert_eq!(
            core.conversations(true, 10)
                .unwrap()
                .iter()
                .find(|c| c.conversation_id == "c3")
                .unwrap()
                .pinned_at,
            Some(102)
        );
        let _ = core.drain_events();
        // unpin c2：保留 hidden c1 的 pin 不越 hidden 分区。
        core.set_conversation_pinned("c2", false, 0)
            .expect("unpin c2");
        let after_unpin = core.drain_events();
        assert!(matches!(
            after_unpin.first(),
            Some(Event::ConversationPreferenceChanged {
                pinned_at: None,
                ..
            })
        ));
        let c2 = core
            .conversations(false, 10)
            .unwrap()
            .into_iter()
            .find(|c| c.conversation_id == "c2")
            .unwrap();
        assert_eq!(c2.pinned_at, None);
        assert!(!c2.muted);
        let visible: Vec<String> = core
            .conversations(false, 10)
            .unwrap()
            .into_iter()
            .map(|c| c.conversation_id)
            .collect();
        assert_eq!(visible, vec!["c3", "c2"]);

        // mute：只改 muted；幂等同值也发 pref→changed；pref 先于 changed。
        core.set_conversation_muted("c2", true).expect("mute c2");
        let events = core.drain_events();
        assert!(
            matches!(events.first(), Some(Event::ConversationPreferenceChanged { conversation_id, pinned_at: None, muted: true, .. }) if conversation_id == "c2")
        );
        assert!(matches!(
            events.get(1),
            Some(Event::ConversationsChanged { count: 2 })
        ));
        let c2 = core
            .conversations(false, 10)
            .unwrap()
            .into_iter()
            .find(|c| c.conversation_id == "c2")
            .unwrap();
        assert!(c2.muted);
        assert_eq!(c2.unread_count, 0);
        core.set_conversation_muted("c2", true)
            .expect("idempotent mute");
        let events = core.drain_events();
        assert!(matches!(
            events.first(),
            Some(Event::ConversationPreferenceChanged { muted: true, .. })
        ));
        assert!(
            events
                .iter()
                .any(|e| matches!(e, Event::ConversationsChanged { count: 2 }))
        );

        // PodSystem / 不存在会话：NotFound，不能改任何本地状态。
        assert!(core.set_conversation_pinned("pod_system", true, 1).is_err());
        assert!(core.set_conversation_muted("pod_system", true).is_err());
        assert!(core.set_conversation_pinned("c404", true, 1).is_err());
        let _ = core.drain_events();
    }

    #[tokio::test]
    async fn reply_pointer_h4_rejects_system_and_retry_keeps_pointer_after_target_removed() {
        let (mut core, transport, _) = start_registered().await;
        let mut upsert = ConversationUpsert::new("c3", ConversationType::DmAgent);
        upsert.last_seq = 3;
        core.upsert_conversation(&upsert).expect("登记 c3");
        for value in [
            serde_json::json!({"messageId":"m1","conversationId":"c3","seq":1,"sender":{"kind":"account","id":ACCOUNT},"text":"target","at":SERVER_TIME,"attachments":[],"mentions":[]}),
            serde_json::json!({"messageId":"m2","conversationId":"c3","seq":2,"sender":{"kind":"system"},"text":"system","at":SERVER_TIME + 1,"attachments":[],"mentions":[]}),
        ] {
            let message: crate::protocol::types::Message =
                serde_json::from_value(value).expect("DTO");
            core.apply_sync_event(crate::sync::SyncEvent::MessageAppended {
                conversation_id: "c3".to_owned(),
                message,
                replay: false,
            })
            .expect("seed");
        }
        let _ = core.drain_events();
        // H-4: SYSTEM target 拒绝，零网络、零新行。
        let requests_before = transport.request_count();
        let page_before = core
            .messages_page("c3", crate::db::MessageAnchor::Latest, 50)
            .unwrap()
            .messages
            .len();
        let error = core
            .send_message_with_reply("c3", "quoted system", "cmid-sys", Some("m2"))
            .await
            .expect_err("system target");
        assert_eq!(error.code(), Some(codes::INVALID_REPLY));
        assert_eq!(transport.request_count(), requests_before);
        assert_eq!(
            core.messages_page("c3", crate::db::MessageAnchor::Latest, 50)
                .unwrap()
                .messages
                .len(),
            page_before
        );

        // 新发引用：消息/outbox 落 reply seq；请求带同一 pointer；失败保留 failed row。
        transport.respond_error(500, "internal", "boom");
        let error = core
            .send_message_with_reply("c3", "reply", "cmid-reply-fail", Some("m1"))
            .await
            .expect_err("500");
        assert!(matches!(error, CoreError::Protocol { status: 500, .. }));
        let body = request_body(transport.last_request().as_ref().expect("send request"));
        assert_eq!(body["replyTo"]["messageId"], "m1");
        assert_eq!(body["replyTo"]["seq"], 1);
        let row = core
            .messages_page("c3", crate::db::MessageAnchor::Latest, 50)
            .unwrap()
            .messages
            .into_iter()
            .find(|m| m.client_msg_id.as_deref() == Some("cmid-reply-fail"))
            .expect("failed row");
        assert_eq!(row.reply_to_id.as_deref(), Some("m1"));
        assert_eq!(row.reply_to_seq, Some(1));
        assert_eq!(row.state, db::MessageState::Failed);
        let _ = core.drain_events();
        // 目标被清后 retry 仍使用 row 的同一 pointer（服务端 400 invalid_reply，不静默降级）。
        core.test_delete_message_by_message_id("m1");
        transport.respond_error(400, "invalid_reply", "gone");
        let error = core
            .retry_send("cmid-reply-fail")
            .await
            .expect_err("target gone");
        assert_eq!(error.code(), Some(codes::INVALID_REPLY));
        let retried = request_body(transport.last_request().as_ref().expect("retry request"));
        assert_eq!(retried["replyTo"]["messageId"], "m1");
        assert_eq!(retried["replyTo"]["seq"], 1);
        let row = core
            .messages_page("c3", crate::db::MessageAnchor::Latest, 50)
            .unwrap()
            .messages
            .into_iter()
            .find(|m| m.client_msg_id.as_deref() == Some("cmid-reply-fail"))
            .expect("failed row after retry");
        assert_eq!(row.reply_to_seq, Some(1));
        assert_eq!(row.state, db::MessageState::Failed);
    }

    #[tokio::test]
    async fn reply_legacy_null_seq_is_resolved_or_invalid_without_silent_drop() {
        let (mut core, transport, _) = start_registered().await;
        let mut upsert = ConversationUpsert::new("c3", ConversationType::DmAgent);
        upsert.last_seq = 1;
        core.upsert_conversation(&upsert).expect("登记 c3");
        let message: crate::protocol::types::Message = serde_json::from_value(serde_json::json!({
            "messageId":"m1","conversationId":"c3","seq":1,"sender":{"kind":"account","id":ACCOUNT},"text":"target","at":SERVER_TIME,"attachments":[],"mentions":[]
        }))
        .expect("DTO");
        core.apply_sync_event(crate::sync::SyncEvent::MessageAppended {
            conversation_id: "c3".to_owned(),
            message,
            replay: false,
        })
        .expect("seed");
        let _ = core.drain_events();
        transport.respond_error(500, "internal", "boom");
        core.send_message_with_reply("c3", "legacy reply", "cmid-legacy", Some("m1"))
            .await
            .expect_err("fail first");
        let _ = core.drain_events();
        core.test_clear_reply_seq("cmid-legacy");
        // 本地目标仍在 → legacy 仅内存补 seq，请求带 replyTo。
        transport.respond_ok(serde_json::json!({"duplicate":false,"message":{"messageId":"m2","conversationId":"c3","seq":2,"sender":{"kind":"account","id":ACCOUNT},"text":"legacy reply","at":SERVER_TIME,"attachments":[],"mentions":[],"replyTo":{"messageId":"m1","seq":1}}}));
        let settled = core.retry_send("cmid-legacy").await.expect("legacy retry");
        assert_eq!(settled.reply_to_seq, Some(1));
        let body = request_body(
            transport
                .last_request()
                .as_ref()
                .expect("legacy retry request"),
        );
        assert_eq!(body["replyTo"]["seq"], 1);
        // legacy seq NULL + target 消失 → invalid_reply，且 failed 行不得被提前改成 pending。
        let _ = core.drain_events();
        transport.respond_error(500, "internal", "boom");
        core.send_message_with_reply("c3", "legacy bad", "cmid-legacy-bad", Some("m1"))
            .await
            .expect_err("fail bad legacy");
        let _ = core.drain_events();
        core.test_clear_reply_seq("cmid-legacy-bad");
        core.test_delete_message_by_message_id("m1");
        let before = transport.request_count();
        let error = core
            .retry_send("cmid-legacy-bad")
            .await
            .expect_err("legacy target gone");
        assert_eq!(error.code(), Some(codes::INVALID_REPLY));
        assert_eq!(transport.request_count(), before);
        let bad = core
            .messages_page("c3", crate::db::MessageAnchor::Latest, 50)
            .unwrap()
            .messages
            .into_iter()
            .find(|m| m.client_msg_id.as_deref() == Some("cmid-legacy-bad"))
            .expect("bad legacy row");
        assert_eq!(
            bad.state,
            db::MessageState::Failed,
            "invalid legacy must not leave pending"
        );
    }

    #[tokio::test]
    async fn read_message_context_two_requests_and_transient_contract() {
        let (mut core, transport, _) = start_registered().await;
        core.upsert_conversation(&ConversationUpsert::new("c1", ConversationType::DmAgent))
            .expect("c1");
        let _ = core.drain_events();
        let _ = transport.take_requests();
        transport.respond_ok(context_page(vec![
            context_message("m1", 1, "account", None),
            context_message("m2", 2, "agent", Some(("m1", 1))),
        ]));
        transport.respond_ok(context_page(vec![context_message(
            "m3", 3, "account", None,
        )]));
        let handle = core
            .begin_message_context("c1", "m2", 2, 50)
            .expect("begin");
        let outcome = handle.fetch().await;
        let window = core
            .finish_message_context(&handle, outcome)
            .expect("finish");
        assert!(window.target_found);
        assert!(window.after_loaded);
        assert_eq!(window.after_error_code, None);
        assert_eq!(
            window.messages.iter().map(|m| m.seq).collect::<Vec<_>>(),
            vec![1, 2, 3]
        );
        let target = window.messages.iter().find(|m| m.seq == 2).unwrap();
        assert_eq!(target.reply_to_id.as_deref(), Some("m1"));
        assert_eq!(target.reply_to_seq, Some(1));
        assert!(!target.is_mine);
        let requests = transport.requests();
        assert_eq!(requests.len(), 2, "before+after exactly 2 requests");
        assert!(
            requests[0].url.contains("beforeSeq=3"),
            "url={}",
            requests[0].url
        );
        assert!(
            requests[1].url.contains("afterSeq=2"),
            "url={}",
            requests[1].url
        );
        assert!(requests[0].url.contains("limit=50"));
        assert!(
            core.drain_events().is_empty(),
            "success context emits no event"
        );
        assert!(
            core.messages_page("c1", crate::db::MessageAnchor::Latest, 50)
                .unwrap()
                .messages
                .is_empty(),
            "context must not write DB"
        );
    }

    #[tokio::test]
    async fn read_message_context_target_missing_and_after_partial() {
        let (mut core, transport, _) = start_registered().await;
        let _ = core.drain_events();
        let _ = transport.take_requests();
        transport.respond_ok(context_page(vec![context_message(
            "m1", 1, "account", None,
        )]));
        let handle = core
            .begin_message_context("c1", "m2", 2, 50)
            .expect("begin missing");
        let outcome = handle.fetch().await;
        let window = core
            .finish_message_context(&handle, outcome)
            .expect("finish missing");
        assert!(!window.target_found);
        assert!(window.messages.is_empty());
        assert!(!window.after_loaded);
        assert_eq!(
            transport.request_count(),
            1,
            "target missing must not send after"
        );
        assert!(core.drain_events().is_empty());

        transport.respond_ok(context_page(vec![
            context_message("m1", 1, "account", None),
            context_message("m2", 2, "agent", None),
        ]));
        transport.respond_error(500, "internal", "boom");
        let handle = core
            .begin_message_context("c1", "m2", 2, 50)
            .expect("begin partial");
        let outcome = handle.fetch().await;
        let window = core
            .finish_message_context(&handle, outcome)
            .expect("finish partial");
        assert!(window.target_found);
        assert!(!window.after_loaded);
        assert_eq!(
            window.messages.iter().map(|m| m.seq).collect::<Vec<_>>(),
            vec![1, 2]
        );
        assert_eq!(window.after_error_code.as_deref(), Some("internal"));
        assert!(
            core.drain_events().is_empty(),
            "non-auth after failure must emit no event"
        );
        // input guards
        assert!(core.begin_message_context("c1", "m2", 0, 50).is_err());
        assert!(
            core.begin_message_context("c1", "m2", i64::MAX, 50)
                .is_err()
        );
        assert!(core.begin_message_context("c1", "m2", 2, 0).is_err());
        assert!(core.begin_message_context("c1", "", 2, 50).is_err());
    }

    #[tokio::test]
    async fn read_message_context_auth_required_before_and_after() {
        for after in [false, true] {
            let (mut core, transport, _) = start_registered().await;
            let _ = core.drain_events();
            if after {
                transport.respond_ok(context_page(vec![
                    context_message("m1", 1, "account", None),
                    context_message("m2", 2, "agent", None),
                ]));
            }
            transport.respond_error(401, "invalid_token", "token 已失效");
            let handle = core
                .begin_message_context("c1", "m2", 2, 50)
                .expect("begin");
            let outcome = handle.fetch().await;
            let error = core
                .finish_message_context(&handle, outcome)
                .expect_err("401 must Err");
            assert!(matches!(
                error,
                CoreError::AuthRequired {
                    reason: AuthRequiredReason::TokenRejected
                }
            ));
            assert!(!core.session().has_token(), "401 must clear token");
            let events = core.drain_events();
            assert!(
                events
                    .iter()
                    .any(|e| matches!(e, Event::AuthRequired { .. })),
                "401 must emit AuthRequired"
            );
            assert!(
                !events.iter().any(|e| matches!(e, Event::Error { .. })),
                "auth context does not emit generic Error"
            );
        }
    }

    #[tokio::test]
    async fn read_message_context_generation_stale_discards_and_does_not_emit_auth() {
        let (mut core, transport, _) = start_registered().await;
        let _ = core.drain_events();
        transport.respond_error(401, "invalid_token", "token 已失效");
        let handle = core
            .begin_message_context("c1", "m2", 2, 50)
            .expect("begin");
        core.session().clear();
        let outcome = handle.fetch().await;
        let error = core
            .finish_message_context(&handle, outcome)
            .expect_err("stale");
        assert!(matches!(error, CoreError::Cancelled));
        let events = core.drain_events();
        assert!(
            !events
                .iter()
                .any(|e| matches!(e, Event::AuthRequired { .. })),
            "stale generation must not emit AuthRequired"
        );
    }
}
