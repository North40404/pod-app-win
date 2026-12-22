//! task-42 T1/T2 core tests：流式上传、limits/usage/delete、with-attachments send 幂等链。
//! 不联网（MemoryTransport），不持真实 Core 锁等网络（测试走 Core 便利入口时单线程 block_on）。

use std::path::PathBuf;
use std::sync::{Arc, Mutex};

use crate::config::{CoreConfig, ServerProfile};
use crate::crypto::{InMemoryKeyStore, InMemorySecretStore};
use crate::db::{ConversationUpsert, MessageState};
use crate::error::CoreError;
use crate::net::{HttpMethod, HttpTransport, MemoryTransport};
use crate::protocol::types::{AttachmentKind, ConversationType, MessageAttachment};
use crate::runtime::{Core, CoreIdentity, Event};
use crate::sync::CancelToken;

const ACCOUNT: &str = "acc0000000001";
const ORIGIN: &str = "https://pod.example.com";
const TOKEN: &str = "AAECAwQFBgcICQoLDA0ODxAREhMUFRYXGBkaGxwdHh8";
const SERVER_TIME: i64 = 1_766_580_000_000;

fn config() -> CoreConfig {
    CoreConfig::new(
        ServerProfile::new(ORIGIN),
        PathBuf::from("unused-in-memory"),
    )
}

fn block_on<F: std::future::Future>(future: F) -> F::Output {
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("测试 runtime")
        .block_on(future)
}

fn register_response() -> serde_json::Value {
    serde_json::json!({
        "accountId": ACCOUNT,
        "deviceId": "d1",
        "role": "app",
        "token": TOKEN,
        "account": {"accountId": ACCOUNT, "nickname": "阿岚"},
        "serverTime": SERVER_TIME
    })
}

struct Harness {
    core: Core,
    transport: Arc<MemoryTransport>,
}

fn start_registered() -> Harness {
    let mut core =
        Core::start_in_memory(config(), CoreIdentity::new(ACCOUNT, "d1")).expect("启动内核");
    let transport = Arc::new(MemoryTransport::new());
    core.install_key_store(Arc::new(InMemoryKeyStore::new()));
    core.install_secret_store(Arc::new(InMemorySecretStore::new()));
    core.install_transport(transport.clone() as Arc<dyn HttpTransport>)
        .expect("注入传输");
    transport.respond_ok(register_response());
    block_on(core.register("correct-horse-9", Some("阿岚"), None)).expect("注册");
    let _ = core.drain_events();
    let _ = transport.take_requests();
    Harness { core, transport }
}

fn seed_conversation(core: &mut Core) {
    let mut upsert = ConversationUpsert::new("c1", ConversationType::DmAgent);
    upsert.last_seq = 0;
    core.upsert_conversation(&upsert).expect("seed c1");
}

fn unique_temp_file(tag: &str, bytes: &[u8]) -> PathBuf {
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |delta| delta.as_nanos());
    let path = std::env::temp_dir().join(format!(
        "pod-core-task42-{tag}-{}-{nanos}.bin",
        std::process::id()
    ));
    std::fs::write(&path, bytes).expect("write tmp upload file");
    path
}

fn upload_response(file_id: &str, name: &str) -> serde_json::Value {
    serde_json::json!({
        "ok": true,
        "file": {
            "id": file_id,
            "name": name,
            "size": 12,
            "mime": "application/pdf",
            "status": "pending",
            "createdAt": SERVER_TIME,
            "expiresAt": SERVER_TIME + 3_600_000_i64
        },
        "usage": {"usedBytes": 100, "quotaBytes": 1000, "fileCount": 1}
    })
}

fn attachment(file_id: &str, name: &str) -> MessageAttachment {
    MessageAttachment {
        kind: AttachmentKind::Chat,
        id: file_id.to_owned(),
        name: name.to_owned(),
        size: 12,
        mime: "application/pdf".to_owned(),
        duration_ms: None,
    }
}

