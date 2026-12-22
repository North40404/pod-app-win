//! task-18 群聊一期 core 层测试（group-chat-contract v1 §4/§9）。
//!
//! 覆盖：6 个管理端点的真实 HTTP 方法/路径/JSON、群 settings 三字段 DTO roundtrip、
//! 成功后本地 Conversation.members/settings/title 的单一真源写回与 ConversationsChanged、
//! dissolve 本地列表移除 + pending 清除、server 错误码透传且本地不变。
//! 不新增 message/窗口路径；群消息/read/窗口沿用现有 API。

use std::path::PathBuf;
use std::sync::Arc;

use crate::config::{CoreConfig, ServerProfile};
use crate::crypto::{InMemoryKeyStore, InMemorySecretStore};
use crate::error::CoreError;
use crate::net::dto::{
    CreateGroupRequest, GroupConversationResponse, GroupSettings, GroupSettingsPatch,
    GroupSettingsResponse,
};
use crate::net::{HttpMethod, HttpRequest, HttpTransport, MemoryTransport};
use crate::protocol::types::{ConversationType, MemberRole};
use crate::runtime::{Core, CoreIdentity, Event};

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

fn group_settings_value(user_invite_policy: &str, agent_invite_enabled: bool) -> serde_json::Value {
    serde_json::json!({
        "userInvitePolicy": user_invite_policy,
        "agentInviteEnabled": agent_invite_enabled,
        "maxMembers": 50
    })
}

fn group_members(agent_ids: &[&str]) -> Vec<serde_json::Value> {
    let mut members = vec![serde_json::json!({
        "kind": "account",
        "id": ACCOUNT,
        "role": "owner",
        "displayName": "阿岚",
        "avatar": "",
        "joinedAt": SERVER_TIME
    })];
    for agent_id in agent_ids {
        members.push(serde_json::json!({
            "kind": "agent",
            "id": agent_id,
            "role": "member",
            "displayName": format!("助手{agent_id}"),
            "avatar": "",
            "joinedAt": SERVER_TIME + 1
        }));
    }
    members
}

fn group_response(
    group_id: &str,
    title: &str,
    agent_ids: &[&str],
    settings: &serde_json::Value,
    last_seq: i64,
) -> serde_json::Value {
    serde_json::json!({
        "ok": true,
        "group": {
            "conversationId": group_id,
            "type": "group",
            "title": title,
            "avatar": "",
            "members": group_members(agent_ids),
            "createdAt": SERVER_TIME,
            "updatedAt": SERVER_TIME + 100,
            "lastSeq": last_seq,
            "unread": 0,
            "readSeq": 0,
            "settings": settings
        }
    })
}

fn take_request(transport: &MemoryTransport) -> HttpRequest {
    let mut requests = transport.take_requests();
    assert_eq!(requests.len(), 1, "群管理命令应只发一个 HTTP 请求");
    requests.remove(0)
}

fn body_json(request: &HttpRequest) -> serde_json::Value {
    serde_json::from_slice(request.body.as_deref().expect("JSON request body"))
        .expect("request body is JSON")
}

fn expect_conversations_changed(core: &mut Core) {
    let events = core.drain_events();
    assert!(
        events
            .iter()
            .any(|event| matches!(event, Event::ConversationsChanged { .. })),
        "群管理成功必须发既有 ConversationsChanged: {events:?}"
    );
}

fn assert_protocol_error<T: std::fmt::Debug>(
    result: Result<T, CoreError>,
    expected_status: u16,
    expected_code: &str,
) {
    match result {
        Err(CoreError::Protocol {
            status,
            code,
            retryable,
            ..
        }) => {
            assert_eq!(status, expected_status);
            assert_eq!(code, expected_code);
            assert!(!retryable, "群管理 4xx 不应标记 retryable");
        }
        other => panic!("期望 Protocol {expected_status}/{expected_code}，实际 {other:?}"),
    }
}

