//! 附件发送 Windows worker 集成：文件选择→入队→上传 Ready→带附件发送。

use super::*;
use crate::attachment_send::UploadItemState;

fn upload_json(file_id: &str, name: &str, size: i64) -> serde_json::Value {
    serde_json::json!({
        "file": {
            "id": file_id,
            "name": name,
            "size": size,
            "mime": "text/plain",
            "status": "pending",
            "createdAt": 1_766_580_000_000_i64,
            "expiresAt": 1_766_580_360_000_i64
        },
        "usage": { "usedBytes": size, "quotaBytes": 1_073_741_824_i64, "fileCount": 1 }
    })
}

fn temp_file(tag: &str, name: &str, bytes: &[u8]) -> PathBuf {
    let dir = unique_temp_dir(tag);
    std::fs::create_dir_all(&dir).expect("临时目录");
    let path = dir.join(name);
    std::fs::write(&path, bytes).expect("写临时文件");
    path
}

fn latest_upload_state(
    events: &[WorkerEvent],
) -> Option<&crate::attachment_send::AttachmentUploadState> {
    events.iter().rev().find_map(|event| match event {
        WorkerEvent::AttachmentUploads(state) => Some(state),
        _ => None,
    })
}

#[test]
fn attachment_upload_ready_stays_pending_until_send_with_ordered_refs() {
    let transport = Arc::new(ScriptTransport::new());
    let handle = spawn_worker(Arc::clone(&transport), Duration::from_secs(2));
    login_and_sync(&handle, &transport);

    let path = temp_file("upload-ready", "report.txt", b"hello");
    let file_id = "a".repeat(32);
    transport.respond_ok(upload_json(&file_id, "report.txt", 5));
    handle
        .command(UiCommand::StartAttachmentUploads {
            view_id: view::view_id("c1"),
            protocol_id: "c1".to_owned(),
            paths: vec![path.clone()],
        })
        .expect("入队上传");
    let events = wait_event(&handle, Duration::from_secs(5), |event| {
        matches!(event, WorkerEvent::AttachmentUploads(state)
            if state.items.iter().any(|item| item.state == UploadItemState::Ready))
    });
    let state = latest_upload_state(&events).expect("Ready 快照");
    let item = &state.items[0];
    assert_eq!(item.display_name, "report.txt");
    assert_eq!(item.total_bytes, 5);
    assert_eq!(item.bytes_sent, 5);
    assert_eq!(item.attachment.as_ref().expect("attachment").id, file_id);
    assert!(
        item.expires_at_ms
            .is_some_and(|expiry| expiry > crate::app::wall_now_ms()),
        "expiresAt 按 createdAt→expiresAt 相对 TTL 换算到本地时钟"
    );
    let upload_id = item.upload_id;
    // 上传结束不等于发送：Ready 后没有任何 message 发送请求。
    assert!(
        !transport
            .urls()
            .iter()
            .any(|url| url.ends_with("/messages")),
        "上传 Ready 不自动发送"
    );

    let mut sent = send_json(1);
    sent["message"]["text"] = serde_json::json!("");
    sent["message"]["attachments"] = serde_json::json!([{
        "kind": "chat", "id": file_id, "name": "report.txt", "size": 5, "mime": "text/plain"
    }]);
    transport.respond_ok(sent);
    handle
        .command(UiCommand::SendWithAttachments {
            view_id: view::view_id("c1"),
            protocol_id: "c1".to_owned(),
            text: String::new(),
            client_msg_id: "cm-upload-1".to_owned(),
            at_ms: 1_766_580_000_000,
            reply_to_message_id: None,
            upload_ids: vec![upload_id],
        })
        .expect("入队带附件发送");
    let send_events = wait_event(&handle, Duration::from_secs(5), |event| {
        matches!(event, WorkerEvent::SendSettled { .. })
    });
    let settled = send_events.iter().rev().find_map(|event| match event {
        WorkerEvent::SendSettled { result, .. } => Some(result.clone()),
        _ => None,
    });
    assert!(
        matches!(settled, Some(Ok(1))),
        "空文本 + Ready 附件可发送：{send_events:?}"
    );
    // 发送成功后待发条清空（快照事件在 SendSettled 前已发布）。
    let after = latest_upload_state(&send_events);
    assert!(
        after.is_some_and(|state| state.items.iter().all(|item| item.upload_id != upload_id)),
        "发送成功后该 upload 项必须从待发区移除"
    );
    // 请求体 attachments 只发送 refs（不带客户端 name/size/mime 权威），按快照 id。
    let urls = transport.urls();
    let bodies = transport.bodies();
    let index = urls
        .iter()
        .rposition(|url| url.ends_with("/conversations/c1/messages"))
        .expect("带附件发送请求");
    let body: serde_json::Value =
        serde_json::from_slice(bodies[index].as_ref().expect("body")).expect("send body json");
    assert_eq!(body["attachments"][0]["kind"], "chat");
    assert_eq!(body["attachments"][0]["id"], file_id);
    assert!(
        body["attachments"][0].get("name").is_none(),
        "发送请求只带 refs"
    );
    assert!(body["attachments"][0].get("size").is_none());

    let _ = std::fs::remove_dir_all(path.parent().expect("parent"));
}

#[test]
fn attachment_batch_over_ten_is_rejected_atomically_without_network() {
    let transport = Arc::new(ScriptTransport::new());
    let handle = spawn_worker(Arc::clone(&transport), Duration::from_secs(2));
    login_and_sync(&handle, &transport);
    let path = temp_file("upload-over10", "a.txt", b"x");
    let paths = vec![path.clone(); 11];
    handle
        .command(UiCommand::StartAttachmentUploads {
            view_id: view::view_id("c1"),
            protocol_id: "c1".to_owned(),
            paths,
        })
        .expect("入队超 10 批量");
    let events = wait_event(
        &handle,
        Duration::from_secs(5),
        |event| matches!(event, WorkerEvent::Notice(text) if text.contains("每条消息最多 10 个附件")),
    );
    assert!(
        !events.iter().any(|event| match event {
            WorkerEvent::AttachmentUploads(state) => !state.items.is_empty(),
            _ => false,
        }),
        "超 10 整批拒绝，不部分入队"
    );
    assert!(
        !transport
            .urls()
            .iter()
            .any(|url| url.ends_with("/attachments")),
        "整批拒绝不发上传网络"
    );
    let _ = std::fs::remove_dir_all(path.parent().expect("parent"));
}

