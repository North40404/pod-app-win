//! M2 收尾（EX-1/EX-3/EX-5/ATT-1）core 侧测试：mock transport，不联网。
//!
//! - `configure_server` 同址（含 net=None 初始 auto-configure）/异址语义、大小写+尾斜杠；
//! - 换服后 origin 守卫（login/login_password/begin/recover）与 wipe 后新服 register/begin；
//! - `AuthRequired` 两出口清内存+SecretStore token、停同步、排空旧队列、阶段归 Offline；
//! - `clear_pending_enrollments` 保留 `completed` 入网后的正式设备密钥（换服/切回/wipe）；
//! - `set_device_platform` 三路径 body、默认 None、归一、wipe/configure 保留；
//! - 附件下载失败同时入队 `Event::Error("net.attachment")`（既有语义固定）。
//!
//! 放在 `runtime::core` 的子模块：可访问 `Core` 私有 `db`/`sync`/`last_phase`/`pending_enrollments`
//! 做精确断言。

use std::path::PathBuf;
use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};

use crate::config::{CoreConfig, ServerProfile};
use crate::crypto::{InMemoryKeyStore, InMemorySecretStore, KeyId, KeyStore as _, load_token};
use crate::db::{self, SyncPhase as DbSyncPhase};
use crate::error::{AuthRequiredReason, CoreError};
use crate::net::{HttpTransport, MemoryTransport};
use crate::protocol::types::Role;
use crate::runtime::{Core, CoreIdentity, Event, LoginOutcome, SessionState};
use crate::sync::{
    AppendAll, BackfillReason, BackfillRequest, MemorySink, SseClientConfig, StaticToken, SyncDeps,
    SyncEvent, SyncPhase as ConnectionPhase, SyncStatus,
};

const ACCOUNT: &str = "acc0000000001";
const OTHER_ACCOUNT: &str = "acc0000000002";
const ORIGIN: &str = "https://pod.example.com";
const OTHER_ORIGIN: &str = "http://127.0.0.1:8800";
const TOKEN_1: &str = "AAECAwQFBgcICQoLDA0ODxAREhMUFRYXGBkaGxwdHh8";
const TOKEN_2: &str = "AQIDBAUGBwgJCgsMDQ4PEBESExQVFhcYGRobHB0eHyA";
const NONCE: &str = "AQIDBAUGBwgJCgsMDQ4PEBESExQVFhcYGRobHB0eHyA";
const PASSWORD: &str = "correct-horse-9";
const DEVICE_NAME: &str = "Android 测试机";
const REQUEST_TOKEN: &str = "abcdefghijklmnopqrstuv";
const FINGERPRINT: &str = "a1b2c3d4e5f67890";
const SERVER_TIME: i64 = 1_766_580_000_000;
const OLD_SEED: &str = "000g4-0r40m-30e20-9185g-r38e1w";
const ATTACHMENT_ID: &str = "0123456789abcdef0123456789abcdef";

fn config() -> CoreConfig {
    CoreConfig::new(
        ServerProfile::new(ORIGIN),
        PathBuf::from("unused-in-memory"),
    )
}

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

/// 磁盘库 Core（`wipe` 需要真实 profile 库：wipe 会删库文件并重开；内存库不能用）。
fn disk_harness() -> (Harness, PathBuf) {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |delta| delta.as_nanos());
    let dir = std::env::temp_dir().join(format!("pod-core-life-{}-{nanos}", std::process::id()));
    let cfg = CoreConfig::new(ServerProfile::new(ORIGIN), dir.clone());
    let mut core = Core::start(cfg, CoreIdentity::new(ACCOUNT, "d1")).expect("启动磁盘内核");
    let transport = Arc::new(MemoryTransport::new());
    let key_store = Arc::new(InMemoryKeyStore::new());
    let secret_store = Arc::new(InMemorySecretStore::new());
    core.install_key_store(key_store.clone());
    core.install_secret_store(secret_store.clone());
    core.install_transport(transport.clone() as Arc<dyn HttpTransport>)
        .expect("注入传输");
    let _ = core.drain_events();
    (
        Harness {
            core,
            transport,
            key_store,
            secret_store,
        },
        dir,
    )
}

