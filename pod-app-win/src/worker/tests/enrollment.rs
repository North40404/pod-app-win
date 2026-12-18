//! 新设备入网（M2）worker 测试：DeviceNotRegistered → begin → pending → approved → complete。
//!
//! 全程注入 `ScriptTransport`（不联网）；`enrollment_poll` 在测试夹具里加速到 10ms。

use super::*;

use crate::keystore::KeyVault;
use pod_core::crypto::DeviceKey;

/// 完整 16 位设备指纹（与老设备「待批准」显示的 fingerprint 对比）。
const FINGERPRINT: &str = "a1b2c3d4e5f67890";
/// 服务端预分配的新设备 id（`d2`；不同于自动注册/找回测试里的 `d1`）。
const ENROLL_DEVICE_ID: &str = "d2";
/// pending 状态响应里的服务端设备名样例（仅测试回填；**不是**默认名，默认名由服务端按
/// platform 分配为 `Pod桌面端`；客户端入网请求不再上送设备名）。
const ENROLL_DEVICE_NAME: &str = "Windows 桌面";
/// 服务端 pending 请求 id。
const ENROLL_REQUEST_ID: &str = "dr1";
/// 服务端 requestToken（22 字符；只在 core 内存，不应出现在任何事件/快照里）。
const ENROLL_REQUEST_TOKEN: &str = "abcdefghijklmnopqrstuv";
/// 入网 complete 后 `/auth/login` 下发的 43 字符 token。
const ENROLL_ACCESS_TOKEN: &str = "CAECAwQFBgcICQoLDA0ODxAREhMUFRYXGBkaGxwdHh8";
/// 远未来过期时间（毫秒；core 用本机 `now_ms` 判 active，无需精确时钟）。
const FAR_FUTURE_MS: i64 = 4_000_000_000_000;

/// `POST /auth/device-requests` 响应（v0.4 §6.1）。
fn enrollment_create_json() -> serde_json::Value {
    serde_json::json!({
        "requestId": ENROLL_REQUEST_ID,
        "requestToken": ENROLL_REQUEST_TOKEN,
        "deviceId": ENROLL_DEVICE_ID,
        "fingerprint": FINGERPRINT,
        "roles": ["app"],
        "expiresAt": FAR_FUTURE_MS,
        "serverTime": 1_766_580_000_000_i64
    })
}

/// `GET /auth/device-requests/{id}` 状态响应（pending/approved/rejected/expired/invalidated）。
fn enrollment_status_json(state: &str) -> serde_json::Value {
    serde_json::json!({
        "requestId": ENROLL_REQUEST_ID,
        "state": state,
        "deviceId": ENROLL_DEVICE_ID,
        "newDevicePubkey": "AAECAwQFBgcICQoLDA0ODxAREhMUFRYXGBkaGxwdHh8",
        "deviceName": ENROLL_DEVICE_NAME,
        "fingerprint": FINGERPRINT,
        "roles": ["app"],
        "expiresAt": FAR_FUTURE_MS,
        "createdAt": 1_766_580_000_000_i64
    })
}

/// complete 内的挑战登录响应（deviceId 必须是 pending 的 `d2`，accountId 不变）。
fn enrollment_login_json() -> serde_json::Value {
    serde_json::json!({
        "accountId": ACCOUNT_ID,
        "deviceId": ENROLL_DEVICE_ID,
        "role": "app",
        "token": ENROLL_ACCESS_TOKEN,
        "account": {"accountId": ACCOUNT_ID, "nickname": "新用户"},
        "serverTime": 1_766_580_060_000_i64
    })
}

/// 给假传输排上「首次登录 → 入网成功」的完整脚本：
/// info → create → poll(pending) → poll(approved) → complete 内 poll(approved) → challenge → login → sync。
fn script_enrollment_success(transport: &ScriptTransport) {
    transport.respond_ok(info_json());
    transport.respond_ok(enrollment_create_json());
    transport.respond_ok(enrollment_status_json("pending"));
    transport.respond_ok(enrollment_status_json("approved"));
    transport.respond_ok(enrollment_status_json("approved")); // complete 内部再 poll 一次
    transport.respond_ok(challenge_json());
    transport.respond_ok(enrollment_login_json());
    transport.respond_ok(sync_doc_json());
    transport.respond_ok(serde_json::json!({"conversations": []}));
}

fn enrollment_pending(events: &[WorkerEvent]) -> EnrollmentPending {
    events
        .iter()
        .find_map(|event| match event {
            WorkerEvent::EnrollmentPending(pending) => Some(pending.clone()),
            _ => None,
        })
        .expect("应收到 EnrollmentPending")
}

fn enrollment_ended(events: &[WorkerEvent]) -> (EnrollmentOutcome, String) {
    events
        .iter()
        .rev()
        .find_map(|event| match event {
            WorkerEvent::EnrollmentEnded { outcome, message } => Some((*outcome, message.clone())),
            _ => None,
        })
        .expect("应收到 EnrollmentEnded")
}

fn count_url(transport: &ScriptTransport, suffix: &str) -> usize {
    transport
        .urls()
        .iter()
        .filter(|url| url.ends_with(suffix))
        .count()
}

/// 等收尾的 `State{Idle}`（`finish_*` 先发结果事件、再发状态复位；UI 两帧内都会处理）。
fn wait_idle(handle: &WorkerHandle) -> Vec<WorkerEvent> {
    wait_event(handle, Duration::from_secs(5), |event| {
        matches!(
            event,
            WorkerEvent::State {
                state: ConnState::Idle,
                ..
            }
        )
    })
}