fn send_ok_response(message_text: &str, attachments: serde_json::Value) -> serde_json::Value {
    serde_json::json!({
        "ok": true,
        "message": {
            "messageId": "m1",
            "conversationId": "c1",
            "seq": 1,
            "sender": {"kind": "account", "id": ACCOUNT, "name": "阿岚"},
            "text": message_text,
            "at": SERVER_TIME + 1,
            "attachments": attachments,
            "mentions": []
        }
    })
}

#[test]
fn streaming_upload_builds_file_request_progresses_and_updates_usage_cache() {
    let mut h = start_registered();
    let bytes = b"hello world!";
    let path = unique_temp_file("upload", bytes);
    let response = upload_response("aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa", "服务端名.pdf");
    h.transport.respond_ok(response);

    let progress = Arc::new(Mutex::new(Vec::<(u64, u64)>::new()));
    let progress_for_cb = Arc::clone(&progress);
    let cancel = CancelToken::new();
    let response = block_on(h.core.upload_attachment_file(
        "报告 2026.pdf",
        &path,
        Some("upload-1"),
        &move |sent, total| {
            progress_for_cb.lock().unwrap().push((sent, total));
        },
        &cancel,
    ))
    .expect("upload file");
    assert_eq!(response.file.name, "服务端名.pdf");
    assert_eq!(response.file.status, "pending");
    assert_eq!(response.usage.used_bytes, 100);
    assert_eq!(
        h.core.attachment_usage().used_bytes,
        100,
        "成功 response.usage 更新 core cache"
    );

    let requests = h.transport.take_requests();
    assert_eq!(requests.len(), 1, "只发 POST /attachments");
    let request = &requests[0];
    assert_eq!(request.method, HttpMethod::Post);
    assert_eq!(request.url, format!("{ORIGIN}/attachments"));
    assert_eq!(request.header("content-length"), Some("12"));
    assert_eq!(request.header("x-upload-id"), Some("upload-1"));
    assert!(
        request
            .header("x-file-name")
            .is_some_and(|value| value.contains('%'))
    );
    assert!(
        request
            .header("x-file-name")
            .is_some_and(|value| !value.contains("报告"))
    );
    assert!(
        request
            .header("authorization")
            .is_some_and(|value| value.starts_with("Bearer "))
    );
    assert_eq!(
        request.body.as_deref(),
        Some(bytes.as_slice()),
        "MemoryTransport 默认回退读文件后发 body"
    );
    assert!(
        request.file_body.is_none(),
        "默认回退执行后不应把路径传入 mock transport"
    );

    let observed = progress.lock().unwrap().clone();
    assert!(observed.len() >= 2, "应包含 0 和最终 100%：{observed:?}");
    assert_eq!(observed.first(), Some(&(0, 12)));
    assert_eq!(observed.last(), Some(&(12, 12)));
    let mut previous = 0;
    for (sent, total) in observed {
        assert_eq!(total, 12);
        assert!(sent >= previous, "bytes_sent must be monotonic");
        previous = sent;
    }
    std::fs::remove_file(path).ok();
}

