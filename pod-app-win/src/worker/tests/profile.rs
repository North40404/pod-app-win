//! 本人资料更新（`PATCH /auth/me`）：worker 成功/失败事件与上送 body。

use super::*;

#[test]
fn update_profile_success_emits_authoritative_profile_and_sends_partial_patch() {
    let transport = Arc::new(ScriptTransport::new());
    let mut handle = spawn_worker(Arc::clone(&transport), Duration::from_secs(2));
    login_and_sync(&handle, &transport);
    let _ = drain_handle_events(&handle);

    transport.respond_ok(serde_json::json!({
        "account": {
            "accountId": ACCOUNT_ID,
            "nickname": " 新昵称 ",
            "avatar": "data:image/jpeg;base64,NEW",
            "createdAt": 1_766_580_000_001_i64,
        }
    }));
    handle
        .command(UiCommand::UpdateProfile {
            nickname: Some("新昵称".to_owned()),
            avatar: Some("data:image/jpeg;base64,NEW".to_owned()),
        })
        .expect("入队资料更新");
    let events = wait_event(&handle, Duration::from_secs(5), |event| {
        matches!(event, WorkerEvent::ProfileUpdated(_))
    });
    let profile = events
        .iter()
        .find_map(|event| match event {
            WorkerEvent::ProfileUpdated(profile) => Some(profile.clone()),
            _ => None,
        })
        .expect("应收到服务端权威 ProfileUpdated");
    assert_eq!(profile.account_id, ACCOUNT_ID);
    assert_eq!(
        profile.nickname, " 新昵称 ",
        "worker 原样回传服务端归一结果"
    );
    assert_eq!(profile.avatar, "data:image/jpeg;base64,NEW");
    let body = transport
        .json_body_for("/auth/me")
        .expect("PATCH /auth/me body");
    assert_eq!(body["nickname"], "新昵称");
    assert_eq!(body["avatar"], "data:image/jpeg;base64,NEW");
    assert_eq!(body.as_object().expect("object").len(), 2);
    assert!(
        transport.methods().contains(&HttpMethod::Patch),
        "资料更新必须走 PATCH /auth/me：{:?}",
        transport.urls()
    );
    assert_eq!(transport.pending(), 0, "脚本响应应全部消费");
    let _ = handle.shutdown();
}

#[test]
fn update_profile_can_clear_avatar_alone_without_sending_nickname() {
    let transport = Arc::new(ScriptTransport::new());
    let mut handle = spawn_worker(Arc::clone(&transport), Duration::from_secs(2));
    login_and_sync(&handle, &transport);
    let _ = drain_handle_events(&handle);

    transport.respond_ok(serde_json::json!({
        "account": {
            "accountId": ACCOUNT_ID,
            "nickname": "新用户",
            "avatar": "",
            "createdAt": 1,
        }
    }));
    handle
        .command(UiCommand::UpdateProfile {
            nickname: None,
            avatar: Some(String::new()),
        })
        .expect("入队清空头像");
    let events = wait_event(&handle, Duration::from_secs(5), |event| {
        matches!(event, WorkerEvent::ProfileUpdated(_))
    });
    assert!(events.iter().any(|event| matches!(
        event,
        WorkerEvent::ProfileUpdated(profile) if profile.avatar.is_empty()
    )));
    let body = transport.json_body_for("/auth/me").expect("清空头像 body");
    assert_eq!(body["avatar"], "");
    assert!(
        body.get("nickname").is_none(),
        "只改头像时不得发送 nickname：{body}"
    );
    let _ = handle.shutdown();
}

#[test]
fn update_profile_failure_reports_code_and_does_not_emit_success() {
    let transport = Arc::new(ScriptTransport::new());
    let mut handle = spawn_worker(Arc::clone(&transport), Duration::from_secs(2));
    login_and_sync(&handle, &transport);
    let _ = drain_handle_events(&handle);

    transport.respond_error(400, "invalid_nickname", "昵称不合法");
    handle
        .command(UiCommand::UpdateProfile {
            nickname: Some("x".to_owned()),
            avatar: Some("data:image/png;base64,AAAA".to_owned()),
        })
        .expect("入队非法昵称");
    let events = wait_event(&handle, Duration::from_secs(5), |event| {
        matches!(event, WorkerEvent::ProfileUpdateFailed(_))
    });
    let error = events
        .iter()
        .find_map(|event| match event {
            WorkerEvent::ProfileUpdateFailed(error) => Some(error.clone()),
            _ => None,
        })
        .expect("应收到 ProfileUpdateFailed");
    assert!(error.contains("invalid_nickname"), "{error}");
    assert!(error.contains("1–32"), "应有可操作的昵称提示：{error}");
    assert!(
        !events
            .iter()
            .any(|event| matches!(event, WorkerEvent::ProfileUpdated(_))),
        "失败不得发 ProfileUpdated：{events:?}"
    );
    let _ = handle.shutdown();
}

#[test]
fn update_profile_with_both_fields_absent_fails_locally_without_network() {
    let transport = Arc::new(ScriptTransport::new());
    let mut handle = spawn_worker(Arc::clone(&transport), Duration::from_secs(2));
    login_and_sync(&handle, &transport);
    let _ = drain_handle_events(&handle);
    let requests_before = transport.urls().len();
    handle
        .command(UiCommand::UpdateProfile {
            nickname: None,
            avatar: None,
        })
        .expect("入队空资料更新");
    let events = wait_event(&handle, Duration::from_secs(5), |event| {
        matches!(event, WorkerEvent::ProfileUpdateFailed(_))
    });
    assert!(events.iter().any(|event| matches!(
        event,
        WorkerEvent::ProfileUpdateFailed(error) if error.contains("invalid_request")
    )));
    assert_eq!(
        transport.urls().len(),
        requests_before,
        "空 patch 本地失败不得联网"
    );
    let _ = handle.shutdown();
}
