//! M4 core 测试：`delete_agent` / `purge_device`（§3.1/§3.2）、`DeviceRequest` 事件（§4.1）
//! 与附件异步下载原语（§2.2 基础设施：`AuthSession::generation` + `AttachmentDownloadHandle`）。
//!
//! 放在 `runtime::core` 子模块：可直接构造 mock transport + 已认证会话，不联网。

use std::path::PathBuf;
use std::sync::Arc;

use crate::config::{CoreConfig, ServerProfile};
use crate::crypto::{DeviceKey, TokenRecord};
use crate::db::{ConversationUpsert, MessageAnchor};
use crate::error::{AuthRequiredReason, CoreError, TransportKind};
use crate::net::{HttpMethod, HttpResponse, HttpTransport, MemoryTransport};
use crate::protocol::frames::DeviceRequestEvent;
use crate::protocol::types::{ConversationType, Message, Role, Sender, SenderKind};
use crate::runtime::{CoreIdentity, Event};
use crate::sync::SyncEvent;

use super::{AttachmentDownloadHandle, Core};

const ACCOUNT: &str = "acc0000000001";
const ORIGIN: &str = "https://pod.example.com";
const TOKEN: &str = "AAECAwQFBgcICQoLDA0ODxAREhMUFRYXGBkaGxwdHh8";
const SERVER_TIME: i64 = 1_766_580_000_000;
const FILE_ID: &str = "0123456789abcdef0123456789abcdef";
const PUBKEY: &str = "xA9MdIDOWRFlFNUJcLPvr63O5tE928p2a8XX5_qkx78";
const FINGERPRINT: &str = "6cf8a643171b990c";

fn block_on<F: std::future::Future>(future: F) -> F::Output {
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("测试 runtime")
        .block_on(future)
}

fn config() -> CoreConfig {
    CoreConfig::new(
        ServerProfile::new(ORIGIN),
        PathBuf::from("unused-in-memory"),
    )
}

fn token_record() -> TokenRecord {
    let key = DeviceKey::from_seed([7_u8; 32]);
    TokenRecord::new(
        ORIGIN,
        ACCOUNT,
        "d1",
        key.key_id().clone(),
        Role::App,
        TOKEN,
        SERVER_TIME,
    )
    .expect("token record")
}

/// 内存内核 + mock transport + 已认证 token（`sync` 未挂载）。
fn authed_harness() -> (Core, Arc<MemoryTransport>) {
    let mut core =
        Core::start_in_memory(config(), CoreIdentity::new(ACCOUNT, "d1")).expect("启动内核");
    let transport = Arc::new(MemoryTransport::new());
    core.install_transport(transport.clone() as Arc<dyn HttpTransport>)
        .expect("注入 mock transport");
    core.session.set(token_record());
    let _ = core.drain_events();
    (core, transport)
}

/// 造一个本地会话 `c1` + 一条已确认消息（用于断言 delete/purge 不改本地数据）。
fn seed_conversation_with_message(core: &mut Core) {
    let mut upsert = ConversationUpsert::new("c1", ConversationType::DmAgent);
    upsert.last_seq = 1;
    core.upsert_conversation(&upsert)
        .expect("upsert conversation");
    let message = Message {
        message_id: "m1".to_owned(),
        conversation_id: "c1".to_owned(),
        seq: 1,
        sender: Sender {
            kind: SenderKind::Account,
            id: Some(ACCOUNT.to_owned()),
            name: None,
        },
        text: "hello".to_owned(),
        at: SERVER_TIME,
        attachments: Vec::new(),
        mentions: Vec::new(),
        reply_to: None,
    };
    core.apply_sync_event(SyncEvent::MessageAppended {
        conversation_id: "c1".to_owned(),
        message,
        replay: false,
    })
    .expect("apply message");
    let _ = core.drain_events();
}