async fn registered_disk_harness() -> (Harness, PathBuf) {
    let (mut h, dir) = disk_harness();
    h.transport.respond_ok(register_response("d1", TOKEN_1));
    h.core
        .register(PASSWORD, Some("新用户"), None)
        .await
        .expect("注册");
    let _ = h.core.drain_events();
    (h, dir)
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

async fn registered_harness() -> Harness {
    let mut h = harness();
    h.transport.respond_ok(register_response("d1", TOKEN_1));
    h.core
        .register(PASSWORD, Some("新用户"), None)
        .await
        .expect("注册");
    let _ = h.core.drain_events();
    h
}

/// 当前 SecretStore 里该 origin/账号是否有 token。
fn has_persisted_token(h: &Harness) -> bool {
    load_token(h.secret_store.as_ref(), ORIGIN, ACCOUNT)
        .expect("读 token")
        .is_some()
}

fn loopback_deps() -> SyncDeps {
    SyncDeps::new(
        SseClientConfig::new("http://127.0.0.1:1", Role::App, ACCOUNT, "d1"),
        Arc::new(MemorySink::new()),
        Arc::new(AppendAll),
        Arc::new(StaticToken::new(Some(TOKEN_1.to_owned()))),
    )
}

fn is_logged_out(event: &Event) -> bool {
    matches!(
        event,
        Event::SessionStateChanged {
            state: SessionState::LoggedOut,
            ..
        }
    )
}

fn key_of(h: &Harness, key_id: &str) -> bool {
    h.key_store
        .load(&KeyId::parse(key_id.to_owned()).expect("keyId"))
        .expect("读 key")
        .is_some()
}

// ---------------------------------------------------------------------
// EX-3：configure_server 同址 / 异址
// ---------------------------------------------------------------------

#[tokio::test]
async fn configure_server_same_origin_keeps_session_token_events_and_sync() {
    let mut h = registered_harness().await;
    assert!(h.core.session().has_token());
    assert!(has_persisted_token(&h), "注册后 SecretStore 应有 token");
    let before_identity = h.core.stored_identity().expect("身份").expect("有身份");

    // 挂一个 loopback 监督器，证明同址 configure 不会 stop_sync。
    let handle = tokio::runtime::Handle::current();
    h.core
        .start_sync(&handle, loopback_deps())
        .expect("挂同步监督器");
    let _ = h.core.drain_events();

    // 同址（大小写不同 + 尾斜杠）→ 只归一 base_url；不清会话/不删 token/不停同步/不发事件。
    h.core
        .configure_server("https://POD.EXAMPLE.COM/")
        .expect("同址 configure");
    assert_eq!(h.core.config().server.base_url, "https://POD.EXAMPLE.COM");
    assert_eq!(
        h.core.session().token().as_deref(),
        Some(TOKEN_1),
        "同址 configure 不得清内存会话"
    );
    assert!(
        has_persisted_token(&h),
        "同址 configure 不得删 SecretStore token"
    );
    assert!(
        h.core.drain_events().is_empty(),
        "同址 configure 不得发 LoggedOut/其它事件"
    );
    assert_eq!(
        h.core.stored_identity().expect("身份"),
        Some(before_identity),
        "同址 configure 不得改 meta/身份"
    );
    assert!(h.core.is_network_configured());

    // 监督器仍在运行：再次 start_sync 必须被「已在运行」拒绝（handle 未被 take）。
    match h.core.start_sync(&handle, loopback_deps()) {
        Err(CoreError::NotReady { reason }) => {
            assert!(reason.contains("已在运行"), "reason={reason}");
        }
        other => panic!("同址 configure 不得停同步（start_sync 应报已在运行）：{other:?}"),
    }
    h.core.stop_sync();
    assert_eq!(h.core.sync_status(), SyncStatus::offline());

    // 大小写同址后转异址：按登录时小写 origin 保存的 SecretStore 记录也必须删掉（大小写漂移不残留）。
    h.core
        .configure_server("http://127.0.0.1:8800")
        .expect("异址 configure");
    assert!(
        !has_persisted_token(&h),
        "大小写同址后异址仍必须删旧 origin 的 SecretStore token"
    );
}

#[test]
fn configure_server_same_origin_without_network_only_creates_it_without_events() {
    // 初始 auto-configure 场景：config.base_url 已是目标 origin，但 net=None → 只建网，不发 LoggedOut。
    let mut core =
        Core::start_in_memory(config(), CoreIdentity::new(ACCOUNT, "d1")).expect("启动内核");
    let _ = core.drain_events();
    assert!(!core.is_network_configured());
    assert!(!core.session().has_token());

    core.configure_server(ORIGIN).expect("同址初始 configure");
    assert!(core.is_network_configured(), "同址 net=None 必须建网");
    assert!(
        core.drain_events().is_empty(),
        "同址初始 configure 不得 emit LoggedOut"
    );
    assert_eq!(core.config().server.base_url, ORIGIN);

    // 已建网后同址又调一次：仍无事件、幂等。
    core.configure_server("https://POD.example.com/")
        .expect("同址二次 configure");
    assert_eq!(
        core.config().server.base_url,
        "https://POD.example.com",
        "同址可把 config.base_url 更新为 normalized"
    );
    assert!(core.drain_events().is_empty());
    assert!(core.is_network_configured());
}

#[tokio::test]
async fn configure_server_different_origin_clears_session_token_phase_and_allows_switch_back() {
    let mut h = registered_harness().await;
    assert!(h.core.session().has_token());
    assert!(has_persisted_token(&h));
    let _ = h.core.drain_events();

    h.core
        .configure_server("http://127.0.0.1:8800/")
        .expect("异址 configure");
    assert_eq!(h.core.config().server.base_url, OTHER_ORIGIN);
    assert!(!h.core.session().has_token(), "异址必须清内存会话");
    assert!(
        !has_persisted_token(&h),
        "异址必须删旧 origin 的 SecretStore token"
    );
    let events = h.core.drain_events();
    assert_eq!(events.len(), 1, "异址只发一条 LoggedOut：{events:?}");
    assert!(is_logged_out(&events[0]));
    assert_eq!(h.core.last_phase, ConnectionPhase::Offline);
    let snapshot = h.core.snapshot().expect("快照");
    assert!(!snapshot.online, "异址后 snapshot.online 必须 false");
    assert_eq!(snapshot.sync_phase, DbSyncPhase::Idle);
    assert_eq!(h.core.sync_status(), SyncStatus::offline());
    assert!(h.core.sync.is_none());
    assert!(
        h.core.stored_identity().expect("身份").is_some(),
        "异址不删 meta/身份（切回旧服仍可登录）"
    );
    assert_eq!(
        h.core.stored_server_origin().expect("origin").as_deref(),
        Some(ORIGIN)
    );
    assert!(h.core.is_network_configured());

    // 切回旧 origin：清（空）状态 → 注入 mock → 密码登录恢复（login_password 的 origin 守卫匹配）。
    h.core.configure_server(ORIGIN).expect("切回原服");
    h.core
        .install_transport(h.transport.clone() as Arc<dyn HttpTransport>)
        .expect("注入传输");
    h.transport.respond_ok(challenge_response());
    h.transport.respond_ok(register_response("d1", TOKEN_2));
    let outcome = h
        .core
        .login_password(ACCOUNT, PASSWORD)
        .await
        .expect("切回后密码登录");
    assert!(matches!(outcome, LoginOutcome::Authenticated(_)));
    assert_eq!(h.core.session().token().as_deref(), Some(TOKEN_2));
    assert!(has_persisted_token(&h), "新 token 写回 SecretStore");
}

#[tokio::test]
async fn configure_server_same_origin_preserves_pending_enrollment_and_key() {
    let mut h = harness();
    h.transport
        .respond_ok(create_response("dr1", "d2", db::now_ms() + 600_000));
    let info = h
        .core
        .begin_device_enrollment(ACCOUNT, PASSWORD)
        .await
        .expect("begin");
    assert_eq!(info.request_id, "dr1");
    assert_eq!(h.core.pending_enrollments.len(), 1);
    assert_eq!(h.key_store.len(), 1, "暂存密钥");
    let pubkey = last_body(&h.transport)["device"]["pubkey"]
        .as_str()
        .expect("pubkey")
        .to_owned();
    let _ = h.core.drain_events();
    let before = h.transport.request_count();

    // 同址（大小写+尾斜杠）：pending 记录与暂存密钥保留，不发事件，begin 幂等不联网。
    h.core
        .configure_server("https://POD.EXAMPLE.COM/")
        .expect("同址 configure");
    assert_eq!(
        h.core.pending_enrollments.len(),
        1,
        "同址不得清 pending 记录"
    );
    assert!(h.core.pending_enrollments.contains_key("dr1"));
    assert_eq!(h.key_store.len(), 1, "同址不得删暂存密钥");
    assert!(h.core.drain_events().is_empty());
    let again = h
        .core
        .begin_device_enrollment(ACCOUNT, PASSWORD)
        .await
        .expect("幂等 begin");
    assert_eq!(again.request_id, "dr1");
    assert_eq!(
        h.transport.request_count(),
        before,
        "同址 configure 后 pending 仍可用：begin 幂等不重新发起网络"
    );
    // requestToken 仍可用于 poll。
    h.transport.respond_ok(status_response(
        "pending",
        &pubkey,
        DEVICE_NAME,
        db::now_ms() + 600_000,
        SERVER_TIME,
    ));
    let polled = h
        .core
        .poll_device_enrollment("dr1")
        .await
        .expect("同址 configure 后仍可 poll");
    assert_eq!(polled.state, "pending");
}

#[tokio::test]
async fn configure_server_different_origin_drops_pending_record_and_staged_key() {
    let mut h = harness();
    h.transport
        .respond_ok(create_response("dr1", "d2", db::now_ms() + 600_000));
    h.core
        .begin_device_enrollment(ACCOUNT, PASSWORD)
        .await
        .expect("begin");
    assert_eq!(h.core.pending_enrollments.len(), 1);
    assert_eq!(h.key_store.len(), 1);
    let _ = h.core.drain_events();

    h.core
        .configure_server("http://127.0.0.1:8800")
        .expect("异址 configure");
    assert!(
        h.core.pending_enrollments.is_empty(),
        "异址必须清 pending 记录"
    );
    assert_eq!(h.key_store.len(), 0, "异址必须删未完成入网的暂存密钥");
    let events = h.core.drain_events();
    assert!(
        events.iter().any(is_logged_out),
        "异址应发 LoggedOut：{events:?}"
    );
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
        "pending 已清：poll/complete 404 本地返回不联网"
    );
}