/// 核心闭环（要求 1/3）：手工登录 + 密码非空 + `DeviceNotRegistered`
/// → begin → `EnrollmentPending`（完整指纹）→ 轮询 pending→approved → complete
/// → 既有 `after_authenticated`（密钥落盘/会话/SSE/同步）→ `Authenticated`。
#[test]
fn manual_login_without_device_key_begins_enrollment_and_completes_after_approval() {
    let transport = Arc::new(ScriptTransport::new());
    let vault = Arc::new(MemoryVault::new());
    let mut handle = spawn_worker_with_vault(
        Arc::clone(&transport),
        Duration::from_secs(2),
        Arc::clone(&vault),
    );
    script_enrollment_success(&transport);
    handle
        .command(UiCommand::Login(login_request(false)))
        .expect("入队手工登录");

    // 1) 先进入等待老设备批准：EnrollmentPending 带完整 16 位指纹/设备名/账号，尚无 Authenticated。
    let events = wait_event(&handle, Duration::from_secs(5), |event| {
        matches!(event, WorkerEvent::EnrollmentPending(_))
    });
    let pending = enrollment_pending(&events);
    assert_eq!(pending.request_id, ENROLL_REQUEST_ID);
    assert_eq!(pending.device_id, ENROLL_DEVICE_ID);
    assert_eq!(
        pending.device_name, "",
        "begin 响应无 deviceName（客户端不再上送，服务端尚未回填）；poll 后由服务端回填"
    );
    assert_eq!(pending.fingerprint, FINGERPRINT);
    assert_eq!(
        pending.fingerprint.len(),
        16,
        "指纹必须完整 16 位（不截断）"
    );
    assert_eq!(pending.account_id, ACCOUNT_ID);
    assert!(pending.expires_at > 0, "应带服务端过期时间");
    assert!(
        !events
            .iter()
            .any(|event| matches!(event, WorkerEvent::Authenticated(_))),
        "待批准阶段不得 Authenticated：{events:?}"
    );
    assert!(
        !events
            .iter()
            .any(|event| matches!(event, WorkerEvent::EnrollmentEnded { .. })),
        "待批准阶段不得结束：{events:?}"
    );
    assert!(
        !format!("{pending:?}").contains(ENROLL_REQUEST_TOKEN),
        "EnrollmentPending 不得含 requestToken"
    );
    // 首次 poll（pending）后：服务端回填默认名（样例 ENROLL_DEVICE_NAME），worker 再次推更新快照。
    let updated_events = wait_event(
        &handle,
        Duration::from_secs(5),
        |event| matches!(event, WorkerEvent::EnrollmentPending(updated) if updated.device_name == ENROLL_DEVICE_NAME),
    );
    let updated = updated_events
        .iter()
        .rev()
        .find_map(|event| match event {
            WorkerEvent::EnrollmentPending(updated) => Some(updated.clone()),
            _ => None,
        })
        .expect("应有服务端回填设备名的 EnrollmentPending");
    assert_eq!(updated.request_id, pending.request_id);
    assert_eq!(updated.fingerprint, pending.fingerprint);

    // 2) 老设备批准 → complete → 既有认证收尾 → Authenticated（新设备 d2）。
    let events = wait_event(&handle, Duration::from_secs(5), |event| {
        matches!(event, WorkerEvent::Authenticated(_))
    });
    let auth = events
        .iter()
        .find_map(|event| match event {
            WorkerEvent::Authenticated(auth) => Some(auth.clone()),
            _ => None,
        })
        .expect("应收到 Authenticated");
    assert_eq!(auth.account_id, ACCOUNT_ID, "入网后 accountId 不变");
    assert_eq!(
        auth.device_id, ENROLL_DEVICE_ID,
        "使用服务端预分配的新设备 id"
    );
    assert_eq!(auth.nickname, "新用户");
    assert!(
        auth.recovery_seed.is_none(),
        "入网不是注册/找回：不得下发恢复种子"
    );
    assert_eq!(vault.len(), 1, "入网密钥应持久化到注入的密钥端口");
    assert!(vault.contains(ACCOUNT_ID));

    // 首次结构同步（既有 complete_authentication → run_sync 路径）。
    let events = wait_event(&handle, Duration::from_secs(5), |event| {
        matches!(event, WorkerEvent::Conversations(_))
    });
    assert!(
        events
            .iter()
            .any(|event| matches!(event, WorkerEvent::Conversations(rows) if rows.iter().any(|row| row.protocol_id == "c1"))),
        "入网成功后应走首次结构同步：{events:?}"
    );

    // 3) 请求序列：无密码登录请求（DeviceNotRegistered 本地即回）；begin 恰一次；complete 走 challenge+login。
    let urls = transport.urls();
    assert_eq!(count_url(&transport, "/info"), 1);
    assert_eq!(
        count_url(&transport, "/auth/login/password"),
        0,
        "本机没有设备密钥时不发密码登录请求：{urls:?}"
    );
    assert_eq!(
        count_url(&transport, "/auth/device-requests"),
        1,
        "begin 恰一次"
    );
    assert!(
        urls.iter()
            .filter(|url| url.ends_with("/auth/device-requests/dr1"))
            .count()
            >= 3,
        "pending 轮询 + approved 轮询 + complete 内复核：{urls:?}"
    );
    assert_eq!(count_url(&transport, "/auth/challenge"), 1);
    assert_eq!(count_url(&transport, "/auth/login"), 1);
    assert!(urls.iter().any(|url| url.contains("/sync")), "{urls:?}");
    assert!(
        urls.iter().any(|url| url.contains("/conversations?limit=")),
        "{urls:?}"
    );

    // 4) begin 请求体：accountId + password + roles=app + device{pubkey,platform} + proof；无 username/name。
    let body = transport
        .json_body_for("/auth/device-requests")
        .expect("应捕获 begin 请求体");
    let object = body.as_object().expect("begin body 为 JSON 对象");
    assert!(
        !object.contains_key("username"),
        "账号 v2 无 username：{body}"
    );
    assert_eq!(
        object.get("accountId").and_then(|value| value.as_str()),
        Some(ACCOUNT_ID)
    );
    assert_eq!(
        object.get("password").and_then(|value| value.as_str()),
        Some("correct-horse-9"),
        "密码只在 begin 请求里上送"
    );
    assert_eq!(object.get("roles"), Some(&serde_json::json!(["app"])));
    let device = object
        .get("device")
        .and_then(|value| value.as_object())
        .expect("begin 必须带 device{}");
    assert!(
        !device.contains_key("name"),
        "入网 begin 不得再上送设备名（服务端按 platform 分配默认名）：{body}"
    );
    assert_eq!(
        device.get("platform").and_then(|value| value.as_str()),
        Some("windows"),
        "入网 begin 必须上报 platform=windows"
    );
    assert!(
        device
            .get("pubkey")
            .and_then(|value| value.as_str())
            .is_some_and(|pubkey| pubkey.len() == 43),
        "应上送入网设备公钥（43 字符 base64url）"
    );
    assert!(
        object
            .get("proof")
            .and_then(|value| value.as_object())
            .is_some()
    );
    // complete 的挑战登录用预分配的 d2（不是 d1）。
    let login_body = transport
        .json_body_for("/auth/login")
        .expect("应捕获 /auth/login 请求体");
    assert_eq!(
        login_body.get("deviceId").and_then(|value| value.as_str()),
        Some(ENROLL_DEVICE_ID),
        "{login_body}"
    );
    assert!(transport.pending() == 0, "脚本响应应全部消费");
    handle.shutdown();
}