fn assert_local_state_unchanged(
    core: &Core,
    before_conversations: &[crate::db::Conversation],
    before_messages: &crate::db::MessagePage,
) {
    assert_eq!(
        core.conversations(true, 50).expect("conversations"),
        before_conversations,
        "本地会话/高水位不得被修改"
    );
    assert_eq!(
        core.messages_page("c1", MessageAnchor::Latest, 50)
            .expect("messages"),
        *before_messages,
        "本地消息不得被删除/修改"
    );
}

fn assert_invalid_request(error: &CoreError, expected_message_part: &str) {
    match error {
        CoreError::Protocol {
            status,
            code,
            retryable,
            message,
            ..
        } => {
            assert_eq!(*status, 400);
            assert_eq!(code, "invalid_request");
            assert!(!retryable);
            assert!(
                message.contains(expected_message_part),
                "message={message} 应包含 {expected_message_part}"
            );
        }
        other => panic!("期望 Protocol 400 invalid_request，实际 {other:?}"),
    }
}

// ---------------------------------------------------------------------
// B) delete_agent（M4 §3.2）
// ---------------------------------------------------------------------

#[test]
fn delete_agent_sends_delete_keeps_local_state_and_maps_errors() {
    let (mut core, transport) = authed_harness();
    seed_conversation_with_message(&mut core);
    let before_conversations = core.conversations(true, 50).expect("conversations");
    let before_messages = core
        .messages_page("c1", MessageAnchor::Latest, 50)
        .expect("messages");

    // 空 agentId（含纯空白）→ 400 invalid_request，不联网、不发事件。
    let error = block_on(core.delete_agent("   ")).expect_err("空 agentId");
    assert_invalid_request(&error, "agentId");
    assert_eq!(transport.request_count(), 0, "空 agentId 不得联网");
    assert!(core.drain_events().is_empty());

    // 成功：DELETE /agents/{id}（去首尾空白）+ Bearer；响应 {ok,agentId,deletedAt} 容忍。
    transport.respond_ok(serde_json::json!({
        "ok": true,
        "agentId": "a1",
        "deletedAt": 1_766_580_100_000_i64
    }));
    block_on(core.delete_agent(" a1 ")).expect("delete_agent");
    let request = transport.last_request().expect("delete request");
    assert_eq!(request.method, HttpMethod::Delete);
    assert_eq!(request.url, format!("{ORIGIN}/agents/a1"));
    assert!(request.has_bearer_auth(), "app token");
    assert!(
        request.body.as_deref().is_none_or(|body| body.is_empty()),
        "DELETE 无请求体"
    );
    assert_eq!(transport.request_count(), 1);
    assert!(
        core.drain_events().is_empty(),
        "成功不发事件（宿主自行 list_agents 刷新）"
    );
    assert_local_state_unchanged(&core, &before_conversations, &before_messages);

    // 业务错误 403 forbidden_owner：原样透传 + Event::Error(net.agents.delete)。
    transport.respond_error(403, "forbidden_owner", "只有 owner 能删除该 agent");
    let error = block_on(core.delete_agent("a1")).expect_err("403");
    assert_eq!(error.code(), Some("forbidden_owner"));
    assert!(
        error.to_string().contains("只有 owner"),
        "服务端文案原样保留：{error}"
    );
    let events = core.drain_events();
    assert!(
        events.iter().any(
            |event| matches!(event, Event::Error { scope, .. } if *scope == "net.agents.delete")
        ),
        "非 401 失败发 Event::Error(net.agents.delete)：{events:?}"
    );
    assert_local_state_unchanged(&core, &before_conversations, &before_messages);

    // 404 agent_not_found 原样透传（重复删除/不存在）。
    transport.respond_error(404, "agent_not_found", "联系人不存在");
    let error = block_on(core.delete_agent("a404")).expect_err("404");
    assert_eq!(error.code(), Some("agent_not_found"));
    let _ = core.drain_events();

    // 401：清 token、停同步、发 AuthRequired（统一失效出口；scope 不产生 net.agents.delete Error）。
    transport.respond_error(401, "invalid_token", "token 已失效");
    let error = block_on(core.delete_agent("a1")).expect_err("401");
    assert!(matches!(
        error,
        CoreError::AuthRequired {
            reason: AuthRequiredReason::TokenRejected
        }
    ));
    assert!(!core.session().has_token(), "401 后内存 token 已清");
    let events = core.drain_events();
    assert!(
        events
            .iter()
            .any(|event| matches!(event, Event::AuthRequired { .. })),
        "401 发 AuthRequired：{events:?}"
    );
    assert!(
        !events.iter().any(
            |event| matches!(event, Event::Error { scope, .. } if *scope == "net.agents.delete")
        ),
        "401 只走 AuthRequired，不重复 Error：{events:?}"
    );
}