/// 带附件发送失败：本地行保留 refs；RetrySend 复用同 clientMsgId 且不再上传，重试 body 仍带 refs。
#[test]
fn attachment_send_failure_retry_reuses_local_refs_without_reupload() {
    let transport = Arc::new(ScriptTransport::new());
    let handle = spawn_worker(Arc::clone(&transport), Duration::from_secs(2));
    login_and_sync(&handle, &transport);
    let path = temp_file("upload-retry", "report.txt", b"hello");
    let file_id = "b".repeat(32);
    transport.respond_ok(upload_json(&file_id, "report.txt", 5));
    handle
        .command(UiCommand::StartAttachmentUploads {
            view_id: view::view_id("c1"),
            protocol_id: "c1".to_owned(),
            paths: vec![path.clone()],
        })
        .expect("入队上传");
    let events = wait_event(&handle, Duration::from_secs(5), |event| {
        matches!(event, WorkerEvent::AttachmentUploads(state)
            if state.items.iter().any(|item| item.state == UploadItemState::Ready))
    });
    let upload_id = latest_upload_state(&events).expect("Ready 快照").items[0].upload_id;

    transport.respond_error(500, "internal", "服务端内部错误");
    handle
        .command(UiCommand::SendWithAttachments {
            view_id: view::view_id("c1"),
            protocol_id: "c1".to_owned(),
            text: String::new(),
            client_msg_id: "cm-upload-fail-1".to_owned(),
            at_ms: 1_766_580_000_000,
            reply_to_message_id: None,
            upload_ids: vec![upload_id],
        })
        .expect("入队带附件发送");
    let events = wait_event(&handle, Duration::from_secs(5), |event| {
        matches!(event, WorkerEvent::SendSettled { .. })
    });
    let first = events.iter().find_map(|event| match event {
        WorkerEvent::SendSettled { result, .. } => Some(result.clone()),
        _ => None,
    });
    assert!(
        first.is_some_and(|result| result.is_err()),
        "首次发送应失败"
    );
    assert!(
        events.iter().any(|event| matches!(event, WorkerEvent::Core(inner) if inner.iter().any(|e| matches!(e, Event::MessageUpdated { message, .. } if message.state == pod_core::db::MessageState::Failed)))),
        "失败沿用气泡（MessageUpdated failed）"
    );
    assert!(
        latest_upload_state(&events).is_some_and(|state| state.items.is_empty()),
        "本地行已持 refs：待发区已移除，重试不回填"
    );
    let upload_requests_before = transport
        .urls()
        .iter()
        .filter(|url| url.ends_with("/attachments"))
        .count();

    transport.respond_ok(send_json(2));
    handle
        .command(UiCommand::RetrySend {
            protocol_id: "c1".to_owned(),
            text: String::new(),
            client_msg_id: "cm-upload-fail-1".to_owned(),
        })
        .expect("入队重试");
    let events = wait_event(&handle, Duration::from_secs(5), |event| {
        matches!(event, WorkerEvent::RetrySettled(_))
    });
    assert!(
        events
            .iter()
            .any(|event| matches!(event, WorkerEvent::RetrySettled(Ok(())))),
        "重试成功：{events:?}"
    );
    assert_eq!(
        transport
            .urls()
            .iter()
            .filter(|url| url.ends_with("/attachments"))
            .count(),
        upload_requests_before,
        "RetrySend 不得重新上传附件"
    );
    let urls = transport.urls();
    let bodies = transport.bodies();
    let index = urls
        .iter()
        .rposition(|url| url.ends_with("/conversations/c1/messages"))
        .expect("重试发送请求");
    let body: serde_json::Value = serde_json::from_slice(bodies[index].as_ref().expect("body"))
        .expect("retry send body json");
    assert_eq!(
        body["attachments"][0]["id"], file_id,
        "重试 body 仍带本地行 refs"
    );
    assert_eq!(body["clientMsgId"], "cm-upload-fail-1", "重试复用同幂等键");
    let _ = std::fs::remove_dir_all(path.parent().expect("parent"));
}

/// Ready 移除：本地立即消失 + best-effort DELETE 一次；不重传、不重试删除。
#[test]
fn attachment_ready_remove_best_effort_deletes_once() {
    let transport = Arc::new(ScriptTransport::new());
    let handle = spawn_worker(Arc::clone(&transport), Duration::from_secs(2));
    login_and_sync(&handle, &transport);
    let path = temp_file("upload-remove", "report.txt", b"hello");
    let file_id = "c".repeat(32);
    transport.respond_ok(upload_json(&file_id, "report.txt", 5));
    handle
        .command(UiCommand::StartAttachmentUploads {
            view_id: view::view_id("c1"),
            protocol_id: "c1".to_owned(),
            paths: vec![path.clone()],
        })
        .expect("入队上传");
    let events = wait_event(&handle, Duration::from_secs(5), |event| {
        matches!(event, WorkerEvent::AttachmentUploads(state)
            if state.items.iter().any(|item| item.state == UploadItemState::Ready))
    });
    let upload_id = latest_upload_state(&events).expect("Ready 快照").items[0].upload_id;
    let upload_posts = transport
        .urls()
        .iter()
        .filter(|url| url.ends_with("/attachments"))
        .count();
    transport.respond_ok(serde_json::json!({}));
    handle
        .command(UiCommand::RemoveAttachmentUpload { upload_id })
        .expect("移除 Ready 项");
    let events = wait_event(&handle, Duration::from_secs(5), |event| {
        matches!(event, WorkerEvent::AttachmentUploads(state)
            if state.items.iter().all(|item| item.upload_id != upload_id))
    });
    assert!(latest_upload_state(&events).is_some_and(|state| state.items.is_empty()));
    let deadline = Instant::now() + Duration::from_secs(2);
    while Instant::now() < deadline {
        if transport
            .urls()
            .iter()
            .any(|url| url.ends_with(&format!("/attachments/{file_id}")))
        {
            break;
        }
        thread::sleep(Duration::from_millis(10));
    }
    assert!(
        transport
            .urls()
            .iter()
            .any(|url| url.ends_with(&format!("/attachments/{file_id}"))),
        "Ready 移除必须 best-effort DELETE 对应 fileId：{:?}",
        transport.urls()
    );
    assert_eq!(
        transport
            .urls()
            .iter()
            .filter(|url| url.ends_with("/attachments"))
            .count(),
        upload_posts,
        "移除不重新上传"
    );
    let _ = std::fs::remove_dir_all(path.parent().expect("parent"));
}

