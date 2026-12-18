//! 新设备入网 + wipe 的 core 侧测试（mock transport / 内存 KeyStore/SecretStore；不联网）。
//!
//! 覆盖 ffi-contract §8.1 C 的 1–8、17 项：`begin/poll/complete/cancel`、`wipe`、
//! `stored_server_origin`；全部经 `Core` 公开 API，不触碰内部字段。

use std::path::PathBuf;
use std::sync::Arc;

use crate::config::{CoreConfig, ServerProfile};
use crate::crypto::{
    Ed25519Signature, InMemoryKeyStore, InMemorySecretStore, KeyId, KeyStore,
    build_device_request_message, build_login_message_v4, parse_public_key_base64url, verify,
};
use crate::db::{self, ConversationUpsert};
use crate::error::{CoreError, TransportKind};
use crate::net::{HttpMethod, HttpTransport, MemoryTransport};
use crate::protocol::types::{ConversationType, Role};
use crate::runtime::enrollment::{REQUEST_TOKEN_LEN, STATE_APPROVED, STATE_PENDING};
use crate::runtime::{Core, CoreIdentity, DeviceEnrollmentInfo, Event, LoginOutcome, SessionState};

const ACCOUNT: &str = "acc0000000001";
const OTHER_ACCOUNT: &str = "acc0000000002";
const ORIGIN: &str = "https://pod.example.com";
const TOKEN_1: &str = "AAECAwQFBgcICQoLDA0ODxAREhMUFRYXGBkaGxwdHh8";
const TOKEN_2: &str = "AQIDBAUGBwgJCgsMDQ4PEBESExQVFhcYGRobHB0eHyA";
const NONCE: &str = "AQIDBAUGBwgJCgsMDQ4PEBESExQVFhcYGRobHB0eHyA";
const PASSWORD: &str = "correct-horse-9";
const REQUEST_TOKEN: &str = "abcdefghijklmnopqrstuv";
const FINGERPRINT: &str = "a1b2c3d4e5f67890";
/// 服务端按 platform 分配的默认设备名（仅响应回填/本地展示缓存，客户端不上送）。
const DEVICE_NAME: &str = "Android 测试机";
const SERVER_TIME: i64 = 1_766_580_000_000;

fn config() -> CoreConfig {
    CoreConfig::new(
        ServerProfile::new(ORIGIN),
        PathBuf::from("unused-in-memory"),
    )
}

/// 测试装配：内存 Core + 可断言的三件依赖（传输/密钥库/token 库）。
struct Harness {
    core: Core,
    transport: Arc<MemoryTransport>,
    key_store: Arc<InMemoryKeyStore>,
    secret_store: Arc<InMemorySecretStore>,
}

fn harness() -> Harness {
    let mut core =
        Core::start_in_memory(config(), CoreIdentity::new(ACCOUNT, "d1")).expect("启动内核");
    let transport = Arc::new(MemoryTransport::new());
    let key_store = Arc::new(InMemoryKeyStore::new());
    let secret_store = Arc::new(InMemorySecretStore::new());
    core.install_key_store(key_store.clone());
    core.install_secret_store(secret_store.clone());
    core.install_transport(transport.clone() as Arc<dyn HttpTransport>)
        .expect("注入传输");
    let _ = core.drain_events();
    Harness {
        core,
        transport,
        key_store,
        secret_store,
    }
}

/// 未配置网络/未注入 store 的裸 Core（校验 `NotReady` 与本地守卫）。
fn bare_core() -> Core {
    Core::start_in_memory(config(), CoreIdentity::new(ACCOUNT, "d1")).expect("启动内核")
}

fn register_response(device_id: &str, token: &str) -> serde_json::Value {
    serde_json::json!({
        "accountId": ACCOUNT,
        "deviceId": device_id,
        "role": "app",
        "token": token,
        "account": {"accountId": ACCOUNT, "nickname": "新用户"},
        "serverTime": SERVER_TIME
    })
}

fn create_response(request_id: &str, device_id: &str, expires_at: i64) -> serde_json::Value {
    serde_json::json!({
        "requestId": request_id,
        "requestToken": REQUEST_TOKEN,
        "deviceId": device_id,
        "fingerprint": FINGERPRINT,
        "roles": ["app"],
        "expiresAt": expires_at,
        "serverTime": SERVER_TIME
    })
}

fn status_response(
    state: &str,
    pubkey: &str,
    device_name: &str,
    expires_at: i64,
    created_at: i64,
) -> serde_json::Value {
    serde_json::json!({
        "requestId": "dr1",
        "state": state,
        "deviceId": "d2",
        "newDevicePubkey": pubkey,
        "deviceName": device_name,
        "fingerprint": FINGERPRINT,
        "roles": ["app"],
        "expiresAt": expires_at,
        "createdAt": created_at
    })
}

fn challenge_response() -> serde_json::Value {
    serde_json::json!({
        "accountId": ACCOUNT,
        "nonce": NONCE,
        "at": SERVER_TIME,
        "expiresAt": SERVER_TIME + 120_000
    })
}

fn request_body(request: &crate::net::HttpRequest) -> serde_json::Value {
    serde_json::from_slice(request.body.as_deref().expect("请求体")).expect("请求体 JSON")
}

fn last_body(transport: &MemoryTransport) -> serde_json::Value {
    request_body(&transport.last_request().expect("应有请求"))
}

fn create_pubkey(transport: &MemoryTransport) -> String {
    last_body(transport)["device"]["pubkey"]
        .as_str()
        .expect("create 请求含 device.pubkey")
        .to_owned()
}

/// 断言 `complete` 的 409 错误形状（`code` + `details.reason`）。
fn assert_resolved_error(error: CoreError, expected_reason: &str) {
    match error {
        CoreError::Protocol {
            status,
            code,
            retryable,
            details,
            ..
        } => {
            assert_eq!(status, 409, "already_resolved 必须 409");
            assert_eq!(code, "device_request_already_resolved");
            assert!(!retryable, "入网终态不可重试");
            assert_eq!(
                details.and_then(|details| details.reason).as_deref(),
                Some(expected_reason),
                "details.reason 应为服务端终态串"
            );
        }
        other => panic!("期望 409 device_request_already_resolved，实际 {other:?}"),
    }
}