// ---------------------------------------------------------------------
// B) purge_device（M4 §3.1）
// ---------------------------------------------------------------------

#[test]
fn purge_device_posts_to_purge_with_empty_body_and_maps_errors_with_scope() {
    let (mut core, transport) = authed_harness();
    seed_conversation_with_message(&mut core);
    let before_conversations = core.conversations(true, 50).expect("conversations");
    let before_messages = core
        .messages_page("c1", MessageAnchor::Latest, 50)
        .expect("messages");

    // 空 deviceId → 400 invalid_request，不联网、不发事件。
    let error = block_on(core.purge_device("  ")).expect_err("空 deviceId");
    assert_invalid_request(&error, "deviceId");
    assert_eq!(transport.request_count(), 0);
    assert!(core.drain_events().is_empty());

    // 成功：POST /auth/devices/{id}/purge（去首尾空白）+ Bearer + 空对象体；忽略响应体字段。
    transport.respond_ok(serde_json::json!({
        "ok": true,
        "deviceId": "d2",
        "deletedAt": 1_766_580_100_000_i64
    }));
    block_on(core.purge_device(" d2 ")).expect("purge_device");
    let request = transport.last_request().expect("purge request");
    assert_eq!(request.method, HttpMethod::Post);
    assert_eq!(request.url, format!("{ORIGIN}/auth/devices/d2/purge"));
    assert!(request.has_bearer_auth(), "app token");
    let body: serde_json::Value =
        serde_json::from_slice(request.body.as_deref().expect("body")).expect("JSON body");
    assert_eq!(body, serde_json::json!({}), "请求体为空对象（无业务字段）");
    assert_eq!(transport.request_count(), 1);
    assert!(
        core.drain_events().is_empty(),
        "成功不发事件（宿主返回后自行 list_devices 刷新）"
    );
    assert_local_state_unchanged(&core, &before_conversations, &before_messages);

    // 409 device_not_revoked：原样透传 + Event::Error(net.devices.purge)。
    transport.respond_error(409, "device_not_revoked", "只能删除已吊销的设备");
    let error = block_on(core.purge_device("d2")).expect_err("409");
    assert_eq!(error.code(), Some("device_not_revoked"));
    let events = core.drain_events();
    assert!(
        events.iter().any(|event| matches!(
            event,
            Event::Error { scope, .. } if *scope == "net.devices.purge"
        )),
        "非 401 失败发 Event::Error(net.devices.purge)：{events:?}"
    );

    // 404 device_not_found 原样透传。
    transport.respond_error(404, "device_not_found", "设备不存在");
    let error = block_on(core.purge_device("d404")).expect_err("404");
    assert_eq!(error.code(), Some("device_not_found"));
    let _ = core.drain_events();

    // 401：统一 AuthRequired（清 token/停同步/事件），不产生 scope Error。
    transport.respond_error(401, "invalid_token", "token 已失效");
    let error = block_on(core.purge_device("d2")).expect_err("401");
    assert!(matches!(
        error,
        CoreError::AuthRequired {
            reason: AuthRequiredReason::TokenRejected
        }
    ));
    assert!(!core.session().has_token());
    let events = core.drain_events();
    assert!(
        events
            .iter()
            .any(|event| matches!(event, Event::AuthRequired { .. })),
        "401 发 AuthRequired：{events:?}"
    );
    assert!(
        !events.iter().any(|event| matches!(
            event,
            Event::Error { scope, .. } if *scope == "net.devices.purge"
        )),
        "401 不重复 Error：{events:?}"
    );
}