/// 5xx 自动重试耗尽（初始 attempt1 + 自动 2 次 = 3 次）→ Failed（保留 retryable）；
/// 手动重试：同 upload id 新 attempt、新 POST；成功后 Ready。
#[test]
fn attachment_failed_upload_can_retry_with_new_attempt() {
    let transport = Arc::new(ScriptTransport::new());
    let handle = spawn_worker(Arc::clone(&transport), Duration::from_secs(2));
    login_and_sync(&handle, &transport);
    let path = temp_file("upload-retry-failed", "report.txt", b"hello");
    let file_id = "d".repeat(32);
    // 初始 + 自动重试 2 次（X-Upload-Id 同 key）：三次 500 才落入 Failed。
    for _ in 0..3 {
        transport.respond_error(500, "internal", "服务端内部错误");
    }
    handle
        .command(UiCommand::StartAttachmentUploads {
            view_id: view::view_id("c1"),
            protocol_id: "c1".to_owned(),
            paths: vec![path.clone()],
        })
        .expect("入队上传");
    let events = wait_event(&handle, Duration::from_secs(5), |event| {
        matches!(event, WorkerEvent::AttachmentUploads(state)
            if state.items.iter().any(|item| item.state == UploadItemState::Failed))
    });
    let failed = latest_upload_state(&events).expect("Failed 快照").items[0].clone();
    assert_eq!(failed.attempt, 3, "5xx 自动重试 2 次后 attempt=3 才 Failed");
    assert!(failed.retryable, "500 上传失败应给手动重试");
    assert_eq!(failed.error_code.as_deref(), Some("internal"));
    assert!(failed.error_message.is_some());
    let upload_id = failed.upload_id;
    let requests_before = transport
        .urls()
        .iter()
        .filter(|url| url.ends_with("/attachments"))
        .count();

    transport.respond_ok(upload_json(&file_id, "report.txt", 5));
    handle
        .command(UiCommand::RetryAttachmentUpload { upload_id })
        .expect("重试上传");
    let events = wait_event(&handle, Duration::from_secs(5), |event| {
        matches!(event, WorkerEvent::AttachmentUploads(state)
            if state.items.iter().any(|item| item.state == UploadItemState::Ready))
    });
    let ready = latest_upload_state(&events).expect("重试 Ready 快照").items[0].clone();
    assert_eq!(ready.upload_id, upload_id, "重试复用同 logical upload id");
    assert_eq!(ready.attempt, 4, "自动重试耗尽后手动重试 attempt+1");
    assert_eq!(ready.bytes_sent, 5);
    assert_eq!(ready.attachment.expect("attachment").id, file_id);
    assert_eq!(
        transport
            .urls()
            .iter()
            .filter(|url| url.ends_with("/attachments"))
            .count(),
        requests_before + 1,
        "手动重试应重新 POST 新 attempt"
    );
    let keys = transport.upload_keys();
    assert_eq!(keys.len(), 4, "3 次自动尝试 + 1 次手动重试各带 X-Upload-Id");
    assert!(
        keys.windows(2).all(|window| window[0] == window[1]),
        "自动/手动重试必须复用同一 X-Upload-Id（attempt 变化）：{keys:?}"
    );
    let _ = std::fs::remove_dir_all(path.parent().expect("parent"));
}

/// 429：暂停后同 upload_id 自动重排重试（attempt=2）；success 后 Ready。
#[test]
fn attachment_429_pauses_then_auto_retries_same_upload() {
    let transport = Arc::new(ScriptTransport::new());
    let handle = spawn_worker(Arc::clone(&transport), Duration::from_secs(2));
    login_and_sync(&handle, &transport);
    let path = temp_file("upload-429", "report.txt", b"hello");
    let file_id = "e".repeat(32);
    transport.respond_error_details(
        429,
        "rate_limited",
        "上传过于频繁",
        serde_json::json!({ "retryAfterMs": 1 }),
    );
    transport.respond_ok(upload_json(&file_id, "report.txt", 5));
    handle
        .command(UiCommand::StartAttachmentUploads {
            view_id: view::view_id("c1"),
            protocol_id: "c1".to_owned(),
            paths: vec![path.clone()],
        })
        .expect("入队上传");
    let events = wait_event(&handle, Duration::from_secs(8), |event| {
        matches!(event, WorkerEvent::AttachmentUploads(state)
            if state.items.iter().any(|item| item.state == UploadItemState::Ready))
    });
    let ready = latest_upload_state(&events).expect("Ready 快照").items[0].clone();
    assert_eq!(ready.attempt, 2, "429 自动重试 attempt+1");
    assert_eq!(ready.bytes_sent, 5);
    assert_eq!(ready.attachment.expect("attachment").id, file_id);
    assert_eq!(
        transport
            .urls()
            .iter()
            .filter(|url| url.ends_with("/attachments"))
            .count(),
        2,
        "429 后自动再 POST 一次（不是无限重试）"
    );
    let keys = transport.upload_keys();
    assert_eq!(keys.len(), 2);
    assert_eq!(keys[0], keys[1], "429 自动重试必须复用同 X-Upload-Id");
    let _ = std::fs::remove_dir_all(path.parent().expect("parent"));
}

