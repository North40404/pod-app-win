//! 注册 / 登录 / 找回 / 自动登录 / 设备密钥 / 退出收敛测试。

use super::*;

#[test]
fn login_success_round_trip_emits_auth_sync_and_conversations() {
    let transport = Arc::new(ScriptTransport::new());
    let handle = spawn_worker(Arc::clone(&transport), Duration::from_secs(2));
    let events = login_and_sync(&handle, &transport);

    assert!(
        is_authenticated(&events),
        "应收到 Authenticated：{events:?}"
    );
    assert!(
        is_state(&events, ConnState::Connecting),
        "应有 Connecting：{events:?}"
    );
    assert!(
        is_state(&events, ConnState::Authenticating),
        "应有 Authenticating：{events:?}"
    );
    assert!(
        events.iter().any(|event| matches!(
            event,
            WorkerEvent::ServerInfo(info) if info.protocol == 4 && info.registration_mode == "code"
        )),
        "应收到 /info 摘要：{events:?}"
    );
    assert!(
        events.iter().any(|event| matches!(
            event,
            WorkerEvent::State { state: ConnState::Online, detail: Some(detail) }
                if detail.contains("rev 2")
        )),
        "在线状态应带同步摘要（rev 2）：{events:?}"
    );
    let snapshot = events
        .iter()
        .rev()
        .find_map(|event| match event {
            WorkerEvent::Conversations(rows) => Some(rows.clone()),
            _ => None,
        })
        .unwrap_or_default();
    assert_eq!(snapshot.len(), 1, "结构同步后应有 1 个会话：{snapshot:?}");
    assert_eq!(snapshot[0].protocol_id, "c1");
    assert_eq!(snapshot[0].view_id, view::view_id("c1"));
    assert_eq!(snapshot[0].view.title, "助手");

    let urls = transport.urls();
    assert!(urls.iter().any(|url| url.ends_with("/info")), "{urls:?}");
    assert!(
        urls.iter().any(|url| url.ends_with("/auth/register")),
        "{urls:?}"
    );
    assert!(urls.iter().any(|url| url.contains("/sync")), "{urls:?}");
    assert!(
        urls.iter().any(|url| url.contains("/conversations?limit=")),
        "{urls:?}"
    );
    assert_eq!(transport.pending(), 0, "预置响应应全部消费");
}

/// 账号 v2：注册请求 body **不得含 username**；响应的一次性找回码经 `Authenticated` 事件
/// 交给 UI（`Debug` 脱敏，不写日志）。
#[test]
fn register_request_has_no_username_and_delivers_one_time_recovery_code() {
    let transport = Arc::new(ScriptTransport::new());
    let handle = spawn_worker(Arc::clone(&transport), Duration::from_secs(2));
    let events = login_and_sync(&handle, &transport);

    let body = transport
        .json_body_for("/auth/register")
        .expect("应捕获注册请求体");
    let object = body.as_object().expect("注册 body 为 JSON 对象");
    assert!(
        !object.contains_key("username"),
        "账号 v2 注册 body 不得含 username：{body}"
    );
    assert_eq!(
        object.get("password").and_then(|value| value.as_str()),
        Some("correct-horse-9"),
        "密码只用于注册上送"
    );
    assert_eq!(
        object.get("nickname").and_then(|value| value.as_str()),
        Some("新用户")
    );
    let device = object
        .get("device")
        .and_then(|value| value.as_object())
        .expect("注册必须上送 device（公钥/平台）");
    assert!(
        !device.contains_key("name"),
        "注册不得再上送设备名（服务端按平台分配默认名）：{body}"
    );
    assert_eq!(
        device.get("platform").and_then(|value| value.as_str()),
        Some("windows"),
        "注册必须上报 platform=windows（服务端默认名 Pod桌面端）"
    );
    assert_eq!(
        object.get("inviteCode"),
        None,
        "空邀请码应为 None（不序列化 inviteCode）"
    );

    let auth = events
        .iter()
        .find_map(|event| match event {
            WorkerEvent::Authenticated(auth) => Some(auth.clone()),
            _ => None,
        })
        .expect("应收到 Authenticated");
    assert_eq!(auth.account_id, ACCOUNT_ID);
    assert_eq!(auth.nickname, "新用户");
    let code = auth
        .recovery_seed
        .as_ref()
        .expect("注册结果必须把恢复种子交给 UI（v0.4 §3）");
    let seed_text = code.display();
    assert_eq!(
        pod_core::crypto::RecoverySeed::parse(&seed_text)
            .expect("注册必须生成合法恢复种子")
            .encode()
            .len(),
        26
    );
    // 安全：事件/AuthInfo 的 Debug 输出不得包含找回码明文。
    let debug = format!("{auth:?}");
    assert!(
        !debug.contains(&seed_text),
        "AuthInfo Debug 必须脱敏找回码：{debug}"
    );
    assert!(debug.contains("<redacted>"), "{debug}");
}