// ---------------------------------------------------------------------
// C) DeviceRequest（M4 §4.1）
// ---------------------------------------------------------------------

fn device_request_event(
    event: DeviceRequestEvent,
    state: &str,
    roles: Vec<Role>,
    server_time: i64,
) -> Event {
    Event::DeviceRequest {
        event,
        request_id: "dr1".to_owned(),
        state: state.to_owned(),
        device_id: "d9".to_owned(),
        new_device_pubkey: PUBKEY.to_owned(),
        fingerprint: FINGERPRINT.to_owned(),
        roles,
        expires_at: 1_766_580_600_000,
        server_time,
    }
}

fn device_request_sync(
    event: DeviceRequestEvent,
    state: &str,
    roles: Vec<Role>,
    server_time: i64,
) -> SyncEvent {
    match device_request_event(event, state, roles, server_time) {
        Event::DeviceRequest {
            event,
            request_id,
            state,
            device_id,
            new_device_pubkey,
            fingerprint,
            roles,
            expires_at,
            server_time,
        } => SyncEvent::DeviceRequest {
            event,
            request_id,
            state,
            device_id,
            new_device_pubkey,
            fingerprint,
            roles,
            expires_at,
            server_time,
        },
        _ => unreachable!("device_request_event 恒返回 DeviceRequest"),
    }
}

#[test]
fn apply_sync_event_device_request_maps_all_fields_in_order_without_local_changes() {
    let (mut core, transport) = authed_harness();
    seed_conversation_with_message(&mut core);
    let before_conversations = core.conversations(true, 50).expect("conversations");
    let before_messages = core
        .messages_page("c1", MessageAnchor::Latest, 50)
        .expect("messages");
    let before_rev = core.db.sync_state().expect("sync state").rev;

    let created = device_request_sync(
        DeviceRequestEvent::Created,
        "pending",
        vec![Role::App],
        SERVER_TIME,
    );
    let resolved = device_request_sync(
        DeviceRequestEvent::Resolved,
        "approved",
        vec![Role::App, Role::Harness],
        SERVER_TIME + 1,
    );
    let expected_created = device_request_event(
        DeviceRequestEvent::Created,
        "pending",
        vec![Role::App],
        SERVER_TIME,
    );
    let expected_resolved = device_request_event(
        DeviceRequestEvent::Resolved,
        "approved",
        vec![Role::App, Role::Harness],
        SERVER_TIME + 1,
    );
    assert!(
        !format!("{expected_created:?}").contains("code"),
        "Event::DeviceRequest 不再携带 code 字段：{expected_created:?}"
    );

    // 逐条返回 produced（调用方同批可见）+ 入队（全序 created → resolved）。
    let produced = core.apply_sync_event(created).expect("apply created");
    assert_eq!(produced, vec![expected_created.clone()]);
    let produced = core.apply_sync_event(resolved).expect("apply resolved");
    assert_eq!(produced, vec![expected_resolved.clone()]);
    let queued = core.drain_events();
    assert_eq!(
        queued,
        vec![expected_created, expected_resolved],
        "事件顺序保持（created → resolved），字段全、无丢失"
    );

    // 不写库/不改游标/不改 rev/不影响本地消息与会话。
    assert_local_state_unchanged(&core, &before_conversations, &before_messages);
    assert_eq!(
        core.db.sync_state().expect("sync state").rev,
        before_rev,
        "device_request 不改 rev"
    );
    assert_eq!(
        transport.request_count(),
        0,
        "device_request 纯事件，不发网络"
    );

    // 未知枚举取值（event）原样透传到 Event（tolerant）。
    let unknown = SyncEvent::DeviceRequest {
        event: DeviceRequestEvent::Unknown("expired".to_owned()),
        request_id: "dr2".to_owned(),
        state: "cancelled".to_owned(),
        device_id: "d10".to_owned(),
        new_device_pubkey: "pubkey".to_owned(),
        fingerprint: "0011223344556677".to_owned(),
        roles: Vec::new(),
        expires_at: 1,
        server_time: 2,
    };
    let produced = core.apply_sync_event(unknown).expect("apply unknown");
    match &produced[0] {
        Event::DeviceRequest { event, state, .. } => {
            assert_eq!(
                *event,
                DeviceRequestEvent::Unknown("expired".to_owned()),
                "未知 event 原样保留"
            );
            assert_eq!(state, "cancelled");
        }
        other => panic!("期望 DeviceRequest，实际 {other:?}"),
    }
    let _ = core.drain_events();
}