// ---------------------------------------------------------------------
// EX-3：completed 入网后的正式设备密钥（clear_pending_enrollments 不得误删）
// ---------------------------------------------------------------------

/// 走完 begin → approved → complete（入网设备 d2 / TOKEN_2 成为正式身份），返回正式 keyId。
async fn completed_enrollment(h: &mut Harness) -> String {
    let expires = db::now_ms() + 600_000;
    h.transport
        .respond_ok(create_response("dr1", "d2", expires));
    h.core
        .begin_device_enrollment(ACCOUNT, PASSWORD)
        .await
        .expect("begin");
    let pubkey = last_body(&h.transport)["device"]["pubkey"]
        .as_str()
        .expect("pubkey")
        .to_owned();
    h.transport.respond_ok(status_response(
        "approved",
        &pubkey,
        DEVICE_NAME,
        expires,
        SERVER_TIME,
    ));
    h.transport.respond_ok(challenge_response());
    h.transport.respond_ok(register_response("d2", TOKEN_2));
    let outcome = h
        .core
        .complete_device_enrollment("dr1")
        .await
        .expect("complete");
    assert_eq!(outcome.session.device_id, "d2");
    assert!(h.core.session().has_token());
    let stored = h.core.stored_identity().expect("身份").expect("有身份");
    assert_eq!(stored.device_id, "d2");
    assert!(
        key_of(h, &stored.key_id),
        "complete 后正式设备密钥应在 KeyStore"
    );
    let _ = h.core.drain_events();
    stored.key_id
}