/// 终态：rejected / expired / invalidated → `EnrollmentEnded{outcome, message}` → 回 Idle，不认证。
fn run_terminal_poll_state(state: &str, expected: EnrollmentOutcome, message_fragment: &str) {
    let transport = Arc::new(ScriptTransport::new());
    let vault = Arc::new(MemoryVault::new());
    let mut handle = spawn_worker_with_vault(
        Arc::clone(&transport),
        Duration::from_secs(2),
        Arc::clone(&vault),
    );
    transport.respond_ok(info_json());
    transport.respond_ok(enrollment_create_json());
    transport.respond_ok(enrollment_status_json(state));
    handle
        .command(UiCommand::Login(login_request(false)))
        .expect("入队手工登录");
    let events = wait_event(&handle, Duration::from_secs(5), |event| {
        matches!(event, WorkerEvent::EnrollmentEnded { .. })
    });
    let (outcome, message) = enrollment_ended(&events);
    assert_eq!(outcome, expected, "state={state} 应映射为 {expected:?}");
    assert!(
        message.contains(message_fragment),
        "失败提示应可读且可操作（含「{message_fragment}」）：{message}"
    );
    assert!(
        message.contains("连接并登录"),
        "应给重试/返回路径：{message}"
    );
    assert!(
        !events
            .iter()
            .any(|event| matches!(event, WorkerEvent::Authenticated(_))),
        "终态不得 Authenticated：{events:?}"
    );
    assert!(vault.is_empty(), "终态后暂存入网密钥必须删除");
    let idle = wait_idle(&handle);
    assert!(is_state(&idle, ConnState::Idle), "结束应回 Idle：{idle:?}");
    // 终态后不得继续轮询。
    let polls = count_url(&transport, "/auth/device-requests/dr1");
    std::thread::sleep(Duration::from_millis(60));
    assert_eq!(
        count_url(&transport, "/auth/device-requests/dr1"),
        polls,
        "终态后不得继续轮询"
    );
    handle.shutdown();
}

#[test]
fn rejected_expired_and_invalidated_end_waiting_with_specific_messages() {
    run_terminal_poll_state("rejected", EnrollmentOutcome::Rejected, "拒绝");
    run_terminal_poll_state("expired", EnrollmentOutcome::Expired, "过期");
    run_terminal_poll_state("invalidated", EnrollmentOutcome::Invalidated, "作废");
}

/// 404 `device_request_not_found` 按终态处理（如服务端已清理/重启后 pending 丢失）。
#[test]
fn not_found_404_is_terminal_and_cleans_up() {
    let transport = Arc::new(ScriptTransport::new());
    let vault = Arc::new(MemoryVault::new());
    let mut handle = spawn_worker_with_vault(
        Arc::clone(&transport),
        Duration::from_secs(2),
        Arc::clone(&vault),
    );
    transport.respond_ok(info_json());
    transport.respond_ok(enrollment_create_json());
    transport.respond_error(404, "device_request_not_found", "入网请求不存在或已过期");
    handle
        .command(UiCommand::Login(login_request(false)))
        .expect("入队手工登录");
    let events = wait_event(&handle, Duration::from_secs(5), |event| {
        matches!(event, WorkerEvent::EnrollmentEnded { .. })
    });
    let (outcome, message) = enrollment_ended(&events);
    assert_eq!(outcome, EnrollmentOutcome::NotFound);
    assert!(
        message.contains("不存在") || message.contains("已清理"),
        "{message}"
    );
    assert!(message.contains("连接并登录"), "应给重试路径：{message}");
    assert!(vault.is_empty(), "404 后 core 已清记录+暂存密钥");
    assert!(
        !events
            .iter()
            .any(|event| matches!(event, WorkerEvent::Authenticated(_)))
    );
    let idle = wait_idle(&handle);
    assert!(
        is_state(&idle, ConnState::Idle),
        "404 后应回 Idle：{idle:?}"
    );
    handle.shutdown();
}

/// 错密码（begin 401 invalid_credentials）：走既有 AuthFailed 登录失败文案，不进等待态。
#[test]
fn begin_wrong_password_reports_login_failure_without_entering_wait() {
    let transport = Arc::new(ScriptTransport::new());
    let vault = Arc::new(MemoryVault::new());
    let mut handle = spawn_worker_with_vault(
        Arc::clone(&transport),
        Duration::from_secs(2),
        Arc::clone(&vault),
    );
    transport.respond_ok(info_json());
    transport.respond_error(401, "invalid_credentials", "账号或密码不正确");
    handle
        .command(UiCommand::Login(login_request(false)))
        .expect("入队手工登录");
    let events = wait_event(&handle, Duration::from_secs(5), |event| {
        matches!(event, WorkerEvent::AuthFailed(_))
    });
    let error = events
        .iter()
        .find_map(|event| match event {
            WorkerEvent::AuthFailed(text) => Some(text.clone()),
            _ => None,
        })
        .expect("应收到 AuthFailed");
    assert!(
        error.contains("密码") && error.contains("invalid_credentials"),
        "错密码应清晰映射（含 invalid_credentials）：{error}"
    );
    assert!(
        !events.iter().any(|event| matches!(
            event,
            WorkerEvent::EnrollmentPending(_) | WorkerEvent::Authenticated(_)
        )),
        "begin 失败不得进入等待态/认证：{events:?}"
    );
    let idle = wait_idle(&handle);
    assert!(is_state(&idle, ConnState::Idle), "失败后回 Idle：{idle:?}");
    assert!(vault.is_empty(), "begin 失败不留暂存密钥");
    assert_eq!(count_url(&transport, "/auth/device-requests"), 1);
    assert_eq!(count_url(&transport, "/auth/login/password"), 0);
    handle.shutdown();
}