// ---------------------------------------------------------------------
// E) 附件异步下载原语（M4 §2.2 基础设施；FFI 下载方法本批不改）
// ---------------------------------------------------------------------

#[test]
fn attachment_download_handle_is_send_sync_and_generation_guards_stale_results() {
    fn assert_send_sync_clone<T: Send + Sync + Clone>() {}
    assert_send_sync_clone::<AttachmentDownloadHandle>();

    let (mut core, transport) = authed_harness();
    let body = b"attachment-bytes\x00\x01payload".to_vec();

    // 非法 fileId：先于网络 → 400 invalid_request；不发请求；与 download_attachment 同文案。
    let error = core
        .begin_attachment_download("not-a-file-id")
        .expect_err("非法 fileId");
    match &error {
        CoreError::Protocol {
            status,
            code,
            message,
            ..
        } => {
            assert_eq!((*status, code.as_str()), (400, "invalid_request"));
            assert!(message.contains("附件 id 非法"));
        }
        other => panic!("期望 Protocol 400 invalid_request，实际 {other:?}"),
    }
    assert_eq!(transport.request_count(), 0, "非法 fileId 不联网");

    // 准备句柄：捕获代次；不联网。
    let handle = core.begin_attachment_download(FILE_ID).expect("准备句柄");
    let generation = handle.generation();
    assert_eq!(generation, 1, "新会话 0 → token set 后 1");
    assert_eq!(generation, core.session().generation());
    assert!(core.attachment_generation_is_current(generation));
    assert_eq!(handle.clone().generation(), generation, "Clone 保持代次");
    assert_eq!(transport.request_count(), 0, "准备句柄不联网");
    assert!(!format!("{handle:?}").contains(TOKEN), "Debug 不泄露 token");

    // 锁外下载：GET /attachments/{id} + Bearer；返回字节。
    let mut response = HttpResponse::new(200, body.clone());
    response
        .headers
        .push(("content-length".to_owned(), body.len().to_string()));
    transport.respond_raw(response);
    let bytes = block_on(handle.download(FILE_ID)).expect("下载");
    assert_eq!(bytes, body);
    let request = transport.last_request().expect("download request");
    assert_eq!(request.method, HttpMethod::Get);
    assert_eq!(request.url, format!("{ORIGIN}/attachments/{FILE_ID}"));
    assert!(request.has_bearer_auth(), "下载带当前登录 token");
    assert_eq!(transport.request_count(), 1);

    // 代次变化（登出）：旧代次的结果/错误必须丢弃。
    core.session.clear();
    assert!(!core.attachment_generation_is_current(generation));
    let stale_transport_error = CoreError::Transport {
        kind: TransportKind::Timeout,
        message: "timed out".to_owned(),
        retryable: true,
    };
    assert!(
        !core.finish_attachment_download_error(
            generation,
            "net.attachment",
            &stale_transport_error
        ),
        "旧代次错误必须丢弃（返回 false）"
    );
    assert!(
        core.drain_events().is_empty(),
        "旧代次错误不得入队 Event::Error"
    );
    assert!(!core.session().has_token());

    // 重登（新代次）：旧代次的 401 不得清掉新 token、不得发 AuthRequired。
    core.session.set(token_record());
    let new_generation = core.session().generation();
    assert_ne!(new_generation, generation);
    let stale_401 = CoreError::AuthRequired {
        reason: AuthRequiredReason::TokenRejected,
    };
    assert!(!core.finish_attachment_download_error(generation, "net.attachment", &stale_401));
    assert!(core.session().has_token(), "旧代次 401 不得清新会话 token");
    assert!(
        core.drain_events().is_empty(),
        "旧代次 401 不得发 AuthRequired"
    );

    // 同代次非 401：统一出口发 Event::Error(net.attachment)；不清 token。
    let current_error = CoreError::Transport {
        kind: TransportKind::Timeout,
        message: "timed out".to_owned(),
        retryable: true,
    };
    assert!(core.finish_attachment_download_error(
        new_generation,
        "net.attachment",
        &current_error
    ));
    let events = core.drain_events();
    assert!(
        events.iter().any(|event| matches!(
            event,
            Event::Error { scope, .. } if *scope == "net.attachment"
        )),
        "同代次非 401 走统一 Error 事件：{events:?}"
    );
    assert!(core.session().has_token(), "非 401 不清 token");

    // 同代次 401：清 token + AuthRequired 事件；代次随之过期。
    let current_401 = CoreError::AuthRequired {
        reason: AuthRequiredReason::TokenRejected,
    };
    assert!(core.finish_attachment_download_error(new_generation, "net.attachment", &current_401));
    assert!(!core.session().has_token(), "同代次 401 清 token");
    assert!(!core.attachment_generation_is_current(new_generation));
    let events = core.drain_events();
    assert!(
        events
            .iter()
            .any(|event| matches!(event, Event::AuthRequired { .. })),
        "同代次 401 发 AuthRequired：{events:?}"
    );
}

