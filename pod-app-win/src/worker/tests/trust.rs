//! M4 信任设备：删除已吊销设备（purge，§3.1）+ 批准/拒绝的 `DeviceRequestSettled` 顺序（§4.2）。

use super::*;

/// 一条设备列表项（`GET /auth/devices` 响应元素）。
fn device_json(device_id: &str, current: bool) -> serde_json::Value {
    serde_json::json!({
        "deviceId": device_id,
        "name": "Windows 桌面",
        "platform": "windows",
        "createdAt": 1_766_580_000_000_i64,
        "lastSeenAt": 1_766_580_060_000_i64,
        "current": current,
        "revokedAt": null,
        "roles": ["app"],
        "fingerprint": "a1b2c3d4e5f67890"
    })
}

/// 一条 pending 设备请求（`GET /auth/device-requests` 响应元素；app 批准流程用）。
fn pending_request_json(request_id: &str) -> serde_json::Value {
    serde_json::json!({
        "requestId": request_id,
        "state": "pending",
        "deviceId": "d2",
        "newDevicePubkey": "AAECAwQFBgcICQoLDA0ODxAREhMUFRYXGBkaGxwdHh8",
        "deviceName": "新手机",
        "fingerprint": "a1b2c3d4e5f67890",
        "roles": ["app"],
        "expiresAt": 1_766_580_600_000_i64,
        "createdAt": 1_766_580_000_000_i64
    })
}

/// 按 `request_id` 找 `DeviceRequestSettled` 的位置与 state。
fn settled_position(events: &[WorkerEvent], request_id: &str) -> Option<(usize, String)> {
    events
        .iter()
        .enumerate()
        .find_map(|(index, event)| match event {
            WorkerEvent::DeviceRequestSettled {
                request_id: id,
                state,
            } if id == request_id => Some((index, state.clone())),
            _ => None,
        })
}

/// purge 成功：`Notice("已删除已吊销设备 d2")` 先于刷新后的 `TrustState`；请求为
/// `POST /auth/devices/d2/purge` + `GET /auth/devices` + `GET /auth/device-requests`。
#[test]
fn purge_device_success_emits_notice_then_refreshes_trust() {
    let transport = Arc::new(ScriptTransport::new());
    let handle = spawn_worker(Arc::clone(&transport), Duration::from_secs(2));
    login_and_sync(&handle, &transport);
    let base = transport.urls().len();
    let methods_base = transport.methods().len();

    transport.respond_ok(serde_json::json!({"ok": true, "deviceId": "d2"}));
    transport.respond_ok(serde_json::json!({"devices": [device_json("d1", true)]}));
    transport.respond_ok(serde_json::json!({"requests": []}));

    handle
        .command(UiCommand::PurgeDevice {
            device_id: "d2".to_owned(),
        })
        .expect("入队 purge");
    let events = wait_event(&handle, Duration::from_secs(5), |event| {
        matches!(event, WorkerEvent::TrustState { .. })
    });
    let notice = events
        .iter()
        .position(
            |event| matches!(event, WorkerEvent::Notice(text) if text == "已删除已吊销设备 d2"),
        )
        .unwrap_or_else(|| panic!("成功 Notice 文案应为「已删除已吊销设备 d2」：{events:?}"));
    let trust = events
        .iter()
        .position(|event| matches!(event, WorkerEvent::TrustState { .. }))
        .expect("应有 TrustState 快照");
    assert!(notice < trust, "应先 Notice 再刷新 TrustState：{events:?}");
    let devices = events
        .iter()
        .find_map(|event| match event {
            WorkerEvent::TrustState { devices, requests } => {
                Some((devices.clone(), requests.clone()))
            }
            _ => None,
        })
        .expect("应有 TrustState");
    assert_eq!(devices.0.len(), 1, "刷新后的设备列表应来自服务端");
    assert_eq!(devices.0[0].device_id, "d1");
    assert!(devices.0[0].current);
    assert!(devices.1.is_empty(), "pending 列表来自服务端刷新");

    let urls = transport.urls();
    let new_urls: Vec<&String> = urls.iter().skip(base).collect();
    assert_eq!(new_urls.len(), 3, "purge 成功只发 3 个请求：{new_urls:?}");
    assert!(
        new_urls[0].ends_with("/auth/devices/d2/purge"),
        "应先 POST purge：{new_urls:?}"
    );
    assert!(new_urls[1].ends_with("/auth/devices"), "随后 GET 设备列表");
    assert!(
        new_urls[2].ends_with("/auth/device-requests"),
        "再 GET pending 列表"
    );
    let methods = transport.methods();
    assert_eq!(methods[methods_base], HttpMethod::Post, "purge 必须是 POST");
    assert_eq!(methods[methods_base + 1], HttpMethod::Get);
    assert_eq!(methods[methods_base + 2], HttpMethod::Get);
    assert_eq!(transport.pending(), 0, "脚本响应应全部消费");
}