#[tokio::test]
async fn completed_enrollment_key_survives_server_switch_and_allows_switch_back_login() {
    let mut h = harness();
    let key_id = completed_enrollment(&mut h).await;
    assert_eq!(h.key_store.len(), 1);

    // 异址 configure：pending 记录（含 completed）被 drain，但正式设备密钥必须保留。
    h.core
        .configure_server("http://127.0.0.1:8800")
        .expect("异址 configure");
    assert!(h.core.pending_enrollments.is_empty());
    assert_eq!(h.key_store.len(), 1, "completed 正式设备密钥不得被换服误删");
    assert!(key_of(&h, &key_id), "正式设备密钥仍可 load");
    assert!(!h.core.session().has_token());
    assert_eq!(
        h.core
            .stored_identity()
            .expect("身份")
            .expect("有身份")
            .key_id,
        key_id,
        "meta.keyId 仍指向正式设备密钥"
    );
    let _ = h.core.drain_events();

    // 切回旧 origin + 密码登录：设备密钥可用 → 恢复会话（load key 不返回 DeviceNotRegistered）。
    h.core.configure_server(ORIGIN).expect("切回旧 origin");
    h.core
        .install_transport(h.transport.clone() as Arc<dyn HttpTransport>)
        .expect("注入传输");
    h.transport.respond_ok(challenge_response());
    h.transport.respond_ok(register_response("d2", TOKEN_2));
    let outcome = h
        .core
        .login_password(ACCOUNT, PASSWORD)
        .await
        .expect("切回旧服密码登录");
    assert!(
        matches!(outcome, LoginOutcome::Authenticated(_)),
        "切回旧服应能登录：{outcome:?}"
    );
    assert_eq!(h.core.session().token().as_deref(), Some(TOKEN_2));
    assert!(key_of(&h, &key_id), "登录后正式设备密钥仍在");
}

#[tokio::test]
async fn wipe_removes_completed_formal_key_and_staged_pending_keys() {
    let (mut h, dir) = disk_harness();
    let key_id = completed_enrollment(&mut h).await;
    assert!(key_of(&h, &key_id));

    // wipe：按 meta.keyId 删正式设备密钥 + 清 pending 记录（wipe 行为保持）。
    h.core.wipe().expect("wipe");
    assert!(
        !key_of(&h, &key_id),
        "wipe 必须删除 completed 入网后的正式设备密钥"
    );
    assert_eq!(h.key_store.len(), 0);
    assert!(h.core.stored_identity().expect("身份").is_none());
    assert!(h.core.pending_enrollments.is_empty());
    assert!(!h.core.session().has_token());
    let events = h.core.drain_events();
    assert!(
        events.iter().any(is_logged_out),
        "wipe 发 LoggedOut：{events:?}"
    );
    assert!(
        events
            .iter()
            .any(|event| matches!(event, Event::ConversationsChanged { count: 0 }))
    );

    // wipe 后仍可重新入网：begin 写入暂存密钥；再 wipe 必须把暂存密钥也删掉。
    h.transport
        .respond_ok(create_response("dr1", "d2", db::now_ms() + 600_000));
    h.core
        .begin_device_enrollment(ACCOUNT, PASSWORD)
        .await
        .expect("wipe 后重新 begin");
    assert_eq!(h.key_store.len(), 1, "begin 写入暂存密钥");
    h.core.wipe().expect("二次 wipe");
    assert_eq!(h.key_store.len(), 0, "wipe 必须删除暂存入网密钥");
    assert!(h.core.pending_enrollments.is_empty());
    drop(h);
    let _ = std::fs::remove_dir_all(&dir);
}

// ---------------------------------------------------------------------
// EX-3：换服后的 origin 守卫（login/login_password/begin/recover）与 wipe 后新服可用
// ---------------------------------------------------------------------

#[tokio::test]
async fn origin_guards_block_login_begin_and_recover_after_switch() {
    let mut h = registered_harness().await;
    let before_identity = h.core.stored_identity().expect("身份").expect("有身份");
    h.core
        .configure_server("http://127.0.0.1:8800")
        .expect("异址 configure");
    h.core
        .install_transport(h.transport.clone() as Arc<dyn HttpTransport>)
        .expect("注入传输");
    let _ = h.core.drain_events();
    let before_requests = h.transport.request_count();
    let before_keys = h.key_store.len();

    // login / login_password：serverOrigin 不匹配 → DeviceNotRegistered（不联网、不删 meta/key）。
    assert_eq!(
        h.core.login().await.expect("challenge login"),
        LoginOutcome::DeviceNotRegistered
    );
    assert_eq!(
        h.core
            .login_password(ACCOUNT, PASSWORD)
            .await
            .expect("password login"),
        LoginOutcome::DeviceNotRegistered
    );

    // begin：不论 accountId 是否等于旧账号，一律 NotReady（提示先清空本机数据）。
    for account in [ACCOUNT, OTHER_ACCOUNT] {
        let error = h
            .core
            .begin_device_enrollment(account, PASSWORD)
            .await
            .expect_err("异址 begin 应 NotReady");
        match &error {
            CoreError::NotReady { reason } => {
                assert!(reason.contains("其它服务器"), "reason={reason}");
                assert!(reason.contains("清空本机数据"), "reason={reason}");
            }
            other => panic!("期望 NotReady，实际 {other:?}"),
        }
    }
    // recover：异址一律 NotReady（先于 challenge 网络/暂存密钥）。
    let error = h
        .core
        .recover(OLD_SEED, "recovered-horse-9")
        .await
        .expect_err("异址 recover 应 NotReady");
    match &error {
        CoreError::NotReady { reason } => {
            assert!(reason.contains("其它服务器"), "reason={reason}");
            assert!(reason.contains("清空本机数据"), "reason={reason}");
        }
        other => panic!("期望 NotReady，实际 {other:?}"),
    }

    assert_eq!(
        h.transport.request_count(),
        before_requests,
        "换服守卫不得发网络（旧 key 不发新服）"
    );
    assert_eq!(h.key_store.len(), before_keys, "守卫失败不得增删密钥");
    assert_eq!(
        h.core.stored_identity().expect("身份"),
        Some(before_identity),
        "守卫失败不得改 meta/身份"
    );
    assert!(!h.core.session().has_token());
}