/// X-Upload-Id 后：5xx/可重试 Transport 自动重试（最多2次）成功；明确 400 不自动重试。
#[test]
fn attachment_retryable_errors_auto_retry_but_explicit_4xx_does_not() {
    use pod_core::error::{CoreError, TransportKind};

    // 先 transport 可重试，再 503，再成功 → attempt=3，共 3 次 POST。
    let transport = Arc::new(ScriptTransport::new());
    let handle = spawn_worker(Arc::clone(&transport), Duration::from_secs(2));
    login_and_sync(&handle, &transport);
    let path = temp_file("upload-auto-5xx", "report.txt", b"hello");
    let file_id = "7".repeat(32);
    transport.push(
        Duration::ZERO,
        Err(CoreError::Transport {
            kind: TransportKind::Http,
            message: "simulated retryable transport".to_owned(),
            retryable: true,
        }),
    );
    transport.respond_error(503, "unavailable", "服务端暂时不可用");
    transport.respond_ok(upload_json(&file_id, "report.txt", 5));
    handle
        .command(UiCommand::StartAttachmentUploads {
            view_id: view::view_id("c1"),
            protocol_id: "c1".to_owned(),
            paths: vec![path.clone()],
        })
        .expect("入队上传");
    let events = wait_event(&handle, Duration::from_secs(5), |event| {
        matches!(event, WorkerEvent::AttachmentUploads(state)
            if state.items.iter().any(|item| item.state == UploadItemState::Ready))
    });
    let ready = latest_upload_state(&events).expect("Ready 快照").items[0].clone();
    assert_eq!(
        ready.attempt, 3,
        "可重试 transport + 503 各自动重试一次，第三尝试成功"
    );
    assert_eq!(ready.bytes_sent, 5);
    assert_eq!(
        transport
            .urls()
            .iter()
            .filter(|url| url.ends_with("/attachments"))
            .count(),
        3,
        "初始 + 2 次自动重试"
    );
    let keys = transport.upload_keys();
    assert_eq!(keys.len(), 3);
    assert!(
        keys.windows(2).all(|window| window[0] == window[1]),
        "5xx/transport 自动重试必须复用同 X-Upload-Id：{keys:?}"
    );
    let _ = std::fs::remove_dir_all(path.parent().expect("parent"));

    // 明确 400 invalid_request（retryable=false）→ 不自动重试，attempt=1 Failed。
    let transport = Arc::new(ScriptTransport::new());
    let handle = spawn_worker(Arc::clone(&transport), Duration::from_secs(2));
    login_and_sync(&handle, &transport);
    let path = temp_file("upload-auto-4xx", "report.txt", b"hello");
    transport.respond_error(400, "invalid_request", "非法文件名");
    transport.respond_ok(upload_json(&file_id, "report.txt", 5)); // 不应被消费
    handle
        .command(UiCommand::StartAttachmentUploads {
            view_id: view::view_id("c1"),
            protocol_id: "c1".to_owned(),
            paths: vec![path.clone()],
        })
        .expect("入队上传");
    let events = wait_event(&handle, Duration::from_secs(5), |event| {
        matches!(event, WorkerEvent::AttachmentUploads(state)
            if state.items.iter().any(|item| item.state == UploadItemState::Failed))
    });
    let failed = latest_upload_state(&events).expect("Failed 快照").items[0].clone();
    assert_eq!(failed.attempt, 1, "明确 4xx 不得自动重试");
    assert!(!failed.retryable, "400 invalid_request 不可重试");
    assert_eq!(failed.error_code.as_deref(), Some("invalid_request"));
    assert_eq!(
        transport
            .urls()
            .iter()
            .filter(|url| url.ends_with("/attachments"))
            .count(),
        1,
        "400 只 POST 一次"
    );
    assert!(!events.iter().any(|event| matches!(event, WorkerEvent::AttachmentUploads(state) if state.items.iter().any(|item| item.state == UploadItemState::Ready))));
    let _ = std::fs::remove_dir_all(path.parent().expect("parent"));
}

/// Permit 泄漏回归：3 文件慢上传（前2并发 in-flight，第3 queued）→ 取消中间（uploading）→
/// on_finished 返回的 permit 必须驱动第3项开始并最终 Ready（旧实现丢弃返回值会永久 ghost 占位）。
#[test]
fn cancel_middle_of_three_slow_uploads_lets_third_start_and_finish() {
    let transport = Arc::new(ScriptTransport::new());
    let handle = spawn_worker(Arc::clone(&transport), Duration::from_secs(2));
    login_and_sync(&handle, &transport);
    let paths: Vec<PathBuf> = (0..3)
        .map(|i| temp_file("upload-cancel-middle", &format!("file-{i}.txt"), b"hello"))
        .collect();
    let slow_id = "8".repeat(32);
    let fast_id = "9".repeat(32);
    // 前两项慢响应；第三项（queued）只有在 permit 释放后才会发起，拿到快响应。
    transport.respond_ok_after(
        Duration::from_secs(3),
        upload_json(&slow_id, "slow-1.txt", 5),
    );
    transport.respond_ok_after(
        Duration::from_secs(3),
        upload_json(&slow_id, "slow-2.txt", 5),
    );
    transport.respond_ok(upload_json(&fast_id, "third.txt", 5));
    handle
        .command(UiCommand::StartAttachmentUploads {
            view_id: view::view_id("c1"),
            protocol_id: "c1".to_owned(),
            paths: paths.clone(),
        })
        .expect("入队 3 文件");
    let events = wait_event(&handle, Duration::from_secs(5), |event| {
        matches!(event, WorkerEvent::AttachmentUploads(state)
            if state.items.len() == 3
                && state.items.iter().filter(|item| item.state == UploadItemState::Uploading).count() == 2
                && state.items.iter().filter(|item| item.state == UploadItemState::Queued).count() == 1)
    });
    let initial = latest_upload_state(&events).expect("3 项初始快照");
    let ids: Vec<u64> = initial.items.iter().map(|item| item.upload_id).collect();
    assert_eq!(ids.len(), 3);
    let middle = ids[1];
    let third = ids[2];
    // 确认前两个慢请求已真正发起（避免取消抢在 execute 之前，让 queued 拿到慢响应）。
    wait_until(
        Duration::from_secs(3),
        "前两个慢上传已发起",
        || {
            transport
                .urls()
                .iter()
                .filter(|url| url.ends_with("/attachments"))
                .count()
                >= 2
        },
    );
    assert_eq!(
        transport
            .urls()
            .iter()
            .filter(|url| url.ends_with("/attachments"))
            .count(),
        2,
        "第三项此时不得提前发网络"
    );
    handle
        .command(UiCommand::CancelAttachmentUpload { upload_id: middle })
        .expect("取消中间上传");
    let events = wait_event(&handle, Duration::from_secs(5), |event| {
        matches!(event, WorkerEvent::AttachmentUploads(state)
            if state.items.iter().any(|item| item.upload_id == third && item.state == UploadItemState::Ready))
    });
    let final_state = latest_upload_state(&events).expect("取消后 Ready 快照");
    assert!(
        final_state
            .items
            .iter()
            .all(|item| item.upload_id != middle),
        "取消的中间项必须从快照消失"
    );
    let third_item = final_state
        .items
        .iter()
        .find(|item| item.upload_id == third)
        .expect("第三项仍存在");
    assert_eq!(
        third_item.state,
        UploadItemState::Ready,
        "第三项必须在 permit 归还后启动并完成"
    );
    assert_eq!(
        third_item.attachment.as_ref().expect("attachment").id,
        fast_id
    );
    assert_eq!(
        transport
            .urls()
            .iter()
            .filter(|url| url.ends_with("/attachments"))
            .count(),
        3,
        "取消中间后第三项才发起：共 3 次 POST（初始 2 + 第三 1）"
    );
    let _ = std::fs::remove_dir_all(paths[0].parent().expect("parent"));
}