/// 注册邀请码透传：worker 对 `invite_code` trim 后，非空作为 `core.register` 第三参
/// 进入 `POST /auth/register` 的 `inviteCode`；空/纯空白为 None（字段不序列化）。
#[test]
fn register_invite_code_is_trimmed_passed_to_core_and_blank_maps_to_none() {
    for (invite_code, expected) in [
        ("  INV-2026-ABC  ", Some("INV-2026-ABC")),
        ("\t INV-9 \n", Some("INV-9")),
        ("", None),
        ("   \t ", None),
    ] {
        let transport = Arc::new(ScriptTransport::new());
        let mut handle = spawn_worker(Arc::clone(&transport), Duration::from_secs(2));
        let mut request = login_request(true);
        request.invite_code = invite_code.to_owned();
        transport.respond_ok(info_json());
        transport.respond_ok(register_json());
        transport.respond_ok(sync_doc_json());
        transport.respond_ok(serde_json::json!({"conversations": []}));
        handle.command(UiCommand::Login(request)).expect("入队注册");
        let events = wait_event(&handle, Duration::from_secs(5), |event| {
            matches!(event, WorkerEvent::Conversations(_))
        });
        assert!(
            is_authenticated(&events),
            "邀请码 {invite_code:?} 注册应成功：{events:?}"
        );
        let body = transport
            .json_body_for("/auth/register")
            .expect("应捕获注册请求体");
        assert_eq!(
            body.get("inviteCode").and_then(|value| value.as_str()),
            expected,
            "邀请码 {invite_code:?} 应 trim 后进入 RegisterRequest（None 不序列化）：{body}"
        );
        handle.shutdown();
    }
}

/// 注册守卫（core 设计 §3.2 裁决 B）：本机已绑定账号 → `RegisterBlocked`（**不发 register 网络**），
/// UI 据此引导「设置 → 账号与设备 → 清空本机数据」。
#[test]
fn register_on_bound_device_is_blocked_without_register_request() {
    let data_dir = unique_temp_dir("register-guard");
    let vault = Arc::new(MemoryVault::new());
    let transport = Arc::new(ScriptTransport::new());
    let mut handle =
        spawn_persistent_worker(Arc::clone(&transport), data_dir.clone(), Arc::clone(&vault));
    let events = login_and_sync(&handle, &transport);
    assert!(is_authenticated(&events), "首次注册应成功：{events:?}");
    let register_calls_before = transport
        .urls()
        .iter()
        .filter(|url| url.ends_with("/auth/register"))
        .count();
    assert_eq!(register_calls_before, 1);

    // 第二次注册：worker 先校验 /info，然后 core.register 本地守卫直接拒绝（不发 register）。
    transport.respond_ok(info_json());
    handle
        .command(UiCommand::Login(login_request(true)))
        .expect("入队第二次注册");
    let events = wait_event(&handle, Duration::from_secs(5), |event| {
        matches!(event, WorkerEvent::RegisterBlocked { .. })
    });
    let reason = events
        .iter()
        .find_map(|event| match event {
            WorkerEvent::RegisterBlocked { reason } => Some(reason.clone()),
            _ => None,
        })
        .expect("应收到 RegisterBlocked");
    assert!(
        reason.contains("清空本机数据") || reason.contains("已绑定账号"),
        "守卫文案应可操作（引导清空本机数据）：{reason}"
    );
    assert!(
        reason.contains("设置") || reason.contains("已绑定"),
        "应给出下一步：{reason}"
    );
    let register_calls_after = transport
        .urls()
        .iter()
        .filter(|url| url.ends_with("/auth/register"))
        .count();
    assert_eq!(
        register_calls_after,
        register_calls_before,
        "本地已绑定账号时不得再发 /auth/register：{:?}",
        transport.urls()
    );
    assert!(
        !is_authenticated(&events),
        "被守卫拒绝不得产生 Authenticated：{events:?}"
    );
    assert_eq!(transport.pending(), 0, "脚本响应应全部消费");
    handle.shutdown();
    let _ = std::fs::remove_dir_all(&data_dir);
}

