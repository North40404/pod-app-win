//! task-63：worker 附件清理命令 → Core（cleanup-preview / cleanup）→ 事件 + usage 快照集成。

use super::*;

fn cleanup_preview_json() -> serde_json::Value {
    serde_json::json!({
        "cutoffAt": 1_797_000_000_000_i64,
        "buckets": [
            {"scope": "older_than_7d", "fileCount": 2, "bytes": 12_345},
            {"scope": "within_7d", "fileCount": 1, "bytes": 678},
            {"scope": "all", "fileCount": 3, "bytes": 13_023}
        ],
        // usage 含 pending：14,000 != all bucket 13,023（契约 §7）。
        "usage": {"usedBytes": 14_000, "quotaBytes": 1_073_741_824_i64, "fileCount": 4}
    })
}

#[test]
fn worker_cleanup_preview_and_cleanup_use_core_and_emit_ui_events() {
    let transport = Arc::new(ScriptTransport::new());
    let handle = spawn_worker(Arc::clone(&transport), Duration::from_secs(2));
    login_and_sync(&handle, &transport);
    let _ = drain_handle_events(&handle);
    let methods_before_preview = transport.methods().len();

    // 1) preview：GET /attachments/cleanup-preview → AttachmentCleanupPreview(Ok)；同时发布 usage 快照。
    transport.respond_ok(cleanup_preview_json());
    let preview_request = handle
        .command_with_id(UiCommand::AttachmentCleanupPreview)
        .expect("入队 preview");
    let events = wait_event(&handle, Duration::from_secs(5), |event| {
        matches!(event, WorkerEvent::AttachmentCleanupPreview(_))
    });
    let preview = events
        .into_iter()
        .find_map(|event| match event {
            WorkerEvent::AttachmentCleanupPreview(Ok(preview)) => Some(preview),
            _ => None,
        })
        .expect("preview Ok 事件");
    assert_eq!(preview.cutoff_at, 1_797_000_000_000);
    assert_eq!(preview.buckets.len(), 3);
    assert_eq!(preview.buckets[1].scope, "within_7d");
    assert_eq!(preview.buckets[1].bytes, 678);
    assert_eq!(preview.usage.used_bytes, 14_000);
    assert!(
        transport
            .urls()
            .iter()
            .skip(methods_before_preview)
            .any(|url| url.ends_with("/attachments/cleanup-preview")),
        "preview 必须走 core ApiClient（不直接 HTTP 来自 UI）: {:?}",
        transport.urls()
    );
    assert_eq!(transport.methods()[methods_before_preview], HttpMethod::Get);
    assert!(
        preview_request > 0,
        "preview 命令带 request id 以便 UI 过滤过期回包"
    );
    // preview handler 在 core 回写 usage 后发布 AttachmentUploads 快照（校准设置里的已用/配额）。
    let events = wait_event(
        &handle,
        Duration::from_secs(5),
        |event| matches!(event, WorkerEvent::AttachmentUploads(state) if state.usage.used_bytes == 14_000),
    );
    assert!(events.iter().any(|event| matches!(event, WorkerEvent::AttachmentUploads(state) if state.usage.quota_bytes == 1_073_741_824)));

    // 2) cleanup：POST /attachments/cleanup，body 只带严格 scope token；响应 removed/usage 发事件。
    let methods_before_cleanup = transport.methods().len();
    transport.respond_ok(serde_json::json!({
        "scope": "older_than_7d",
        "removedFiles": 1,
        "removedBytes": 42,
        "usage": {"usedBytes": 6, "quotaBytes": 1_073_741_824_i64, "fileCount": 1}
    }));
    let cleanup_request = handle
        .command_with_id(UiCommand::CleanupAttachments {
            scope: "older_than_7d".to_owned(),
        })
        .expect("入队 cleanup");
    assert!(cleanup_request > preview_request);
    let events = wait_event(&handle, Duration::from_secs(5), |event| {
        matches!(event, WorkerEvent::AttachmentCleanupResult(_))
    });
    let result = events
        .into_iter()
        .find_map(|event| match event {
            WorkerEvent::AttachmentCleanupResult(Ok(result)) => Some(result),
            _ => None,
        })
        .expect("cleanup Ok 事件");
    assert_eq!(result.removed_files, 1);
    assert_eq!(result.removed_bytes, 42);
    assert_eq!(result.usage.used_bytes, 6);
    assert_eq!(
        transport.methods()[methods_before_cleanup],
        HttpMethod::Post
    );
    assert!(
        transport
            .urls()
            .iter()
            .skip(methods_before_cleanup)
            .any(|url| url.ends_with("/attachments/cleanup")),
        "{:?}",
        transport.urls()
    );
    assert_eq!(
        transport.json_body_for("/attachments/cleanup"),
        Some(serde_json::json!({"scope": "older_than_7d"})),
        "cleanup body 只带严格 scope token"
    );
    let events = wait_event(
        &handle,
        Duration::from_secs(5),
        |event| matches!(event, WorkerEvent::AttachmentUploads(state) if state.usage.used_bytes == 6),
    );
    assert!(events.iter().any(|event| matches!(event, WorkerEvent::AttachmentUploads(state) if state.usage.file_count == 1)));
}

#[test]
fn worker_cleanup_preview_failure_emits_error_event_without_changing_usage() {
    let transport = Arc::new(ScriptTransport::new());
    let handle = spawn_worker(Arc::clone(&transport), Duration::from_secs(2));
    login_and_sync(&handle, &transport);
    let _ = drain_handle_events(&handle);
    transport.respond_error(500, "internal", "preview down");
    handle
        .command(UiCommand::AttachmentCleanupPreview)
        .expect("入队 preview");
    let events = wait_event(&handle, Duration::from_secs(5), |event| {
        matches!(event, WorkerEvent::AttachmentCleanupPreview(_))
    });
    let error = events
        .into_iter()
        .find_map(|event| match event {
            WorkerEvent::AttachmentCleanupPreview(Err(error)) => Some(error),
            _ => None,
        })
        .expect("preview Err 事件");
    assert!(
        error.contains("获取清理预览失败"),
        "可读错误需给弹窗内显：{error}"
    );
    assert!(
        error.contains("preview down") || error.contains("internal"),
        "{error}"
    );
    let events = wait_event(
        &handle,
        Duration::from_secs(5),
        |event| matches!(event, WorkerEvent::AttachmentUploads(state) if state.usage.used_bytes == 0),
    );
    assert!(
        events
            .iter()
            .any(|event| matches!(event, WorkerEvent::AttachmentUploads(_)))
    );
}