#[test]
fn attachment_limits_usage_and_delete_use_server_and_cache() {
    let mut h = start_registered();
    let defaults = h.core.attachment_limits();
    assert!(!defaults.from_server);
    assert_eq!(
        defaults.file_max_bytes,
        crate::net::DEFAULT_FILE_MAX_BYTES as u64
    );
    assert_eq!(
        defaults.max_attachments_per_message,
        crate::net::DEFAULT_MAX_ATTACHMENTS_PER_MESSAGE
    );

    h.transport.respond_ok(serde_json::json!({
        "ok": true,
        "protocol": 4,
        "name": "pod",
        "version": "test",
        "limits": {
            "fileMaxBytes": 1024,
            "attachmentQuotaBytes": 4096,
            "attachmentPendingTtlMs": 30000,
            "maxAttachmentsPerMessage": 2
        }
    }));
    let limits = block_on(h.core.refresh_attachment_limits()).expect("refresh limits");
    assert!(limits.from_server);
    assert_eq!(limits.file_max_bytes, 1024);
    assert_eq!(limits.attachment_quota_bytes, 4096);
    assert_eq!(limits.attachment_pending_ttl_ms, 30000);
    assert_eq!(limits.max_attachments_per_message, 2);
    assert_eq!(h.core.attachment_limits(), limits);
    let request = h.transport.take_requests().remove(0);
    assert_eq!(request.method, HttpMethod::Get);
    assert_eq!(request.url, format!("{ORIGIN}/info"));

    h.transport.respond_ok(serde_json::json!({
        "ok": true,
        "usage": {"usedBytes": 123, "quotaBytes": 456, "fileCount": 2}
    }));
    let usage = block_on(h.core.get_attachment_usage()).expect("get usage");
    assert_eq!(
        (usage.used_bytes, usage.quota_bytes, usage.file_count),
        (123, 456, 2)
    );
    assert_eq!(h.core.attachment_usage().used_bytes, 123);
    let request = h.transport.take_requests().remove(0);
    assert_eq!(request.method, HttpMethod::Get);
    assert_eq!(request.url, format!("{ORIGIN}/attachments/usage"));

    let file_id = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";
    h.transport.respond_ok(serde_json::json!({"ok": true}));
    block_on(h.core.delete_attachment(file_id)).expect("delete pending");
    let request = h.transport.take_requests().remove(0);
    assert_eq!(request.method, HttpMethod::Delete);
    assert_eq!(request.url, format!("{ORIGIN}/attachments/{file_id}"));

    h.transport.respond_error(404, "not_found", "附件已清理");
    let err = block_on(h.core.delete_attachment(file_id)).expect_err("404 mapped");
    assert!(matches!(err, CoreError::Protocol { status: 404, .. }));
    let _ = h.core.drain_events();
    let _ = h.transport.take_requests();
}

#[test]
fn send_text_with_attachments_serializes_only_refs_and_uses_server_snapshots() {
    let mut h = start_registered();
    seed_conversation(&mut h.core);
    let id_a = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
    let id_b = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";
    let attachments = vec![
        attachment(id_a, "upload-a.pdf"),
        attachment(id_b, "upload-b.pdf"),
    ];
    let server_attachments = serde_json::json!([
        {"kind": "chat", "id": id_a, "name": "server-a.pdf", "size": 12, "mime": "application/pdf"},
        {"kind": "chat", "id": id_b, "name": "server-b.pdf", "size": 12, "mime": "application/pdf"}
    ]);
    h.transport
        .respond_ok(send_ok_response("", server_attachments));

    let row =
        block_on(
            h.core
                .send_text_with_attachments("c1", "", "att-cid-1", None, &attachments),
        )
        .expect("send with attachments");
    assert_eq!(row.state, MessageState::Synced);
    assert_eq!(row.seq, 1);
    assert_eq!(row.attachments.len(), 2);
    assert_eq!(
        row.attachments[0].name, "server-a.pdf",
        "send 响应回填覆盖本地快照"
    );
    assert_eq!(row.attachments[1].id, id_b);
    assert_eq!(row.text, "");
    let stored = h
        .core
        .db
        .message_by_client_msg_id("att-cid-1")
        .unwrap()
        .unwrap();
    assert_eq!(stored.attachments[0].name, "server-a.pdf");
    let request = h.transport.take_requests().remove(0);
    assert_eq!(request.method, HttpMethod::Post);
    assert_eq!(request.url, format!("{ORIGIN}/conversations/c1/messages"));
    let body: serde_json::Value = serde_json::from_slice(request.body.as_deref().unwrap()).unwrap();
    assert_eq!(body["clientMsgId"], "att-cid-1");
    assert_eq!(body["text"], "");
    assert_eq!(
        body["attachments"],
        serde_json::json!([
            {"kind": "chat", "id": id_a},
            {"kind": "chat", "id": id_b}
        ]),
        "请求只含 kind/id 引用，顺序=选择顺序；无 name/size/mime"
    );
    let events = h.core.drain_events();
    assert!(events.iter().any(|event| matches!(
        event,
        Event::MessageUpdated { message, .. } if message.attachments.first().is_some_and(|a| a.name == "server-a.pdf")
    )));
}