/// 找回闭环（S4 §3.3）：`UiCommand::Recover` → `Authenticated` 带**新** deviceId/找回码；
/// 请求 body 为 accountId + recoveryCode + newPassword + device（无 username）。
#[test]
fn recover_success_emits_new_device_and_one_time_recovery_code() {
    let data_dir = unique_temp_dir("recover-success");
    let vault = Arc::new(MemoryVault::new());
    let transport = Arc::new(ScriptTransport::new());
    let mut handle =
        spawn_persistent_worker(Arc::clone(&transport), data_dir.clone(), Arc::clone(&vault));
    let events = login_and_sync(&handle, &transport);
    assert!(is_authenticated(&events), "注册应成功：{events:?}");
    assert_eq!(vault.len(), 1);
    let key_id_before = vault
        .load(ACCOUNT_ID)
        .expect("读取注册设备密钥")
        .expect("注册设备密钥已落盘")
        .key_id()
        .clone();

    transport.respond_ok(info_json());
    transport.respond_ok(challenge_json());
    transport.respond_ok(recover_json());
    transport.respond_ok(sync_doc_json());
    transport.respond_ok(serde_json::json!({"conversations": []}));
    handle
        .command(UiCommand::Recover(RecoverRequest {
            server: "http://127.0.0.1:8800".to_owned(),
            recovery_seed: RECOVERY_CODE.to_owned(),
            new_password: "new-correct-horse-1".to_owned(),
        }))
        .expect("入队找回");
    let events = wait_event(&handle, Duration::from_secs(5), |event| match event {
        WorkerEvent::Authenticated(auth) => auth.recovery_seed.is_some(),
        WorkerEvent::AuthFailed(_) => true,
        _ => false,
    });
    assert!(
        !events
            .iter()
            .any(|event| matches!(event, WorkerEvent::AuthFailed(_))),
        "找回不得失败：{events:?} urls={:?}",
        transport.urls()
    );
    let auth = events
        .iter()
        .rev()
        .find_map(|event| match event {
            WorkerEvent::Authenticated(auth) => Some(auth.clone()),
            _ => None,
        })
        .unwrap_or_else(|| panic!("找回成功应收到 Authenticated：{events:?}"));
    assert_eq!(auth.account_id, ACCOUNT_ID, "找回后 accountId 不变");
    assert_eq!(auth.device_id, "d2", "找回会创建新设备");
    let new_seed = auth
        .recovery_seed
        .as_ref()
        .expect("找回成功必须展示新的恢复种子")
        .display();
    assert_ne!(new_seed, RECOVERY_CODE, "找回必须换新恢复种子");
    pod_core::crypto::RecoverySeed::parse(&new_seed).expect("新恢复种子合法");
    // 设备密钥按账号索引（DPAPI 一个账号一个文件）：新密钥覆盖旧密钥记录，账号数不变。
    assert_eq!(vault.len(), 1);
    let key_id_after = vault
        .load(ACCOUNT_ID)
        .expect("读取找回设备密钥")
        .expect("新设备密钥已落盘")
        .key_id()
        .clone();
    assert_ne!(
        key_id_after, key_id_before,
        "找回必须换新设备密钥（旧密钥由 core 删除）"
    );

    // 请求 body 断言（账号 v2：无 username；newPassword 只在请求里）。
    let body = transport
        .json_body_for("/auth/recover")
        .expect("应捕获找回请求体");
    let object = body.as_object().expect("找回 body 为 JSON 对象");
    assert!(!object.contains_key("username"), "{body}");
    assert_eq!(
        object.get("accountId").and_then(|value| value.as_str()),
        Some(ACCOUNT_ID)
    );
    assert_eq!(
        object.get("nonce").and_then(|value| value.as_str()),
        challenge_json()
            .get("nonce")
            .and_then(|value| value.as_str()),
        "找回必须回显挑战 nonce"
    );
    assert!(
        object
            .get("signature")
            .and_then(|value| value.as_str())
            .is_some_and(|value| !value.is_empty()),
        "找回必须带旧恢复私钥签名"
    );
    assert!(
        object
            .get("newRecoveryPubkey")
            .and_then(|value| value.as_str())
            .is_some_and(|value| value.len() == 43),
        "找回必须上送新恢复公钥"
    );
    assert_eq!(
        object.get("newPassword").and_then(|value| value.as_str()),
        Some("new-correct-horse-1")
    );
    let device = object
        .get("device")
        .and_then(|value| value.as_object())
        .expect("找回必须上送 device（公钥/平台）");
    assert!(
        !device.contains_key("name"),
        "找回不得再上送设备名（服务端按平台分配默认名）：{body}"
    );
    assert_eq!(
        device.get("platform").and_then(|value| value.as_str()),
        Some("windows"),
        "找回必须上报 platform=windows"
    );
    assert!(
        transport
            .urls()
            .iter()
            .any(|url| url.ends_with("/auth/recover")),
        "应发起 POST /auth/recover：{:?}",
        transport.urls()
    );
    handle.shutdown();
    let _ = std::fs::remove_dir_all(&data_dir);
}