/// purge 失败：409 `device_not_revoked` / 400 `cannot_purge_current_device` /
/// 404 `device_not_found` → 可读 `TrustActionFailed`；不触发刷新（无后续请求）。
#[test]
fn purge_device_failures_map_business_errors_without_refresh() {
    let transport = Arc::new(ScriptTransport::new());
    let handle = spawn_worker(Arc::clone(&transport), Duration::from_secs(2));
    login_and_sync(&handle, &transport);
    let base = transport.urls().len();

    let cases: [(u16, &str, &str, &[&str]); 3] = [
        (
            409,
            "device_not_revoked",
            "只能删除已吊销的设备",
            &["device_not_revoked", "已吊销"],
        ),
        (
            400,
            "cannot_purge_current_device",
            "不能删除当前设备",
            &["cannot_purge_current_device", "当前"],
        ),
        (
            404,
            "device_not_found",
            "设备不存在",
            &["device_not_found", "不存在"],
        ),
    ];
    for (index, (status, code, message, needles)) in cases.into_iter().enumerate() {
        let before = transport.urls().len();
        transport.respond_error(status, code, message);
        handle
            .command(UiCommand::PurgeDevice {
                device_id: "d2".to_owned(),
            })
            .expect("入队 purge");
        let events = wait_event(&handle, Duration::from_secs(5), |event| {
            matches!(event, WorkerEvent::TrustActionFailed(_))
        });
        let error = events
            .iter()
            .rev()
            .find_map(|event| match event {
                WorkerEvent::TrustActionFailed(error) => Some(error.clone()),
                _ => None,
            })
            .unwrap_or_else(|| panic!("第 {index} 个失败用例应有 TrustActionFailed：{events:?}"));
        for needle in needles {
            assert!(
                error.contains(needle),
                "code={code} 的文案应含 {needle}：{error}"
            );
        }
        let urls = transport.urls();
        assert_eq!(
            urls.len(),
            before + 1,
            "purge 失败不应触发信任快照刷新（code={code}）：{urls:?}"
        );
        assert!(
            urls[before].ends_with("/auth/devices/d2/purge"),
            "失败用例只应发一次 purge：{urls:?}"
        );
        assert_eq!(transport.methods()[before], HttpMethod::Post);
        assert_eq!(transport.pending(), 0, "每个用例脚本应全部消费");
    }
    let urls = transport.urls();
    assert_eq!(
        urls.len(),
        base + 3,
        "三个失败用例各只发一次 purge，无刷新：{urls:?}"
    );
}

/// 未登录：purge 直接 `TrustActionFailed("未登录：…")`，不发网络请求。
#[test]
fn purge_device_requires_login() {
    let transport = Arc::new(ScriptTransport::new());
    let handle = spawn_worker(Arc::clone(&transport), Duration::from_secs(2));
    let before = transport.urls().len();
    handle
        .command(UiCommand::PurgeDevice {
            device_id: "d2".to_owned(),
        })
        .expect("入队 purge");
    let events = wait_event(&handle, Duration::from_secs(5), |event| {
        matches!(event, WorkerEvent::TrustActionFailed(_))
    });
    let error = events
        .iter()
        .find_map(|event| match event {
            WorkerEvent::TrustActionFailed(error) => Some(error.clone()),
            _ => None,
        })
        .expect("应有 TrustActionFailed");
    assert!(error.contains("未登录"), "未登录文案：{error}");
    assert_eq!(
        transport.urls().len(),
        before,
        "未登录不得联网：{:?}",
        transport.urls()
    );
}