#[test]
fn send_with_attachments_validates_locally_before_network_and_keeps_old_api() {
    let mut h = start_registered();
    seed_conversation(&mut h.core);
    let before = h.transport.request_count();

    let err = block_on(
        h.core
            .send_text_with_attachments("c1", "", "empty-1", None, &[]),
    )
    .expect_err("empty text and no attachments");
    assert!(matches!(err, CoreError::Protocol { code, .. } if code == "empty_message"));

    let mut eleven = Vec::new();
    for i in 0..11u32 {
        let id = format!("{:032x}", 1000 + i);
        eleven.push(attachment(&id, "many.pdf"));
    }
    let err = block_on(
        h.core
            .send_text_with_attachments("c1", "", "many-1", None, &eleven),
    )
    .expect_err(">10");
    assert!(matches!(err, CoreError::Protocol { code, .. } if code == "invalid_attachments"));

    let duplicated = vec![
        attachment("cccccccccccccccccccccccccccccccc", "a.pdf"),
        attachment("cccccccccccccccccccccccccccccccc", "a.pdf"),
    ];
    let err = block_on(
        h.core
            .send_text_with_attachments("c1", "", "dup-1", None, &duplicated),
    )
    .expect_err("duplicate id");
    assert!(matches!(err, CoreError::Protocol { code, .. } if code == "invalid_attachments"));

    let mut bad_kind = attachment("dddddddddddddddddddddddddddddddd", "d.pdf");
    bad_kind.kind = AttachmentKind::Drive;
    let err = block_on(
        h.core
            .send_text_with_attachments("c1", "x", "drive-1", None, &[bad_kind]),
    )
    .expect_err("drive kind rejected for chat send");
    assert!(matches!(err, CoreError::Protocol { code, .. } if code == "invalid_attachments"));

    assert_eq!(
        h.transport.request_count(),
        before,
        "本地预校验失败不得发网络/新增本地消息"
    );
    assert_eq!(h.core.db.message_count("c1").unwrap(), 0);

    // Text-only old signature/prepare path unchanged: request has no attachments key or [].
    h.transport
        .respond_ok(send_ok_response("hello", serde_json::json!([])));
    let old_row = block_on(h.core.send_message_with_reply("c1", "hello", "old-1", None))
        .expect("old send path");
    assert_eq!(old_row.text, "hello");
    let body: serde_json::Value = serde_json::from_slice(
        h.transport
            .take_requests()
            .remove(0)
            .body
            .as_deref()
            .unwrap(),
    )
    .unwrap();
    assert_eq!(body["attachments"], serde_json::json!([]));
}

