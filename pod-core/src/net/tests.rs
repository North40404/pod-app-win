//! `net` 单元测试：mock transport 下的请求构造、错误映射、token 生命周期（不联网）。

use std::sync::Arc;

use super::auth::AuthSession;
use super::client::{ApiClient, MessageAnchor, RecoverParams, normalize_base_url};
use super::dto::{
    DeviceRegistration, DeviceRequestApproveRequest, DeviceRequestCreateRequest,
    DeviceRequestRejectRequest, RecoverRequest, RecoveryProof, RegisterRequest,
};
use super::percent_encode_utf8;
use super::transport::{HttpMethod, HttpRequest, HttpResponse, HttpTransport, MemoryTransport};
use crate::crypto::{
    DeviceKey, Ed25519Signature, RecoverySeed, SIGNATURE_BASE64URL_LEN, TokenRecord,
    build_approve_device_message, build_device_request_message, build_login_message_with_role,
    build_password_login_message, build_recover_message, build_recovery_proof_message,
    canonical_roles, parse_public_key_base64url, password_sha256_hex, verify,
    verify_recovery_signature,
};
use crate::error::{AuthRequiredReason, CoreError, TransportKind};
use crate::protocol::types::{Role, SendMessageRequest};

const BASE: &str = "https://pod.example.com";
const TOKEN: &str = "AAECAwQFBgcICQoLDA0ODxAREhMUFRYXGBkaGxwdHh8";
const ACCOUNT: &str = "acc0000000001";
const DEVICE: &str = "d1";
const NONCE: &str = "AQIDBAUGBwgJCgsMDQ4PEBESExQVFhcYGRobHB0eHyA";
const AT: i64 = 1_766_580_000_000;
/// 恢复种子黄金向量（crypto/recovery.rs 冻结；`[0x00..=0x0f]`）。
const RECOVERY_SEED_BYTES: [u8; 16] = [
    0x00, 0x01, 0x02, 0x03, 0x04, 0x05, 0x06, 0x07, 0x08, 0x09, 0x0a, 0x0b, 0x0c, 0x0d, 0x0e, 0x0f,
];

fn key() -> DeviceKey {
    DeviceKey::from_seed([11_u8; 32])
}

/// 恢复种子（固定向量；测试里只用于派生恢复公钥/签名）。
fn recovery_seed() -> RecoverySeed {
    RecoverySeed::from_bytes(RECOVERY_SEED_BYTES)
}

/// 恢复密钥（旧种子派生；找回签名与注册 proof 都用它验签）。
fn recovery_key() -> crate::crypto::RecoveryKey {
    recovery_seed().derive_key()
}

/// v0.4 注册请求：设备密钥 + 客户端恢复公钥 + 持有证明（S4 §3.2）。
fn register_request() -> RegisterRequest {
    let recovery = recovery_key();
    let recovery_pubkey = recovery.public_key_base64url();
    RegisterRequest {
        password: "correct-horse-9".to_owned(),
        nickname: Some("新用户".to_owned()),
        invite_code: Some("invite-1".to_owned()),
        device: DeviceRegistration {
            pubkey: key().public_key_base64url(),
            platform: Some("windows".to_owned()),
        },
        recovery_proof: RecoveryProof {
            at: AT,
            signature: recovery.sign(&build_recovery_proof_message(&recovery_pubkey, AT)),
        },
        recovery_pubkey,
    }
}

fn token_record(key: &DeviceKey) -> TokenRecord {
    TokenRecord::new(
        BASE,
        "acc0000000001",
        "d1",
        key.key_id().clone(),
        Role::App,
        TOKEN,
        1_766_580_000_000,
    )
    .expect("token 记录")
}

/// 用恢复公钥验证注册 proof（canonical：`pod-v4-recovery-proof\n<pubkey>\n<at>`）。
fn assert_recovery_proof_valid(pubkey_base64url: &str, at: i64, signature: &str) {
    let public_key = parse_public_key_base64url(pubkey_base64url).expect("恢复公钥格式");
    let message = build_recovery_proof_message(pubkey_base64url, at);
    assert!(
        verify_recovery_signature(&public_key, &message, signature),
        "恢复公钥持有证明必须可验签（v0.4 §3.2）"
    );
}

/// 构造「已登录」客户端 + 可断言的 mock 传输。
fn authed_client() -> (ApiClient, Arc<MemoryTransport>) {
    let transport = Arc::new(MemoryTransport::new());
    let session = AuthSession::new();
    session.set(token_record(&key()));
    let client = ApiClient::new(BASE, transport.clone() as Arc<dyn HttpTransport>)
        .expect("客户端")
        .with_session(session);
    (client, transport)
}

/// 构造未登录客户端。
fn anonymous_client() -> (ApiClient, Arc<MemoryTransport>) {
    let transport = Arc::new(MemoryTransport::new());
    let client = ApiClient::new(BASE, transport.clone() as Arc<dyn HttpTransport>).expect("客户端");
    (client, transport)
}

#[test]
fn normalize_base_url_normalizes_and_rejects() {
    assert_eq!(
        normalize_base_url("https://pod.example.com/").unwrap(),
        BASE
    );
    assert_eq!(
        normalize_base_url(" http://127.0.0.1:8800 ").unwrap(),
        "http://127.0.0.1:8800"
    );
    assert!(matches!(normalize_base_url(""), Err(CoreError::Config(_))));
    assert!(matches!(
        normalize_base_url("ftp://pod.example.com"),
        Err(CoreError::Config(_))
    ));
    assert!(matches!(
        normalize_base_url("http://host/path?x=1"),
        Err(CoreError::Config(_))
    ));
    assert!(matches!(
        normalize_base_url("https://"),
        Err(CoreError::Config(_))
    ));
}

#[test]
fn percent_encode_utf8_keeps_unreserved_and_encodes_rest() {
    assert_eq!(percent_encode_utf8("aZ09-._~"), "aZ09-._~");
    assert_eq!(percent_encode_utf8("a b"), "a%20b");
    assert_eq!(percent_encode_utf8("你好.txt"), "%E4%BD%A0%E5%A5%BD.txt");
    assert_eq!(percent_encode_utf8("a/b?c#d"), "a%2Fb%3Fc%23d");
}