/// 拒绝 pending：`DeviceRequestSettled{state:"rejected"}` 先于原 `Notice`，再刷新 `TrustState`。
#[test]
fn reject_device_request_emits_settled_before_notice_and_refresh() {
    let transport = Arc::new(ScriptTransport::new());
    let handle = spawn_worker(Arc::clone(&transport), Duration::from_secs(2));
    login_and_sync(&handle, &transport);
    let base = transport.urls().len();
    let methods_base = transport.methods().len();

    transport.respond_ok(serde_json::json!({}));
    transport.respond_ok(serde_json::json!({"devices": []}));
    transport.respond_ok(serde_json::json!({"requests": []}));

    handle
        .command(UiCommand::RejectDeviceRequest {
            request_id: "dr1".to_owned(),
        })
        .expect("入队拒绝");
    let events = wait_event(&handle, Duration::from_secs(5), |event| {
        matches!(event, WorkerEvent::TrustState { .. })
    });
    let (settled_index, state) =
        settled_position(&events, "dr1").expect("拒绝成功应发 DeviceRequestSettled");
    assert_eq!(state, "rejected");
    let notice = events
        .iter()
        .position(|event| matches!(event, WorkerEvent::Notice(text) if text == "已拒绝该设备请求"))
        .expect("旧 Notice 文案应保持不变");
    let trust = events
        .iter()
        .position(|event| matches!(event, WorkerEvent::TrustState { .. }))
        .expect("应有 TrustState");
    assert!(
        settled_index < notice && notice < trust,
        "顺序应为 Settled → Notice → TrustState：{events:?}"
    );

    let urls = transport.urls();
    let new_urls: Vec<&String> = urls.iter().skip(base).collect();
    assert_eq!(new_urls.len(), 3, "拒绝成功应发 3 个请求：{new_urls:?}");
    assert!(new_urls[0].ends_with("/auth/device-requests/dr1/reject"));
    assert!(new_urls[1].ends_with("/auth/devices"));
    assert!(new_urls[2].ends_with("/auth/device-requests"));
    let methods = transport.methods();
    assert_eq!(methods[methods_base], HttpMethod::Post);
    assert_eq!(methods[methods_base + 1], HttpMethod::Get);
    assert_eq!(methods[methods_base + 2], HttpMethod::Get);
    assert_eq!(transport.pending(), 0, "脚本响应应全部消费");
}