#[test]
fn attachment_send_failure_retry_reuses_client_msg_id_and_refs_without_reupload() {
    let mut h = start_registered();
    seed_conversation(&mut h.core);
    let file_id = "eeeeeeeeeeeeeeeeeeeeeeeeeeeeeeee";
    let attachments = vec![attachment(file_id, "upload-e.pdf")];
    h.transport
        .respond_error(503, "service_unavailable", "暂时不可用");
    let err = block_on(h.core.send_text_with_attachments(
        "c1",
        "with file",
        "retry-cid-1",
        None,
        &attachments,
    ))
    .expect_err("first send fails");
    assert!(matches!(err, CoreError::Protocol { status: 503, .. }));
    let failed = h
        .core
        .db
        .message_by_client_msg_id("retry-cid-1")
        .unwrap()
        .unwrap();
    assert_eq!(failed.state, MessageState::Failed);
    assert_eq!(failed.attachments[0].id, file_id);
    let first_request = h.transport.take_requests().remove(0);
    let first_body: serde_json::Value =
        serde_json::from_slice(first_request.body.as_deref().unwrap()).unwrap();

    h.transport.respond_ok(send_ok_response(
        "with file",
        serde_json::json!([{"kind": "chat", "id": file_id, "name": "server-e.pdf", "size": 12, "mime": "application/pdf"}]),
    ));
    let retried = block_on(h.core.retry_send("retry-cid-1")).expect("retry send");
    assert_eq!(retried.state, MessageState::Synced);
    assert_eq!(retried.attachments[0].name, "server-e.pdf");
    assert_eq!(
        h.core.db.message_count("c1").unwrap(),
        1,
        "同 clientMsgId 不新增行"
    );
    let retry_request = h.transport.take_requests().remove(0);
    let retry_body: serde_json::Value =
        serde_json::from_slice(retry_request.body.as_deref().unwrap()).unwrap();
    assert_eq!(first_body["clientMsgId"], "retry-cid-1");
    assert_eq!(retry_body["clientMsgId"], "retry-cid-1");
    assert_eq!(
        first_body["attachments"], retry_body["attachments"],
        "重试复用本地行附件引用"
    );
    assert_eq!(retry_body["attachments"][0]["id"], file_id);
    assert!(
        retry_body["attachments"][0].get("name").is_none(),
        "重试不带 name/size/mime"
    );

    // A synced duplicate retry must not issue another HTTP request.
    let requests_before = h.transport.request_count();
    let same = block_on(h.core.retry_send("retry-cid-1")).expect("synced retry local");
    assert_eq!(same.state, MessageState::Synced);
    assert_eq!(
        h.transport.request_count(),
        requests_before,
        "synced retry 不发网络"
    );
    let _ = h.core.drain_events();
}
#[test]
fn partial_info_limits_fields_fall_back_to_protocol_defaults() {
    let mut h = start_registered();
    h.transport.respond_ok(serde_json::json!({
        "ok": true,
        "protocol": 4,
        "limits": {"fileMaxBytes": 2048}
    }));
    let limits = block_on(h.core.refresh_attachment_limits()).expect("partial limits");
    assert!(limits.from_server);
    assert_eq!(limits.file_max_bytes, 2048);
    assert_eq!(
        limits.attachment_quota_bytes,
        crate::net::DEFAULT_ATTACHMENT_QUOTA_BYTES as u64
    );
    assert_eq!(
        limits.attachment_pending_ttl_ms,
        crate::net::DEFAULT_ATTACHMENT_PENDING_TTL_MS as u64
    );
    assert_eq!(
        limits.max_attachments_per_message,
        crate::net::DEFAULT_MAX_ATTACHMENTS_PER_MESSAGE
    );
}

// ---------------------------------------------------------------------------
// task-61：attachment cleanup contract v0 —— preview / cleanup / scope 校验 / usage 回写
// ---------------------------------------------------------------------------