// ---------------------------------------------------------------------
// E1 begin
// ---------------------------------------------------------------------

#[tokio::test]
async fn begin_creates_pending_and_signs_device_request_proof() {
    let mut h = harness();
    let expires = db::now_ms() + 600_000;
    h.transport
        .respond_ok(create_response("dr1", "d2", expires));

    let info = h
        .core
        .begin_device_enrollment(ACCOUNT, PASSWORD)
        .await
        .expect("begin");
    assert_eq!(info.request_id, "dr1");
    assert_eq!(info.device_id, "d2");
    assert_eq!(
        info.device_name, "",
        "begin 不再上送/返回设备名；deviceName 由 poll 以服务端默认名回填"
    );
    assert_eq!(info.fingerprint, FINGERPRINT);
    assert_eq!(info.state, STATE_PENDING);
    assert!(info.expires_at > info.created_at);
    assert!(
        !format!("{info:?}").contains(REQUEST_TOKEN),
        "requestToken 不得出现在快照/Debug"
    );

    // 密钥与状态：暂存 1 条；begin 不写 meta / 不建会话。
    assert_eq!(h.key_store.len(), 1, "begin 生成并暂存新设备密钥");
    assert!(
        h.core.stored_identity().expect("读身份").is_none(),
        "begin 不写身份 meta"
    );
    assert!(!h.core.session().has_token(), "begin 不建会话");

    // 请求构造：POST /auth/device-requests，无 Bearer；角色/密码/设备/proof。
    let requests = h.transport.requests();
    assert_eq!(requests.len(), 1);
    assert_eq!(requests[0].method, HttpMethod::Post);
    assert_eq!(requests[0].url, format!("{ORIGIN}/auth/device-requests"));
    assert!(!requests[0].has_bearer_auth(), "入网创建不需要 token");
    let body = request_body(&requests[0]);
    assert_eq!(body["accountId"], ACCOUNT);
    assert_eq!(body["password"], PASSWORD);
    assert_eq!(body["roles"], serde_json::json!(["app"]));
    assert!(
        body["device"].get("name").is_none(),
        "入网创建请求不得上送设备名（服务端按 platform 分配默认名）：{body}"
    );
    assert!(
        body["device"].get("platform").is_none(),
        "platform 默认 None（D12）"
    );
    let pubkey = body["device"]["pubkey"].as_str().expect("pubkey");
    assert_eq!(pubkey.len(), crate::crypto::PUBLIC_KEY_BASE64URL_LEN);
    let proof = &body["proof"];
    let at = proof["at"].as_i64().expect("proof.at");
    let signature = proof["signature"].as_str().expect("proof.signature");
    let canonical = build_device_request_message(ACCOUNT, "app", pubkey, at);
    let public_key = parse_public_key_base64url(pubkey).expect("公钥");
    let signature = Ed25519Signature::from_base64url(signature).expect("签名格式");
    verify(&public_key, canonical.as_bytes(), &signature)
        .expect("proof 必须用新设备私钥签 pod-v4-device-request（roles=app）");
}

#[tokio::test]
async fn begin_validates_input_before_network() {
    let mut h = harness();

    // accountId 非法（旧 u{n}/长度不符）：400 invalid_account_id。
    let error = h
        .core
        .begin_device_enrollment("u1", PASSWORD)
        .await
        .expect_err("accountId 非法");
    assert!(matches!(
        &error,
        CoreError::Protocol { status: 400, code, .. } if code == "invalid_account_id"
    ));
    // 空密码 → 400 invalid_password。
    let error = h
        .core
        .begin_device_enrollment(ACCOUNT, "")
        .await
        .expect_err("空密码");
    assert!(matches!(
        &error,
        CoreError::Protocol { status: 400, code, .. } if code == "invalid_password"
    ));
    assert_eq!(h.transport.request_count(), 0, "本地校验失败不得联网");
    assert_eq!(h.key_store.len(), 0, "本地校验失败不得生成密钥");

    // 网络未配置 → NotReady（在生成密钥前失败）。
    let mut bare = bare_core();
    let error = bare
        .begin_device_enrollment(ACCOUNT, PASSWORD)
        .await
        .expect_err("未配置网络");
    assert!(matches!(error, CoreError::NotReady { .. }));
}

#[tokio::test]
async fn begin_rejects_logged_in_and_other_account_binding() {
    // 1) 已登录 → NotReady（不联网）。
    let mut h = harness();
    h.transport.respond_ok(register_response("d1", TOKEN_1));
    h.core.register(PASSWORD, None, None).await.expect("注册");
    let before = h.transport.request_count();
    let error = h
        .core
        .begin_device_enrollment(ACCOUNT, PASSWORD)
        .await
        .expect_err("已登录");
    assert!(matches!(&error, CoreError::NotReady { reason } if reason.contains("已登录")));
    assert_eq!(h.transport.request_count(), before, "已登录守卫不得联网");

    // 2) 登出后保留身份：他账号入网被单机单账号守卫拦截（不联网、不删旧密钥）。
    h.transport.respond_ok(serde_json::json!({}));
    h.core.logout().await.expect("登出");
    let before = h.transport.request_count();
    let error = h
        .core
        .begin_device_enrollment(OTHER_ACCOUNT, PASSWORD)
        .await
        .expect_err("他账号");
    assert!(matches!(&error, CoreError::NotReady { reason } if reason.contains("其它账号")));
    assert_eq!(h.transport.request_count(), before, "他账号守卫不得联网");
    assert_eq!(h.key_store.len(), 1, "守卫拒绝不删旧身份密钥");

    // 3) 同账号允许重新入网（设备被吊销后重新配对场景）；begin 不删旧密钥。
    let expires = db::now_ms() + 600_000;
    h.transport
        .respond_ok(create_response("dr9", "d9", expires));
    let info = h
        .core
        .begin_device_enrollment(ACCOUNT, PASSWORD)
        .await
        .expect("同账号重入网");
    assert_eq!(info.request_id, "dr9");
    assert_eq!(info.device_id, "d9");
    assert_eq!(
        h.key_store.len(),
        2,
        "新暂存密钥 + 旧身份密钥（complete 成功后才删旧）"
    );
}