/// begin 429 限流：`retryAfterMs` 折算成可读等待秒数（AuthFailed，不进等待）。
#[test]
fn begin_rate_limited_reports_retry_after_seconds() {
    let transport = Arc::new(ScriptTransport::new());
    let vault = Arc::new(MemoryVault::new());
    let mut handle = spawn_worker_with_vault(
        Arc::clone(&transport),
        Duration::from_secs(2),
        Arc::clone(&vault),
    );
    transport.respond_ok(info_json());
    transport.respond_error_details(
        429,
        "too_many_attempts",
        "尝试过于频繁",
        serde_json::json!({"scope": "login", "retryAfterMs": 30_000}),
    );
    handle
        .command(UiCommand::Login(login_request(false)))
        .expect("入队手工登录");
    let events = wait_event(&handle, Duration::from_secs(5), |event| {
        matches!(event, WorkerEvent::AuthFailed(_))
    });
    let error = events
        .iter()
        .find_map(|event| match event {
            WorkerEvent::AuthFailed(text) => Some(text.clone()),
            _ => None,
        })
        .expect("应收到 AuthFailed");
    assert!(error.contains("too_many_attempts"), "{error}");
    assert!(
        error.contains("30 秒"),
        "429 应把 retryAfterMs 折算成等待秒数：{error}"
    );
    assert!(
        !events
            .iter()
            .any(|event| matches!(event, WorkerEvent::EnrollmentPending(_)))
    );
    handle.shutdown();
}

/// 密码为空的手工登录：`core.login()`（设备挑战）→ DeviceNotRegistered，**不得**触发入网。
#[test]
fn empty_password_manual_login_does_not_start_enrollment() {
    let transport = Arc::new(ScriptTransport::new());
    let mut handle = spawn_worker(Arc::clone(&transport), Duration::from_secs(2));
    transport.respond_ok(info_json());
    let mut request = login_request(false);
    request.password.clear();
    handle
        .command(UiCommand::Login(request))
        .expect("入队手工登录（空密码）");
    let events = wait_event(&handle, Duration::from_secs(5), |event| {
        matches!(event, WorkerEvent::AuthFailed(_))
    });
    let error = events
        .iter()
        .find_map(|event| match event {
            WorkerEvent::AuthFailed(text) => Some(text.clone()),
            _ => None,
        })
        .expect("应收到 AuthFailed");
    assert!(
        error.contains("本机没有可用的设备密钥"),
        "空密码保持原失败文案：{error}"
    );
    assert!(
        !events
            .iter()
            .any(|event| matches!(event, WorkerEvent::EnrollmentPending(_))),
        "空密码不得触发入网：{events:?}"
    );
    assert_eq!(
        count_url(&transport, "/auth/device-requests"),
        0,
        "空密码不得 POST /auth/device-requests：{:?}",
        transport.urls()
    );
    assert_eq!(count_url(&transport, "/auth/login/password"), 0);
    handle.shutdown();
}

/// 自动登录（LoginMode::Auto，无密码）即使走到 `DeviceNotRegistered` 也**不得**触发入网。
///
/// 构造：密钥端口有该账号的记录（probe=Present → 走 Auto 登录），但本地库无身份 meta
/// → `Core::login()` 返回 `DeviceNotRegistered` → 既有「自动登录失败」文案，不 begin。
#[test]
fn auto_login_never_starts_enrollment() {
    let transport = Arc::new(ScriptTransport::new());
    let vault = Arc::new(MemoryVault::new());
    let record = DeviceKey::from_seed([9u8; 32]).to_record();
    KeyVault::save(vault.as_ref(), ACCOUNT_ID, &record).expect("预置密钥端口记录");
    let mut handle = spawn_worker_with_vault(
        Arc::clone(&transport),
        Duration::from_secs(2),
        Arc::clone(&vault),
    );
    transport.respond_ok(info_json());
    handle
        .command(UiCommand::AutoLogin(auto_login_request()))
        .expect("入队自动登录");
    let events = wait_event(&handle, Duration::from_secs(5), |event| {
        matches!(event, WorkerEvent::AuthFailed(_))
    });
    let error = events
        .iter()
        .find_map(|event| match event {
            WorkerEvent::AuthFailed(text) => Some(text.clone()),
            _ => None,
        })
        .expect("应收到 AuthFailed（自动登录失败）");
    assert!(error.contains("自动登录失败"), "{error}");
    assert!(error.contains("本机没有可用的设备密钥"), "{error}");
    assert!(
        !events
            .iter()
            .any(|event| matches!(event, WorkerEvent::EnrollmentPending(_))),
        "自动登录不得触发入网：{events:?}"
    );
    assert_eq!(
        count_url(&transport, "/auth/device-requests"),
        0,
        "自动登录不得 begin：{:?}",
        transport.urls()
    );
    assert_eq!(count_url(&transport, "/auth/challenge"), 0);
    handle.shutdown();
}