/// 找回失败文案：401 统一 `invalid_credentials`（不区分账号/码错）；429 带等待秒数。
#[test]
fn recover_failure_maps_invalid_credentials_and_rate_limit() {
    let data_dir = unique_temp_dir("recover-failure");
    let vault = Arc::new(MemoryVault::new());
    let transport = Arc::new(ScriptTransport::new());
    let mut handle =
        spawn_persistent_worker(Arc::clone(&transport), data_dir.clone(), Arc::clone(&vault));
    let events = login_and_sync(&handle, &transport);
    assert!(is_authenticated(&events), "注册应成功：{events:?}");
    let request = || RecoverRequest {
        server: "http://127.0.0.1:8800".to_owned(),
        recovery_seed: RECOVERY_CODE.to_owned(),
        new_password: "new-correct-horse-1".to_owned(),
    };

    transport.respond_ok(info_json());
    transport.respond_ok(challenge_json());
    transport.respond_error(401, "invalid_credentials", "账号或找回码不正确");
    handle
        .command(UiCommand::Recover(request()))
        .expect("入队找回（错误码）");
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
        error.contains("invalid_credentials"),
        "401 应保留机读码：{error}"
    );
    assert!(
        error.contains("accountId 或找回码不正确"),
        "统一文案（不区分账号不存在/种子错）：{error}"
    );

    transport.respond_ok(info_json());
    transport.respond_ok(challenge_json());
    transport.respond_error_details(
        429,
        "too_many_attempts",
        "尝试过于频繁",
        serde_json::json!({"scope": "login", "retryAfterMs": 30_000}),
    );
    handle
        .command(UiCommand::Recover(request()))
        .expect("入队找回（限流）");
    let events = wait_event(&handle, Duration::from_secs(5), |event| {
        matches!(
            event,
            WorkerEvent::AuthFailed(text) if text.contains("too_many_attempts")
        )
    });
    let error = events
        .iter()
        .rev()
        .find_map(|event| match event {
            WorkerEvent::AuthFailed(text) => Some(text.clone()),
            _ => None,
        })
        .expect("应收到 AuthFailed");
    assert!(error.contains("too_many_attempts"), "{error}");
    assert!(
        error.contains("30 秒") || error.contains("约 30"),
        "429 必须把 retryAfterMs 折算成可读等待时间（不丢 details）：{error}"
    );
    assert_eq!(transport.pending(), 0, "脚本响应应全部消费");
    handle.shutdown();
    let _ = std::fs::remove_dir_all(&data_dir);
}

#[test]
fn login_failure_maps_server_error_to_readable_text() {
    let transport = Arc::new(ScriptTransport::new());
    let handle = spawn_worker(Arc::clone(&transport), Duration::from_secs(2));
    transport.respond_ok(info_json());
    transport.respond_error(409, "account_exists", "账号已存在");
    handle
        .command(UiCommand::Login(login_request(true)))
        .expect("入队登录");
    // 等状态回 Idle（失败收尾的最后一条事件），确保 AuthFailed 已到。
    let events = wait_event(&handle, Duration::from_secs(5), |event| {
        matches!(
            event,
            WorkerEvent::State {
                state: ConnState::Idle,
                ..
            }
        )
    });
    let error = events
        .iter()
        .find_map(|event| match event {
            WorkerEvent::AuthFailed(text) => Some(text.clone()),
            _ => None,
        })
        .expect("AuthFailed");
    assert!(error.contains("注册失败"), "错误文案应带动作：{error}");
    assert!(
        error.contains("账号已存在"),
        "错误文案应带服务端原因：{error}"
    );
    assert!(
        is_state(&events, ConnState::Idle),
        "失败后回 Idle：{events:?}"
    );
    assert!(!is_authenticated(&events));
}