#[tokio::test]
async fn begin_wrong_password_rolls_back_key_without_auth_required() {
    let mut h = harness();
    h.transport
        .respond_error(401, "invalid_credentials", "账号或密码错误");
    let error = h
        .core
        .begin_device_enrollment(ACCOUNT, "wrong-password")
        .await
        .expect_err("错密码");
    match error {
        CoreError::Protocol { status, code, .. } => assert_eq!(
            (status, code.as_str()),
            (401, "invalid_credentials"),
            "入网 401 是业务失败，不是 AuthRequired"
        ),
        other => panic!("期望 Protocol 401 invalid_credentials，实际 {other:?}"),
    }
    assert_eq!(h.key_store.len(), 0, "失败必须回滚暂存密钥");
    assert!(!h.core.session().has_token(), "入网失败不得建立会话");
    let events = h.core.drain_events();
    assert!(
        events.iter().any(|event| matches!(
            event,
            Event::Error {
                scope: "net.enrollment.begin",
                ..
            }
        )),
        "begin 失败应发 Error 事件：{events:?}"
    );
    assert!(
        !events
            .iter()
            .any(|event| matches!(event, Event::AuthRequired { .. })),
        "入网阶段不得误发 AuthRequired：{events:?}"
    );
}

#[tokio::test]
async fn begin_is_idempotent_while_pending_and_prunes_expired() {
    let mut h = harness();
    let expires = db::now_ms() + 600_000;
    h.transport
        .respond_ok(create_response("dr1", "d2", expires));
    let first = h
        .core
        .begin_device_enrollment(ACCOUNT, PASSWORD)
        .await
        .expect("begin");
    assert_eq!(h.transport.request_count(), 1);
    assert_eq!(h.key_store.len(), 1);

    // 同账号未终态/未过期/未完成 → 直接返回原记录（不联网、不新建 key）。
    let second = h
        .core
        .begin_device_enrollment(ACCOUNT, PASSWORD)
        .await
        .expect("幂等");
    assert_eq!(second, first, "幂等命中返回同一快照");
    assert_eq!(h.transport.request_count(), 1, "幂等命中不得联网");
    assert_eq!(h.key_store.len(), 1, "幂等命中不得新建密钥");

    // 服务端把 expiresAt 回填为已过去 → 下次 begin 视为过期：清理旧记录/密钥并新建。
    let pubkey = create_pubkey(&h.transport);
    h.transport
        .respond_ok(status_response("pending", &pubkey, DEVICE_NAME, 1, 1));
    let polled = h.core.poll_device_enrollment("dr1").await.expect("poll");
    assert_eq!(polled.expires_at, 1, "expiresAt 以服务端为准");
    h.transport
        .respond_ok(create_response("dr2", "d3", db::now_ms() + 600_000));
    let third = h
        .core
        .begin_device_enrollment(ACCOUNT, PASSWORD)
        .await
        .expect("过期后重新 begin");
    assert_eq!(third.request_id, "dr2");
    assert_eq!(third.device_id, "d3");
    assert_eq!(h.key_store.len(), 1, "旧暂存密钥被清理，只剩新密钥");
    assert_eq!(h.transport.request_count(), 3, "create + poll + create");

    // 旧记录已清理 → poll/complete 404 且不联网。
    let before = h.transport.request_count();
    assert!(matches!(
        h.core.poll_device_enrollment("dr1").await,
        Err(CoreError::Protocol { status: 404, code, .. }) if code == "device_request_not_found"
    ));
    assert!(matches!(
        h.core.complete_device_enrollment("dr1").await,
        Err(CoreError::Protocol { status: 404, code, .. }) if code == "device_request_not_found"
    ));
    assert_eq!(h.transport.request_count(), before, "旧记录已清理不得联网");
}

// ---------------------------------------------------------------------
// E2 poll
// ---------------------------------------------------------------------

#[tokio::test]
async fn poll_uses_request_token_and_server_fields() {
    let mut h = harness();
    let expires = db::now_ms() + 600_000;
    h.transport
        .respond_ok(create_response("dr1", "d2", expires));
    h.core
        .begin_device_enrollment(ACCOUNT, PASSWORD)
        .await
        .expect("begin");
    let pubkey = create_pubkey(&h.transport);

    // pending：deviceName/fingerprint/createdAt/expiresAt 以服务端为准。
    let server_created = SERVER_TIME;
    let server_expires = db::now_ms() + 900_000;
    h.transport.respond_ok(status_response(
        "pending",
        &pubkey,
        "服务端规范化名",
        server_expires,
        server_created,
    ));
    let info = h
        .core
        .poll_device_enrollment("dr1")
        .await
        .expect("poll pending");
    assert_eq!(info.state, "pending");
    assert_eq!(info.device_name, "服务端规范化名");
    assert_eq!(info.created_at, server_created);
    assert_eq!(info.expires_at, server_expires);
    let request = h.transport.last_request().expect("轮询请求");
    assert_eq!(request.method, HttpMethod::Get);
    assert_eq!(request.url, format!("{ORIGIN}/auth/device-requests/dr1"));
    assert_eq!(
        request.header("x-device-request-token"),
        Some(REQUEST_TOKEN),
        "轮询用 X-Device-Request-Token 承载 requestToken"
    );
    assert!(!request.has_bearer_auth(), "轮询不带 Bearer");
    assert_eq!(
        request.header("x-device-request-token").unwrap().len(),
        REQUEST_TOKEN_LEN
    );
    assert_eq!(h.key_store.len(), 1, "pending 保留暂存密钥");

    // approved：保留密钥与记录（complete 要用）。
    h.transport.respond_ok(status_response(
        "approved",
        &pubkey,
        "",
        server_expires,
        server_created,
    ));
    let info = h
        .core
        .poll_device_enrollment("dr1")
        .await
        .expect("poll approved");
    assert_eq!(info.state, STATE_APPROVED);
    assert_eq!(
        info.device_name, "服务端规范化名",
        "服务端空 deviceName 保留已缓存值"
    );
    assert_eq!(h.key_store.len(), 1, "approved 保留密钥");

    // rejected：删暂存密钥、保留记录（供 complete 返回 409 本地终态）。
    h.transport.respond_ok(status_response(
        "rejected",
        &pubkey,
        "",
        server_expires,
        server_created,
    ));
    let info = h
        .core
        .poll_device_enrollment("dr1")
        .await
        .expect("poll rejected");
    assert_eq!(info.state, "rejected");
    assert!(info.is_terminal());
    assert_eq!(h.key_store.len(), 0, "终态必须删暂存密钥");
    let before = h.transport.request_count();
    assert_resolved_error(
        h.core
            .complete_device_enrollment("dr1")
            .await
            .expect_err("终态 complete"),
        "rejected",
    );
    assert_eq!(
        h.transport.request_count(),
        before,
        "本地终态 complete 不得联网"
    );
}