/// 取消等待（轮询空闲时）：`UiCommand::CancelEnrollment` → `Ended{Cancelled}`、清暂存密钥、
/// 停止轮询、回登录页（Idle）。
#[test]
fn cancel_waiting_returns_to_login_and_stops_polling() {
    let transport = Arc::new(ScriptTransport::new());
    let vault = Arc::new(MemoryVault::new());
    let mut handle = spawn_worker_with_vault(
        Arc::clone(&transport),
        Duration::from_secs(2),
        Arc::clone(&vault),
    );
    transport.respond_ok(info_json());
    transport.respond_ok(enrollment_create_json());
    // 足够多 pending 响应：取消前可以轮询若干次。
    for _ in 0..200 {
        transport.respond_ok(enrollment_status_json("pending"));
    }
    handle
        .command(UiCommand::Login(login_request(false)))
        .expect("入队手工登录");
    wait_event(&handle, Duration::from_secs(5), |event| {
        matches!(event, WorkerEvent::EnrollmentPending(_))
    });
    handle
        .command(UiCommand::CancelEnrollment)
        .expect("入队取消等待");
    let events = wait_event(&handle, Duration::from_secs(5), |event| {
        matches!(event, WorkerEvent::EnrollmentEnded { .. })
    });
    let (outcome, message) = enrollment_ended(&events);
    assert_eq!(outcome, EnrollmentOutcome::Cancelled);
    assert!(message.contains("已取消等待"), "{message}");
    assert!(
        message.contains("本机已放弃") && message.contains("待批准记录可能仍会保留"),
        "取消文案应说明仅本地生效：{message}"
    );
    assert!(
        !events
            .iter()
            .any(|event| matches!(event, WorkerEvent::Authenticated(_))),
        "取消不得认证"
    );
    assert!(vault.is_empty(), "取消后暂存入网密钥必须删除");
    let idle = wait_idle(&handle);
    assert!(is_state(&idle, ConnState::Idle), "取消后回 Idle：{idle:?}");
    // 取消后不得再发轮询请求。
    let polls = count_url(&transport, "/auth/device-requests/dr1");
    std::thread::sleep(Duration::from_millis(80));
    assert_eq!(
        count_url(&transport, "/auth/device-requests/dr1"),
        polls,
        "取消后不得继续轮询：{:?}",
        transport.urls()
    );
    handle.shutdown();
}

/// 轮询在途时取消：`CancelEnrollment` + `request_cancel` 立即打断延迟中的 poll（不等到响应），
/// 快速回 `Ended{Cancelled}`；不会发出后续轮询。
#[test]
fn cancel_during_inflight_poll_interrupts_quickly() {
    let transport = Arc::new(ScriptTransport::new());
    let vault = Arc::new(MemoryVault::new());
    let mut handle = spawn_worker_with_vault(
        Arc::clone(&transport),
        Duration::from_secs(3),
        Arc::clone(&vault),
    );
    transport.respond_ok(info_json());
    transport.respond_ok(enrollment_create_json());
    // 第一次 poll 故意延迟 1200ms：让 worker 处于「轮询在途」。
    transport.respond_ok_after(
        Duration::from_millis(1200),
        enrollment_status_json("pending"),
    );
    let started = Instant::now();
    handle
        .command(UiCommand::Login(login_request(false)))
        .expect("入队手工登录");
    wait_event(&handle, Duration::from_secs(5), |event| {
        matches!(event, WorkerEvent::EnrollmentPending(_))
    });
    // 等这一次 poll 请求确实发出（在途）。
    let deadline = Instant::now() + Duration::from_secs(2);
    while !transport
        .urls()
        .iter()
        .any(|url| url.ends_with("/auth/device-requests/dr1"))
    {
        assert!(Instant::now() < deadline, "轮询请求应已发出");
        std::thread::sleep(Duration::from_millis(5));
    }
    // 模拟 UI「取消等待」：命令 + request_cancel（立即打断在途轮询）。
    handle
        .command(UiCommand::CancelEnrollment)
        .expect("入队取消等待");
    handle.request_cancel();
    let events = wait_event(&handle, Duration::from_secs(2), |event| {
        matches!(event, WorkerEvent::EnrollmentEnded { .. })
    });
    let elapsed = started.elapsed();
    let (outcome, message) = enrollment_ended(&events);
    assert_eq!(outcome, EnrollmentOutcome::Cancelled);
    assert!(message.contains("已取消等待"), "{message}");
    assert!(
        elapsed < Duration::from_millis(900),
        "取消应在在途 poll 的 1200ms 延迟响应之前生效（实际 {elapsed:?}）"
    );
    assert!(vault.is_empty(), "取消后暂存入网密钥必须删除");
    assert_eq!(
        count_url(&transport, "/auth/device-requests/dr1"),
        1,
        "取消后不得再发起后续轮询：{:?}",
        transport.urls()
    );
    handle.shutdown();
}

/// 网络/5xx 连续失败：重试到上限（3 次）→ `Ended{Failed}` + 可重试提示；core pending 保留，
/// 重新「连接并登录」时 begin 幂等返回**同一** requestId/指纹（不重复 POST 创建、不换 key），
/// 批准后可 complete 成功，且入网密钥正确落盘（不被孤儿密钥覆盖）。
#[test]
fn transient_poll_failures_retry_then_fail_and_login_again_resumes_same_request() {
    let transport = Arc::new(ScriptTransport::new());
    let vault = Arc::new(MemoryVault::new());
    let mut handle = spawn_worker_with_vault(
        Arc::clone(&transport),
        Duration::from_secs(2),
        Arc::clone(&vault),
    );
    transport.respond_ok(info_json());
    transport.respond_ok(enrollment_create_json());
    for _ in 0..ENROLLMENT_MAX_CONSECUTIVE_FAILURES {
        transport.respond_error(500, "internal", "服务端临时错误");
    }
    handle
        .command(UiCommand::Login(login_request(false)))
        .expect("入队手工登录");
    let events = wait_event(&handle, Duration::from_secs(5), |event| {
        matches!(event, WorkerEvent::EnrollmentEnded { .. })
    });
    let (outcome, message) = enrollment_ended(&events);
    assert_eq!(outcome, EnrollmentOutcome::Failed);
    assert!(
        message.contains("等待老设备批准失败") && message.contains("重试"),
        "{message}"
    );
    assert!(
        message.contains("继续同一请求") || message.contains("同一指纹"),
        "应说明重试可继续同一请求：{message}"
    );
    assert_eq!(
        count_url(&transport, "/auth/device-requests/dr1"),
        ENROLLMENT_MAX_CONSECUTIVE_FAILURES as usize,
        "连续失败达到上限后结束等待（不再轮询）"
    );
    assert!(
        !vault.contains(ACCOUNT_ID),
        "pending 未完成前不落盘 DPAPI 密钥"
    );

    // 重新点「连接并登录」：DeviceNotRegistered → begin 幂等（本地返回同一 pending，不联网创建）。
    transport.respond_ok(info_json());
    transport.respond_ok(enrollment_status_json("approved")); // 恢复后的第一次 poll 已批准
    transport.respond_ok(enrollment_status_json("approved")); // complete 内复核
    transport.respond_ok(challenge_json());
    transport.respond_ok(enrollment_login_json());
    transport.respond_ok(sync_doc_json());
    transport.respond_ok(serde_json::json!({"conversations": []}));
    handle
        .command(UiCommand::Login(login_request(false)))
        .expect("重试手工登录");
    let events = wait_event(&handle, Duration::from_secs(5), |event| {
        matches!(event, WorkerEvent::EnrollmentPending(_))
    });
    let pending = enrollment_pending(&events);
    assert_eq!(
        pending.request_id, ENROLL_REQUEST_ID,
        "重试继续同一 pending"
    );
    assert_eq!(pending.fingerprint, FINGERPRINT, "重试保持同一指纹");
    let events = wait_event(&handle, Duration::from_secs(5), |event| {
        matches!(event, WorkerEvent::Authenticated(_))
    });
    let auth = events
        .iter()
        .find_map(|event| match event {
            WorkerEvent::Authenticated(auth) => Some(auth.clone()),
            _ => None,
        })
        .expect("重试后应认证成功");
    assert_eq!(auth.device_id, ENROLL_DEVICE_ID);
    assert!(
        vault.contains(ACCOUNT_ID),
        "重试完成后入网密钥必须正确落盘（未被孤儿暂存记录覆盖）"
    );
    assert_eq!(
        count_url(&transport, "/auth/device-requests"),
        1,
        "幂等 begin 不得重复 POST 创建 pending：{:?}",
        transport.urls()
    );
    assert_eq!(count_url(&transport, "/auth/challenge"), 1);
    assert_eq!(count_url(&transport, "/auth/login"), 1);
    handle.shutdown();
}