/// 批准 pending：`DeviceRequestSettled{state:"approved"}` 先于原 `Notice`，再刷新 `TrustState`。
#[test]
fn approve_device_request_emits_settled_before_notice_and_refresh() {
    let transport = Arc::new(ScriptTransport::new());
    let handle = spawn_worker(Arc::clone(&transport), Duration::from_secs(2));
    login_and_sync(&handle, &transport);
    let base = transport.urls().len();
    let methods_base = transport.methods().len();

    // 批准前先 GET pending 列表（找请求/角色），再 POST approve；随后刷新设备 + pending。
    transport.respond_ok(serde_json::json!({"requests": [pending_request_json("dr1")]}));
    transport.respond_ok(serde_json::json!({
        "requestId": "dr1",
        "deviceId": "d2",
        "state": "approved"
    }));
    transport.respond_ok(
        serde_json::json!({"devices": [device_json("d1", true), device_json("d2", false)]}),
    );
    transport.respond_ok(serde_json::json!({"requests": []}));

    handle
        .command(UiCommand::ApproveDeviceRequest {
            request_id: "dr1".to_owned(),
        })
        .expect("入队批准");
    let events = wait_event(&handle, Duration::from_secs(8), |event| {
        matches!(event, WorkerEvent::TrustState { .. })
    });
    let (settled_index, state) =
        settled_position(&events, "dr1").expect("批准成功应发 DeviceRequestSettled");
    assert_eq!(state, "approved");
    let notice = events
        .iter()
        .position(|event| {
            matches!(event, WorkerEvent::Notice(text) if text == "已批准设备 d2（approved）")
        })
        .unwrap_or_else(|| panic!("旧 Notice 文案应保持不变：{events:?}"));
    let trust = events
        .iter()
        .position(|event| matches!(event, WorkerEvent::TrustState { .. }))
        .expect("应有 TrustState");
    assert!(
        settled_index < notice && notice < trust,
        "顺序应为 Settled → Notice → TrustState：{events:?}"
    );
    let devices = events
        .iter()
        .find_map(|event| match event {
            WorkerEvent::TrustState { devices, .. } => Some(devices.clone()),
            _ => None,
        })
        .expect("应有 TrustState");
    assert_eq!(devices.len(), 2, "刷新后设备列表应来自服务端");

    let urls = transport.urls();
    let new_urls: Vec<&String> = urls.iter().skip(base).collect();
    assert_eq!(new_urls.len(), 4, "批准成功应发 4 个请求：{new_urls:?}");
    assert!(
        new_urls[0].ends_with("/auth/device-requests"),
        "应先 GET pending 列表：{new_urls:?}"
    );
    assert!(
        new_urls[1].ends_with("/auth/device-requests/dr1/approve"),
        "随后 POST approve：{new_urls:?}"
    );
    assert!(new_urls[2].ends_with("/auth/devices"));
    assert!(new_urls[3].ends_with("/auth/device-requests"));
    let methods = transport.methods();
    assert_eq!(methods[methods_base], HttpMethod::Get);
    assert_eq!(methods[methods_base + 1], HttpMethod::Post);
    assert_eq!(methods[methods_base + 2], HttpMethod::Get);
    assert_eq!(methods[methods_base + 3], HttpMethod::Get);
    assert_eq!(transport.pending(), 0, "脚本响应应全部消费");
}

/// 当前设备重命名成功：`PATCH /auth/devices/d1 {name}` → 重新拉列表取设备 → `DeviceRenamed`
/// （权威 DeviceInfo）→ 刷新信任快照（`GET /auth/devices` + `GET /auth/device-requests`）。
#[test]
fn rename_current_device_success_emits_renamed_then_refreshes_trust() {
    let transport = Arc::new(ScriptTransport::new());
    let handle = spawn_worker(Arc::clone(&transport), Duration::from_secs(2));
    login_and_sync(&handle, &transport);
    let base = transport.urls().len();
    let methods_base = transport.methods().len();

    let renamed_device = serde_json::json!({
        "deviceId": "d1",
        "name": "我的桌面",
        "platform": "windows",
        "createdAt": 1_766_580_000_000_i64,
        "lastSeenAt": 1_766_580_060_000_i64,
        "current": true,
        "revokedAt": null,
        "roles": ["app"],
        "fingerprint": "a1b2c3d4e5f67890"
    });
    // 1) PATCH 响应（core 不解析 body）；2) core.rename_device 内部 GET /auth/devices；
    // 3) refresh trust 的 GET /auth/devices；4) GET /auth/device-requests。
    transport.respond_ok(serde_json::json!({}));
    transport.respond_ok(serde_json::json!({"devices": [renamed_device.clone()]}));
    transport.respond_ok(serde_json::json!({"devices": [renamed_device.clone()]}));
    transport.respond_ok(serde_json::json!({"requests": []}));

    handle
        .command(UiCommand::RenameDevice {
            device_id: "d1".to_owned(),
            name: "我的桌面".to_owned(),
        })
        .expect("入队重命名");
    let events = wait_event(&handle, Duration::from_secs(5), |event| {
        matches!(event, WorkerEvent::TrustState { .. })
    });
    let renamed_index = events
        .iter()
        .position(|event| matches!(event, WorkerEvent::DeviceRenamed { .. }))
        .unwrap_or_else(|| panic!("成功应先发 DeviceRenamed：{events:?}"));
    let trust_index = events
        .iter()
        .position(|event| matches!(event, WorkerEvent::TrustState { .. }))
        .expect("随后应有 TrustState 刷新");
    assert!(
        renamed_index < trust_index,
        "顺序应为 DeviceRenamed → TrustState：{events:?}"
    );
    let renamed = events
        .iter()
        .find_map(|event| match event {
            WorkerEvent::DeviceRenamed { device } => Some(device.clone()),
            _ => None,
        })
        .expect("应有 DeviceRenamed");
    assert_eq!(renamed.device_id, "d1");
    assert_eq!(renamed.name, "我的桌面", "DeviceRenamed 应带服务端权威新名");
    assert!(renamed.current);

    let urls = transport.urls();
    let new_urls: Vec<&String> = urls.iter().skip(base).collect();
    assert_eq!(new_urls.len(), 4, "改名成功应发 4 个请求：{new_urls:?}");
    assert!(new_urls[0].ends_with("/auth/devices/d1"), "{new_urls:?}");
    assert!(new_urls[1].ends_with("/auth/devices"));
    assert!(new_urls[2].ends_with("/auth/devices"));
    assert!(new_urls[3].ends_with("/auth/device-requests"));
    let methods = transport.methods();
    assert_eq!(methods[methods_base], HttpMethod::Patch, "改名必须 PATCH");
    assert_eq!(methods[methods_base + 1], HttpMethod::Get);
    assert_eq!(methods[methods_base + 2], HttpMethod::Get);
    assert_eq!(methods[methods_base + 3], HttpMethod::Get);
    let body = transport
        .json_body_for("/auth/devices/d1")
        .expect("应捕获 PATCH body");
    assert_eq!(body, serde_json::json!({"name": "我的桌面"}));
    assert_eq!(transport.pending(), 0, "脚本响应应全部消费");
}