#[tokio::test]
async fn poll_not_found_cleans_record_and_key_without_error_event() {
    let mut h = harness();
    h.transport
        .respond_ok(create_response("dr1", "d2", db::now_ms() + 600_000));
    h.core
        .begin_device_enrollment(ACCOUNT, PASSWORD)
        .await
        .expect("begin");
    let _ = h.core.drain_events();

    h.transport
        .respond_error(404, "device_request_not_found", "入网请求不存在或已过期");
    let error = h.core.poll_device_enrollment("dr1").await.expect_err("404");
    assert!(matches!(
        &error,
        CoreError::Protocol { status: 404, code, .. } if code == "device_request_not_found"
    ));
    assert_eq!(h.key_store.len(), 0, "404 清理暂存密钥");
    assert!(
        h.core.drain_events().is_empty(),
        "404 是预期终态，不 note_net_error/不发事件"
    );

    // 记录已移除 → 后续 poll/complete 404 且不联网（不调 note_net_error）。
    let before = h.transport.request_count();
    assert!(matches!(
        h.core.poll_device_enrollment("dr1").await,
        Err(CoreError::Protocol { status: 404, code, .. }) if code == "device_request_not_found"
    ));
    assert!(matches!(
        h.core.complete_device_enrollment("dr1").await,
        Err(CoreError::Protocol { status: 404, code, .. }) if code == "device_request_not_found"
    ));
    assert_eq!(
        h.transport.request_count(),
        before,
        "未知 requestId 不发网络"
    );
}

#[tokio::test]
async fn poll_transport_failure_keeps_record_for_retry() {
    let mut h = harness();
    h.transport
        .respond_ok(create_response("dr1", "d2", db::now_ms() + 600_000));
    h.core
        .begin_device_enrollment(ACCOUNT, PASSWORD)
        .await
        .expect("begin");
    let pubkey = create_pubkey(&h.transport);
    let _ = h.core.drain_events();

    h.transport.fail_next(CoreError::Transport {
        kind: TransportKind::Timeout,
        message: "连接超时".to_owned(),
        retryable: true,
    });
    let error = h
        .core
        .poll_device_enrollment("dr1")
        .await
        .expect_err("超时");
    assert!(matches!(
        &error,
        CoreError::Transport {
            kind: TransportKind::Timeout,
            retryable: true,
            ..
        }
    ));
    assert_eq!(h.key_store.len(), 1, "非终态错误保留暂存密钥");
    let events = h.core.drain_events();
    assert!(
        events.iter().any(|event| matches!(
            event,
            Event::Error {
                scope: "net.enrollment.poll",
                ..
            }
        )),
        "Transport 失败应发 Error 事件：{events:?}"
    );
    assert!(
        !events
            .iter()
            .any(|event| matches!(event, Event::AuthRequired { .. })),
        "poll 失败不得发 AuthRequired"
    );

    // 重试成功：记录/密钥仍在。
    let expires = db::now_ms() + 900_000;
    h.transport.respond_ok(status_response(
        "pending",
        &pubkey,
        DEVICE_NAME,
        expires,
        SERVER_TIME,
    ));
    let info = h
        .core
        .poll_device_enrollment("dr1")
        .await
        .expect("重试成功");
    assert_eq!(info.state, "pending");
    assert_eq!(h.key_store.len(), 1);
}

// ---------------------------------------------------------------------
// E3 complete
// ---------------------------------------------------------------------

/// 走完「begin → poll approved → challenge → login」的准备，返回 (pubkey, key_id)。
async fn begin_and_approve(h: &mut Harness, expires: i64) -> (String, KeyId) {
    h.transport
        .respond_ok(create_response("dr1", "d2", expires));
    h.core
        .begin_device_enrollment(ACCOUNT, PASSWORD)
        .await
        .expect("begin");
    let pubkey = create_pubkey(&h.transport);
    let key_id = KeyId::from_public_key(&parse_public_key_base64url(&pubkey).expect("公钥"));
    h.transport.respond_ok(status_response(
        "approved",
        &pubkey,
        DEVICE_NAME,
        expires,
        SERVER_TIME,
    ));
    (pubkey, key_id)
}