#[test]
fn group_admin_flow_matches_wire_and_updates_single_local_state() {
    let mut h = start_registered();
    let default_settings = group_settings_value("owner_only", true);

    // 1) POST /groups
    h.transport.respond_ok(group_response(
        "g1",
        "三人小组",
        &["a13", "a14"],
        &default_settings,
        0,
    ));
    let create_patch = GroupSettingsPatch {
        user_invite_policy: Some("owner_only".to_owned()),
        agent_invite_enabled: Some(true),
    };
    let created = block_on(h.core.create_group(
        "三人小组",
        &["a13".to_owned(), "a14".to_owned()],
        Some(create_patch),
    ))
    .expect("create group");
    assert_eq!(created.conversation_id, "g1");
    assert_eq!(created.conversation_type, ConversationType::Group);
    assert_eq!(created.title, "三人小组");
    assert_eq!(created.members.len(), 3, "owner account + 2 agents");
    assert_eq!(
        created.members[0].kind,
        crate::protocol::types::MemberKind::Account
    );
    assert_eq!(created.members[0].role, MemberRole::Owner);
    assert_eq!(created.members[1].id, "a13");
    assert_eq!(created.members[1].role, MemberRole::Member);
    assert_eq!(created.settings["userInvitePolicy"], "owner_only");
    assert_eq!(created.settings["agentInviteEnabled"], true);
    assert_eq!(created.settings["maxMembers"], 50);
    assert_eq!(h.core.conversations(false, 10).unwrap().len(), 1);
    expect_conversations_changed(&mut h.core);
    let request = take_request(&h.transport);
    assert_eq!(request.method, HttpMethod::Post);
    assert_eq!(request.url, format!("{ORIGIN}/groups"));
    let body = body_json(&request);
    assert_eq!(body["name"], "三人小组");
    assert_eq!(body["agentIds"], serde_json::json!(["a13", "a14"]));
    assert_eq!(body["settings"]["userInvitePolicy"], "owner_only");
    assert_eq!(body["settings"]["agentInviteEnabled"], true);
    assert!(
        body["settings"].get("maxMembers").is_none(),
        "创建不得传 maxMembers"
    );

    // 2) PATCH /groups/{gid}
    h.transport.respond_ok(group_response(
        "g1",
        "新群名",
        &["a13", "a14"],
        &default_settings,
        0,
    ));
    let renamed = block_on(h.core.rename_group("g1", "新群名")).expect("rename");
    assert_eq!(renamed.title, "新群名");
    assert_eq!(renamed.members.len(), 3);
    expect_conversations_changed(&mut h.core);
    let request = take_request(&h.transport);
    assert_eq!(request.method, HttpMethod::Patch);
    assert_eq!(request.url, format!("{ORIGIN}/groups/g1"));
    assert_eq!(body_json(&request), serde_json::json!({"name": "新群名"}));

    // 3) PATCH /groups/{gid}/settings（返回 settings 三字段快照）
    let all_members = group_settings_value("all_members", false);
    h.transport.respond_ok(serde_json::json!({
        "ok": true,
        "settings": all_members
    }));
    let settings = block_on(h.core.update_group_settings(
        "g1",
        GroupSettingsPatch {
            user_invite_policy: Some("all_members".to_owned()),
            agent_invite_enabled: Some(false),
        },
    ))
    .expect("update settings");
    assert_eq!(settings.user_invite_policy, "all_members");
    assert!(!settings.agent_invite_enabled);
    assert_eq!(settings.max_members, 50);
    let local = h.core.db.get_conversation("g1").unwrap().unwrap();
    assert_eq!(local.settings["userInvitePolicy"], "all_members");
    assert_eq!(local.settings["agentInviteEnabled"], false);
    assert_eq!(local.settings["maxMembers"], 50);
    assert_eq!(local.members.len(), 3, "settings-only patch 不丢成员");
    expect_conversations_changed(&mut h.core);
    let request = take_request(&h.transport);
    assert_eq!(request.method, HttpMethod::Patch);
    assert_eq!(request.url, format!("{ORIGIN}/groups/g1/settings"));
    assert_eq!(
        body_json(&request),
        serde_json::json!({"userInvitePolicy": "all_members", "agentInviteEnabled": false})
    );

    // 4) POST /groups/{gid}/members
    h.transport.respond_ok(group_response(
        "g1",
        "新群名",
        &["a13", "a14", "a15"],
        &all_members,
        0,
    ));
    let added = block_on(h.core.add_group_agent("g1", "a15")).expect("add agent");
    assert_eq!(added.members.len(), 4);
    assert_eq!(added.members.last().unwrap().id, "a15");
    expect_conversations_changed(&mut h.core);
    let request = take_request(&h.transport);
    assert_eq!(request.method, HttpMethod::Post);
    assert_eq!(request.url, format!("{ORIGIN}/groups/g1/members"));
    assert_eq!(body_json(&request), serde_json::json!({"agentId": "a15"}));

    // 5) DELETE /groups/{gid}/members/{memberKind}/{memberId}
    h.transport.respond_ok(group_response(
        "g1",
        "新群名",
        &["a13", "a14"],
        &all_members,
        0,
    ));
    let removed = block_on(h.core.remove_group_member("g1", "agent", "a15")).expect("remove agent");
    assert_eq!(removed.members.len(), 3);
    assert!(removed.members.iter().all(|member| member.id != "a15"));
    expect_conversations_changed(&mut h.core);
    let request = take_request(&h.transport);
    assert_eq!(request.method, HttpMethod::Delete);
    assert_eq!(request.url, format!("{ORIGIN}/groups/g1/members/agent/a15"));
    assert!(request.body.is_none(), "DELETE 成员无 body");

    // 6) POST /groups/{gid}/dissolve：本地可见列表移除，pending 清掉
    h.transport.respond_ok(serde_json::json!({"ok": true}));
    block_on(h.core.dissolve_group("g1")).expect("dissolve");
    assert!(
        h.core
            .conversations(false, 10)
            .unwrap()
            .iter()
            .all(|conversation| conversation.conversation_id != "g1"),
        "dissolve 后本地列表不再显示"
    );
    let hidden = h.core.db.get_conversation("g1").unwrap().unwrap();
    assert!(hidden.is_hidden());
    assert!(h.core.db.window_state("g1").unwrap().unwrap().is_cleared());
    assert!(h.core.pending_warm_starts().unwrap().is_empty());
    expect_conversations_changed(&mut h.core);
    let request = take_request(&h.transport);
    assert_eq!(request.method, HttpMethod::Post);
    assert_eq!(request.url, format!("{ORIGIN}/groups/g1/dissolve"));
    assert!(request.body.is_none(), "dissolve 无 body");
    assert_eq!(h.transport.pending_responses(), 0, "mock 响应全部消费");
}