#[test]
fn attachment_download_handle_preconditions_match_existing_download_semantics() {
    let mut core =
        Core::start_in_memory(config(), CoreIdentity::new(ACCOUNT, "d1")).expect("启动内核");
    let _ = core.drain_events();
    core.session.set(token_record());

    // 未配置网络 → NotReady（先于 token 校验；与 Core::download_attachment 同序）。
    let error = core
        .begin_attachment_download(FILE_ID)
        .expect_err("未配置网络");
    assert!(matches!(error, CoreError::NotReady { .. }), "{error:?}");
    assert!(matches!(
        core.attachment_download_handle(),
        Err(CoreError::NotReady { .. })
    ));

    // 配置网络但未登录 → AuthRequired{LoginRequired}；不联网。
    core.session.clear();
    let transport = Arc::new(MemoryTransport::new());
    core.install_transport(transport.clone() as Arc<dyn HttpTransport>)
        .expect("注入 mock transport");
    let error = core.begin_attachment_download(FILE_ID).expect_err("未登录");
    assert!(matches!(
        error,
        CoreError::AuthRequired {
            reason: AuthRequiredReason::LoginRequired
        }
    ));
    assert!(matches!(
        core.attachment_download_handle(),
        Err(CoreError::AuthRequired {
            reason: AuthRequiredReason::LoginRequired
        })
    ));
    assert_eq!(transport.request_count(), 0, "未登录不联网");

    // 已登录：handle.download 自身也校验 fileId（不改变既有 32 位小写 hex 口径）。
    core.session.set(token_record());
    let handle = core.attachment_download_handle().expect("句柄");
    let error = block_on(handle.download("bad id")).expect_err("非法 fileId");
    assert!(
        matches!(error, CoreError::Protocol { status: 400, code, .. } if code == "invalid_request")
    );
    assert_eq!(transport.request_count(), 0, "非法 fileId 不发请求");

    // 旧 Core::download_attachment 行为保持：已配置未登录 → AuthRequired + 事件（先于任何网络）。
    core.session.clear();
    let error = block_on(core.download_attachment(FILE_ID)).expect_err("未登录");
    assert!(matches!(
        error,
        CoreError::AuthRequired {
            reason: AuthRequiredReason::LoginRequired
        }
    ));
    assert_eq!(transport.request_count(), 0);
    let events = core.drain_events();
    assert!(
        events
            .iter()
            .any(|event| matches!(event, Event::AuthRequired { .. })),
        "既有 download_attachment 的未登录语义保持不变：{events:?}"
    );
}