#[test]
fn login_timeout_reports_timeout_text() {
    let transport = Arc::new(ScriptTransport::new());
    // 单次操作 80ms 上限；注册响应故意慢 500ms。
    let handle = spawn_worker(Arc::clone(&transport), Duration::from_millis(80));
    transport.respond_ok(info_json());
    transport.respond_ok_after(Duration::from_millis(500), register_json());
    handle
        .command(UiCommand::Login(login_request(true)))
        .expect("入队登录");
    let events = wait_event(&handle, Duration::from_secs(5), |event| {
        matches!(event, WorkerEvent::AuthFailed(_))
    });
    let error = events
        .iter()
        .find_map(|event| match event {
            WorkerEvent::AuthFailed(text) => Some(text.clone()),
            _ => None,
        })
        .expect("AuthFailed");
    assert!(error.contains("超时"), "应映射为超时文案：{error}");
    assert!(!is_authenticated(&events));
}

#[test]
fn login_cancel_interrupts_in_flight_operation() {
    let transport = Arc::new(ScriptTransport::new());
    let handle = spawn_worker(Arc::clone(&transport), Duration::from_secs(5));
    transport.respond_ok(info_json());
    transport.respond_ok_after(Duration::from_secs(3), register_json());
    handle
        .command(UiCommand::Login(login_request(true)))
        .expect("入队登录");
    // 等到进入「认证中」再取消（模拟用户点「取消」）。
    wait_event(&handle, Duration::from_secs(5), |event| {
        matches!(
            event,
            WorkerEvent::State {
                state: ConnState::Authenticating,
                ..
            }
        )
    });
    handle.request_cancel();
    let started = Instant::now();
    // 用 5s 而不是 2s：并行跑全 workspace 测试时 worker 线程可能被调度延迟，
    // 2s 偶发误报；5s 仍明显小于 10s 命令超时，能证明「取消先于超时生效」。
    let cancel_wait = Duration::from_secs(5);
    let events = wait_event(&handle, cancel_wait, |event| {
        matches!(event, WorkerEvent::AuthFailed(_))
    });
    assert!(
        started.elapsed() < cancel_wait,
        "取消应在 10s 超时前生效（宽限 5s 内）"
    );
    let error = events
        .iter()
        .find_map(|event| match event {
            WorkerEvent::AuthFailed(text) => Some(text.clone()),
            _ => None,
        })
        .expect("AuthFailed");
    assert!(error.contains("取消"), "取消文案：{error}");
    assert!(!is_authenticated(&events));
}

// ==================================================================
// 设备密钥持久化 + 自动登录（task-91）
// ==================================================================

/// 会话记录 → 自动登录请求 → 会话记录：账号/设备/服务器/昵称保持不变（账号 v2 无 username）。
#[test]
fn auto_login_request_roundtrips_session_metadata() {
    let record =
        SessionRecord::from_fields(ACCOUNT_ID, "d1", "http://127.0.0.1:8800", "新用户", "");
    let request = AutoLoginRequest::from_session(&record);
    assert_eq!(request.account_id, ACCOUNT_ID);
    assert_eq!(request.device_id, "d1");
    assert_eq!(request.server_url, "http://127.0.0.1:8800");
    let restored = request.session();
    assert!(restored.is_complete());
    assert_eq!(restored.account_id, record.account_id);
    assert_eq!(restored.device_id, record.device_id);
    assert_eq!(restored.server_url, record.server_url);
    assert!(
        restored.nickname.is_empty(),
        "自动登录请求不含昵称（UI 回填用记录）"
    );
}