#[test]
fn group_error_envelopes_map_and_do_not_mutate_local_state() {
    let mut h = start_registered();

    h.transport
        .respond_error(400, "invalid_group_name", "群名非法");
    assert_protocol_error(
        block_on(h.core.create_group("", &[], None)),
        400,
        "invalid_group_name",
    );
    assert!(h.core.conversations(false, 10).unwrap().is_empty());
    let _ = h.core.drain_events();

    // 成功建群作为后续错误操作基线。
    let settings = group_settings_value("owner_only", true);
    h.transport.respond_ok(group_response(
        "g1",
        "原群名",
        &["a13", "a14"],
        &settings,
        0,
    ));
    block_on(h.core.create_group("原群名", &[], None)).expect("seed group");
    let _ = h.core.drain_events();
    let _ = h.transport.take_requests();

    h.transport.respond_error(403, "not_group_owner", "非群主");
    assert_protocol_error(
        block_on(h.core.rename_group("g1", "改不动")),
        403,
        "not_group_owner",
    );
    assert_eq!(
        h.core.db.get_conversation("g1").unwrap().unwrap().title,
        "原群名"
    );

    h.transport
        .respond_error(400, "invalid_request", "至少一个字段");
    assert_protocol_error(
        block_on(h.core.update_group_settings(
            "g1",
            GroupSettingsPatch {
                user_invite_policy: None,
                agent_invite_enabled: None,
            },
        )),
        400,
        "invalid_request",
    );
    assert_eq!(
        h.core.db.get_conversation("g1").unwrap().unwrap().settings["userInvitePolicy"],
        "owner_only"
    );

    h.transport
        .respond_error(403, "agent_invite_disabled", "agent 邀请关闭");
    assert_protocol_error(
        block_on(h.core.add_group_agent("g1", "a15")),
        403,
        "agent_invite_disabled",
    );
    h.transport.respond_error(409, "already_member", "已是成员");
    assert_protocol_error(
        block_on(h.core.add_group_agent("g1", "a13")),
        409,
        "already_member",
    );
    h.transport
        .respond_error(409, "member_limit_exceeded", "人数到顶");
    assert_protocol_error(
        block_on(h.core.add_group_agent("g1", "a16")),
        409,
        "member_limit_exceeded",
    );
    assert_eq!(
        h.core
            .db
            .get_conversation("g1")
            .unwrap()
            .unwrap()
            .members
            .len(),
        3
    );

    h.transport
        .respond_error(404, "group_not_found", "群不存在");
    assert_protocol_error(
        block_on(h.core.remove_group_member("g1", "agent", "a15")),
        404,
        "group_not_found",
    );

    h.transport.respond_error(403, "not_group_owner", "非群主");
    assert_protocol_error(
        block_on(h.core.dissolve_group("g1")),
        403,
        "not_group_owner",
    );
    assert_eq!(
        h.core.conversations(false, 10).unwrap().len(),
        1,
        "失败管理操作不得隐藏群"
    );

    let events = h.core.drain_events();
    assert!(
        !events
            .iter()
            .any(|event| matches!(event, Event::ConversationsChanged { .. })),
        "失败操作不得发 ConversationsChanged: {events:?}"
    );
}