#[tokio::test]
async fn complete_approved_logs_in_and_commits_auth() {
    let mut h = harness();
    let expires = db::now_ms() + 600_000;
    let (pubkey, key_id) = begin_and_approve(&mut h, expires).await;
    h.transport.respond_ok(challenge_response());
    h.transport.respond_ok(register_response("d2", TOKEN_1));
    let _ = h.core.drain_events();

    let outcome = h
        .core
        .complete_device_enrollment("dr1")
        .await
        .expect("complete");
    assert_eq!(outcome.session.account_id, ACCOUNT);
    assert_eq!(outcome.session.device_id, "d2");
    assert_eq!(outcome.session.role, Role::App);
    assert!(outcome.recovery_seed.is_none(), "入网完成不返回恢复种子");
    assert!(
        !format!("{outcome:?}").contains(TOKEN_1),
        "AuthOutcome Debug 不得泄露 token"
    );

    // 会话与持久化（commit_auth：meta → token → 内存会话/身份 → 事件）。
    assert!(h.core.session().has_token());
    assert_eq!(h.core.session().token().as_deref(), Some(TOKEN_1));
    let stored = h.core.stored_identity().expect("读身份").expect("已绑定");
    assert_eq!(stored.account_id, ACCOUNT);
    assert_eq!(stored.device_id, "d2");
    assert_eq!(stored.key_id, key_id.as_str());
    assert_eq!(
        h.core.stored_server_origin().expect("origin").as_deref(),
        Some(ORIGIN)
    );
    assert_eq!(h.key_store.len(), 1, "入网密钥成为正式设备密钥（保留）");
    assert_eq!(h.secret_store.len(), 1, "token 写入 SecretStore");

    // 事件：SessionStateChanged(Authenticated)（入网完成同 login 收尾）。
    let events = h.core.drain_events();
    assert!(
        events.iter().any(|event| matches!(
            event,
            Event::SessionStateChanged {
                state: SessionState::Authenticated,
                account_id: Some(account_id),
                device_id: Some(device_id),
            } if account_id == ACCOUNT && device_id == "d2"
        )),
        "应投递 SessionStateChanged(Authenticated)：{events:?}"
    );

    // 请求序列：create → poll → challenge → login；登录签名用入网私钥签含 role=app 的 canonical。
    let requests = h.transport.requests();
    let urls: Vec<String> = requests.iter().map(|request| request.url.clone()).collect();
    let expected = vec![
        format!("{ORIGIN}/auth/device-requests"),
        format!("{ORIGIN}/auth/device-requests/dr1"),
        format!("{ORIGIN}/auth/challenge"),
        format!("{ORIGIN}/auth/login"),
    ];
    assert_eq!(
        urls, expected,
        "complete 必须先轮询确认 approved 再挑战登录"
    );
    let login = request_body(&requests[3]);
    assert_eq!(login["accountId"], ACCOUNT);
    assert_eq!(login["deviceId"], "d2");
    assert_eq!(login["role"], "app");
    assert_eq!(login["nonce"], NONCE);
    let canonical = build_login_message_v4(ACCOUNT, "d2", "app", NONCE, SERVER_TIME);
    let signature =
        Ed25519Signature::from_base64url(login["signature"].as_str().expect("签名")).expect("签名");
    verify(
        &parse_public_key_base64url(&pubkey).expect("公钥"),
        canonical.as_bytes(),
        &signature,
    )
    .expect("登录签名必须用入网私钥签 pod-v4-login（含 role=app）");

    // 幂等：再次 complete 不联网、返回同会话、不重复发事件。
    let before = h.transport.request_count();
    let again = h
        .core
        .complete_device_enrollment("dr1")
        .await
        .expect("幂等 complete");
    assert_eq!(again.session, outcome.session);
    assert!(again.recovery_seed.is_none());
    assert_eq!(h.transport.request_count(), before, "幂等重入不得联网");
    assert!(h.core.drain_events().is_empty(), "幂等重入不得重复发事件");
}

#[tokio::test]
async fn complete_pending_returns_request_not_pending_and_keeps_key() {
    let mut h = harness();
    let expires = db::now_ms() + 600_000;
    h.transport
        .respond_ok(create_response("dr1", "d2", expires));
    h.core
        .begin_device_enrollment(ACCOUNT, PASSWORD)
        .await
        .expect("begin");
    let pubkey = create_pubkey(&h.transport);
    h.transport.respond_ok(status_response(
        "pending",
        &pubkey,
        DEVICE_NAME,
        expires,
        SERVER_TIME,
    ));

    let error = h
        .core
        .complete_device_enrollment("dr1")
        .await
        .expect_err("未批准");
    match error {
        CoreError::Protocol {
            status,
            code,
            retryable,
            details,
            ..
        } => {
            assert_eq!((status, code.as_str()), (409, "request_not_pending"));
            assert!(!retryable);
            assert!(details.is_none(), "request_not_pending 不带 details");
        }
        other => panic!("期望 409 request_not_pending，实际 {other:?}"),
    }
    assert_eq!(
        h.key_store.len(),
        1,
        "pending 保留密钥/记录可再 poll/complete"
    );
    assert_eq!(h.transport.request_count(), 2, "create + poll（未进登录）");
    assert!(!h.core.session().has_token());
    assert!(h.core.stored_identity().expect("读身份").is_none());
}

#[tokio::test]
async fn complete_unknown_or_cancelled_request_returns_404_without_network() {
    let mut h = harness();
    // 未知 requestId：404 且不发网络。
    assert!(matches!(
        h.core.complete_device_enrollment("dr404").await,
        Err(CoreError::Protocol { status: 404, code, .. }) if code == "device_request_not_found"
    ));
    assert_eq!(h.transport.request_count(), 0, "未知 requestId 不得联网");

    // cancel 后：记录移除 + 暂存密钥删除；poll/complete → 404 且不联网。
    let expires = db::now_ms() + 600_000;
    h.transport
        .respond_ok(create_response("dr1", "d2", expires));
    h.core
        .begin_device_enrollment(ACCOUNT, PASSWORD)
        .await
        .expect("begin");
    assert_eq!(h.key_store.len(), 1);
    h.core.cancel_device_enrollment("dr1");
    assert_eq!(h.key_store.len(), 0, "cancel 删除暂存密钥");
    let before = h.transport.request_count();
    assert!(matches!(
        h.core.complete_device_enrollment("dr1").await,
        Err(CoreError::Protocol { status: 404, code, .. }) if code == "device_request_not_found"
    ));
    assert!(matches!(
        h.core.poll_device_enrollment("dr1").await,
        Err(CoreError::Protocol { status: 404, code, .. }) if code == "device_request_not_found"
    ));
    assert_eq!(h.transport.request_count(), before, "cancel 后不得联网");
    // 幂等：重复 cancel / 未知 id 均无操作。
    h.core.cancel_device_enrollment("dr1");
    h.core.cancel_device_enrollment("dr404");
}