/// 507 storage_full 是明确不可重试（core retryable=false）：只 POST 1 次，Failed.retryable=false；
/// 不能因为属于 5xx 就自动重试（task-49 回归；500/502/503/504 才自动最多2次）。
#[test]
fn attachment_507_storage_full_does_not_auto_retry() {
    let transport = Arc::new(ScriptTransport::new());
    let handle = spawn_worker(Arc::clone(&transport), Duration::from_secs(2));
    login_and_sync(&handle, &transport);
    let path = temp_file("upload-507", "report.txt", b"hello");
    let file_id = "6".repeat(32);
    transport.respond_error(507, "storage_full", "服务器存储空间不足");
    transport.respond_ok(upload_json(&file_id, "report.txt", 5)); // 不应被消费
    handle
        .command(UiCommand::StartAttachmentUploads {
            view_id: view::view_id("c1"),
            protocol_id: "c1".to_owned(),
            paths: vec![path.clone()],
        })
        .expect("入队上传");
    let events = wait_event(&handle, Duration::from_secs(5), |event| {
        matches!(event, WorkerEvent::AttachmentUploads(state)
            if state.items.iter().any(|item| item.state == UploadItemState::Failed))
    });
    let failed = latest_upload_state(&events).expect("Failed 快照").items[0].clone();
    assert_eq!(failed.attempt, 1, "507 不得自动重试");
    assert!(!failed.retryable, "507 storage_full 不可重试");
    assert_eq!(failed.error_code.as_deref(), Some("storage_full"));
    assert_eq!(
        transport
            .urls()
            .iter()
            .filter(|url| url.ends_with("/attachments"))
            .count(),
        1,
        "507 storage_full 只能 POST 一次（旧实现因 status 500..=599 错自动重试）"
    );
    assert!(!events.iter().any(|event| matches!(event, WorkerEvent::AttachmentUploads(state) if state.items.iter().any(|item| item.state == UploadItemState::Ready))));
    let _ = std::fs::remove_dir_all(path.parent().expect("parent"));
}

/// task-54：两个独立 Worker（模拟进程重启）都用 upload_id=1 上传时，X-Upload-Id 必须不同；
/// 同一 Worker 内的 429/5xx/manual retry 仍复用同 key（上面各测已断言）。旧实现两次都是 win-1-1。
#[test]
fn x_upload_id_is_not_reused_across_worker_restarts() {
    let file_id = "5".repeat(32);
    let mut keys = Vec::new();
    let mut dirs = Vec::new();
    for tag in ["restart-a", "restart-b"] {
        let transport = Arc::new(ScriptTransport::new());
        let handle = spawn_worker(Arc::clone(&transport), Duration::from_secs(2));
        login_and_sync(&handle, &transport);
        let path = temp_file(tag, "report.txt", b"hello");
        dirs.push(path.parent().expect("parent").to_path_buf());
        transport.respond_ok(upload_json(&file_id, "report.txt", 5));
        handle
            .command(UiCommand::StartAttachmentUploads {
                view_id: view::view_id("c1"),
                protocol_id: "c1".to_owned(),
                paths: vec![path.clone()],
            })
            .expect("入队上传");
        let events = wait_event(&handle, Duration::from_secs(5), |event| {
            matches!(event, WorkerEvent::AttachmentUploads(state)
                if state.items.iter().any(|item| item.state == UploadItemState::Ready))
        });
        let item = latest_upload_state(&events).expect("Ready 快照").items[0].clone();
        assert_eq!(
            item.upload_id, 1,
            "每个新 Worker 的 upload_id 都从 1 开始（复现旧碰撞条件）"
        );
        let seen = transport.upload_keys();
        assert_eq!(seen.len(), 1);
        keys.push(seen[0].clone());
        drop(handle);
    }
    assert_eq!(keys.len(), 2);
    assert_ne!(
        keys[0], keys[1],
        "跨重启（不同 Uploads 实例）的 X-Upload-Id 不得复用：{keys:?}"
    );
    assert_ne!(keys[0], "win-1-1", "run nonce 不得再生成旧 win-1-1");
    assert_ne!(keys[1], "win-1-1");
    for key in &keys {
        assert!(key.starts_with("win-") && key.len() <= 64);
    }
    for dir in dirs {
        let _ = std::fs::remove_dir_all(dir);
    }
}

// ======================================================================
// H3 task-87：失败分类/attempt 预算/429+5xx 尾插/permit 迁移全部走 core
// attachment_upload_retry::apply_upload_failure；host 只应用 plan。
// ======================================================================