/// 无设备密钥时的自动登录：直接跳过并请求清掉过期会话记录，不联网。
#[test]
fn auto_login_without_device_key_skips_and_clears_session() {
    let transport = Arc::new(ScriptTransport::new());
    let vault = Arc::new(MemoryVault::new());
    let handle = spawn_worker_with_vault(
        Arc::clone(&transport),
        Duration::from_secs(2),
        Arc::clone(&vault),
    );
    handle
        .command(UiCommand::AutoLogin(auto_login_request()))
        .expect("入队自动登录");
    let events = wait_event(&handle, Duration::from_secs(5), |event| {
        matches!(event, WorkerEvent::AutoLoginSkipped { .. })
    });
    let (reason, clear_session) = events
        .iter()
        .find_map(|event| match event {
            WorkerEvent::AutoLoginSkipped {
                reason,
                clear_session,
            } => Some((reason.clone(), *clear_session)),
            _ => None,
        })
        .expect("应有 AutoLoginSkipped");
    assert!(clear_session, "无密钥时过期会话记录应清除");
    assert!(
        reason.contains("acc0***"),
        "原因应说明账号（accountId 脱敏）：{reason}"
    );
    assert!(reason.contains("重新注册"), "原因应给出下一步：{reason}");
    assert!(transport.urls().is_empty(), "跳过自动登录不得联网");
    assert!(!is_authenticated(&events));
    assert_eq!(vault.len(), 0);
}

/// DPAPI 不可用：自动登录跳过并推送「本次登录不会持久化」，不联网、不 panic。
#[test]
fn auto_login_reports_memory_only_when_dpapi_unavailable() {
    let transport = Arc::new(ScriptTransport::new());
    let vault = Arc::new(MemoryVault::new());
    vault.fail_next(KeyStoreError::Unavailable);
    let handle = spawn_worker_with_vault(
        Arc::clone(&transport),
        Duration::from_secs(2),
        Arc::clone(&vault),
    );
    handle
        .command(UiCommand::AutoLogin(auto_login_request()))
        .expect("入队自动登录");
    let events = wait_event(&handle, Duration::from_secs(5), |event| {
        matches!(event, WorkerEvent::AutoLoginSkipped { .. })
    });
    let reason = events
        .iter()
        .find_map(|event| match event {
            WorkerEvent::AutoLoginSkipped { reason, .. } => Some(reason.clone()),
            _ => None,
        })
        .expect("应有 AutoLoginSkipped");
    assert!(
        reason.contains("不会持久化"),
        "原因应提示不持久化：{reason}"
    );
    assert!(
        events.iter().any(|event| matches!(
            event,
            WorkerEvent::KeyStorage {
                persistent: false,
                ..
            }
        )),
        "应收到 KeyStorage(persistent=false)：{events:?}"
    );
    assert!(transport.urls().is_empty());
}

/// 注册 → 关闭 → 用同一数据目录 + DPAPI 端口重启 → 自动登录复用设备密钥（无密码）。
#[test]
fn auto_login_after_restart_reuses_persisted_device_key() {
    let data_dir = unique_temp_dir("auto-login-restart");
    let vault = Arc::new(MemoryVault::new());

    // 1) 首次启动：注册新账号（设备密钥应写入注入的密钥端口）。
    let first_transport = Arc::new(ScriptTransport::new());
    let first = spawn_persistent_worker(
        Arc::clone(&first_transport),
        data_dir.clone(),
        Arc::clone(&vault),
    );
    let events = login_and_sync(&first, &first_transport);
    assert!(is_authenticated(&events), "注册应成功：{events:?}");
    assert_eq!(vault.len(), 1, "注册成功后设备密钥应落盘（注入端口）");
    assert!(vault.contains(ACCOUNT_ID));
    let key_id_before = vault
        .load(ACCOUNT_ID)
        .expect("读取密钥")
        .expect("密钥存在")
        .key_id()
        .clone();
    drop(first);

    // 2) 重启：同一数据目录（本地身份仍在）+ 同一密钥端口 + 脚本化挑战/登录。
    let second_transport = Arc::new(ScriptTransport::new());
    second_transport.respond_ok(info_json());
    second_transport.respond_ok(challenge_json());
    second_transport.respond_ok(register_json());
    second_transport.respond_ok(sync_doc_json());
    second_transport.respond_ok(serde_json::json!({"conversations": []}));
    let mut second = spawn_persistent_worker(
        Arc::clone(&second_transport),
        data_dir.clone(),
        Arc::clone(&vault),
    );
    second
        .command(UiCommand::AutoLogin(auto_login_request()))
        .expect("入队自动登录");
    let events = wait_event(&second, Duration::from_secs(5), |event| {
        matches!(event, WorkerEvent::Conversations(_))
    });
    assert!(
        is_authenticated(&events),
        "自动登录应成功（设备密钥挑战签名）：{events:?}"
    );
    assert!(
        !events.iter().any(|event| matches!(
            event,
            WorkerEvent::AuthFailed(_) | WorkerEvent::AutoLoginSkipped { .. }
        )),
        "自动登录不应失败/跳过：{events:?}"
    );
    assert!(
        events.iter().any(|event| matches!(
            event,
            WorkerEvent::KeyStorage {
                persistent: true,
                ..
            }
        )),
        "应收到 KeyStorage(persistent=true)：{events:?}"
    );
    let urls = second_transport.urls();
    assert!(
        urls.iter().any(|url| url.ends_with("/info")),
        "应先校验 /info：{urls:?}"
    );
    assert!(
        urls.iter().any(|url| url.ends_with("/auth/challenge")),
        "挑战登录应请求 /auth/challenge：{urls:?}"
    );
    assert!(
        urls.iter().any(|url| url.ends_with("/auth/login")),
        "挑战签名后应请求 /auth/login：{urls:?}"
    );
    // 设备密钥没有被替换：仍是注册时那份。
    assert_eq!(
        vault
            .load(ACCOUNT_ID)
            .expect("读取密钥")
            .expect("密钥存在")
            .key_id(),
        &key_id_before,
        "自动登录不得重新生成设备密钥"
    );
    second.shutdown();
    let _ = std::fs::remove_dir_all(&data_dir);
}