#[tokio::test]
async fn complete_server_404_cleans_record_and_key() {
    let mut h = harness();
    h.transport
        .respond_ok(create_response("dr1", "d2", db::now_ms() + 600_000));
    h.core
        .begin_device_enrollment(ACCOUNT, PASSWORD)
        .await
        .expect("begin");
    h.transport
        .respond_error(404, "device_request_not_found", "入网请求不存在或已过期");
    let error = h
        .core
        .complete_device_enrollment("dr1")
        .await
        .expect_err("404");
    assert!(matches!(
        &error,
        CoreError::Protocol { status: 404, code, .. } if code == "device_request_not_found"
    ));
    assert_eq!(h.key_store.len(), 0, "404 清理暂存密钥");
    let before = h.transport.request_count();
    assert!(matches!(
        h.core.complete_device_enrollment("dr1").await,
        Err(CoreError::Protocol { status: 404, code, .. }) if code == "device_request_not_found"
    ));
    assert_eq!(h.transport.request_count(), before, "记录已清理不得联网");
}

#[tokio::test]
async fn complete_rejected_from_server_marks_resolved_and_deletes_key() {
    let mut h = harness();
    let expires = db::now_ms() + 600_000;
    h.transport
        .respond_ok(create_response("dr1", "d2", expires));
    h.core
        .begin_device_enrollment(ACCOUNT, PASSWORD)
        .await
        .expect("begin");
    let pubkey = create_pubkey(&h.transport);
    h.transport.respond_ok(status_response(
        "expired",
        &pubkey,
        DEVICE_NAME,
        expires,
        SERVER_TIME,
    ));

    assert_resolved_error(
        h.core
            .complete_device_enrollment("dr1")
            .await
            .expect_err("expired"),
        "expired",
    );
    assert_eq!(h.key_store.len(), 0, "服务端终态删暂存密钥");
    assert!(!h.core.session().has_token());

    // 记录置本地终态：再次 complete 不联网、仍 409 already_resolved。
    let before = h.transport.request_count();
    assert_resolved_error(
        h.core
            .complete_device_enrollment("dr1")
            .await
            .expect_err("本地终态"),
        "expired",
    );
    assert_eq!(h.transport.request_count(), before, "本地终态不得联网");
}

#[tokio::test]
async fn complete_login_failure_keeps_record_and_can_retry() {
    let mut h = harness();
    let expires = db::now_ms() + 600_000;
    let (pubkey, _key_id) = begin_and_approve(&mut h, expires).await;
    let _ = h.core.drain_events();

    // 第一次：poll approved → challenge ok → login 500 → 保留记录/密钥可重试。
    h.transport.respond_ok(challenge_response());
    h.transport.respond_error(500, "internal", "服务端内部错误");
    let error = h
        .core
        .complete_device_enrollment("dr1")
        .await
        .expect_err("500");
    assert!(matches!(
        &error,
        CoreError::Protocol { status: 500, code, .. } if code == "internal"
    ));
    assert_eq!(h.key_store.len(), 1, "登录失败保留暂存密钥/记录可重试");
    assert!(
        h.core.stored_identity().expect("读身份").is_none(),
        "登录失败不得写入身份 meta"
    );
    assert!(!h.core.session().has_token());
    let events = h.core.drain_events();
    assert!(
        events.iter().any(|event| matches!(
            event,
            Event::Error {
                scope: "net.enrollment.login",
                ..
            }
        )),
        "登录失败应发 Error 事件：{events:?}"
    );
    assert!(
        !events
            .iter()
            .any(|event| matches!(event, Event::AuthRequired { .. })),
        "入网登录失败不得误发 AuthRequired：{events:?}"
    );

    // 重试：poll approved → challenge → login 成功。
    h.transport.respond_ok(status_response(
        "approved",
        &pubkey,
        DEVICE_NAME,
        expires,
        SERVER_TIME,
    ));
    h.transport.respond_ok(challenge_response());
    h.transport.respond_ok(register_response("d2", TOKEN_1));
    let outcome = h
        .core
        .complete_device_enrollment("dr1")
        .await
        .expect("重试成功");
    assert_eq!(outcome.session.device_id, "d2");
    assert_eq!(h.key_store.len(), 1);
    assert!(h.core.session().has_token());
}

#[tokio::test]
async fn complete_missing_key_returns_crypto_and_cleans_record() {
    let mut h = harness();
    let expires = db::now_ms() + 600_000;
    let (_pubkey, key_id) = begin_and_approve(&mut h, expires).await;
    // 模拟 Keystore 丢失入网密钥（如用户清数据/Keystore alias 失效）。
    h.key_store.delete(&key_id).expect("删密钥");
    assert_eq!(h.key_store.len(), 0);

    let error = h
        .core
        .complete_device_enrollment("dr1")
        .await
        .expect_err("密钥缺失");
    assert!(matches!(error, CoreError::Crypto(_)), "密钥缺失 → Crypto");
    assert!(!h.core.session().has_token());
    assert!(h.core.stored_identity().expect("读身份").is_none());
    let before = h.transport.request_count();
    assert!(matches!(
        h.core.complete_device_enrollment("dr1").await,
        Err(CoreError::Protocol { status: 404, code, .. }) if code == "device_request_not_found"
    ));
    assert_eq!(
        h.transport.request_count(),
        before,
        "密钥缺失后记录清理，不得联网"
    );
}

#[tokio::test]
async fn complete_when_logged_in_returns_not_ready() {
    let mut h = harness();
    let expires = db::now_ms() + 600_000;
    h.transport
        .respond_ok(create_response("dr1", "d2", expires));
    h.core
        .begin_device_enrollment(ACCOUNT, PASSWORD)
        .await
        .expect("begin");
    // 另一条认证链路成功（如注册首设备）→ 已登录；此时完成未完成入网记录 → NotReady。
    h.transport.respond_ok(register_response("d7", TOKEN_1));
    h.core.register(PASSWORD, None, None).await.expect("注册");
    let before = h.transport.request_count();
    let error = h
        .core
        .complete_device_enrollment("dr1")
        .await
        .expect_err("已登录");
    assert!(matches!(&error, CoreError::NotReady { reason } if reason.contains("已登录")));
    assert_eq!(h.transport.request_count(), before, "已登录守卫不得联网");
    assert_eq!(h.key_store.len(), 2, "入网暂存密钥 + 注册设备密钥均保留");
}