/// complete 时服务端返回 `409 device_request_already_resolved`（details.reason）→ 映射终态。
#[test]
fn complete_already_resolved_maps_reason_to_terminal_outcome() {
    let transport = Arc::new(ScriptTransport::new());
    let vault = Arc::new(MemoryVault::new());
    let mut handle = spawn_worker_with_vault(
        Arc::clone(&transport),
        Duration::from_secs(2),
        Arc::clone(&vault),
    );
    transport.respond_ok(info_json());
    transport.respond_ok(enrollment_create_json());
    transport.respond_ok(enrollment_status_json("approved")); // 第一次 poll 看到 approved
    transport.respond_error_details(
        409,
        "device_request_already_resolved",
        "入网请求已终结（rejected）",
        serde_json::json!({"reason": "rejected"}),
    );
    handle
        .command(UiCommand::Login(login_request(false)))
        .expect("入队手工登录");
    let events = wait_event(&handle, Duration::from_secs(5), |event| {
        matches!(event, WorkerEvent::EnrollmentEnded { .. })
    });
    let (outcome, message) = enrollment_ended(&events);
    assert_eq!(outcome, EnrollmentOutcome::Rejected);
    assert!(message.contains("拒绝"), "{message}");
    assert!(vault.is_empty(), "终态后暂存密钥应清理");
    assert!(
        !events
            .iter()
            .any(|event| matches!(event, WorkerEvent::Authenticated(_)))
    );
    handle.shutdown();
}

// ======================================================================
// 文案纯函数（begin 失败 / 终态 / 网络失败）
// ======================================================================

#[test]
fn enrollment_message_helpers_cover_begin_failures_and_outcomes() {
    use super::super::enrollment::{
        enrollment_begin_failure_text, enrollment_failed_message, enrollment_outcome_message,
    };
    use pod_core::protocol::errors::ErrorDetails;

    // 终态文案：每类都有可读原因（并带重试路径）。
    for (outcome, fragment) in [
        (EnrollmentOutcome::Cancelled, "已取消等待"),
        (EnrollmentOutcome::Rejected, "拒绝"),
        (EnrollmentOutcome::Expired, "过期"),
        (EnrollmentOutcome::Invalidated, "作废"),
        (EnrollmentOutcome::NotFound, "不存在"),
    ] {
        let text = enrollment_outcome_message(outcome);
        assert!(text.contains(fragment), "{outcome:?}: {text}");
        assert!(
            text.contains("连接并登录") || text.contains("老设备") || text.contains("本机"),
            "应给可操作下一步：{outcome:?}: {text}"
        );
    }
    assert!(enrollment_outcome_message(EnrollmentOutcome::Rejected).contains("连接并登录"));

    let failed = enrollment_failed_message("连接超时");
    assert!(failed.contains("连接超时"), "{failed}");
    assert!(failed.contains("重试"), "{failed}");
    assert!(failed.contains("同一指纹"), "{failed}");

    // begin 401 invalid_credentials：明确是账号/密码不对（可重试）。
    let wrong = CoreError::Protocol {
        status: 401,
        code: "invalid_credentials".to_owned(),
        message: "账号或密码不正确".to_owned(),
        retryable: false,
        details: None,
    };
    let text = enrollment_begin_failure_text(&wrong);
    assert!(
        text.contains("账号 ID 或密码不正确") && text.contains("invalid_credentials"),
        "{text}"
    );

    // begin 429：把 retryAfterMs 折成秒（不丢 details）。
    let limited = CoreError::Protocol {
        status: 429,
        code: "too_many_attempts".to_owned(),
        message: "尝试过于频繁".to_owned(),
        retryable: true,
        details: Some(Box::new(ErrorDetails {
            retry_after_ms: Some(30_000),
            ..ErrorDetails::default()
        })),
    };
    let text = enrollment_begin_failure_text(&limited);
    assert!(
        text.contains("too_many_attempts") && text.contains("30 秒"),
        "{text}"
    );

    // begin NotReady（本机绑定其它账号）：保留 core 原因 + 指引清空本机数据。
    let bound = CoreError::NotReady {
        reason: "本机已绑定其它账号：请先清空本机数据后再入网".to_owned(),
    };
    let text = enrollment_begin_failure_text(&bound);
    assert!(text.contains("本机已绑定其它账号"), "{text}");
    assert!(text.contains("清空本机数据"), "{text}");
}

// ======================================================================
// 本地绑定守卫 / 同账号重新入网
// ======================================================================