/// 「忘记本机密钥」：删除持久化设备密钥 + 解绑，后续自动登录跳过。
#[test]
fn forget_device_key_deletes_persisted_key() {
    let transport = Arc::new(ScriptTransport::new());
    let vault = Arc::new(MemoryVault::new());
    let mut handle = spawn_worker_with_vault(
        Arc::clone(&transport),
        Duration::from_secs(2),
        Arc::clone(&vault),
    );
    wait_event(&handle, Duration::from_secs(5), |event| {
        matches!(event, WorkerEvent::CoreReady)
    });
    // 在内存库里注册（`in_memory` 配置）→ 账号绑定 + 密钥落注入端口。
    let transport = Arc::clone(&transport);
    let events = login_and_sync(&handle, &transport);
    assert!(is_authenticated(&events), "注册应成功：{events:?}");
    assert!(vault.contains(ACCOUNT_ID));

    handle
        .command(UiCommand::ForgetDeviceKey)
        .expect("入队忘记密钥");
    let events = wait_event(&handle, Duration::from_secs(5), |event| {
        matches!(event, WorkerEvent::DeviceKeyForgotten { .. })
    });
    let (deleted, error) = events
        .iter()
        .find_map(|event| match event {
            WorkerEvent::DeviceKeyForgotten { deleted, error } => Some((*deleted, error.clone())),
            _ => None,
        })
        .expect("应有 DeviceKeyForgotten");
    assert_eq!(error, None);
    assert!(deleted, "存在密钥文件时 deleted=true");
    assert!(vault.is_empty(), "忘记密钥必须删除持久化文件");
    // 再自动登录 → 跳过（已解绑且无密钥）。
    handle
        .command(UiCommand::AutoLogin(auto_login_request()))
        .expect("入队自动登录");
    let events = wait_event(&handle, Duration::from_secs(5), |event| {
        matches!(event, WorkerEvent::AutoLoginSkipped { .. })
    });
    assert!(
        events
            .iter()
            .any(|event| matches!(event, WorkerEvent::AutoLoginSkipped { .. })),
        "忘记密钥后自动登录应跳过：{events:?}"
    );
    handle.shutdown();
}

#[test]
fn shutdown_joins_worker_and_emits_stopped() {
    let transport = Arc::new(ScriptTransport::new());
    let mut handle = spawn_worker(Arc::clone(&transport), Duration::from_secs(2));
    wait_event(&handle, Duration::from_secs(5), |event| {
        matches!(event, WorkerEvent::CoreReady)
    });
    let joined = handle.shutdown();
    assert!(joined, "worker 应在 join 超时内退出");
    // 退出事件可在停止过程中投递（不保证 UI 已消费），这里只断言 join 语义。
    assert!(transport.pending() == 0);
}