#[tokio::test]
async fn complete_cleans_old_key_on_same_account_reenroll() {
    let mut h = harness();
    // 旧身份：注册成功（旧设备密钥 d1）。
    h.transport.respond_ok(register_response("d1", TOKEN_1));
    h.core.register(PASSWORD, None, None).await.expect("注册");
    let old_key_id = h
        .core
        .stored_identity()
        .expect("读身份")
        .expect("已绑定")
        .key_id;
    assert_eq!(h.key_store.len(), 1);
    // 登出（保留旧密钥）后同账号重新入网。
    h.transport.respond_ok(serde_json::json!({}));
    h.core.logout().await.expect("登出");
    let _ = h.core.drain_events();

    let expires = db::now_ms() + 600_000;
    let (_pubkey, new_key_id) = begin_and_approve(&mut h, expires).await;
    assert_eq!(
        h.key_store.len(),
        2,
        "旧身份密钥 + 新暂存密钥（begin 不删旧 key）"
    );
    h.transport.respond_ok(challenge_response());
    h.transport.respond_ok(register_response("d2", TOKEN_2));
    let outcome = h
        .core
        .complete_device_enrollment("dr1")
        .await
        .expect("重入网完成");
    assert_eq!(outcome.session.device_id, "d2");

    // 新身份生效；旧同账号 key 被 best-effort 删除。
    let stored = h.core.stored_identity().expect("读身份").expect("已绑定");
    assert_eq!(stored.key_id, new_key_id.as_str());
    assert_ne!(stored.key_id, old_key_id, "新设备密钥替换旧密钥");
    assert_eq!(h.key_store.len(), 1, "旧身份密钥已删除，只剩新设备密钥");
    let old_key = KeyId::parse(old_key_id).expect("旧 keyId");
    assert!(
        h.key_store.load(&old_key).expect("读旧密钥").is_none(),
        "旧 key 记录必须已删"
    );
}

#[tokio::test]
async fn cancel_after_completed_is_noop_and_keeps_device_key() {
    let mut h = harness();
    let expires = db::now_ms() + 600_000;
    let _ = begin_and_approve(&mut h, expires).await;
    h.transport.respond_ok(challenge_response());
    h.transport.respond_ok(register_response("d2", TOKEN_1));
    let outcome = h
        .core
        .complete_device_enrollment("dr1")
        .await
        .expect("complete");
    let _ = h.core.drain_events();
    let before = h.transport.request_count();

    h.core.cancel_device_enrollment("dr1");
    assert_eq!(h.key_store.len(), 1, "已完成记录 cancel 不得删正式设备密钥");
    let again = h
        .core
        .complete_device_enrollment("dr1")
        .await
        .expect("仍幂等");
    assert_eq!(again.session, outcome.session);
    assert_eq!(
        h.transport.request_count(),
        before,
        "cancel 已完成 + 幂等 complete 不联网"
    );
}

// ---------------------------------------------------------------------
// wipe
// ---------------------------------------------------------------------