#[test]
fn attachment_cleanup_preview_maps_buckets_and_writes_usage_cache() {
    let mut h = start_registered();
    let cutoff_at = 1_797_000_000_000_i64;
    h.transport.respond_ok(serde_json::json!({
        "ok": true,
        "cutoffAt": cutoff_at,
        "buckets": [
            {"scope": "older_than_7d", "fileCount": 2, "bytes": 12345},
            {"scope": "within_7d", "fileCount": 1, "bytes": 678},
            {"scope": "all", "fileCount": 3, "bytes": 13023}
        ],
        "usage": {"usedBytes": 13023, "quotaBytes": 1073741824_i64, "fileCount": 3}
    }));

    let preview = block_on(h.core.attachment_cleanup_preview()).expect("cleanup preview");
    assert_eq!(
        preview.cutoff_at, cutoff_at,
        "cutoffAt 原样透传，不做本地日期计算"
    );
    assert_eq!(
        preview
            .buckets
            .iter()
            .map(|bucket| (bucket.scope.as_str(), bucket.file_count, bucket.bytes))
            .collect::<Vec<_>>(),
        vec![
            ("older_than_7d", 2, 12345),
            ("within_7d", 1, 678),
            ("all", 3, 13023),
        ],
        "buckets 顺序/字段按 server preview 原样映射"
    );
    assert_eq!(preview.usage.used_bytes, 13023);
    assert_eq!(preview.usage.quota_bytes, 1_073_741_824);
    assert_eq!(preview.usage.file_count, 3);
    assert_eq!(
        h.core.attachment_usage(),
        preview.usage,
        "preview 响应 usage 回写 attachment usage cache（与 upload 同口径）"
    );

    let request = h.transport.take_requests().remove(0);
    assert_eq!(request.method, HttpMethod::Get);
    assert_eq!(request.url, format!("{ORIGIN}/attachments/cleanup-preview"));
    assert!(
        request.has_bearer_auth(),
        "preview 是 app-only，带 Bearer token"
    );
    assert!(
        request.body.as_deref().is_none_or(|body| body.is_empty()),
        "GET preview 无请求体"
    );
    assert!(h.core.drain_events().is_empty(), "成功 preview 不发事件");
}

#[test]
fn cleanup_attachments_posts_scopes_writes_usage_and_rejects_bad_tokens_locally() {
    let mut h = start_registered();
    let cases: [(&str, u64, u64, i64, i64, i64); 3] = [
        ("older_than_7d", 2, 12345, 678, 1_073_741_824, 1),
        ("within_7d", 1, 678, 0, 1_073_741_824, 0),
        ("all", 3, 13023, 0, 1_073_741_824, 0),
    ];
    for (scope, removed_files, removed_bytes, used, quota, file_count) in cases {
        h.transport.respond_ok(serde_json::json!({
            "ok": true,
            "scope": scope,
            "removedFiles": removed_files,
            "removedBytes": removed_bytes,
            "usage": {
                "usedBytes": used,
                "quotaBytes": quota,
                "fileCount": file_count
            }
        }));
        let result = block_on(h.core.cleanup_attachments(scope)).expect("cleanup");
        assert_eq!(result.scope, scope);
        assert_eq!(result.removed_files, removed_files);
        assert_eq!(result.removed_bytes, removed_bytes);
        assert_eq!(result.usage.used_bytes, used);
        assert_eq!(result.usage.quota_bytes, quota);
        assert_eq!(result.usage.file_count, file_count);
        assert_eq!(h.core.attachment_usage(), result.usage);
        let request = h.transport.take_requests().remove(0);
        assert_eq!(request.method, HttpMethod::Post);
        assert_eq!(request.url, format!("{ORIGIN}/attachments/cleanup"));
        assert!(request.has_bearer_auth());
        assert_eq!(request.header("content-type"), Some("application/json"));
        let body: serde_json::Value =
            serde_json::from_slice(request.body.as_deref().expect("json body")).expect("json");
        assert_eq!(body, serde_json::json!({"scope": scope}));
    }

    // 前后空格/大小写/空串/其它 token 必须本地 400 invalid_request 且零网络、不改 usage 缓存。
    let requests_before = h.transport.request_count();
    let cached_usage = h.core.attachment_usage();
    for bad in [
        "",
        " older_than_7d",
        "older_than_7d ",
        "OLDER_THAN_7D",
        "Within_7d",
        "within_7d\n",
        "all;drop",
        "seven_days",
    ] {
        let err = block_on(h.core.cleanup_attachments(bad)).expect_err("invalid scope");
        assert!(
            matches!(&err, CoreError::Protocol { status: 400, code, .. } if code == "invalid_request"),
            "bad scope {bad:?}: {err:?}"
        );
    }
    assert_eq!(
        h.transport.request_count(),
        requests_before,
        "非法 scope 严格校验必须零网络"
    );
    assert_eq!(
        h.core.attachment_usage(),
        cached_usage,
        "非法 scope 不改 usage 缓存"
    );
    assert!(h.core.drain_events().is_empty());
}