/// 本机已绑定**其它**账号、且没有可用设备密钥：密码登录 → DeviceNotRegistered → begin 的本地
/// 守卫返回 `NotReady`（不联网创建 pending）→ 走既有 AuthFailed 文案并指引「清空本机数据」。
#[test]
fn enrollment_begin_on_device_bound_to_other_account_reports_not_ready_guidance() {
    let data_dir = unique_temp_dir("enroll-other-account");
    let vault_a = Arc::new(MemoryVault::new());
    let transport_a = Arc::new(ScriptTransport::new());
    let mut first = spawn_persistent_worker(
        Arc::clone(&transport_a),
        data_dir.clone(),
        Arc::clone(&vault_a),
    );
    let events = login_and_sync(&first, &transport_a);
    assert!(is_authenticated(&events), "账号 A 注册应成功：{events:?}");
    assert!(vault_a.contains(ACCOUNT_ID));
    first.shutdown();

    // 同一 dataDir（meta 仍绑定账号 A）但新 worker 的 KeyStore 为空（模拟密钥丢失）。
    let vault_b = Arc::new(MemoryVault::new());
    let transport_b = Arc::new(ScriptTransport::new());
    let mut second = spawn_persistent_worker(
        Arc::clone(&transport_b),
        data_dir.clone(),
        Arc::clone(&vault_b),
    );
    transport_b.respond_ok(info_json());
    let mut request = login_request(false);
    request.account_id = "acc0000000002".to_owned(); // 另一个账号 B
    second
        .command(UiCommand::Login(request))
        .expect("入队登录（其它账号）");
    let events = wait_event(&second, Duration::from_secs(5), |event| {
        matches!(event, WorkerEvent::AuthFailed(_))
    });
    let error = events
        .iter()
        .find_map(|event| match event {
            WorkerEvent::AuthFailed(text) => Some(text.clone()),
            _ => None,
        })
        .expect("应收到 AuthFailed");
    assert!(
        error.contains("无法发起新设备入网"),
        "应说明是入网发起失败：{error}"
    );
    assert!(
        error.contains("本机已绑定其它账号"),
        "应保留 core 守卫原因：{error}"
    );
    assert!(
        error.contains("清空本机数据"),
        "应给出可操作指引（清空本机数据）：{error}"
    );
    assert!(
        !events
            .iter()
            .any(|event| matches!(event, WorkerEvent::EnrollmentPending(_))),
        "NotReady 不得进入等待态：{events:?}"
    );
    assert_eq!(
        count_url(&transport_b, "/auth/device-requests"),
        0,
        "本地守卫不联网创建 pending：{:?}",
        transport_b.urls()
    );
    assert!(vault_b.is_empty(), "失败不留暂存密钥");
    let idle = wait_idle(&second);
    assert!(is_state(&idle, ConnState::Idle), "失败后回 Idle：{idle:?}");
    second.shutdown();
    let _ = std::fs::remove_dir_all(&data_dir);
}

/// 本机 meta 仍绑定**同一**账号但设备密钥丢失：允许重新入网（core 守卫只拦其它账号）——
/// DeviceNotRegistered → begin → pending → approved → complete → 新设备密钥落盘到该账号。
#[test]
fn same_account_missing_key_can_re_enroll() {
    let data_dir = unique_temp_dir("enroll-same-account");
    let vault_a = Arc::new(MemoryVault::new());
    let transport_a = Arc::new(ScriptTransport::new());
    let mut first = spawn_persistent_worker(
        Arc::clone(&transport_a),
        data_dir.clone(),
        Arc::clone(&vault_a),
    );
    let events = login_and_sync(&first, &transport_a);
    assert!(is_authenticated(&events), "首次注册应成功：{events:?}");
    first.shutdown();

    // 新 worker：同一 dataDir（meta 绑定同一账号）但空 KeyStore。
    let vault_b = Arc::new(MemoryVault::new());
    let transport_b = Arc::new(ScriptTransport::new());
    let mut second = spawn_persistent_worker(
        Arc::clone(&transport_b),
        data_dir.clone(),
        Arc::clone(&vault_b),
    );
    script_enrollment_success(&transport_b);
    second
        .command(UiCommand::Login(login_request(false)))
        .expect("入队登录（同账号、密钥丢失）");
    let events = wait_event(&second, Duration::from_secs(5), |event| {
        matches!(event, WorkerEvent::EnrollmentPending(_))
    });
    let pending = enrollment_pending(&events);
    assert_eq!(pending.account_id, ACCOUNT_ID);
    assert_eq!(pending.fingerprint, FINGERPRINT);
    let events = wait_event(&second, Duration::from_secs(5), |event| {
        matches!(event, WorkerEvent::Authenticated(_))
    });
    let auth = events
        .iter()
        .find_map(|event| match event {
            WorkerEvent::Authenticated(auth) => Some(auth.clone()),
            _ => None,
        })
        .expect("同账号重新入网应认证成功");
    assert_eq!(auth.account_id, ACCOUNT_ID);
    assert_eq!(auth.device_id, ENROLL_DEVICE_ID);
    assert!(
        vault_b.contains(ACCOUNT_ID),
        "新入网密钥应落盘到该账号（DPAPI 端口）"
    );
    assert_eq!(count_url(&transport_b, "/auth/device-requests"), 1);
    second.shutdown();
    let _ = std::fs::remove_dir_all(&data_dir);
}

// ======================================================================
// 真实服务端端到端（手动运行；默认 `#[ignore]`，不参与常规 `cargo test`）
// ======================================================================