/// 5xx 自动重试中间态必须是 queued(attempt=next, error 保留)，不是 failed；
/// 3 次尝试全失败后只有 attempt=3 的 Failed；最终 retryable=true。
#[test]
fn attachment_5xx_auto_retry_emits_queued_intermediate_states_without_failed() {
    let transport = Arc::new(ScriptTransport::new());
    let handle = spawn_worker(Arc::clone(&transport), Duration::from_secs(2));
    login_and_sync(&handle, &transport);
    let path = temp_file("upload-h3-queued", "report.txt", b"hello");
    for _ in 0..3 {
        transport.respond_error(500, "internal", "服务端内部错误");
    }
    handle
        .command(UiCommand::StartAttachmentUploads {
            view_id: view::view_id("c1"),
            protocol_id: "c1".to_owned(),
            paths: vec![path.clone()],
        })
        .expect("入队上传");
    let events = wait_event(&handle, Duration::from_secs(5), |event| {
        matches!(event, WorkerEvent::AttachmentUploads(state)
            if state.items.iter().any(|item| item.state == UploadItemState::Failed))
    });
    let upload_id = latest_upload_state(&events).expect("Failed 快照").items[0].upload_id;
    let mut transitions = Vec::new();
    for event in &events {
        if let WorkerEvent::AttachmentUploads(state) = event
            && let Some(item) = state.items.iter().find(|item| item.upload_id == upload_id)
        {
            let row = (
                item.state,
                item.attempt,
                item.error_code.clone(),
                item.retryable,
            );
            if transitions.last() != Some(&row) {
                transitions.push(row);
            }
        }
    }
    let queued: Vec<(u32, Option<String>, bool)> = transitions
        .iter()
        .filter(|row| row.0 == UploadItemState::Queued)
        .map(|row| (row.1, row.2.clone(), row.3))
        .collect();
    assert_eq!(
        queued,
        vec![
            (2, Some("internal".to_owned()), true),
            (3, Some("internal".to_owned()), true),
        ],
        "中间自动重试应发 queued(attempt=next, error 保留, retryable) 而不是 failed：{transitions:?}"
    );
    let failed_rows: Vec<_> = transitions
        .iter()
        .filter(|row| row.0 == UploadItemState::Failed)
        .collect();
    assert_eq!(failed_rows.len(), 1, "中途不得出现 Failed：{transitions:?}");
    assert_eq!(failed_rows[0].1, 3, "只有预算耗尽的 attempt=3 才 Failed");
    assert!(failed_rows[0].3, "最终 Failed 保持 retryable=true");
    assert!(
        transitions
            .iter()
            .any(|row| row.0 == UploadItemState::Uploading && row.1 == 2)
            && transitions
                .iter()
                .any(|row| row.0 == UploadItemState::Uploading && row.1 == 3),
        "queued 后应以 attempt=2/3 重新 Uploading：{transitions:?}"
    );
    assert_eq!(
        transport
            .urls()
            .iter()
            .filter(|url| url.ends_with("/attachments"))
            .count(),
        3,
        "初始 + 2 自动重试 = 3 次 POST"
    );
    let keys = transport.upload_keys();
    assert_eq!(keys.len(), 3);
    assert!(
        keys.windows(2).all(|w| w[0] == w[1]),
        "同 logical upload 复用 X-Upload-Id：{keys:?}"
    );
    let _ = std::fs::remove_dir_all(path.parent().expect("parent"));
}

/// 429 + 5xx 共用同一 attempt 预算：429,500,500 → attempt 1→2→3 → Failed3（不出现第4次）；
/// key 不变；只有 3 次 POST；中间 queued attempt2/3，无中间 Failed。
#[test]
fn attachment_429_and_5xx_share_attempt_budget() {
    let transport = Arc::new(ScriptTransport::new());
    let handle = spawn_worker(Arc::clone(&transport), Duration::from_secs(2));
    login_and_sync(&handle, &transport);
    let path = temp_file("upload-h3-mixed", "report.txt", b"hello");
    transport.respond_error_details(
        429,
        "rate_limited",
        "上传过于频繁",
        serde_json::json!({ "retryAfterMs": 1 }),
    );
    transport.respond_error(500, "internal", "服务端内部错误");
    transport.respond_error(500, "internal", "服务端内部错误");
    handle
        .command(UiCommand::StartAttachmentUploads {
            view_id: view::view_id("c1"),
            protocol_id: "c1".to_owned(),
            paths: vec![path.clone()],
        })
        .expect("入队上传");
    let events = wait_event(&handle, Duration::from_secs(5), |event| {
        matches!(event, WorkerEvent::AttachmentUploads(state)
            if state.items.iter().any(|item| item.state == UploadItemState::Failed))
    });
    let upload_id = latest_upload_state(&events).expect("Failed 快照").items[0].upload_id;
    let failed = latest_upload_state(&events).expect("Failed 快照").items[0].clone();
    assert_eq!(failed.upload_id, upload_id);
    assert_eq!(
        failed.attempt, 3,
        "429 与 500 共享 attempt 预算，到 3 即停止"
    );
    assert!(failed.retryable);
    let mut attempts = Vec::new();
    for event in &events {
        if let WorkerEvent::AttachmentUploads(state) = event
            && let Some(item) = state.items.iter().find(|item| item.upload_id == upload_id)
            && item.state == UploadItemState::Queued
            && attempts.last() != Some(&item.attempt)
        {
            attempts.push(item.attempt);
        }
    }
    assert_eq!(
        attempts,
        vec![2, 3],
        "混合失败依次 queued attempt=2/3：{attempts:?}"
    );
    let post_count = transport
        .urls()
        .iter()
        .filter(|url| url.ends_with("/attachments"))
        .count();
    assert_eq!(post_count, 3, "混合 429/5xx 总请求数 3");
    let keys = transport.upload_keys();
    assert_eq!(keys.len(), 3);
    assert!(
        keys.windows(2).all(|w| w[0] == w[1]),
        "429 与 5xx 自动重试必须复用同 X-Upload-Id：{keys:?}"
    );
    let _ = std::fs::remove_dir_all(path.parent().expect("parent"));
}