#[tokio::test]
async fn login_origin_guard_ignores_case_and_trailing_slash() {
    let mut h = registered_harness().await;
    // 同址大小写/尾斜杠：configure 不清会话；登出后再 login() 时 origin 守卫应按同源处理。
    h.core
        .configure_server("https://POD.EXAMPLE.COM/")
        .expect("同址 configure");
    h.core.stop_sync();
    h.transport.respond_ok(serde_json::json!({}));
    h.core.logout().await.expect("logout");
    let _ = h.core.drain_events();
    assert!(!h.core.session().has_token());

    h.transport.respond_ok(challenge_response());
    h.transport.respond_ok(register_response("d1", TOKEN_2));
    let outcome = h.core.login().await.expect("同源大小写 login");
    assert!(
        matches!(outcome, LoginOutcome::Authenticated(_)),
        "大小写/尾斜杠同源不得误判换服：{outcome:?}"
    );
    assert_eq!(h.core.session().token().as_deref(), Some(TOKEN_2));
}

#[tokio::test]
async fn register_after_switch_blocked_until_wipe_then_allowed_on_new_origin() {
    let (mut h, dir) = registered_disk_harness().await;
    h.core
        .configure_server("http://127.0.0.1:8800")
        .expect("异址 configure");
    h.core
        .install_transport(h.transport.clone() as Arc<dyn HttpTransport>)
        .expect("注入传输");
    let before = h.transport.request_count();
    let error = h
        .core
        .register(PASSWORD, Some("新账号"), None)
        .await
        .expect_err("旧身份守卫应挡 register");
    assert!(
        matches!(error, CoreError::NotReady { .. }),
        "error={error:?}"
    );
    assert_eq!(h.transport.request_count(), before, "register 守卫不得联网");

    // wipe 清 meta/身份后，新 origin 上 register 可用。
    h.core.wipe().expect("wipe");
    let _ = h.core.drain_events();
    h.transport.respond_ok(register_response("d1", TOKEN_2));
    let outcome = h
        .core
        .register(PASSWORD, Some("新账号"), None)
        .await
        .expect("wipe 后新服 register");
    assert_eq!(outcome.session.account_id, ACCOUNT);
    let request = h.transport.last_request().expect("register 请求");
    assert!(
        request.url.starts_with(OTHER_ORIGIN),
        "register 应发往新 origin：{}",
        request.url
    );
    assert_eq!(
        h.core.stored_server_origin().expect("origin").as_deref(),
        Some(OTHER_ORIGIN)
    );
    assert!(h.core.session().has_token());
    drop(h);
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn begin_after_switch_blocked_until_wipe_then_allowed_on_new_origin() {
    let (mut h, dir) = registered_disk_harness().await;
    h.core
        .configure_server("http://127.0.0.1:8800")
        .expect("异址 configure");
    h.core
        .install_transport(h.transport.clone() as Arc<dyn HttpTransport>)
        .expect("注入传输");
    assert!(matches!(
        h.core.begin_device_enrollment(ACCOUNT, PASSWORD).await,
        Err(CoreError::NotReady { .. })
    ));

    h.core.wipe().expect("wipe");
    let _ = h.core.drain_events();
    h.transport
        .respond_ok(create_response("dr1", "d2", db::now_ms() + 600_000));
    let info = h
        .core
        .begin_device_enrollment(ACCOUNT, PASSWORD)
        .await
        .expect("wipe 后新服 begin");
    assert_eq!(info.request_id, "dr1");
    assert_eq!(h.core.pending_enrollments.len(), 1);
    let request = h.transport.last_request().expect("begin 请求");
    assert!(
        request.url.starts_with(OTHER_ORIGIN),
        "begin 应发往新 origin：{}",
        request.url
    );
    drop(h);
    let _ = std::fs::remove_dir_all(&dir);
}

// ---------------------------------------------------------------------
// EX-1：AuthRequired / 阶段归零 / 队列排空
// ---------------------------------------------------------------------

#[tokio::test]
async fn sse_auth_required_clears_token_and_sync_and_drops_late_terminal() {
    let mut h = registered_harness().await;
    assert!(h.core.session().has_token());
    assert!(has_persisted_token(&h));
    let _ = h.core.drain_events();

    // 先挂一个 loopback 监督器：验证 AuthRequired 会停掉既有同步 handle（不只是空操作）。
    let handle = tokio::runtime::Handle::current();
    h.core
        .start_sync(&handle, loopback_deps())
        .expect("挂同步监督器");
    assert!(h.core.sync.is_some());

    // 模拟 SSE 终态：supervisor 先发 AuthRequired，再发 ConnectionChanged(Terminal)（同批入队）。
    h.core.sync_sink().emit(SyncEvent::AuthRequired {
        reason: AuthRequiredReason::DeviceRevoked,
    });
    h.core.sync_sink().emit(SyncEvent::ConnectionChanged {
        phase: ConnectionPhase::Terminal,
        reconnect_attempt: 0,
    });
    let produced = h.core.apply_pending_sync_events().expect("应用同步事件");
    assert_eq!(
        produced.len(),
        1,
        "AuthRequired 之后的同批 Terminal 应被 stop_sync 排空丢弃：{produced:?}"
    );
    assert!(matches!(
        &produced[0],
        Event::AuthRequired {
            reason: AuthRequiredReason::DeviceRevoked
        }
    ));

    // 清内存 token + 删 SecretStore token + 停同步 + 阶段 Offline（DB Idle）。
    assert!(
        !h.core.session().has_token(),
        "AuthRequired 必须清内存 token"
    );
    assert!(
        !has_persisted_token(&h),
        "AuthRequired 必须尽力删 SecretStore token"
    );
    assert!(h.core.sync.is_none(), "AuthRequired 必须 stop_sync");
    assert_eq!(h.core.sync_status(), SyncStatus::offline());
    assert_eq!(h.core.last_phase, ConnectionPhase::Offline);
    assert!(h.core.auth_invalidated);
    let snapshot = h.core.snapshot().expect("快照");
    assert!(!snapshot.online, "AuthRequired 后 snapshot.online=false");
    assert_eq!(snapshot.sync_phase, DbSyncPhase::Idle);
    assert!(
        h.core.stored_identity().expect("身份").is_some(),
        "只清 token，保留设备身份"
    );
    let events = h.core.drain_events();
    assert_eq!(events.len(), 1, "应恰有一条 AuthRequired：{events:?}");
    assert!(matches!(
        &events[0],
        Event::AuthRequired {
            reason: AuthRequiredReason::DeviceRevoked
        }
    ));

    // 再喂 Terminal（直接 apply / 经队列）：认证失效后的 Terminal 被丢弃，不出现 Terminal 事件。
    let produced = h
        .core
        .apply_sync_event(SyncEvent::ConnectionChanged {
            phase: ConnectionPhase::Terminal,
            reconnect_attempt: 1,
        })
        .expect("apply Terminal");
    assert!(
        produced.is_empty(),
        "失效后的 Terminal 不应产出事件：{produced:?}"
    );
    assert_eq!(h.core.last_phase, ConnectionPhase::Offline);
    assert!(!h.core.snapshot().expect("快照").online);
    assert!(
        h.core.drain_events().is_empty(),
        "不应出现 ConnectionChanged(Terminal)"
    );

    // 新会话（重新登录成功）后 auth_invalidated 复位，正常 ConnectionChanged 仍可应用。
    h.transport.respond_ok(challenge_response());
    h.transport.respond_ok(register_response("d1", TOKEN_2));
    h.core.login().await.expect("重新登录");
    assert!(!h.core.auth_invalidated);
    let produced = h
        .core
        .apply_sync_event(SyncEvent::ConnectionChanged {
            phase: ConnectionPhase::Online,
            reconnect_attempt: 0,
        })
        .expect("apply Online");
    assert!(matches!(
        &produced[0],
        Event::ConnectionChanged {
            phase: ConnectionPhase::Online,
            ..
        }
    ));
}

#[tokio::test]
async fn command_401_clears_token_resets_phase_and_emits_only_auth_required() {
    let mut h = registered_harness().await;
    let _ = h.core.drain_events();
    assert!(has_persisted_token(&h));
    h.transport
        .respond_error(401, "invalid_token", "token 已失效");
    let error = h.core.list_devices().await.expect_err("命令 401");
    assert!(matches!(
        error,
        CoreError::AuthRequired {
            reason: AuthRequiredReason::TokenRejected
        }
    ));
    assert!(!h.core.session().has_token(), "命令 401 清内存 token");
    assert!(!has_persisted_token(&h), "命令 401 删 SecretStore token");
    assert!(h.core.sync.is_none());
    assert_eq!(h.core.last_phase, ConnectionPhase::Offline);
    assert!(h.core.auth_invalidated);
    let snapshot = h.core.snapshot().expect("快照");
    assert!(!snapshot.online);
    assert_eq!(snapshot.sync_phase, DbSyncPhase::Idle);
    let events = h.core.drain_events();
    assert_eq!(
        events.len(),
        1,
        "401 只发 AuthRequired（不发 Error）：{events:?}"
    );
    assert!(matches!(
        &events[0],
        Event::AuthRequired {
            reason: AuthRequiredReason::TokenRejected
        }
    ));
    // 失效后的晚到 Terminal 同样被丢弃。
    let produced = h
        .core
        .apply_sync_event(SyncEvent::ConnectionChanged {
            phase: ConnectionPhase::Terminal,
            reconnect_attempt: 0,
        })
        .expect("apply Terminal");
    assert!(produced.is_empty());
    assert_eq!(h.core.last_phase, ConnectionPhase::Offline);
}

#[tokio::test]
async fn stop_sync_drains_old_queue_and_configure_clears_stale_events() {
    let mut h = registered_harness().await;
    // 旧监督器已入队、尚未 apply 的陈旧事件（含 Terminal / BackfillNeeded）。
    h.core.sync_sink().emit(SyncEvent::ConnectionChanged {
        phase: ConnectionPhase::Terminal,
        reconnect_attempt: 0,
    });
    h.core.sync_sink().emit(SyncEvent::AuthRequired {
        reason: AuthRequiredReason::TokenRejected,
    });
    h.core
        .sync_sink()
        .emit(SyncEvent::BackfillNeeded(BackfillRequest {
            conversation_id: "c1".to_owned(),
            after_seq: 0,
            until_seq: 5,
            reason: BackfillReason::GapOnLiveFrame,
        }));
    // stop_sync 排空旧队列：不再 apply 旧事件。
    h.core.stop_sync();
    let produced = h.core.apply_pending_sync_events().expect("应用同步事件");
    assert!(
        produced.is_empty(),
        "stop_sync 后旧队列必须已清空：{produced:?}"
    );
    assert!(h.core.drain_events().is_empty());
    assert!(h.core.session().has_token(), "仅 stop_sync 不清会话");

    // 换服：旧队列陈旧事件不得在 configure 后出现；只发 LoggedOut。
    h.core.sync_sink().emit(SyncEvent::AuthRequired {
        reason: AuthRequiredReason::TokenRejected,
    });
    h.core.sync_sink().emit(SyncEvent::ConnectionChanged {
        phase: ConnectionPhase::Terminal,
        reconnect_attempt: 0,
    });
    h.core
        .configure_server("http://127.0.0.1:8800")
        .expect("异址 configure");
    let events = h.core.drain_events();
    assert_eq!(
        events.len(),
        1,
        "换服只应发 LoggedOut（旧队列已排空）：{events:?}"
    );
    assert!(is_logged_out(&events[0]));
    let produced = h.core.apply_pending_sync_events().expect("应用同步事件");
    assert!(produced.is_empty(), "旧队列不得在换服后出现：{produced:?}");
    assert!(!h.core.session().has_token());
}

#[tokio::test]
async fn logout_clears_queue_and_sets_phase_offline() {
    let mut h = registered_harness().await;
    h.core.sync_sink().emit(SyncEvent::ConnectionChanged {
        phase: ConnectionPhase::Terminal,
        reconnect_attempt: 0,
    });
    h.transport.respond_ok(serde_json::json!({}));
    h.core.logout().await.expect("logout");
    assert!(!has_persisted_token(&h), "logout 删 SecretStore token");
    assert_eq!(h.core.last_phase, ConnectionPhase::Offline);
    assert_eq!(
        h.core.snapshot().expect("快照").sync_phase,
        DbSyncPhase::Idle
    );
    let events = h.core.drain_events();
    assert!(
        events.iter().any(is_logged_out),
        "logout 发 LoggedOut：{events:?}"
    );
    assert!(
        !events.iter().any(|event| matches!(
            event,
            Event::ConnectionChanged { .. } | Event::AuthRequired { .. }
        )),
        "旧队列 Terminal/AuthRequired 不得在 logout 后出现：{events:?}"
    );
    assert!(h.core.apply_pending_sync_events().expect("应用").is_empty());
}

#[tokio::test]
async fn relogin_drains_stale_queue_before_new_session() {
    let mut h = registered_harness().await;
    let _ = h.core.drain_events();
    // 旧监督器已入队、尚未 apply 的 AuthRequired + Terminal（旧队列）。
    h.core.sync_sink().emit(SyncEvent::AuthRequired {
        reason: AuthRequiredReason::DeviceRevoked,
    });
    h.core.sync_sink().emit(SyncEvent::ConnectionChanged {
        phase: ConnectionPhase::Terminal,
        reconnect_attempt: 0,
    });

    // 重新登录成功：新会话不继承旧队列（旧 AuthRequired/Terminal 不得清掉新 session）。
    h.transport.respond_ok(challenge_response());
    h.transport.respond_ok(register_response("d1", TOKEN_2));
    h.core.login().await.expect("重新登录");
    assert_eq!(h.core.session().token().as_deref(), Some(TOKEN_2));
    assert!(has_persisted_token(&h), "新 token 记录仍在");
    let produced = h.core.apply_pending_sync_events().expect("应用同步事件");
    assert!(
        produced.is_empty(),
        "重新登录后旧队列必须已排空：{produced:?}"
    );
    assert!(
        h.core.session().has_token(),
        "旧 AuthRequired 不得清掉重新登录后的新会话"
    );
    assert_eq!(h.core.session().token().as_deref(), Some(TOKEN_2));
    let events = h.core.drain_events();
    assert!(
        events.iter().all(|event| !matches!(
            event,
            Event::AuthRequired { .. } | Event::ConnectionChanged { .. }
        )),
        "重新登录后不得出现旧 AuthRequired/Terminal：{events:?}"
    );
    assert!(events.iter().any(|event| matches!(
        event,
        Event::SessionStateChanged {
            state: SessionState::Authenticated,
            ..
        }
    )));
}

// ---------------------------------------------------------------------
// EX-5：platform 三路径 / 默认 None / 归一 / wipe & configure 保留
// ---------------------------------------------------------------------

#[tokio::test]
async fn platform_reported_on_register_recover_and_begin() {
    // 1) register：默认 None → body 不带 platform；设 " Android " → body.device.platform == "android"。
    let mut h = harness();
    h.transport.respond_ok(register_response("d1", TOKEN_1));
    h.core
        .register(PASSWORD, Some("新用户"), None)
        .await
        .expect("register");
    let body = last_body(&h.transport);
    assert!(
        body["device"].get("platform").is_none(),
        "默认 platform=None 不上送：{}",
        body["device"]
    );
    assert!(
        body["device"].get("name").is_none(),
        "register 不得上送设备名：{}",
        body["device"]
    );

    let mut h = harness();
    h.core.set_device_platform(Some(" Android "));
    h.transport.respond_ok(register_response("d1", TOKEN_1));
    h.core
        .register(PASSWORD, Some("新用户"), None)
        .await
        .expect("register android");
    let body = last_body(&h.transport);
    assert_eq!(
        body["device"]["platform"], "android",
        "register body: {body}"
    );
    assert!(
        body["device"].get("name").is_none(),
        "register 不再上送设备名（服务端按 platform 分配默认名）：{body}"
    );

    // 2) begin：未知值归一为 other。
    let mut h = harness();
    h.core.set_device_platform(Some(" Plan9 "));
    h.transport
        .respond_ok(create_response("dr1", "d2", db::now_ms() + 600_000));
    h.core
        .begin_device_enrollment(ACCOUNT, PASSWORD)
        .await
        .expect("begin");
    let body = last_body(&h.transport);
    assert_eq!(
        body["device"]["platform"], "other",
        "未知平台归一 other：{body}"
    );
    assert!(
        body["device"].get("name").is_none(),
        "begin 不再上送设备名（服务端按 platform 分配默认名）：{body}"
    );

    // 3) recover：显式设 "WINDOWS" → 归一小写 windows。
    let mut h = harness();
    h.core.set_device_platform(Some("WINDOWS"));
    h.transport.respond_ok(challenge_response());
    h.transport.respond_ok(register_response("d2", TOKEN_2));
    h.core
        .recover(OLD_SEED, "recovered-horse-9")
        .await
        .expect("recover");
    let request = h.transport.last_request().expect("recover 请求");
    assert!(
        request.url.ends_with("/auth/recover"),
        "url={}",
        request.url
    );
    let body = request_body(&request);
    assert_eq!(
        body["device"]["platform"], "windows",
        "recover body: {body}"
    );
    assert!(
        body["device"].get("name").is_none(),
        "recover 不再上送设备名（服务端按 platform 分配默认名）：{body}"
    );

    // 4) 空/空白 → None（不上送）。
    let mut h = harness();
    h.core.set_device_platform(Some("  "));
    h.core.set_device_platform(Some("android"));
    h.core.set_device_platform(None);
    h.transport.respond_ok(register_response("d1", TOKEN_1));
    h.core
        .register(PASSWORD, Some("新用户"), None)
        .await
        .expect("register");
    let body = last_body(&h.transport);
    assert!(
        body["device"].get("platform").is_none(),
        "None 清空 platform：{body}"
    );
    assert!(
        body["device"].get("name").is_none(),
        "register 不得上送设备名：{body}"
    );
}

#[tokio::test]
async fn platform_survives_configure_server_and_wipe() {
    let (mut h, dir) = disk_harness();
    h.core.set_device_platform(Some("android"));

    // configure_server（异址，无本机身份）：platform 保留 → 随后的 begin body 仍带 android。
    h.core
        .configure_server("http://127.0.0.1:8800")
        .expect("异址 configure");
    h.core
        .install_transport(h.transport.clone() as Arc<dyn HttpTransport>)
        .expect("注入传输");
    h.transport
        .respond_ok(create_response("dr1", "d2", db::now_ms() + 600_000));
    h.core
        .begin_device_enrollment(ACCOUNT, PASSWORD)
        .await
        .expect("configure 后 begin");
    let body = last_body(&h.transport);
    assert_eq!(
        body["device"]["platform"], "android",
        "configure 后 platform 保留：{body}"
    );

    // wipe：platform 是宿主能力而非账号数据 → 保留；wipe 后 begin 仍带 android。
    h.core.wipe().expect("wipe");
    let _ = h.core.drain_events();
    h.transport
        .respond_ok(create_response("dr1", "d2", db::now_ms() + 600_000));
    h.core
        .begin_device_enrollment(ACCOUNT, PASSWORD)
        .await
        .expect("wipe 后 begin");
    let body = last_body(&h.transport);
    assert_eq!(
        body["device"]["platform"], "android",
        "wipe 后 platform 保留：{body}"
    );
    drop(h);
    let _ = std::fs::remove_dir_all(&dir);
}

// ---------------------------------------------------------------------
// ATT-1：download_attachment 失败事件面（既有语义固定）
// ---------------------------------------------------------------------

#[tokio::test]
async fn download_attachment_non_auth_failure_also_emits_net_attachment_error() {
    let mut h = registered_harness().await;
    let _ = h.core.drain_events();

    // 本地非法 id：400 invalid_request，不发网络、不发事件。
    let before = h.transport.request_count();
    let error = h
        .core
        .download_attachment("not-a-file-id")
        .await
        .expect_err("非法 file_id");
    assert!(matches!(
        &error,
        CoreError::Protocol {
            status: 400,
            code,
            retryable: false,
            ..
        } if code == "invalid_request"
    ));
    assert_eq!(h.transport.request_count(), before, "非法 file_id 不发网络");
    assert!(h.core.drain_events().is_empty(), "本地校验失败不发事件");
    assert!(h.core.session().has_token());

    // 404（非 401）：命令返回 Err Protocol 404，同时 note_net_error 入队 Event::Error("net.attachment")。
    h.transport
        .respond_error(404, "not_found", "附件不存在或已过期");
    let error = h
        .core
        .download_attachment(ATTACHMENT_ID)
        .await
        .expect_err("404");
    assert!(matches!(
        &error,
        CoreError::Protocol {
            status: 404,
            code,
            retryable: false,
            ..
        } if code == "not_found"
    ));
    let events = h.core.drain_events();
    assert_eq!(events.len(), 1, "非 401 附件失败只发一条 Error：{events:?}");
    match &events[0] {
        Event::Error { scope, message } => {
            assert_eq!(*scope, "net.attachment");
            assert!(message.contains("404"), "message={message}");
        }
        other => panic!("期望 Event::Error(net.attachment)，实际 {other:?}"),
    }
    assert!(
        h.core.session().has_token() && has_persisted_token(&h),
        "非 401 不清 token"
    );
    assert_eq!(
        h.core.last_phase,
        ConnectionPhase::Offline,
        "未挂同步时非 401 不改阶段"
    );

    // 401：走统一 AuthRequired（只发 AuthRequired，不再发 net.attachment Error）。
    h.transport
        .respond_error(401, "invalid_token", "token 已失效");
    let error = h
        .core
        .download_attachment(ATTACHMENT_ID)
        .await
        .expect_err("401");
    assert!(matches!(
        error,
        CoreError::AuthRequired {
            reason: AuthRequiredReason::TokenRejected
        }
    ));
    let events = h.core.drain_events();
    assert_eq!(events.len(), 1, "401 只发 AuthRequired：{events:?}");
    assert!(matches!(
        &events[0],
        Event::AuthRequired {
            reason: AuthRequiredReason::TokenRejected
        }
    ));
    assert!(!has_persisted_token(&h), "401 必须删 SecretStore token");
}