/// 真实服务端 E2E（桌面作为新设备，老设备 = 直接持 token 的 Core）：
/// 老设备注册账号 → 桌面 worker 手工登录（真实 reqwest）→ DeviceNotRegistered →
/// begin → `EnrollmentPending`（完整 16 位指纹）→ 老设备 `list_device_requests` 核对指纹并
/// `approve_device_request` → worker 轮询 approved → `complete` → `Authenticated`（新设备 d2）。
///
/// 运行（需本地 pod-server v0.4.x 全新 dataDir，`POD_SERVER_REGISTRATION_MODE=open`）：
/// ```powershell
/// $env:POD_M2_E2E_SERVER='http://127.0.0.1:18990'
/// cargo test -p pod-app-win real_server_enrollment_e2e -- --ignored --nocapture
/// ```
///
/// 注意：只用临时 dataDir（结束后清理）；不启动 GUI；不修改任何 pod-core/服务端源码。
#[test]
#[ignore = "需要本地 pod-server v0.4.x（POD_M2_E2E_SERVER）与全新 dataDir；手动运行"]
fn real_server_enrollment_e2e() {
    use pod_core::config::{CoreConfig, ServerProfile};

    let Ok(server) = std::env::var("POD_M2_E2E_SERVER") else {
        eprintln!("[e2e] skip：未设置 POD_M2_E2E_SERVER");
        return;
    };
    let server = server.trim_end_matches('/').to_owned();
    let password = "WinPass1234";
    let stamp = format!(
        "{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |elapsed| elapsed.as_nanos())
    );
    let old_dir = std::env::temp_dir().join(format!("pod-m2-e2e-old-{stamp}"));
    let new_dir = std::env::temp_dir().join(format!("pod-m2-e2e-new-{stamp}"));
    std::fs::create_dir_all(&new_dir).expect("创建新设备 dataDir");

    // 1) 老设备：Core 直接注册（默认内存 KeyStore/SecretStore + 真实 reqwest）。
    let old_config = CoreConfig::new(ServerProfile::new(&server), old_dir.clone());
    let mut old = Core::start_in_memory(old_config, CoreIdentity::new("acc0000000000", "d1"))
        .expect("启动老设备 Core");
    old.configure_server(&server)
        .expect("老设备 configure_server");
    let registered = crate::net_runtime::blocking(old.register(password, Some("E2E 老设备"), None))
        .expect("runtime")
        .expect("老设备注册应成功");
    let account_id = registered.session.account_id.clone();
    assert!(pod_core::crypto::is_valid_account_id(&account_id));
    eprintln!(
        "[e2e] 老设备注册成功：account={account_id} device={}",
        registered.session.device_id
    );

    // 2) 新设备：真实 worker（内存库 + 真实 reqwest + 内存密钥端口；不启 SSE）。
    let vault = Arc::new(MemoryVault::new());
    let mut config = WorkerConfig::production(new_dir.clone());
    config.start_sse = false;
    config.key_vault = dyn_vault(&vault);
    config.command_timeout = Duration::from_secs(15);
    config.enrollment_poll = Duration::from_millis(200);
    let mut handle = WorkerHandle::spawn(config).expect("启动真实 worker");
    let _ = wait_event(&handle, Duration::from_secs(10), |event| {
        matches!(event, WorkerEvent::CoreReady)
    });
    let mut request = login_request(false);
    request.server = server.clone();
    request.account_id = account_id.clone();
    request.password = password.to_owned();
    handle
        .command(UiCommand::Login(request))
        .expect("入队手工登录");
    // begin 初始快照无设备名；等 poll 后服务端回填（platform=windows → 默认名 Pod桌面端）。
    let events = wait_event(
        &handle,
        Duration::from_secs(20),
        |event| matches!(event, WorkerEvent::EnrollmentPending(pending) if !pending.device_name.is_empty()),
    );
    let pending = events
        .iter()
        .rev()
        .find_map(|event| match event {
            WorkerEvent::EnrollmentPending(pending) => Some(pending.clone()),
            _ => None,
        })
        .expect("应有带服务端回填设备名的 EnrollmentPending");
    assert_eq!(
        pending.device_name, "Pod桌面端",
        "服务端按 platform=windows 分配默认名"
    );
    eprintln!(
        "[e2e] 桌面新设备 pending：request={} device={} fingerprint={} name={}",
        pending.request_id, pending.device_id, pending.fingerprint, pending.device_name
    );
    assert_eq!(pending.fingerprint.len(), 16, "桌面展示完整 16 位指纹");
    assert_eq!(pending.account_id, account_id);

    // 3) 老设备：列出 pending → 核对指纹一致 → 批准。
    let requests = crate::net_runtime::blocking(old.list_device_requests())
        .expect("runtime")
        .expect("老设备列出 pending");
    let target = requests
        .iter()
        .find(|item| item.request_id == pending.request_id)
        .expect("老设备应看到桌面这条 pending");
    assert_eq!(target.fingerprint, pending.fingerprint, "两端指纹必须一致");
    assert_eq!(target.device_name, pending.device_name);
    assert_eq!(target.state, "pending");
    let approved = crate::net_runtime::blocking(old.approve_device_request(&pending.request_id))
        .expect("runtime")
        .expect("老设备批准应成功");
    assert_eq!(approved.state, "approved");
    eprintln!(
        "[e2e] 老设备批准成功：request={} state={} device={}",
        approved.request_id, approved.state, approved.device_id
    );

    // 4) 桌面 worker 轮询 approved → complete → Authenticated（新设备 d2）。
    let events = wait_event(&handle, Duration::from_secs(20), |event| {
        matches!(event, WorkerEvent::Authenticated(_))
    });
    let auth = events
        .iter()
        .find_map(|event| match event {
            WorkerEvent::Authenticated(auth) => Some(auth.clone()),
            _ => None,
        })
        .expect("入网成功后应 Authenticated");
    assert_eq!(auth.account_id, account_id);
    assert_eq!(auth.device_id, pending.device_id, "应成为预分配的新设备");
    assert!(auth.recovery_seed.is_none());
    assert!(
        vault.contains(&account_id),
        "入网设备密钥应写入注入的密钥端口"
    );
    let _ = wait_event(&handle, Duration::from_secs(20), |event| {
        matches!(event, WorkerEvent::Conversations(_))
    });
    let devices = crate::net_runtime::blocking(old.list_devices())
        .expect("runtime")
        .expect("老设备列出设备");
    assert!(
        devices
            .iter()
            .any(|device| device.device_id == pending.device_id),
        "老设备设备列表应出现新设备：{devices:?}"
    );
    eprintln!(
        "[e2e] PASS：桌面新设备入网成功 account={account_id} device={} fingerprint={}",
        pending.device_id, pending.fingerprint
    );
    handle.shutdown();
    let _ = std::fs::remove_dir_all(&old_dir);
    let _ = std::fs::remove_dir_all(&new_dir);
}