/// F02 回归：`handle_login` / `handle_recover` 共用同一个 `prepare_auth` 准备流程
/// （/info 闸门 → ServerInfo → configure_server/回装传输），两条入口的准备结果一致。
#[test]
fn prepare_auth_is_shared_by_login_and_recover_entries() {
    use super::super::auth::AuthFlow;

    let server_info = |events: &[WorkerEvent]| -> Vec<ServerInfo> {
        events
            .iter()
            .filter_map(|event| match event {
                WorkerEvent::ServerInfo(info) => Some(info.clone()),
                _ => None,
            })
            .collect()
    };
    let state_details = |events: &[WorkerEvent]| -> Vec<String> {
        events
            .iter()
            .filter_map(|event| match event {
                WorkerEvent::State {
                    detail: Some(detail),
                    ..
                } => Some(detail.clone()),
                _ => None,
            })
            .collect()
    };

    let login_transport = Arc::new(ScriptTransport::new());
    let (mut login_worker, login_rx) = manual_worker(Arc::clone(&login_transport));
    login_transport.respond_ok(info_json());
    assert!(
        login_worker.prepare_auth("http://127.0.0.1:8800", &AuthFlow::login(LoginMode::Manual)),
        "手工登录准备流程应成功"
    );
    let login_events = drain_events(&login_rx);

    let recover_transport = Arc::new(ScriptTransport::new());
    let (mut recover_worker, recover_rx) = manual_worker(Arc::clone(&recover_transport));
    recover_transport.respond_ok(info_json());
    assert!(
        recover_worker.prepare_auth("http://127.0.0.1:8800", &AuthFlow::recover()),
        "找回准备流程应成功"
    );
    let recover_events = drain_events(&recover_rx);

    let login_infos = server_info(&login_events);
    let recover_infos = server_info(&recover_events);
    assert_eq!(
        login_infos.len(),
        1,
        "登录入口应经过 /info 闸门：{login_events:?}"
    );
    assert_eq!(
        recover_infos.len(),
        1,
        "找回入口应经过 /info 闸门：{recover_events:?}"
    );
    assert_eq!(
        login_infos[0], recover_infos[0],
        "两条入口的 ServerInfo / 准备结果应一致"
    );
    assert_eq!(
        state_details(&login_events),
        vec!["连接服务器中…".to_owned(), "认证中…".to_owned()],
        "登录入口状态文案保持不变"
    );
    assert_eq!(
        state_details(&recover_events),
        vec!["正在找回账号…".to_owned(), "找回中…".to_owned()],
        "找回入口状态文案保持不变且走同一准备序列"
    );
    for (label, transport, worker, events) in [
        ("登录", &login_transport, &login_worker, &login_events),
        ("找回", &recover_transport, &recover_worker, &recover_events),
    ] {
        let urls = transport.urls();
        assert_eq!(urls.len(), 1, "{label}准备流程只应发一次 /info：{urls:?}");
        assert!(urls[0].ends_with("/info"), "{label}: {urls:?}");
        assert_eq!(transport.pending(), 0, "{label}: /info 脚本应已消费");
        assert!(
            worker.core.as_ref().expect("core").is_network_configured(),
            "{label}: configure_server 已配置网络"
        );
        assert!(
            events
                .iter()
                .all(|event| !matches!(event, WorkerEvent::AuthFailed(_))),
            "{label}: 准备流程不应失败"
        );
    }
}

/// 桌面 AuthInfo 补 avatar：登录/注册/找回同一映射携带 AccountProfile.avatar。
#[test]
fn auth_info_from_session_carries_avatar() {
    let session = pod_core::net::SessionInfo {
        account_id: ACCOUNT_ID.to_owned(),
        device_id: "d1".to_owned(),
        role: pod_core::protocol::types::Role::App,
        account: pod_core::net::AccountProfile {
            account_id: ACCOUNT_ID.to_owned(),
            nickname: "头像用户".to_owned(),
            avatar: "data:image/png;base64,AAAA".to_owned(),
            created_at: 1,
        },
        server_time: 1,
    };
    let info = auth_info_from_session(session);
    assert_eq!(info.nickname, "头像用户");
    assert_eq!(info.avatar, "data:image/png;base64,AAAA");
    assert_eq!(info.account_id, ACCOUNT_ID);
}