#[test]
fn group_message_and_read_reuse_existing_conversation_pipeline() {
    let mut h = start_registered();
    let settings = group_settings_value("owner_only", true);
    h.transport
        .respond_ok(group_response("g1", "群", &["a13"], &settings, 0));
    block_on(h.core.create_group("群", &[], None)).expect("create group");
    let _ = h.core.drain_events();
    let _ = h.transport.take_requests();

    // 群消息走既有 SyncEvent::MessageAppended → messages/cursors/unread 路径（无 type 特判）。
    let message: crate::protocol::types::Message = serde_json::from_value(serde_json::json!({
        "messageId": "m1",
        "conversationId": "g1",
        "seq": 1,
        "sender": {"kind": "agent", "id": "a13", "name": "助手a13"},
        "text": "群里的第一条",
        "at": SERVER_TIME + 1,
        "attachments": [],
        "mentions": []
    }))
    .expect("group message dto");
    let events = h
        .core
        .apply_sync_event(crate::sync::SyncEvent::MessageAppended {
            conversation_id: "g1".to_owned(),
            message,
            replay: false,
        })
        .expect("apply group message");
    assert!(events.iter().any(|event| matches!(
        event,
        Event::MessageAppended { message, replay: false } if message.seq == 1
    )));
    let conversation = h.core.db.get_conversation("g1").unwrap().unwrap();
    assert_eq!(
        conversation.last_seq, 1,
        "既有 messages::insert 尾部高水位路径"
    );
    assert_eq!(h.core.db.message_count("g1").unwrap(), 1);
    let cursor = h.core.db.cursor("g1").unwrap().unwrap();
    assert_eq!((cursor.recv_seq, cursor.synced_seq), (1, 1));
    let page = h
        .core
        .messages_page("g1", crate::db::MessageAnchor::Latest, 50)
        .expect("existing local page");
    assert_eq!(page.messages.len(), 1);
    let _ = h.core.drain_events();

    // read 仍走既有 report_read（POST /conversations/{id}/read）。
    h.transport.respond_ok(serde_json::json!({
        "ok": true,
        "conversationId": "g1",
        "readSeq": 1,
        "lastSeq": 1,
        "unread": 0
    }));
    block_on(h.core.report_read("g1", 1)).expect("group report read");
    assert_eq!(
        h.core.db.cursor("g1").unwrap().unwrap().read_seq,
        1,
        "群已读复用既有 cursors.read_seq"
    );
    let request = take_request(&h.transport);
    assert_eq!(request.method, HttpMethod::Post);
    assert_eq!(request.url, format!("{ORIGIN}/conversations/g1/read"));
    assert_eq!(body_json(&request), serde_json::json!({"seq": 1}));
}