/// 当前设备重命名失败：服务端业务错误映射为 `DeviceRenameFailed`（保留错误码/可操作提示），
/// 不发刷新请求（只 PATCH 一次）；`forbidden_device` / `device_not_found` 同样映射。
#[test]
fn rename_device_failures_map_business_errors_without_refresh() {
    for (status, code, needles) in [
        (
            400_u16,
            "invalid_device_name",
            &["invalid_device_name", "1–32"][..],
        ),
        (
            403,
            "forbidden_device",
            &["forbidden_device", "仅当前设备"][..],
        ),
        (404, "device_not_found", &["device_not_found"][..]),
    ] {
        let transport = Arc::new(ScriptTransport::new());
        let mut handle = spawn_worker(Arc::clone(&transport), Duration::from_secs(2));
        login_and_sync(&handle, &transport);
        let base = transport.urls().len();
        transport.respond_error(status, code, "服务端拒绝");
        handle
            .command(UiCommand::RenameDevice {
                device_id: "d1".to_owned(),
                name: "新名字".to_owned(),
            })
            .expect("入队重命名");
        let events = wait_event(&handle, Duration::from_secs(5), |event| {
            matches!(event, WorkerEvent::DeviceRenameFailed { .. })
        });
        let error = events
            .iter()
            .find_map(|event| match event {
                WorkerEvent::DeviceRenameFailed { error } => Some(error.clone()),
                _ => None,
            })
            .expect("应有 DeviceRenameFailed");
        for needle in needles {
            assert!(
                error.contains(needle),
                "code={code} 的映射文案应含 {needle}：{error}"
            );
        }
        assert!(
            !events
                .iter()
                .any(|event| matches!(event, WorkerEvent::TrustState { .. })),
            "失败不得触发信任刷新：{events:?}"
        );
        let urls = transport.urls();
        assert_eq!(
            urls.len(),
            base + 1,
            "失败只发一次 PATCH（无刷新）：{:?}",
            urls.iter().skip(base).collect::<Vec<_>>()
        );
        assert_eq!(transport.methods()[base], HttpMethod::Patch);
        assert_eq!(transport.pending(), 0);
        handle.shutdown();
    }
}