#[test]
fn request_debug_redacts_authorization_and_body() {
    let request = HttpRequest::new(HttpMethod::Post, format!("{BASE}/auth/register"))
        .with_header("Authorization", format!("Bearer {TOKEN}"))
        .with_header("Content-Type", "application/json")
        .with_body(br#"{"password":"correct-horse"}"#.to_vec());
    let expected_auth = format!("Bearer {TOKEN}");
    assert_eq!(
        request.header("authorization"),
        Some(expected_auth.as_str())
    );
    let debug = format!("{request:?}");
    assert!(!debug.contains(TOKEN), "Debug 不得泄露 token：{debug}");
    assert!(
        !debug.contains("correct-horse"),
        "Debug 不得泄露请求体：{debug}"
    );
    assert!(debug.contains("<redacted>"));
    assert!(
        debug.contains("body_len: Some("),
        "Debug 只输出体长度：{debug}"
    );
}

#[tokio::test]
async fn get_info_builds_public_request() {
    let (client, transport) = anonymous_client();
    transport.respond_ok(serde_json::json!({
        "protocol": 4,
        "name": "pod",
        "version": "0.2.0",
        "registrationMode": "code",
        "serverTime": 1_766_580_000_000_i64,
        "maxDevicesPerAccount": 10,
        "limits": {"fileMaxBytes": 104857600_i64, "driveListLimit": {"default": 50, "max": 200}}
    }));
    let info = client.get_info().await.expect("info");

    assert_eq!(info.protocol, 4);
    assert_eq!(info.registration_mode, "code");
    assert_eq!(info.limits.file_max_bytes, 104_857_600);

    let requests = transport.requests();
    assert_eq!(requests.len(), 1);
    assert_eq!(requests[0].method, HttpMethod::Get);
    assert_eq!(requests[0].url, format!("{BASE}/info"));
    assert!(!requests[0].has_bearer_auth(), "公开端点不得带 token");
}

#[tokio::test]
async fn get_info_protocol_mismatch_is_terminal() {
    let (client, transport) = anonymous_client();
    transport.respond_ok(serde_json::json!({"protocol": 3}));
    assert!(matches!(
        client.get_info().await,
        Err(CoreError::VersionMismatch {
            expected: 4,
            got: 3
        })
    ));
}

#[tokio::test]
async fn error_envelope_maps_to_protocol_with_details() {
    let (client, transport) = authed_client();
    transport.respond_error_with_details(
        409,
        "idempotency_conflict",
        "幂等键冲突",
        Some(serde_json::json!({"reason": "same_key_different_body"})),
    );
    let request = SendMessageRequest {
        client_msg_id: "cmid-1".to_owned(),
        text: "hi".to_owned(),
        attachments: Vec::new(),
        mentions: Vec::new(),
        reply_to: None,
        as_agent_id: None,
    };
    let error = client
        .send_message("c3", &request)
        .await
        .expect_err("应失败");
    match error {
        CoreError::Protocol {
            status,
            code,
            message,
            retryable,
            details,
        } => {
            assert_eq!(status, 409);
            assert_eq!(code, "idempotency_conflict");
            assert_eq!(message, "幂等键冲突");
            assert!(!retryable);
            assert_eq!(
                details.and_then(|details| details.reason),
                Some("same_key_different_body".to_owned())
            );
        }
        other => panic!("期望 Protocol，得到 {other:?}"),
    }
}

#[tokio::test]
async fn auth_endpoint_401_preserves_business_code() {
    let (client, transport) = anonymous_client();
    transport.respond_error(401, "invalid_credentials", "账号或签名错误");
    let request = register_request();
    let error = client.register(&request).await.expect_err("应失败");
    match error {
        CoreError::Protocol { status, code, .. } => {
            assert_eq!(status, 401);
            assert_eq!(code, "invalid_credentials", "登录失败不是 AuthRequired");
        }
        other => panic!("期望 Protocol，得到 {other:?}"),
    }
}

/// v0.4 注册：请求带客户端恢复公钥 + 持有证明；响应**不再**返回恢复码/种子。
#[tokio::test]
async fn register_sends_recovery_pubkey_and_proof_and_returns_session() {
    let (client, transport) = anonymous_client();
    let device_key = key();
    transport.respond_ok(serde_json::json!({
        "accountId": "acc0000000001",
        "deviceId": "d1",
        "role": "app",
        "token": TOKEN,
        "account": {"accountId": "acc0000000001", "nickname": "新用户", "avatar": ""},
        "serverTime": 1_766_580_000_000_i64
    }));
    let request = register_request();
    let outcome = client.register(&request).await.expect("注册");
    assert_eq!(outcome.session.account_id, "acc0000000001");
    assert_eq!(outcome.session.device_id, "d1");
    assert_eq!(outcome.session.role, Role::App);
    assert_eq!(outcome.session.account.nickname, "新用户");
    assert_eq!(outcome.token.as_str(), TOKEN);
    assert!(
        !format!("{outcome:?}").contains(TOKEN),
        "Debug 不得泄露 token"
    );
    assert!(
        !client.session().has_token(),
        "客户端不自动写会话（由 runtime 写）"
    );

    let requests = transport.requests();
    assert_eq!(requests.len(), 1);
    let body: serde_json::Value =
        serde_json::from_slice(requests[0].body.as_deref().unwrap()).unwrap();
    assert!(
        body.get("username").is_none(),
        "账号 v2 注册请求不得含 username：{body}"
    );
    assert_eq!(body["password"], "correct-horse-9");
    assert_eq!(body["nickname"], "新用户");
    assert_eq!(body["inviteCode"], "invite-1");
    assert_eq!(body["device"]["pubkey"], device_key.public_key_base64url());
    assert!(
        body["device"].get("name").is_none(),
        "注册请求不得上送设备名（服务端按 platform 分配默认名）：{body}"
    );
    assert_eq!(body["device"]["platform"], "windows");
    // v0.4 §3.2：只上送恢复公钥 + 持有证明（种子永不上传）。
    assert_eq!(body["recoveryPubkey"], request.recovery_pubkey);
    assert_eq!(body["recoveryProof"]["at"], AT);
    assert!(
        body.get("recoverySeed").is_none() && body.get("recoveryCode").is_none(),
        "注册请求不得包含恢复种子/恢复码：{body}"
    );
    assert_recovery_proof_valid(
        body["recoveryPubkey"].as_str().expect("恢复公钥"),
        body["recoveryProof"]["at"].as_i64().expect("proof.at"),
        body["recoveryProof"]["signature"]
            .as_str()
            .expect("proof.signature"),
    );
}

/// 旧响应里多余的 `username` 字段被忽略（未知字段容忍；S4 §3.1 已删字段）。
#[tokio::test]
async fn register_tolerates_legacy_username_in_response() {
    let (client, transport) = anonymous_client();
    transport.respond_ok(serde_json::json!({
        "accountId": "acc0000000001",
        "deviceId": "d1",
        "role": "app",
        "token": TOKEN,
        "account": {"accountId": "acc0000000001", "username": "legacy_ignored", "nickname": "旧字段测试"},
        "serverTime": 1_766_580_000_000_i64
    }));
    let mut request = register_request();
    request.nickname = Some("旧字段测试".to_owned());
    request.invite_code = None;
    let outcome = client.register(&request).await.expect("注册");
    assert_eq!(outcome.session.account.account_id, "acc0000000001");
    assert_eq!(outcome.session.account.nickname, "旧字段测试");
    let body: serde_json::Value =
        serde_json::from_slice(transport.requests()[0].body.as_deref().unwrap()).unwrap();
    assert!(body.get("inviteCode").is_none(), "缺省字段不发送");
}

/// 注册/找回请求 DTO 的 `Debug` 必须对密码/签名脱敏（S4 §7.2）。
#[test]
fn auth_request_debug_redacts_secrets() {
    // RegisterRequest：password / inviteCode / recoveryProof 脱敏；恢复公钥是公开值。
    let register = register_request();
    let debug = format!("{register:?}");
    assert!(
        !debug.contains("correct-horse-9"),
        "密码不得进 Debug：{debug}"
    );
    assert!(!debug.contains("invite-1"), "邀请码不得进 Debug：{debug}");
    assert!(
        !debug.contains(&register.recovery_proof.signature),
        "持有证明签名不得进 Debug：{debug}"
    );
    assert!(debug.contains("<redacted>"));
    assert!(
        debug.contains(&register.recovery_pubkey),
        "恢复公钥是公开值，可出现在 Debug"
    );

    // RecoverRequest：signature / newPassword 脱敏；nonce/公钥是非机密。
    let secret_signature = "s".repeat(SIGNATURE_BASE64URL_LEN);
    let recover = RecoverRequest {
        account_id: ACCOUNT.to_owned(),
        nonce: NONCE.to_owned(),
        at: AT,
        signature: secret_signature.clone(),
        new_password: "recovered-horse-9".to_owned(),
        new_recovery_pubkey: recovery_key().public_key_base64url(),
        device: DeviceRegistration {
            pubkey: key().public_key_base64url(),
            platform: None,
        },
    };
    let debug = format!("{recover:?}");
    assert!(
        !debug.contains(&secret_signature),
        "找回签名不得进 Debug：{debug}"
    );
    assert!(
        !debug.contains("recovered-horse-9"),
        "新密码不得进 Debug：{debug}"
    );
    assert!(debug.contains(NONCE));
    assert_eq!(recover.account_id, ACCOUNT);
}

/// `POST /auth/recover/challenge`（v0.4 §3.3）：绑定新设备公钥/新恢复公钥/新密码摘要。
#[tokio::test]
async fn recover_challenge_builds_body_with_new_keys_and_password_hash() {
    let (client, transport) = anonymous_client();
    transport.respond_ok(serde_json::json!({
        "nonce": NONCE,
        "at": AT,
        "expiresAt": AT + 120_000
    }));
    let new_device = DeviceKey::from_seed([12_u8; 32]);
    let new_recovery = RecoverySeed::from_bytes([7_u8; 16]).derive_key();
    let challenge = client
        .recover_challenge(
            ACCOUNT,
            "",
            &new_device.public_key_base64url(),
            &new_recovery.public_key_base64url(),
            &password_sha256_hex("recovered-horse-9"),
        )
        .await
        .expect("恢复 challenge");
    assert_eq!(challenge.nonce, NONCE);
    assert_eq!(challenge.at, AT);
    assert_eq!(challenge.expires_at, AT + 120_000);

    let requests = transport.requests();
    assert_eq!(requests.len(), 1);
    assert_eq!(requests[0].method, HttpMethod::Post);
    assert_eq!(requests[0].url, format!("{BASE}/auth/recover/challenge"));
    let body: serde_json::Value =
        serde_json::from_slice(requests[0].body.as_deref().unwrap()).unwrap();
    assert_eq!(body["accountId"], ACCOUNT);
    assert_eq!(body["newDevicePubkey"], new_device.public_key_base64url());
    assert_eq!(
        body["newRecoveryPubkey"],
        new_recovery.public_key_base64url()
    );
    let hash = body["newPasswordHash"].as_str().expect("newPasswordHash");
    assert_eq!(hash.len(), 64, "SHA-256 小写 hex 64 字符");
    assert!(
        hash.chars()
            .all(|ch| ch.is_ascii_digit() || ('a'..='f').contains(&ch)),
        "newPasswordHash 必须为小写 hex：{hash}"
    );
    assert_eq!(hash, password_sha256_hex("recovered-horse-9"));
    assert!(
        body.get("recoverySeed").is_none() && body.get("recoveryCode").is_none(),
        "恢复种子/旧恢复码不得上传：{body}"
    );
    assert!(!requests[0].has_bearer_auth(), "challenge 是公开端点");
}

/// `POST /auth/recover`（v0.4 §3.3）：旧恢复私钥签 challenge 绑定的 canonical；
/// 响应与注册同构（新设备/新 token，**不返回种子**），客户端不自动写会话。
#[tokio::test]
async fn recover_signs_challenge_bound_canonical_with_old_seed() {
    let (client, transport) = anonymous_client();
    transport.respond_ok(serde_json::json!({
        "nonce": NONCE,
        "at": AT,
        "expiresAt": AT + 120_000
    }));
    transport.respond_ok(serde_json::json!({
        "accountId": ACCOUNT,
        "deviceId": "d3",
        "role": "app",
        "token": TOKEN,
        "account": {"accountId": ACCOUNT, "nickname": "新用户"},
        "serverTime": AT
    }));
    let new_device = DeviceKey::from_seed([13_u8; 32]);
    let new_recovery = RecoverySeed::from_bytes([9_u8; 16]).derive_key();
    let new_recovery_pubkey = new_recovery.public_key_base64url();
    let new_password = "recovered-horse-9";
    let password_hash = password_sha256_hex(new_password);
    let challenge = client
        .recover_challenge(
            ACCOUNT,
            "",
            &new_device.public_key_base64url(),
            &new_recovery_pubkey,
            &password_hash,
        )
        .await
        .expect("challenge");
    // 旧恢复私钥签 canonical（客户端 core 同口径）。
    let old_recovery_key = recovery_key();
    let canonical = build_recover_message(
        ACCOUNT,
        &new_device.public_key_base64url(),
        &new_recovery_pubkey,
        &password_hash,
        &challenge.nonce,
        challenge.at,
    );
    let signature = old_recovery_key.sign(&canonical);
    let device = DeviceRegistration {
        pubkey: new_device.public_key_base64url(),
        platform: Some("android".to_owned()),
    };
    let outcome = client
        .recover(&RecoverParams {
            account_id: ACCOUNT,
            nonce: &challenge.nonce,
            at: challenge.at,
            signature: &signature,
            new_password,
            new_recovery_pubkey: &new_recovery_pubkey,
            device: &device,
        })
        .await
        .expect("找回");
    assert_eq!(outcome.session.account_id, ACCOUNT, "accountId 不变");
    assert_eq!(outcome.session.device_id, "d3", "新设备已替换");
    assert_eq!(outcome.session.role, Role::App);
    assert_eq!(outcome.token.as_str(), TOKEN);
    assert!(!format!("{outcome:?}").contains(TOKEN));
    assert!(!client.session().has_token(), "客户端不自动写会话");

    let requests = transport.requests();
    assert_eq!(requests.len(), 2, "challenge + recover");
    assert_eq!(requests[0].url, format!("{BASE}/auth/recover/challenge"));
    assert_eq!(requests[1].method, HttpMethod::Post);
    assert_eq!(requests[1].url, format!("{BASE}/auth/recover"));
    assert!(
        !requests[1].has_bearer_auth(),
        "找回是公开端点，不带旧 token"
    );
    let body: serde_json::Value =
        serde_json::from_slice(requests[1].body.as_deref().unwrap()).unwrap();
    assert_eq!(body["accountId"], ACCOUNT);
    assert_eq!(body["nonce"], NONCE);
    assert_eq!(body["at"], AT);
    assert_eq!(body["newPassword"], new_password);
    assert_eq!(body["newRecoveryPubkey"], new_recovery_pubkey);
    assert_eq!(body["device"]["pubkey"], new_device.public_key_base64url());
    assert!(
        body["device"].get("name").is_none(),
        "找回请求不得上送设备名（服务端按 platform 分配默认名）：{body}"
    );
    assert_eq!(body["device"]["platform"], "android");
    assert!(body.get("username").is_none());
    assert!(
        body.get("recoveryCode").is_none() && body.get("recoverySeed").is_none(),
        "找回请求不得携带旧/新恢复种子：{body}"
    );
    // 服务端用旧恢复公钥重建 canonical 验签（新公钥/新密码摘要来自 challenge 记录）。
    let request_canonical = build_recover_message(
        body["accountId"].as_str().expect("accountId"),
        body["device"]["pubkey"].as_str().expect("newDevicePubkey"),
        body["newRecoveryPubkey"]
            .as_str()
            .expect("newRecoveryPubkey"),
        &password_hash,
        body["nonce"].as_str().expect("nonce"),
        body["at"].as_i64().expect("at"),
    );
    assert!(
        verify_recovery_signature(
            &old_recovery_key.public_key_bytes(),
            &request_canonical,
            body["signature"].as_str().expect("signature"),
        ),
        "找回签名必须用旧恢复私钥对 challenge 绑定 canonical 生成"
    );
}

/// 找回失败统一 401 `invalid_credentials`（Auth 端点模式：不转 AuthRequired）。
#[tokio::test]
async fn recover_401_preserves_invalid_credentials() {
    let (client, transport) = anonymous_client();
    transport.respond_error(401, "invalid_credentials", "账号或恢复签名错误");
    let old_recovery_key = recovery_key();
    let signature = old_recovery_key.sign("recover-canonical");
    let device = DeviceRegistration {
        pubkey: key().public_key_base64url(),
        platform: None,
    };
    let error = client
        .recover(&RecoverParams {
            account_id: ACCOUNT,
            nonce: NONCE,
            at: AT,
            signature: &signature,
            new_password: "recovered-horse-9",
            new_recovery_pubkey: &recovery_key().public_key_base64url(),
            device: &device,
        })
        .await
        .expect_err("应失败");
    match error {
        CoreError::Protocol {
            status,
            code,
            message,
            ..
        } => {
            assert_eq!(status, 401);
            assert_eq!(code, "invalid_credentials");
            assert_eq!(message, "账号或恢复签名错误");
        }
        other => panic!("期望 Protocol，得到 {other:?}"),
    }
    assert_eq!(transport.request_count(), 1, "只发 recover 请求");
}

/// 找回限流 429：retryable + `details.retryAfterMs` 原样保留。
#[tokio::test]
async fn recover_429_is_retryable_with_retry_after() {
    let (client, transport) = anonymous_client();
    transport.respond_error_with_details(
        429,
        "too_many_attempts",
        "尝试过于频繁",
        Some(serde_json::json!({"retryAfterMs": 60000})),
    );
    let old_recovery_key = recovery_key();
    let signature = old_recovery_key.sign("recover-canonical");
    let device = DeviceRegistration {
        pubkey: key().public_key_base64url(),
        platform: None,
    };
    let error = client
        .recover(&RecoverParams {
            account_id: ACCOUNT,
            nonce: NONCE,
            at: AT,
            signature: &signature,
            new_password: "recovered-horse-9",
            new_recovery_pubkey: &recovery_key().public_key_base64url(),
            device: &device,
        })
        .await
        .expect_err("应失败");
    match error {
        CoreError::Protocol {
            status,
            retryable,
            details,
            ..
        } => {
            assert_eq!(status, 429);
            assert!(retryable, "429 必须标记可重试");
            assert_eq!(
                details.and_then(|details| details.retry_after_ms),
                Some(60_000)
            );
        }
        other => panic!("期望 Protocol 429，得到 {other:?}"),
    }
}

#[tokio::test]
async fn login_signs_canonical_and_builds_requests() {
    let (client, transport) = anonymous_client();
    let device_key = key();
    transport.respond_ok(serde_json::json!({
        "nonce": NONCE,
        "at": AT,
        "expiresAt": AT + 120_000
    }));
    transport.respond_ok(serde_json::json!({
        "accountId": ACCOUNT,
        "deviceId": DEVICE,
        "role": "app",
        "token": TOKEN,
        "account": {"accountId": ACCOUNT, "nickname": "新用户"},
        "serverTime": AT
    }));
    let session = client
        .login(&device_key, ACCOUNT, DEVICE)
        .await
        .expect("登录");
    assert_eq!(session.session.account_id, ACCOUNT);
    assert!(!format!("{session:?}").contains(TOKEN));

    let requests = transport.requests();
    assert_eq!(requests.len(), 2, "挑战 + 登录");
    assert_eq!(requests[0].method, HttpMethod::Post);
    assert_eq!(requests[0].url, format!("{BASE}/auth/challenge"));
    let challenge_body: serde_json::Value =
        serde_json::from_slice(requests[0].body.as_deref().unwrap()).unwrap();
    assert_eq!(challenge_body["accountId"], ACCOUNT);
    assert_eq!(challenge_body["deviceId"], DEVICE);

    assert_eq!(requests[1].url, format!("{BASE}/auth/login"));
    let login_body: serde_json::Value =
        serde_json::from_slice(requests[1].body.as_deref().unwrap()).unwrap();
    assert_eq!(login_body["nonce"], NONCE);
    assert_eq!(login_body["at"], AT);
    assert_eq!(login_body["role"], "app");
    let signature = login_body["signature"].as_str().expect("签名");
    assert_eq!(signature.len(), SIGNATURE_BASE64URL_LEN);
    // v0.4 canonical 含 role：`pod-v4-login\n<account>\n<device>\n<role>\n<nonce>\n<at>`。
    let canonical =
        build_login_message_with_role(ACCOUNT, DEVICE, "app", NONCE, AT).expect("canonical");
    let parsed_signature = Ed25519Signature::from_base64url(signature).expect("签名格式");
    verify(
        device_key.public_key(),
        canonical.as_bytes(),
        &parsed_signature,
    )
    .expect("role 入 canonical 后签名可验（v0.4 §3.3/§5）");
    assert!(canonical.contains("\napp\n"), "canonical 必须含 role 段");
    assert!(!requests[1].has_bearer_auth(), "登录端点不需要 token");
}

/// harness 登录：role 同时进 canonical 与请求体（跨角色复用签名必须失败）。
#[tokio::test]
async fn login_with_harness_role_puts_role_into_canonical_and_body() {
    let (client, transport) = anonymous_client();
    let client = client.with_role(Role::Harness);
    let device_key = key();
    transport.respond_ok(serde_json::json!({
        "nonce": NONCE,
        "at": AT,
        "expiresAt": AT + 120_000
    }));
    transport.respond_ok(serde_json::json!({
        "accountId": ACCOUNT,
        "deviceId": "d3",
        "role": "harness",
        "token": TOKEN,
        "account": {"accountId": ACCOUNT},
        "serverTime": AT
    }));
    let session = client
        .login(&device_key, ACCOUNT, "d3")
        .await
        .expect("harness 登录");
    assert_eq!(session.session.role, Role::Harness);

    let requests = transport.requests();
    let login_body: serde_json::Value =
        serde_json::from_slice(requests[1].body.as_deref().unwrap()).unwrap();
    assert_eq!(login_body["role"], "harness");
    let harness_canonical = build_login_message_with_role(ACCOUNT, "d3", "harness", NONCE, AT)
        .expect("harness canonical");
    let app_canonical =
        build_login_message_with_role(ACCOUNT, "d3", "app", NONCE, AT).expect("app canonical");
    assert_ne!(
        harness_canonical, app_canonical,
        "角色不同 canonical 必须不同，防跨角色复用签名"
    );
    let signature =
        Ed25519Signature::from_base64url(login_body["signature"].as_str().expect("签名"))
            .expect("签名格式");
    verify(
        device_key.public_key(),
        harness_canonical.as_bytes(),
        &signature,
    )
    .expect("harness canonical 验签");
    assert!(
        verify(
            device_key.public_key(),
            app_canonical.as_bytes(),
            &signature
        )
        .is_err(),
        "同一签名不得在 app canonical 上复用"
    );
}

/// 密码 + 设备签名登录（v0.4 §5）：challenge → 签 `pod-v4-password-login` → `/auth/login/password`。
#[tokio::test]
async fn login_password_signs_password_canonical_and_posts_password_endpoint() {
    let (client, transport) = anonymous_client();
    let device_key = key();
    transport.respond_ok(serde_json::json!({
        "nonce": NONCE,
        "at": AT,
        "expiresAt": AT + 120_000
    }));
    transport.respond_ok(serde_json::json!({
        "accountId": ACCOUNT,
        "deviceId": DEVICE,
        "role": "app",
        "token": TOKEN,
        "account": {"accountId": ACCOUNT, "nickname": "新用户"},
        "serverTime": AT
    }));
    let session = client
        .login_password(&device_key, ACCOUNT, DEVICE, "correct-horse-9")
        .await
        .expect("密码登录");
    assert_eq!(session.session.role, Role::App);
    assert_eq!(session.token.as_str(), TOKEN);

    let requests = transport.requests();
    assert_eq!(requests.len(), 2, "challenge + password login");
    assert_eq!(requests[0].url, format!("{BASE}/auth/challenge"));
    assert_eq!(requests[1].method, HttpMethod::Post);
    assert_eq!(
        requests[1].url,
        format!("{BASE}/auth/login/password"),
        "密码登录走独立端点"
    );
    let body: serde_json::Value =
        serde_json::from_slice(requests[1].body.as_deref().unwrap()).unwrap();
    assert_eq!(body["accountId"], ACCOUNT);
    assert_eq!(body["deviceId"], DEVICE);
    assert_eq!(body["nonce"], NONCE);
    assert_eq!(body["at"], AT);
    assert_eq!(body["password"], "correct-horse-9");
    assert!(
        body.get("role").is_none(),
        "密码登录请求不显式声明 role（服务端固定 app）：{body}"
    );
    // canonical 与自动登录域分离：`pod-v4-password-login\n<account>\n<device>\napp\n<nonce>\n<at>`。
    let canonical = build_password_login_message(ACCOUNT, DEVICE, NONCE, AT);
    assert!(canonical.starts_with("pod-v4-password-login\n"));
    assert_ne!(
        canonical,
        build_login_message_with_role(ACCOUNT, DEVICE, "app", NONCE, AT).expect("登录 canonical"),
        "密码登录 canonical 必须与自动登录域分离"
    );
    let signature = Ed25519Signature::from_base64url(body["signature"].as_str().expect("签名"))
        .expect("签名格式");
    verify(device_key.public_key(), canonical.as_bytes(), &signature).expect("密码登录签名可验");
    assert!(!requests[1].has_bearer_auth());
}

/// 密码登录只允许 app：响应 role=harness 视为协议违例（v0.4 §5 仅 role=app）。
#[tokio::test]
async fn login_password_rejects_harness_role_response() {
    let (client, transport) = anonymous_client();
    transport.respond_ok(serde_json::json!({
        "nonce": NONCE,
        "at": AT,
        "expiresAt": AT + 120_000
    }));
    transport.respond_ok(serde_json::json!({
        "accountId": ACCOUNT,
        "deviceId": DEVICE,
        "role": "harness",
        "token": TOKEN,
        "account": {"accountId": ACCOUNT},
        "serverTime": AT
    }));
    let error = client
        .login_password(&key(), ACCOUNT, DEVICE, "correct-horse-9")
        .await
        .expect_err("密码登录不得返回 harness 角色");
    match error {
        CoreError::Protocol {
            status,
            code,
            message,
            ..
        } => {
            assert_eq!(status, 200, "响应自相矛盾按协议违例处理");
            assert_eq!(code, "internal");
            assert!(message.contains("密码登录响应"), "实际文案：{message}");
        }
        other => panic!("期望 Protocol 违例，得到 {other:?}"),
    }
}

#[tokio::test]
async fn authorized_call_without_token_fails_fast() {
    let (client, transport) = anonymous_client();
    let error = client
        .list_conversations(50, None)
        .await
        .expect_err("应失败");
    assert!(matches!(
        error,
        CoreError::AuthRequired {
            reason: AuthRequiredReason::LoginRequired
        }
    ));
    assert_eq!(transport.request_count(), 0, "无 token 不得发请求");
}

#[tokio::test]
async fn api_401_maps_to_auth_required() {
    let (client, transport) = authed_client();
    transport.respond_error(401, "invalid_token", "token 失效");
    let error = client
        .list_conversations(50, None)
        .await
        .expect_err("应失败");
    assert!(matches!(
        error,
        CoreError::AuthRequired {
            reason: AuthRequiredReason::TokenRejected
        }
    ));
}

#[tokio::test]
async fn sync_since_rev_query() {
    let (client, transport) = authed_client();
    transport.respond_ok(serde_json::json!({"rev": 322, "doc": {"rev": 322, "conversations": []}}));
    let response = client.sync(Some(321)).await.expect("sync");
    assert_eq!(response.rev, 322);
    assert!(response.doc.is_some());
    let requests = transport.requests();
    assert_eq!(requests[0].url, format!("{BASE}/sync?sinceRev=321"));
    assert!(requests[0].has_bearer_auth());

    transport.respond_ok(serde_json::json!({"rev": 322, "unchanged": true}));
    let response = client.sync(None).await.expect("全量 sync");
    assert!(response.unchanged);
    assert_eq!(transport.requests()[1].url, format!("{BASE}/sync"));
}

#[tokio::test]
async fn list_messages_anchor_query_and_path_validation() {
    let (client, transport) = authed_client();
    let page = serde_json::json!({
        "conversationId": "c3",
        "messages": [],
        "hasMore": false,
        "lastSeq": 4
    });
    transport.respond_ok(page.clone());
    let message_page = client
        .list_messages("c3", MessageAnchor::Before(121), 50)
        .await
        .expect("分页");
    assert_eq!(message_page.conversation_id, "c3");
    assert!(!message_page.has_more);
    assert_eq!(
        transport.requests()[0].url,
        format!("{BASE}/conversations/c3/messages?limit=50&beforeSeq=121")
    );

    transport.respond_ok(page);
    client
        .list_messages("c3", MessageAnchor::After(480), 20)
        .await
        .expect("补拉");
    assert_eq!(
        transport.requests()[1].url,
        format!("{BASE}/conversations/c3/messages?limit=20&afterSeq=480")
    );

    let error = client
        .list_messages("../evil", MessageAnchor::Latest, 50)
        .await
        .expect_err("路径参数必须校验");
    assert!(matches!(error, CoreError::Protocol { status: 400, .. }));
    assert_eq!(transport.request_count(), 2, "非法路径不发请求");
}

#[tokio::test]
async fn send_message_builds_body_and_parses_duplicate() {
    let (client, transport) = authed_client();
    transport.respond_ok(serde_json::json!({
        "duplicate": true,
        "message": {
            "messageId": "m8",
            "conversationId": "c3",
            "seq": 1,
            "sender": {"kind": "account", "id": "acc0000000001", "name": "阿岚"},
            "text": "你好",
            "at": 1_766_580_000_000_i64,
            "attachments": [],
            "mentions": []
        }
    }));
    let request = SendMessageRequest {
        client_msg_id: "cmid-0001".to_owned(),
        text: "你好".to_owned(),
        attachments: Vec::new(),
        mentions: Vec::new(),
        reply_to: None,
        as_agent_id: None,
    };
    let response = client.send_message("c3", &request).await.expect("发送");
    assert!(response.duplicate);
    assert_eq!(response.message.message_id, "m8");
    assert_eq!(response.message.seq, 1);

    let recorded = transport.requests();
    assert_eq!(recorded[0].method, HttpMethod::Post);
    assert_eq!(recorded[0].url, format!("{BASE}/conversations/c3/messages"));
    let body: serde_json::Value =
        serde_json::from_slice(recorded[0].body.as_deref().unwrap()).unwrap();
    assert_eq!(body["clientMsgId"], "cmid-0001");
    assert_eq!(body["text"], "你好");
    assert!(body.get("asAgentId").is_none(), "app 不发送 asAgentId");
    assert!(body.get("replyTo").is_none());
}

#[tokio::test]
async fn mark_read_and_typing_requests() {
    let (client, transport) = authed_client();
    transport.respond_ok(serde_json::json!({
        "conversationId": "c3",
        "readSeq": 120,
        "lastSeq": 480,
        "unread": 3
    }));
    let read = client.mark_read("c3", 120).await.expect("回执");
    assert_eq!(read.read_seq, 120);
    assert_eq!(read.unread, 3);
    assert_eq!(
        transport.requests()[0].url,
        format!("{BASE}/conversations/c3/read")
    );

    transport.respond_ok(serde_json::json!({}));
    client.typing("c3", true).await.expect("typing");
    transport.respond_ok(serde_json::json!({}));
    client.typing("c3", false).await.expect("typing stop");
    let requests = transport.requests();
    let start: serde_json::Value =
        serde_json::from_slice(requests[1].body.as_deref().unwrap()).unwrap();
    let stop: serde_json::Value =
        serde_json::from_slice(requests[2].body.as_deref().unwrap()).unwrap();
    assert_eq!(start["state"], "start");
    assert_eq!(stop["state"], "stop");
    assert_eq!(requests[2].url, format!("{BASE}/conversations/c3/typing"));

    assert!(matches!(
        client.mark_read("c3", -1).await,
        Err(CoreError::Protocol { status: 400, .. })
    ));
}

#[tokio::test]
async fn create_conversation_dm_agent_body() {
    let (client, transport) = authed_client();
    transport.respond_ok(serde_json::json!({
        "created": true,
        "conversation": {"conversationId": "c3", "type": "dm_agent", "title": "助手", "lastSeq": 0}
    }));
    let response = client
        .create_conversation_dm_agent("a2")
        .await
        .expect("建会话");
    assert!(response.created);
    assert_eq!(response.conversation.conversation_id, "c3");
    let body: serde_json::Value =
        serde_json::from_slice(transport.requests()[0].body.as_deref().unwrap()).unwrap();
    assert_eq!(body["type"], "dm_agent");
    assert_eq!(body["agentId"], "a2");
    assert!(body.get("peerAccountId").is_none());
}

#[tokio::test]
async fn list_conversations_query() {
    let (client, transport) = authed_client();
    transport.respond_ok(serde_json::json!({"conversations": [], "nextCursor": null}));
    let list = client.list_conversations(50, None).await.expect("列表");
    assert!(list.conversations.is_empty());
    assert_eq!(
        transport.requests()[0].url,
        format!("{BASE}/conversations?limit=50")
    );

    transport.respond_ok(serde_json::json!({"conversations": []}));
    client
        .list_conversations(20, Some("YTEy"))
        .await
        .expect("游标");
    assert_eq!(
        transport.requests()[1].url,
        format!("{BASE}/conversations?limit=20&cursor=YTEy")
    );
}

#[tokio::test]
async fn upload_attachment_headers_and_body() {
    let (client, transport) = authed_client();
    transport.respond_ok(serde_json::json!({
        "file": {
            "id": "0123456789abcdef0123456789abcdef",
            "name": "报告 2026.pdf",
            "size": 12,
            "mime": "application/pdf",
            "status": "pending",
            "expiresAt": 1_766_580_600_000_i64
        },
        "usage": {"usedBytes": 12, "quotaBytes": 1073741824_i64, "fileCount": 1}
    }));
    let response = client
        .upload_attachment("报告 2026.pdf", "application/pdf", b"hello world!".to_vec())
        .await
        .expect("上传");
    assert_eq!(response.file.status, "pending");
    assert_eq!(response.file.size, 12);
    assert_eq!(response.usage.file_count, 1);

    let request = &transport.requests()[0];
    assert_eq!(request.method, HttpMethod::Post);
    assert_eq!(request.url, format!("{BASE}/attachments"));
    assert!(request.has_bearer_auth());
    let encoded_name = percent_encode_utf8("报告 2026.pdf");
    assert_eq!(
        request.header("x-file-name"),
        Some(encoded_name.as_str()),
        "X-File-Name 必须 UTF-8 percent-encoding（草案 §9.1）"
    );
    assert_eq!(request.header("content-type"), Some("application/pdf"));
    assert_eq!(request.body.as_deref(), Some(b"hello world!".as_slice()));
}

#[tokio::test]
async fn download_attachment_returns_bytes_and_maps_404() {
    let (client, transport) = authed_client();
    transport.respond_raw(super::transport::HttpResponse::new(
        200,
        b"raw-bytes".to_vec(),
    ));
    let bytes = client
        .download_attachment("0123456789abcdef0123456789abcdef")
        .await
        .expect("下载");
    assert_eq!(bytes, b"raw-bytes");
    let request = &transport.requests()[0];
    assert_eq!(
        request.url,
        format!("{BASE}/attachments/0123456789abcdef0123456789abcdef")
    );
    assert!(request.has_bearer_auth(), "下载只认 Authorization 头");

    transport.respond_error_with_details(
        404,
        "not_found",
        "文件不存在",
        Some(serde_json::json!({"resource": "attachment", "reason": "deleted"})),
    );
    let error = client
        .download_attachment("0123456789abcdef0123456789abcdef")
        .await
        .expect_err("404");
    match error {
        CoreError::Protocol {
            status,
            code,
            details,
            ..
        } => {
            assert_eq!(status, 404);
            assert_eq!(code, "not_found");
            assert_eq!(
                details.and_then(|details| details.reason),
                Some("deleted".to_owned())
            );
        }
        other => panic!("期望 Protocol，得到 {other:?}"),
    }
}

#[tokio::test]
async fn download_attachment_with_progress_reports_received_and_total() {
    let (client, transport) = authed_client();
    transport.respond_raw(super::transport::HttpResponse::new(
        200,
        b"raw-bytes".to_vec(),
    ));
    let seen = std::sync::Mutex::new(Vec::new());
    let bytes = client
        .download_attachment_with_progress(
            "0123456789abcdef0123456789abcdef",
            &|received, total| {
                seen.lock().expect("progress").push((received, total));
            },
        )
        .await
        .expect("下载");
    assert_eq!(bytes, b"raw-bytes");
    assert_eq!(
        *seen.lock().expect("progress"),
        vec![(9, Some(9))],
        "MemoryTransport 默认一次性回报完成进度"
    );
}

#[tokio::test]
async fn transport_error_is_propagated() {
    let (client, transport) = authed_client();
    transport.fail_next(CoreError::Transport {
        kind: TransportKind::Timeout,
        message: "连接超时".to_owned(),
        retryable: true,
    });
    let error = client.list_conversations(50, None).await.expect_err("超时");
    assert!(matches!(
        error,
        CoreError::Transport {
            kind: TransportKind::Timeout,
            retryable: true,
            ..
        }
    ));
}

#[tokio::test]
async fn logout_sends_bearer_and_tolerates_401() {
    let (client, transport) = authed_client();
    transport.respond_ok(serde_json::json!({}));
    client.logout().await.expect("登出");
    let request = &transport.requests()[0];
    assert_eq!(request.method, HttpMethod::Post);
    assert_eq!(request.url, format!("{BASE}/auth/logout"));
    assert!(request.has_bearer_auth());

    let (client, transport) = authed_client();
    transport.respond_error(401, "invalid_token", "token 已失效");
    client.logout().await.expect("已失效 token 的登出视为成功");
}

#[tokio::test]
async fn token_session_lifecycle_is_reflected_in_requests() {
    let transport = Arc::new(MemoryTransport::new());
    let session = AuthSession::new();
    let client = ApiClient::new(BASE, transport.clone() as Arc<dyn HttpTransport>)
        .expect("客户端")
        .with_session(session.clone());

    assert!(!client.session().has_token());
    session.set(token_record(&key()));
    transport.respond_ok(serde_json::json!({"conversations": []}));
    client
        .list_conversations(50, None)
        .await
        .expect("登录后请求");
    assert!(transport.requests()[0].has_bearer_auth());

    session.clear();
    assert!(client.session().identity().is_none());
    let error = client
        .list_conversations(50, None)
        .await
        .expect_err("登出后");
    assert!(matches!(
        error,
        CoreError::AuthRequired {
            reason: AuthRequiredReason::LoginRequired
        }
    ));
    assert_eq!(transport.request_count(), 1, "无 token 不发请求");
}

#[tokio::test]
async fn create_agent_builds_app_request_and_parses_attachment() {
    let (client, transport) = authed_client();
    transport.respond_ok(serde_json::json!({
        "ok": true,
        "agent": {
            "agentId": "a1",
            "ownerAccountId": "acc0000000001",
            "name": "小助手",
            "avatar": "",
            "visibility": "private",
            "createdAt": 1_766_580_000_000_i64,
            "deletedAt": null,
            "online": false,
            "attachment": null
        }
    }));
    let request = super::dto::CreateAgentRequest {
        name: "小助手".to_owned(),
        avatar: None,
        visibility: Some("private".to_owned()),
    };
    let agent = client.create_agent(&request).await.expect("创建 agent");
    assert_eq!(agent.agent_id, "a1");
    assert!(agent.attachment.is_none());

    let recorded = transport.requests();
    assert_eq!(recorded[0].method, HttpMethod::Post);
    assert_eq!(recorded[0].url, format!("{BASE}/agents"));
    assert!(recorded[0].has_bearer_auth());
    let body: serde_json::Value =
        serde_json::from_slice(recorded[0].body.as_deref().unwrap()).unwrap();
    assert_eq!(body["name"], "小助手");
    assert_eq!(body["visibility"], "private");
    assert!(body.get("avatar").is_none(), "None 字段不发送");
}

#[tokio::test]
async fn update_agent_patches_only_provided_fields() {
    let (client, transport) = authed_client();
    transport.respond_ok(serde_json::json!({
        "ok": true,
        "agent": {
            "agentId": "a7",
            "ownerAccountId": "acc0000000001",
            "name": "新名字",
            "avatar": "",
            "visibility": "private",
            "createdAt": 1_766_580_000_000_i64,
            "deletedAt": null,
            "online": false,
            "attachment": null
        }
    }));
    let request = super::dto::UpdateAgentRequest {
        name: Some("新名字".to_owned()),
        avatar: None,
        visibility: None,
    };
    let agent = client
        .update_agent("a7", &request)
        .await
        .expect("更新 agent");
    assert_eq!(agent.agent_id, "a7");
    assert_eq!(agent.name, "新名字");

    let recorded = transport.requests();
    assert_eq!(recorded[0].method, HttpMethod::Patch);
    assert_eq!(recorded[0].url, format!("{BASE}/agents/a7"));
    assert!(recorded[0].has_bearer_auth());
    let body: serde_json::Value =
        serde_json::from_slice(recorded[0].body.as_deref().unwrap()).unwrap();
    assert_eq!(body["name"], "新名字");
    assert!(body.get("avatar").is_none(), "None 字段不发送");
    assert!(body.get("visibility").is_none(), "None 字段不发送");
}

#[tokio::test]
async fn update_agent_patches_avatar_only_body_and_parses_avatar() {
    let (client, transport) = authed_client();
    transport.respond_ok(serde_json::json!({
        "ok": true,
        "agent": {
            "agentId": "a7",
            "ownerAccountId": "acc0000000001",
            "name": "新名字",
            "avatar": "data:image/png;base64,AAAA",
            "visibility": "private",
            "createdAt": 1_766_580_000_000_i64,
            "deletedAt": null,
            "online": false,
            "attachment": null
        }
    }));
    let request = super::dto::UpdateAgentRequest {
        name: None,
        avatar: Some("data:image/png;base64,AAAA".to_owned()),
        visibility: None,
    };
    let agent = client.update_agent("a7", &request).await.expect("更新头像");
    assert_eq!(agent.avatar, "data:image/png;base64,AAAA");
    let recorded = transport.requests();
    assert_eq!(recorded[0].method, HttpMethod::Patch);
    assert_eq!(recorded[0].url, format!("{BASE}/agents/a7"));
    let body: serde_json::Value =
        serde_json::from_slice(recorded[0].body.as_deref().unwrap()).unwrap();
    assert_eq!(body["avatar"], "data:image/png;base64,AAAA");
    assert!(body.get("name").is_none(), "avatar-only 不带 name：{body}");
    assert!(
        body.get("visibility").is_none(),
        "avatar-only 不带 visibility：{body}"
    );
}

#[tokio::test]
async fn update_agent_maps_server_errors_to_protocol_codes() {
    let (client, transport) = authed_client();
    transport.respond_error(403, "forbidden_owner", "只有 owner 能修改该 agent");
    let request = super::dto::UpdateAgentRequest {
        name: Some("新名字".to_owned()),
        avatar: None,
        visibility: Some("private".to_owned()),
    };
    let error = client.update_agent("a7", &request).await.expect_err("403");
    assert_eq!(error.code(), Some("forbidden_owner"));
    assert!(
        error.to_string().contains("只有 owner"),
        "服务端文案原样保留"
    );
    assert_eq!(
        transport.request_count(),
        1,
        "业务错误不重试（重试归 runtime/sync）"
    );
}

#[tokio::test]
async fn register_harness_and_attach_use_harness_paths() {
    let (client, transport) = authed_client();
    transport.respond_ok(serde_json::json!({
        "ok": true,
        "created": true,
        "harness": {
            "harnessId": "h1",
            "ownerAccountId": "acc0000000001",
            "type": "dsh",
            "name": "家里",
            "version": "0.4.2",
            "capabilities": {"markdown": true},
            "online": false,
            "lastSeenAt": null,
            "createdAt": 1_766_580_000_000_i64
        }
    }));
    let harness = client
        .register_harness(&super::dto::RegisterHarnessRequest {
            harness_type: "dsh".to_owned(),
            name: "家里".to_owned(),
            version: "0.4.2".to_owned(),
            capabilities: serde_json::json!({"markdown": true}),
        })
        .await
        .expect("注册 harness");
    assert_eq!(harness.harness_id, "h1");
    assert!(!harness.online);

    transport.respond_ok(serde_json::json!({
        "ok": true,
        "agent": {
            "agentId": "a1",
            "ownerAccountId": "acc0000000001",
            "name": "小助手",
            "avatar": "",
            "visibility": "private",
            "createdAt": 1_766_580_000_000_i64,
            "deletedAt": null,
            "online": false,
            "attachment": {
                "harnessId": "h1",
                "status": "attached",
                "attachedAt": 1_766_580_000_000_i64,
                "slot": null
            }
        }
    }));
    let attached = client.attach_agent("a1").await.expect("attach");
    let attachment = attached.attachment.expect("attachment");
    assert_eq!(attachment.status, "attached");
    assert_eq!(attachment.harness_id, "h1");

    let recorded = transport.requests();
    assert_eq!(recorded[1].url, format!("{BASE}/agents/a1/attach"));
    assert_eq!(recorded[1].method, HttpMethod::Post);
    let body: serde_json::Value =
        serde_json::from_slice(recorded[1].body.as_deref().unwrap()).unwrap();
    assert_eq!(body, serde_json::json!({}), "attach 空对象体");
    let harness_body: serde_json::Value =
        serde_json::from_slice(recorded[0].body.as_deref().unwrap()).unwrap();
    assert_eq!(harness_body["type"], "dsh");
    assert_eq!(harness_body["name"], "家里");
}

// ---------------------------------------------------------------------------
// v0.4 新设备 pending / 批准 / 设备管理（net 层请求构造与 DTO 映射）
// ---------------------------------------------------------------------------

/// 构造创建 pending 的请求（proof 由新设备私钥签 `pod-v4-device-request`）。
fn device_request_create(
    roles: Vec<Role>,
    with_password: bool,
) -> (DeviceRequestCreateRequest, DeviceKey) {
    let new_device = DeviceKey::from_seed([21_u8; 32]);
    let role_strings: Vec<String> = roles.iter().map(|role| role.as_str().to_owned()).collect();
    let roles_canonical = canonical_roles(&role_strings).expect("roles 规范化");
    let pubkey = new_device.public_key_base64url();
    let proof = RecoveryProof {
        at: AT,
        signature: new_device
            .sign(build_device_request_message(ACCOUNT, &roles_canonical, &pubkey, AT).as_bytes())
            .to_base64url(),
    };
    let request = DeviceRequestCreateRequest {
        account_id: ACCOUNT.to_owned(),
        password: with_password.then(|| "correct-horse-9".to_owned()),
        roles,
        device: DeviceRegistration {
            pubkey,
            platform: Some("android".to_owned()),
        },
        proof,
    };
    (request, new_device)
}

#[tokio::test]
async fn create_device_request_builds_proof_and_parses_pending_response() {
    let (client, transport) = anonymous_client();
    transport.respond_ok(serde_json::json!({
        "requestId": "dr1",
        "requestToken": "AAAAAAAAAAAAAAAAAAAAAA",
        "deviceId": "d2",
        "fingerprint": "a1b2c3d4e5f67890",
        "roles": ["app"],
        "expiresAt": AT + 600_000,
        "serverTime": AT
    }));
    let (request, new_device) = device_request_create(vec![Role::App], true);
    let response = client
        .create_device_request(&request)
        .await
        .expect("创建 pending");
    assert_eq!(response.request_id, "dr1");
    assert_eq!(response.device_id, "d2");
    assert_eq!(response.fingerprint.len(), 16, "指纹 16 位 hex");
    assert_eq!(response.roles, vec![Role::App]);
    assert_eq!(response.expires_at, AT + 600_000);

    let requests = transport.requests();
    assert_eq!(requests.len(), 1);
    assert_eq!(requests[0].method, HttpMethod::Post);
    assert_eq!(requests[0].url, format!("{BASE}/auth/device-requests"));
    assert!(!requests[0].has_bearer_auth(), "新设备没有 token");
    let body: serde_json::Value =
        serde_json::from_slice(requests[0].body.as_deref().unwrap()).unwrap();
    assert_eq!(body["accountId"], ACCOUNT);
    assert_eq!(body["roles"], serde_json::json!(["app"]));
    assert_eq!(body["password"], "correct-horse-9");
    assert_eq!(body["device"]["pubkey"], new_device.public_key_base64url());
    assert!(
        body["device"].get("name").is_none(),
        "入网创建请求不得上送设备名（服务端按 platform 分配默认名）：{body}"
    );
    assert_eq!(body["device"]["platform"], "android");
    // proof 用新设备私钥签 `pod-v4-device-request\n<accountId>\n<roles>\n<pubkey>\n<at>`。
    let canonical = build_device_request_message(
        body["accountId"].as_str().expect("accountId"),
        "app",
        body["device"]["pubkey"].as_str().expect("pubkey"),
        body["proof"]["at"].as_i64().expect("proof.at"),
    );
    let signature =
        Ed25519Signature::from_base64url(body["proof"]["signature"].as_str().expect("proof.sig"))
            .expect("签名格式");
    verify(new_device.public_key(), canonical.as_bytes(), &signature)
        .expect("pending proof 必须可由新设备公钥验签（v0.4 §6.1）");
}

/// 纯 harness pending：不需要密码（用户批准即授权，v0.4 §6.1/§10.1）。
#[tokio::test]
async fn create_device_request_harness_role_needs_no_password() {
    let (client, transport) = anonymous_client();
    transport.respond_ok(serde_json::json!({
        "requestId": "dr9",
        "requestToken": "BBBBBBBBBBBBBBBBBBBBBB",
        "deviceId": "d9",
        "fingerprint": "0123456789abcdef",
        "roles": ["harness"],
        "expiresAt": AT + 600_000
    }));
    let (request, _new_device) = device_request_create(vec![Role::Harness], false);
    let response = client
        .create_device_request(&request)
        .await
        .expect("harness pending");
    assert_eq!(response.roles, vec![Role::Harness]);
    let body: serde_json::Value =
        serde_json::from_slice(transport.requests()[0].body.as_deref().unwrap()).unwrap();
    assert!(
        body.get("password").is_none(),
        "纯 harness pending 不发送密码：{body}"
    );
    assert_eq!(body["roles"], serde_json::json!(["harness"]));
}

/// 新设备轮询：`X-Device-Request-Token` 头、无 Bearer、approved 返回 deviceId。
#[tokio::test]
async fn poll_device_request_sends_request_token_and_parses_approved_state() {
    let (client, transport) = anonymous_client();
    transport.respond_ok(serde_json::json!({
        "requestId": "dr1",
        "state": "approved",
        "deviceId": "d2",
        "newDevicePubkey": key().public_key_base64url(),
        "fingerprint": "a1b2c3d4e5f67890",
        "roles": ["app"],
        "expiresAt": AT + 600_000,
        "createdAt": AT
    }));
    let status = client
        .poll_device_request("dr1", "request-token-22-chars")
        .await
        .expect("轮询");
    assert_eq!(status.state, "approved");
    assert_eq!(status.device_id, "d2");
    assert_eq!(status.request_id, "dr1");
    assert_eq!(status.roles, vec![Role::App]);
    let request = &transport.requests()[0];
    assert_eq!(request.method, HttpMethod::Get);
    assert_eq!(request.url, format!("{BASE}/auth/device-requests/dr1"));
    assert_eq!(
        request.header("x-device-request-token"),
        Some("request-token-22-chars")
    );
    assert!(
        !request.has_bearer_auth(),
        "新设备轮询只认 requestToken（不返回 token）"
    );
}

/// 老设备 pending 列表：app token + 不返回 requestToken（DTO 无该字段）。
#[tokio::test]
async fn list_device_requests_uses_app_token_and_parses_pending_list() {
    let (client, transport) = authed_client();
    transport.respond_ok(serde_json::json!({
        "requests": [{
            "requestId": "dr1",
            "state": "pending",
            "deviceId": "d2",
            "newDevicePubkey": key().public_key_base64url(),
            "fingerprint": "a1b2c3d4e5f67890",
            "roles": ["app"],
            "expiresAt": AT + 600_000,
            "createdAt": AT
        }]
    }));
    let list = client.list_device_requests().await.expect("pending 列表");
    assert_eq!(list.requests.len(), 1);
    let pending = &list.requests[0];
    assert_eq!(pending.request_id, "dr1");
    assert_eq!(pending.state, "pending");
    assert_eq!(pending.new_device_pubkey.len(), 43);
    assert_eq!(pending.fingerprint.len(), 16);
    let request = &transport.requests()[0];
    assert_eq!(request.method, HttpMethod::Get);
    assert_eq!(request.url, format!("{BASE}/auth/device-requests"));
    assert!(request.has_bearer_auth());
}

/// 批准：app token + 老设备私钥签名请求体（canonical 由 runtime 生成，本测试验证可验签）。
#[tokio::test]
async fn approve_device_request_posts_app_token_and_signature() {
    let (client, transport) = authed_client();
    transport.respond_ok(serde_json::json!({
        "requestId": "dr1",
        "deviceId": "d2",
        "state": "approved"
    }));
    let device_key = key();
    let pending_pubkey = DeviceKey::from_seed([22_u8; 32]).public_key_base64url();
    let fingerprint = "a1b2c3d4e5f67890";
    let canonical =
        build_approve_device_message(ACCOUNT, "dr1", &pending_pubkey, fingerprint, "app", AT);
    let response = client
        .approve_device_request(
            "dr1",
            &DeviceRequestApproveRequest {
                at: AT,
                signature: device_key.sign(canonical.as_bytes()).to_base64url(),
            },
        )
        .await
        .expect("批准");
    assert_eq!(response.state, "approved");
    assert_eq!(response.device_id, "d2");

    let request = &transport.requests()[0];
    assert_eq!(request.method, HttpMethod::Post);
    assert_eq!(
        request.url,
        format!("{BASE}/auth/device-requests/dr1/approve")
    );
    assert!(request.has_bearer_auth());
    let body: serde_json::Value = serde_json::from_slice(request.body.as_deref().unwrap()).unwrap();
    assert_eq!(body["at"], AT);
    let signature =
        Ed25519Signature::from_base64url(body["signature"].as_str().expect("signature"))
            .expect("签名格式");
    verify(device_key.public_key(), canonical.as_bytes(), &signature)
        .expect("批准签名可由老设备公钥验签（v0.4 §6.4）");
}

/// 拒绝：app token + 可选 reason。
#[tokio::test]
async fn reject_device_request_posts_reason_with_app_token() {
    let (client, transport) = authed_client();
    transport.respond_ok(serde_json::json!({}));
    client
        .reject_device_request(
            "dr1",
            &DeviceRequestRejectRequest {
                reason: Some("本人未发起该请求".to_owned()),
            },
        )
        .await
        .expect("拒绝");
    let request = &transport.requests()[0];
    assert_eq!(request.method, HttpMethod::Post);
    assert_eq!(
        request.url,
        format!("{BASE}/auth/device-requests/dr1/reject")
    );
    assert!(request.has_bearer_auth());
    let body: serde_json::Value = serde_json::from_slice(request.body.as_deref().unwrap()).unwrap();
    assert_eq!(body["reason"], "本人未发起该请求");
}

/// 设备列表：roles/fingerprint 解析（不回显 pubkey）。
#[tokio::test]
async fn list_devices_parses_roles_and_fingerprint() {
    let (client, transport) = authed_client();
    transport.respond_ok(serde_json::json!({
        "devices": [{
            "deviceId": "d1",
            "name": "Windows 台式机",
            "platform": "windows",
            "createdAt": AT - 1_000,
            "lastSeenAt": AT,
            "current": true,
            "revokedAt": null,
            "roles": ["app", "harness"],
            "fingerprint": "a1b2c3d4e5f67890"
        }],
        "limit": 10
    }));
    let list = client.list_devices().await.expect("设备列表");
    assert_eq!(list.limit, 10);
    assert_eq!(list.devices.len(), 1);
    let device = &list.devices[0];
    assert_eq!(device.device_id, "d1");
    assert!(device.current);
    assert_eq!(device.roles, vec![Role::App, Role::Harness]);
    assert_eq!(device.fingerprint, "a1b2c3d4e5f67890");
    assert!(transport.requests()[0].has_bearer_auth());
}

/// 改名：PATCH body `{name}`，随后重新拉列表取该设备。
#[tokio::test]
async fn rename_device_patches_then_refetches_list() {
    let (client, transport) = authed_client();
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
    let renamed = client.rename_device("d1", "新名字").await.expect("改名");
    assert_eq!(renamed.name, "新名字");
    let requests = transport.requests();
    assert_eq!(requests.len(), 2, "PATCH + 重新拉列表");
    assert_eq!(requests[0].method, HttpMethod::Patch);
    assert_eq!(requests[0].url, format!("{BASE}/auth/devices/d1"));
    assert!(requests[0].has_bearer_auth());
    let body: serde_json::Value =
        serde_json::from_slice(requests[0].body.as_deref().unwrap()).unwrap();
    assert_eq!(body["name"], "新名字");
    assert_eq!(requests[1].method, HttpMethod::Get);
    assert_eq!(requests[1].url, format!("{BASE}/auth/devices"));
}

/// 吊销设备：DELETE + app token。
#[tokio::test]
async fn revoke_device_deletes_with_app_token() {
    let (client, transport) = authed_client();
    transport.respond_ok(serde_json::json!({}));
    client.revoke_device("d2").await.expect("吊销");
    let request = &transport.requests()[0];
    assert_eq!(request.method, HttpMethod::Delete);
    assert_eq!(request.url, format!("{BASE}/auth/devices/d2"));
    assert!(request.has_bearer_auth());
}

/// 删除联系人：DELETE /agents/{id} + app token；响应体 {ok,agentId,deletedAt}/空体都接受。
#[tokio::test]
async fn delete_agent_sends_delete_with_app_token_and_tolerates_response_body() {
    let (client, transport) = authed_client();
    transport.respond_ok(serde_json::json!({
        "ok": true,
        "agentId": "a1",
        "deletedAt": 1_766_580_100_000_i64
    }));
    client.delete_agent("a1").await.expect("删除联系人");
    let request = &transport.requests()[0];
    assert_eq!(request.method, HttpMethod::Delete);
    assert_eq!(request.url, format!("{BASE}/agents/a1"));
    assert!(request.has_bearer_auth(), "app token");
    assert!(
        request.body.as_deref().is_none_or(|body| body.is_empty()),
        "DELETE /agents/{{id}} 无请求体"
    );
    // 空对象 / 空响应体同样 2xx 成功（不解析响应体，对服务端字段扩展前向兼容）。
    transport.respond_ok(serde_json::json!({}));
    client.delete_agent("a1").await.expect("空对象体也接受");
    transport.respond_raw(HttpResponse::new(200, Vec::new()));
    client.delete_agent("a1").await.expect("空响应体也接受");
    assert_eq!(transport.request_count(), 3);

    // 业务错误原样映射（不重试）。
    transport.respond_error(403, "forbidden_owner", "只有 owner 能删除该 agent");
    let error = client.delete_agent("a1").await.expect_err("403");
    assert_eq!(error.code(), Some("forbidden_owner"));
    assert!(error.to_string().contains("只有 owner"));
    transport.respond_error(404, "agent_not_found", "联系人不存在");
    let error = client.delete_agent("a1").await.expect_err("404");
    assert_eq!(error.code(), Some("agent_not_found"));
    assert_eq!(transport.request_count(), 5, "业务错误不重试");
}

/// 删除已吊销设备：POST /auth/devices/{id}/purge + 空对象体 + app token。
#[tokio::test]
async fn purge_device_posts_empty_body_with_app_token_and_maps_errors() {
    let (client, transport) = authed_client();
    transport.respond_ok(serde_json::json!({"ok": true, "deviceId": "d2"}));
    client.purge_device("d2").await.expect("purge");
    let request = &transport.requests()[0];
    assert_eq!(request.method, HttpMethod::Post);
    assert_eq!(request.url, format!("{BASE}/auth/devices/d2/purge"));
    assert!(request.has_bearer_auth(), "app token");
    let body: serde_json::Value =
        serde_json::from_slice(request.body.as_deref().expect("body")).expect("JSON body");
    assert_eq!(body, serde_json::json!({}), "请求体空对象");
    // 空响应体也接受（2xx 即成功）。
    transport.respond_raw(HttpResponse::new(200, Vec::new()));
    client.purge_device("d2").await.expect("空响应体也接受");
    assert_eq!(transport.request_count(), 2);

    // 409 device_not_revoked / 404 device_not_found 原样映射、不重试。
    transport.respond_error(409, "device_not_revoked", "只能删除已吊销的设备");
    let error = client.purge_device("d2").await.expect_err("409");
    assert_eq!(error.code(), Some("device_not_revoked"));
    transport.respond_error(404, "device_not_found", "设备不存在");
    let error = client.purge_device("d404").await.expect_err("404");
    assert_eq!(error.code(), Some("device_not_found"));
    assert_eq!(transport.request_count(), 4, "业务错误不重试");
}

/// 所有设备管理/批准端点无 token 时本地失败（不发请求，v0.4 §7 仅 app token）。
#[tokio::test]
async fn device_management_endpoints_require_token_before_network() {
    let (client, transport) = anonymous_client();
    let login_required = |error: CoreError| {
        assert!(matches!(
            error,
            CoreError::AuthRequired {
                reason: AuthRequiredReason::LoginRequired
            }
        ));
    };
    login_required(
        client
            .list_device_requests()
            .await
            .expect_err("列表需 token"),
    );
    login_required(client.list_devices().await.expect_err("设备列表需 token"));
    login_required(
        client
            .approve_device_request(
                "dr1",
                &DeviceRequestApproveRequest {
                    at: AT,
                    signature: "s".repeat(SIGNATURE_BASE64URL_LEN),
                },
            )
            .await
            .expect_err("批准需 token"),
    );
    login_required(
        client
            .reject_device_request("dr1", &DeviceRequestRejectRequest::default())
            .await
            .expect_err("拒绝需 token"),
    );
    login_required(
        client
            .rename_device("d1", "新名字")
            .await
            .expect_err("改名需 token"),
    );
    login_required(client.revoke_device("d1").await.expect_err("吊销需 token"));
    login_required(client.purge_device("d2").await.expect_err("purge 需 token"));
    login_required(
        client
            .delete_agent("a1")
            .await
            .expect_err("删除联系人需 token"),
    );
    assert_eq!(transport.request_count(), 0, "无 token 不得发请求");
}