#[test]
fn group_dto_roundtrip_and_partial_settings_patch_serialization() {
    let settings: GroupSettings =
        serde_json::from_value(group_settings_value("all_members", false)).expect("settings dto");
    assert_eq!(settings.user_invite_policy, "all_members");
    assert!(!settings.agent_invite_enabled);
    assert_eq!(settings.max_members, 50);
    let response: GroupSettingsResponse = serde_json::from_value(serde_json::json!({
        "ok": true,
        "settings": group_settings_value("owner_only", true)
    }))
    .expect("settings response dto");
    assert!(response.ok);
    assert_eq!(response.settings.max_members, 50);

    let partial = GroupSettingsPatch {
        user_invite_policy: Some("all_members".to_owned()),
        agent_invite_enabled: None,
    };
    let value = serde_json::to_value(&partial).expect("patch serialize");
    assert_eq!(
        value,
        serde_json::json!({"userInvitePolicy": "all_members"})
    );
    let back: GroupSettingsPatch = serde_json::from_value(value).expect("patch deserialize");
    assert_eq!(back, partial);
    assert_eq!(
        serde_json::to_value(GroupSettingsPatch::default()).unwrap(),
        serde_json::json!({})
    );

    let create: CreateGroupRequest = serde_json::from_value(serde_json::json!({
        "name": "x",
        "agentIds": ["a13", "a14"],
        "settings": {"agentInviteEnabled": false}
    }))
    .expect("create request dto");
    assert_eq!(create.agent_ids, vec!["a13", "a14"]);
    assert_eq!(create.settings.unwrap().agent_invite_enabled, Some(false));
    let minimal = CreateGroupRequest {
        name: "x".to_owned(),
        agent_ids: Vec::new(),
        settings: None,
    };
    assert_eq!(
        serde_json::to_value(minimal).unwrap(),
        serde_json::json!({"name": "x"}),
        "空 agentIds/settings 可选字段不发送"
    );

    let group_response: GroupConversationResponse = serde_json::from_value(group_response(
        "g1",
        "三人小组",
        &["a13", "a14"],
        &group_settings_value("owner_only", true),
        0,
    ))
    .expect("group conversation response dto");
    assert!(group_response.ok);
    assert_eq!(group_response.group.conversation_id, "g1");
    assert_eq!(group_response.group.members.len(), 3);
    assert_eq!(group_response.group.settings.unwrap()["maxMembers"], 50);
}

#[test]
fn group_401_maps_auth_required_via_existing_net_error_exit() {
    let mut h = start_registered();
    let settings = group_settings_value("owner_only", true);
    h.transport
        .respond_ok(group_response("g1", "群", &["a13"], &settings, 0));
    block_on(h.core.create_group("群", &[], None)).expect("seed group");
    let _ = h.core.drain_events();
    let _ = h.transport.take_requests();

    h.transport
        .respond_error(401, "token_revoked", "token 已失效");
    let error = block_on(h.core.rename_group("g1", "x")).expect_err("401");
    assert!(matches!(error, CoreError::AuthRequired { .. }));
    let events = h.core.drain_events();
    assert!(
        events
            .iter()
            .any(|event| matches!(event, Event::AuthRequired { .. })),
        "401 must go through existing AuthRequired exit: {events:?}"
    );
    assert_eq!(
        h.core.db.get_conversation("g1").unwrap().unwrap().title,
        "群"
    );
}