#[tokio::test]
async fn wipe_clears_local_data_and_keeps_network_config() {
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |delta| delta.as_nanos());
    let data_dir =
        std::env::temp_dir().join(format!("pod-core-wipe-{}-{nanos}", std::process::id()));
    let cfg = CoreConfig::new(ServerProfile::new(ORIGIN), &data_dir);
    let mut core =
        Core::start(cfg.clone(), CoreIdentity::new(ACCOUNT, "d1")).expect("启动磁盘内核");
    let transport = Arc::new(MemoryTransport::new());
    let key_store = Arc::new(InMemoryKeyStore::new());
    let secret_store = Arc::new(InMemorySecretStore::new());
    core.install_key_store(key_store.clone());
    core.install_secret_store(secret_store.clone());
    core.install_transport(transport.clone() as Arc<dyn HttpTransport>)
        .expect("注入传输");
    let _ = core.drain_events();

    // 注册（设备 d9，用于证明 wipe 后 identity 复位为初始占位 d1）。
    transport.respond_ok(register_response("d9", TOKEN_1));
    core.register(PASSWORD, None, None).await.expect("注册");
    assert_eq!(core.identity().device_id, "d9");
    assert_eq!(
        core.stored_server_origin().expect("origin").as_deref(),
        Some(ORIGIN)
    );

    // 本地数据：会话 + 消息 + 缓存字节。
    let mut upsert = ConversationUpsert::new("c3", ConversationType::DmAgent);
    upsert.last_seq = 1;
    core.upsert_conversation(&upsert).expect("登记会话");
    transport.respond_ok(serde_json::json!({
        "duplicate": false,
        "message": {
            "messageId": "m1", "conversationId": "c3", "seq": 1,
            "sender": {"kind": "account", "id": ACCOUNT}, "text": "hi",
            "at": SERVER_TIME, "attachments": [], "mentions": []
        }
    }));
    core.send_message("c3", "hi", "cmid-1").await.expect("发送");
    assert_eq!(core.conversations(false, 50).expect("会话").len(), 1);
    std::fs::create_dir_all(cfg.files_cache_dir()).expect("缓存目录");
    std::fs::write(cfg.files_cache_dir().join("x.bin"), b"x").expect("写缓存");
    std::fs::create_dir_all(crate::runtime::attachments_cache_dir(&data_dir)).expect("附件缓存");
    std::fs::write(
        crate::runtime::attachments_cache_dir(&data_dir).join("a.bin"),
        b"a",
    )
    .expect("写附件缓存");
    let _ = core.drain_events();

    core.wipe().expect("wipe");

    // 清空：身份/meta/会话/密钥/token/缓存。
    assert_eq!(core.stored_identity().expect("读身份"), None);
    assert_eq!(core.stored_server_origin().expect("origin"), None);
    assert!(core.conversations(false, 50).expect("会话").is_empty());
    assert_eq!(key_store.len(), 0, "已知设备密钥删除");
    assert_eq!(secret_store.len(), 0, "token 记录删除");
    assert_eq!(core.identity().account_id, ACCOUNT);
    assert_eq!(core.identity().device_id, "d1", "identity 复位为初始占位");
    assert!(!core.session().has_token());
    assert!(cfg.profile_db_path().is_file(), "重建空库");
    assert!(
        !cfg.files_cache_dir().join("x.bin").exists(),
        "文件缓存已清理"
    );
    assert!(
        !crate::runtime::attachments_cache_dir(&data_dir)
            .join("a.bin")
            .exists(),
        "附件缓存已清理"
    );

    // 保留：running / net / server / config。
    assert!(core.is_running(), "wipe 不停止内核");
    assert!(core.is_network_configured(), "wipe 保留网络层");
    assert_eq!(core.config().server.base_url, ORIGIN);
    assert_eq!(core.sync_status().phase, crate::sync::SyncPhase::Offline);

    // 事件：清空旧队列后恰为 LoggedOut + ConversationsChanged{0}（无 Shutdown/SessionStarted）。
    let events = core.drain_events();
    assert_eq!(
        events,
        vec![
            Event::SessionStateChanged {
                state: SessionState::LoggedOut,
                account_id: None,
                device_id: None,
            },
            Event::ConversationsChanged { count: 0 },
        ],
        "wipe 只投这两条事件"
    );

    // wipe 后网络仍可用且无身份：login_password → DeviceNotRegistered（而非 NotReady）。
    let outcome = core
        .login_password(ACCOUNT, PASSWORD)
        .await
        .expect("密码登录结果");
    assert_eq!(
        outcome,
        LoginOutcome::DeviceNotRegistered,
        "net 仍在，但无身份 → DeviceNotRegistered"
    );

    // 不被「已绑定账号」守卫拦：可立即重新注册。
    transport.respond_ok(register_response("d10", TOKEN_2));
    let auth = core
        .register(PASSWORD, None, None)
        .await
        .expect("wipe 后重新注册");
    assert_eq!(auth.session.device_id, "d10");
    assert_eq!(key_store.len(), 1);
    assert_eq!(secret_store.len(), 1);
    assert!(core.stored_identity().expect("读身份").is_some());

    // 入网记录/暂存密钥也属于 wipe 范围：登出后 begin → wipe → poll 404、密钥清空。
    transport.respond_ok(serde_json::json!({}));
    core.logout().await.expect("登出");
    transport.respond_ok(create_response("dr1", "d2", db::now_ms() + 600_000));
    core.begin_device_enrollment(ACCOUNT, PASSWORD)
        .await
        .expect("begin");
    assert_eq!(key_store.len(), 2, "旧设备密钥 + 新暂存密钥");
    core.wipe().expect("二次 wipe");
    assert_eq!(key_store.len(), 0, "wipe 清空已知密钥与暂存密钥");
    let before = transport.request_count();
    assert!(matches!(
        core.poll_device_enrollment("dr1").await,
        Err(CoreError::Protocol { status: 404, code, .. }) if code == "device_request_not_found"
    ));
    assert_eq!(
        transport.request_count(),
        before,
        "pending 记录已清空，不得联网"
    );

    // wipe 后仍可重新入网（网络保留）。
    transport.respond_ok(create_response("dr2", "d3", db::now_ms() + 600_000));
    let info = core
        .begin_device_enrollment(ACCOUNT, PASSWORD)
        .await
        .expect("wipe 后可重新入网");
    assert_eq!(info.request_id, "dr2");

    core.stop().expect("停止内核");
    drop(core);
    let _ = std::fs::remove_dir_all(&data_dir);
}

/// `wipe` 未配置网络时也可用；`stored_server_origin` 在无绑定/wipe 后为 `None`。
#[tokio::test]
async fn wipe_without_network_and_stored_origin_none() {
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |delta| delta.as_nanos());
    let data_dir =
        std::env::temp_dir().join(format!("pod-core-wipe-bare-{}-{nanos}", std::process::id()));
    let cfg = CoreConfig::new(ServerProfile::new(ORIGIN), &data_dir);
    let mut core =
        Core::start(cfg.clone(), CoreIdentity::new(ACCOUNT, "d1")).expect("启动磁盘内核");
    let _ = core.drain_events();
    assert_eq!(core.stored_server_origin().expect("origin"), None);
    // 无网络/无库文件：wipe 走内存库重建（不联网、不 panic）。
    core.wipe().expect("无网络 wipe");
    assert!(core.is_running());
    assert!(!core.is_network_configured(), "未配置网络保持未配置");
    let events = core.drain_events();
    assert_eq!(
        events,
        vec![
            Event::SessionStateChanged {
                state: SessionState::LoggedOut,
                account_id: None,
                device_id: None,
            },
            Event::ConversationsChanged { count: 0 },
        ]
    );
    core.stop().expect("停止内核");
    drop(core);
    let _ = std::fs::remove_dir_all(&data_dir);
}

/// `DeviceEnrollmentInfo` 是 `runtime` 的公开导出（FFI 从 `crate::runtime::DeviceEnrollmentInfo` 导入）。
#[test]
fn enrollment_info_is_exported_from_runtime_without_token() {
    let info: DeviceEnrollmentInfo = DeviceEnrollmentInfo {
        request_id: "dr1".to_owned(),
        device_id: "d2".to_owned(),
        device_name: DEVICE_NAME.to_owned(),
        fingerprint: FINGERPRINT.to_owned(),
        state: STATE_PENDING.to_owned(),
        created_at: SERVER_TIME,
        expires_at: SERVER_TIME + 600_000,
    };
    let debug = format!("{info:?}");
    assert!(debug.contains("dr1"));
    assert!(!debug.contains(REQUEST_TOKEN), "快照没有 requestToken 字段");
    assert!(!info.is_terminal());
    assert!(
        DeviceEnrollmentInfo {
            state: "expired".to_owned(),
            ..info.clone()
        }
        .is_terminal()
    );
}