/// 手动 retry attempt+1 且不重置自动预算：3 次 500 Failed3 → 手动 retry 再 500 → Failed4，
/// 不得自动再试第5次；key 仍不变。
#[test]
fn attachment_manual_retry_after_auto_exhaustion_does_not_restore_auto_budget() {
    let transport = Arc::new(ScriptTransport::new());
    let handle = spawn_worker(Arc::clone(&transport), Duration::from_secs(2));
    login_and_sync(&handle, &transport);
    let path = temp_file("upload-h3-manual-budget", "report.txt", b"hello");
    for _ in 0..3 {
        transport.respond_error(500, "internal", "服务端内部错误");
    }
    handle
        .command(UiCommand::StartAttachmentUploads {
            view_id: view::view_id("c1"),
            protocol_id: "c1".to_owned(),
            paths: vec![path.clone()],
        })
        .expect("入队上传");
    let events = wait_event(&handle, Duration::from_secs(5), |event| {
        matches!(event, WorkerEvent::AttachmentUploads(state)
            if state.items.iter().any(|item| item.state == UploadItemState::Failed))
    });
    let upload_id = latest_upload_state(&events).expect("Failed3 快照").items[0].upload_id;
    assert_eq!(latest_upload_state(&events).unwrap().items[0].attempt, 3);
    transport.respond_error(500, "internal", "手动重试仍失败");
    handle
        .command(UiCommand::RetryAttachmentUpload { upload_id })
        .expect("手动重试");
    let events = wait_event(&handle, Duration::from_secs(5), |event| {
        matches!(event, WorkerEvent::AttachmentUploads(state)
            if state.items.iter().any(|item| item.upload_id == upload_id
                && item.state == UploadItemState::Failed
                && item.attempt == 4))
    });
    let failed = latest_upload_state(&events).expect("Failed4 快照").items[0].clone();
    assert_eq!(failed.attempt, 4, "手动 retry 递增 attempt，不重置自动预算");
    assert!(failed.retryable, "attempt4 Failed 仍可再次手动重试");
    assert_eq!(
        transport
            .urls()
            .iter()
            .filter(|url| url.ends_with("/attachments"))
            .count(),
        4,
        "attempt=4 失败后不得自动再试"
    );
    let keys = transport.upload_keys();
    assert_eq!(keys.len(), 4);
    assert!(
        keys.windows(2).all(|w| w[0] == w[1]),
        "手动 retry 仍复用同 X-Upload-Id：{keys:?}"
    );
    let _ = std::fs::remove_dir_all(path.parent().expect("parent"));
}

/// Transport{Cancelled}: helper 归为 Cancelled（不自动重试、不 Failed）；当前 Windows 语义是
/// 静默移除 item（和 CoreError::Cancelled 一致），无额外请求。
#[test]
fn attachment_transport_cancelled_is_dropped_without_auto_retry_or_failed() {
    use pod_core::error::{CoreError, TransportKind};

    let transport = Arc::new(ScriptTransport::new());
    let handle = spawn_worker(Arc::clone(&transport), Duration::from_secs(2));
    login_and_sync(&handle, &transport);
    let path = temp_file("upload-h3-transport-cancelled", "report.txt", b"hello");
    transport.push(
        Duration::ZERO,
        Err(CoreError::Transport {
            kind: TransportKind::Cancelled,
            message: "transport cancelled".to_owned(),
            retryable: true,
        }),
    );
    transport.respond_ok(upload_json(&"8".repeat(32), "report.txt", 5)); // 不应被消费
    handle
        .command(UiCommand::StartAttachmentUploads {
            view_id: view::view_id("c1"),
            protocol_id: "c1".to_owned(),
            paths: vec![path.clone()],
        })
        .expect("入队上传");
    let t = Arc::clone(&transport);
    let events = wait_event(&handle, Duration::from_secs(5), move |event| match event {
        WorkerEvent::AttachmentUploads(state) if state.items.is_empty() => {
            t.urls()
                .iter()
                .filter(|url| url.ends_with("/attachments"))
                .count()
                == 1
        }
        _ => false,
    });
    assert!(
        !events.iter().any(|event| matches!(
            event,
            WorkerEvent::AttachmentUploads(state)
                if state.items.iter().any(|item| item.state == UploadItemState::Failed)
        )),
        "Transport Cancelled 不得变成 Failed：{events:?}"
    );
    assert_eq!(
        transport
            .urls()
            .iter()
            .filter(|url| url.ends_with("/attachments"))
            .count(),
        1,
        "Transport Cancelled 不得自动重试"
    );
    let _ = std::fs::remove_dir_all(path.parent().expect("parent"));
}

/// Backpressure：core helper 归为 Terminal Failed{retryable=true}，不自动重试（但可手动 retry）。
#[test]
fn attachment_backpressure_fails_without_auto_retry_but_keeps_retryable() {
    use pod_core::error::CoreError;

    let transport = Arc::new(ScriptTransport::new());
    let handle = spawn_worker(Arc::clone(&transport), Duration::from_secs(2));
    login_and_sync(&handle, &transport);
    let path = temp_file("upload-h3-backpressure", "report.txt", b"hello");
    transport.push(
        Duration::ZERO,
        Err(CoreError::Backpressure("simulated backpressure".to_owned())),
    );
    transport.respond_ok(upload_json(&"9".repeat(32), "report.txt", 5)); // 不应被消费
    handle
        .command(UiCommand::StartAttachmentUploads {
            view_id: view::view_id("c1"),
            protocol_id: "c1".to_owned(),
            paths: vec![path.clone()],
        })
        .expect("入队上传");
    let events = wait_event(&handle, Duration::from_secs(5), |event| {
        matches!(event, WorkerEvent::AttachmentUploads(state)
            if state.items.iter().any(|item| item.state == UploadItemState::Failed))
    });
    let failed = latest_upload_state(&events).expect("Failed 快照").items[0].clone();
    assert_eq!(failed.attempt, 1, "Backpressure 不自动重试");
    assert!(
        failed.retryable,
        "Backpressure 手动 retry 可用（retryable=true）"
    );
    assert_eq!(
        transport
            .urls()
            .iter()
            .filter(|url| url.ends_with("/attachments"))
            .count(),
        1,
        "Backpressure 只能 POST 一次"
    );
    let _ = std::fs::remove_dir_all(path.parent().expect("parent"));
}

/// H3 queue-full 回退不丢 on_finished permits：
/// ChatSend 在途2 + waiting20（跨 3 个会话累计，避免单条消息 10 附件限制）；另加一个 Drive waiting。
/// 一个 Chat 500 后：on_finished 归还 permit → dispatch 只够给 Drive 保底 → enqueue_retry_tail(20→21) 满
/// → Failed{retryable} 但仍返回该 Drive permit；spawn_permits 正常处理它（on_finished）释放后，
/// 下一个 Chat waiting 获准开始（旧实现若丢 permits 会 ghost/不启动）。另断言 queue/状态数。
#[test]
fn attachment_queue_full_retry_keeps_on_finished_permits_and_next_item_starts() {
    use pod_core::runtime::UploadClass;

    let transport = Arc::new(ScriptTransport::new());
    let (mut worker, rx) = manual_worker(Arc::clone(&transport));
    login_worker(&mut worker, &transport, &rx);
    let dir = unique_temp_dir("upload-h3-queue-full");
    std::fs::create_dir_all(&dir).expect("临时目录");
    let paths: Vec<PathBuf> = (0..22)
        .map(|index| {
            let path = dir.join(format!("f{index}.txt"));
            std::fs::write(&path, b"hello").expect("写临时文件");
            path
        })
        .collect();
    // 前两个请求：一个 50ms 后 500；另一个 5s 后成功（测试期间一直 in-flight）。
    // 两个 task 竞争脚本顺序不影响结论：任一 Chat 先失败即可。
    transport.respond_error_after(Duration::from_millis(50), 500, "internal", "服务端内部错误");
    transport.respond_ok_after(
        Duration::from_secs(5),
        upload_json(&"a".repeat(32), "f.txt", 5),
    );
    for (conv, range) in [("c1", 0..10usize), ("c2", 10..20usize), ("c3", 20..22usize)] {
        worker.handle_start_attachment_uploads(
            view::view_id(conv),
            conv.to_owned(),
            paths[range].to_vec(),
        );
    }
    let initial_events = drain_events(&rx);
    let initial = latest_upload_state(&initial_events)
        .expect("初始 snapshot")
        .clone();
    assert_eq!(initial.items.len(), 22, "跨 3 会话共 22 项均已入队");
    assert_eq!(
        initial
            .items
            .iter()
            .filter(|item| item.state == UploadItemState::Uploading)
            .count(),
        2
    );
    assert_eq!(
        initial
            .items
            .iter()
            .filter(|item| item.state == UploadItemState::Queued)
            .count(),
        20
    );
    let before_queued: Vec<u64> = initial
        .items
        .iter()
        .filter(|item| item.state == UploadItemState::Queued)
        .map(|item| item.upload_id)
        .collect();
    wait_until(
        Duration::from_secs(2),
        "两个 Chat 上传请求均已发起",
        || {
            transport
                .urls()
                .iter()
                .filter(|url| url.ends_with("/attachments"))
                .count()
                >= 2
        },
    );
    // 额外 Drive waiting：让 Chat 失败的 on_finished 唯一 free permit 被 Drive 保底拿走，
    // Chat waiting 保持 20 → enqueue_retry_tail 触发 QueueFull fallback 且 permits 非空。
    let extra = worker
        .uploads
        .scheduler_mut()
        .enqueue_batch(&[(9_999_u64, UploadClass::DriveUpload)], 0)
        .expect("Drive dummy waiting");
    assert!(extra.is_empty());
    assert_eq!(
        worker
            .uploads
            .scheduler()
            .waiting_len(UploadClass::ChatSend),
        20
    );
    assert_eq!(
        worker
            .uploads
            .scheduler()
            .waiting_len(UploadClass::DriveUpload),
        1
    );

    let deadline = Instant::now() + Duration::from_secs(3);
    let mut final_state = None;
    while Instant::now() < deadline {
        worker.poll_uploads();
        let events = drain_events(&rx);
        if let Some(state) = latest_upload_state(&events)
            && state
                .items
                .iter()
                .any(|item| item.state == UploadItemState::Failed)
        {
            final_state = Some(state.clone());
            break;
        }
        thread::sleep(Duration::from_millis(5));
    }
    let state = final_state.expect("应观察到 QueueFull fallback 的 Failed 快照");
    let failed: Vec<_> = state
        .items
        .iter()
        .filter(|i| i.state == UploadItemState::Failed)
        .collect();
    assert_eq!(failed.len(), 1, "仅失败的那个 Chat 项 Failed：{state:?}");
    assert_eq!(failed[0].attempt, 1, "queue-full 回退不递增 attempt");
    assert!(
        failed[0].retryable,
        "queue-full 回退 Failed 保留 retryable=true"
    );
    assert_eq!(failed[0].error_code.as_deref(), Some("internal"));
    let uploading_after: Vec<u64> = state
        .items
        .iter()
        .filter(|item| item.state == UploadItemState::Uploading)
        .map(|item| item.upload_id)
        .collect();
    assert_eq!(
        uploading_after.len(),
        2,
        "permits 不丢：另一个 Chat 仍在途 + 新 Chat 开始"
    );
    assert!(
        uploading_after.iter().any(|id| before_queued.contains(id)),
        "QueueFull 回退返回的 on_finished permit 必须驱动下一 Chat waiting 项开始：{uploading_after:?} / queued_before={before_queued:?}"
    );
    assert_eq!(
        state
            .items
            .iter()
            .filter(|item| item.state == UploadItemState::Queued)
            .count(),
        19,
        "queue 从 20→19（Drive 占位释放后下一 Chat 获准）"
    );
    assert_eq!(
        worker
            .uploads
            .scheduler()
            .waiting_len(UploadClass::ChatSend),
        19
    );
    assert_eq!(
        worker
            .uploads
            .scheduler()
            .waiting_len(UploadClass::DriveUpload),
        0
    );
    assert_eq!(worker.uploads.scheduler().total_in_flight(), 2);
    assert!(
        !worker.uploads.scheduler().contains_upload_id(9_999),
        "dummy Drive permit 已归还，无 ghost"
    );

    worker.uploads.dispose();
    let _ = drain_events(&rx);
    drop(worker);
    let _ = std::fs::remove_dir_all(&dir);
}
