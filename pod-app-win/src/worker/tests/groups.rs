//! 群聊一期 worker：六个管理命令的 core 调用、事件、错误码与既有 ConversationsChanged 刷新。

use super::*;
use pod_core::net::GroupSettingsPatch;

fn member_json(kind: &str, id: &str, role: &str, name: &str) -> serde_json::Value {
    serde_json::json!({
        "kind": kind,
        "id": id,
        "role": role,
        "displayName": name,
        "avatar": "",
        "joinedAt": 1,
    })
}

fn group_json(title: &str, agent_ids: &[&str], enabled: bool) -> serde_json::Value {
    let mut members = vec![member_json("account", ACCOUNT_ID, "owner", "我")];
    for (index, id) in agent_ids.iter().enumerate() {
        members.push(member_json(
            "agent",
            id,
            "member",
            &format!("助手{}", index + 1),
        ));
    }
    serde_json::json!({
        "conversationId": "g99",
        "type": "group",
        "title": title,
        "avatar": "",
        "members": members,
        "createdAt": 1,
        "updatedAt": 1,
        "lastSeq": 0,
        "unread": 0,
        "readSeq": 0,
        "settings": {
            "userInvitePolicy": "owner_only",
            "agentInviteEnabled": enabled,
            "maxMembers": 50
        }
    })
}

fn action_of_done(events: &[WorkerEvent]) -> Option<(GroupActionKind, String, Option<String>)> {
    events.iter().find_map(|event| match event {
        WorkerEvent::GroupActionDone {
            action,
            group_id,
            agent_id,
        } => Some((*action, group_id.clone(), agent_id.clone())),
        _ => None,
    })
}

/// 六个管理命令串联：命令 → PATCH/POST/DELETE 路由/body → GroupActionDone → 既有 Conversations 快照。
#[test]
fn group_admin_commands_call_core_and_existing_conversation_snapshot_refreshes() {
    let transport = Arc::new(ScriptTransport::new());
    let mut handle = spawn_worker(Arc::clone(&transport), Duration::from_secs(2));
    login_and_sync(&handle, &transport);

    // create
    transport.respond_ok(serde_json::json!({"group": group_json("三人小组", &["a1"], true)}));
    handle
        .command(UiCommand::CreateGroup {
            name: "三人小组".to_owned(),
            agent_ids: vec!["a1".to_owned()],
        })
        .expect("创建群聊");
    let events = wait_event(&handle, Duration::from_secs(5), |event| {
        matches!(
            event,
            WorkerEvent::GroupActionDone {
                action: GroupActionKind::Create,
                ..
            }
        )
    });
    assert_eq!(
        action_of_done(&events),
        Some((GroupActionKind::Create, "g99".to_owned(), None))
    );
    let body = transport
        .json_body_for("/groups")
        .expect("POST /groups JSON");
    assert_eq!(body["name"], "三人小组");
    assert_eq!(body["agentIds"], serde_json::json!(["a1"]));
    assert!(
        body.get("settings").is_none(),
        "创建弹窗默认不发 settings 补丁：{body}"
    );

    let events = wait_event(&handle, Duration::from_secs(5), |event| match event {
        WorkerEvent::Conversations(list) => list
            .iter()
            .any(|snapshot| snapshot.view.id == view::view_id("g99")),
        _ => false,
    });
    let snapshot = events
        .iter()
        .find_map(|event| match event {
            WorkerEvent::Conversations(list) => list
                .iter()
                .find(|snapshot| snapshot.view.id == view::view_id("g99"))
                .cloned(),
            _ => None,
        })
        .expect("Conversations 快照应含群聊");
    assert_eq!(snapshot.view.kind, crate::demo::ConversationKind::Group);
    assert_eq!(snapshot.view.title, "三人小组");
    assert_eq!(
        snapshot.view.members.len(),
        2,
        "members 来自 Conversation.members 单一来源"
    );
    assert_eq!(
        snapshot.view.settings.as_ref().map(|s| s.max_members),
        Some(50)
    );

    // rename
    transport.respond_ok(serde_json::json!({"group": group_json("新群名", &["a1"], true)}));
    handle
        .command(UiCommand::RenameGroup {
            group_id: "g99".to_owned(),
            name: "新群名".to_owned(),
        })
        .expect("改名");
    let events = wait_event(&handle, Duration::from_secs(5), |event| {
        matches!(
            event,
            WorkerEvent::GroupActionDone {
                action: GroupActionKind::Rename,
                ..
            }
        )
    });
    assert_eq!(action_of_done(&events).map(|v| v.1), Some("g99".to_owned()));
    let body = transport
        .json_body_for("/groups/g99")
        .expect("PATCH /groups/g99 JSON");
    assert_eq!(body["name"], "新群名");

    // settings：只上送改动的 agentInviteEnabled；userInvitePolicy 不动。
    transport.respond_ok(serde_json::json!({"settings": {
        "userInvitePolicy": "owner_only",
        "agentInviteEnabled": false,
        "maxMembers": 50
    }}));
    handle
        .command(UiCommand::UpdateGroupSettings {
            group_id: "g99".to_owned(),
            patch: GroupSettingsPatch {
                user_invite_policy: None,
                agent_invite_enabled: Some(false),
            },
        })
        .expect("改设置");
    let _ = wait_event(&handle, Duration::from_secs(5), |event| {
        matches!(
            event,
            WorkerEvent::GroupActionDone {
                action: GroupActionKind::UpdateSettings,
                ..
            }
        )
    });
    let body = transport
        .json_body_for("/groups/g99/settings")
        .expect("PATCH settings JSON");
    assert_eq!(body["agentInviteEnabled"], false);
    assert!(body.get("userInvitePolicy").is_none());
    assert!(body.get("maxMembers").is_none());

    // add own agent
    transport.respond_ok(serde_json::json!({"group": group_json("新群名", &["a1", "a2"], false)}));
    handle
        .command(UiCommand::AddGroupAgent {
            group_id: "g99".to_owned(),
            agent_id: "a2".to_owned(),
        })
        .expect("邀请 agent");
    let events = wait_event(&handle, Duration::from_secs(5), |event| {
        matches!(
            event,
            WorkerEvent::GroupActionDone {
                action: GroupActionKind::AddAgent,
                ..
            }
        )
    });
    assert_eq!(
        action_of_done(&events).map(|v| v.2),
        Some(Some("a2".to_owned()))
    );
    assert_eq!(
        transport
            .json_body_for("/groups/g99/members")
            .expect("POST members JSON")["agentId"],
        "a2"
    );

    // remove agent → DELETE /groups/g99/members/agent/a2
    transport.respond_ok(serde_json::json!({"group": group_json("新群名", &["a1"], false)}));
    handle
        .command(UiCommand::RemoveGroupMember {
            group_id: "g99".to_owned(),
            member_kind: "agent".to_owned(),
            member_id: "a2".to_owned(),
        })
        .expect("移除 agent");
    let events = wait_event(&handle, Duration::from_secs(5), |event| {
        matches!(
            event,
            WorkerEvent::GroupActionDone {
                action: GroupActionKind::RemoveMember,
                ..
            }
        )
    });
    assert_eq!(
        action_of_done(&events).map(|v| v.2),
        Some(Some("a2".to_owned()))
    );
    let urls = transport.urls();
    assert!(
        urls.iter()
            .any(|url| url.ends_with("/groups/g99/members/agent/a2")),
        "{urls:?}"
    );
    let methods = transport.methods();
    assert!(
        methods.contains(&HttpMethod::Delete),
        "移除成员必须是 DELETE：{methods:?}"
    );

    // dissolve
    transport.respond_ok(serde_json::json!({}));
    handle
        .command(UiCommand::DissolveGroup {
            group_id: "g99".to_owned(),
        })
        .expect("解散群聊");
    let events = wait_event(&handle, Duration::from_secs(5), |event| {
        matches!(
            event,
            WorkerEvent::GroupActionDone {
                action: GroupActionKind::Dissolve,
                ..
            }
        )
    });
    assert_eq!(action_of_done(&events).map(|v| v.1), Some("g99".to_owned()));
    let _ = wait_event(&handle, Duration::from_secs(5), |event| match event {
        WorkerEvent::Conversations(list) => list
            .iter()
            .all(|snapshot| snapshot.view.id != view::view_id("g99")),
        _ => false,
    });
    let _ = handle.shutdown();
}

/// 服务端权限/业务错误原样进入 GroupActionFailed（含 code + 中文 message），不改本地状态。
#[test]
fn group_action_failure_preserves_server_code_and_does_not_emit_done() {
    let transport = Arc::new(ScriptTransport::new());
    let mut handle = spawn_worker(Arc::clone(&transport), Duration::from_secs(2));
    login_and_sync(&handle, &transport);
    transport.respond_error(403, "not_group_owner", "只有群主可以修改");
    handle
        .command(UiCommand::RenameGroup {
            group_id: "g99".to_owned(),
            name: "新群名".to_owned(),
        })
        .expect("改名");
    let events = wait_event(&handle, Duration::from_secs(5), |event| {
        matches!(
            event,
            WorkerEvent::GroupActionFailed {
                action: GroupActionKind::Rename,
                ..
            }
        )
    });
    let (group_id, error) = events
        .iter()
        .find_map(|event| match event {
            WorkerEvent::GroupActionFailed {
                group_id, error, ..
            } => Some((group_id.clone(), error.clone())),
            _ => None,
        })
        .expect("GroupActionFailed");
    assert_eq!(group_id, "g99");
    assert!(error.contains("修改群名失败"), "{error}");
    assert!(error.contains("not_group_owner"), "{error}");
    assert!(error.contains("只有群主可以修改"), "{error}");
    assert!(
        !events
            .iter()
            .any(|event| matches!(event, WorkerEvent::GroupActionDone { .. }))
    );
    let _ = handle.shutdown();
}

/// 创建时服务端 403 agent_invite_disabled 等错误同样走失败事件（不自行判断开关）。
#[test]
fn create_group_invalid_name_error_is_returned_with_server_code() {
    let transport = Arc::new(ScriptTransport::new());
    let mut handle = spawn_worker(Arc::clone(&transport), Duration::from_secs(2));
    login_and_sync(&handle, &transport);
    transport.respond_error(400, "invalid_group_name", "群名不合法");
    handle
        .command(UiCommand::CreateGroup {
            name: " ".to_owned(),
            agent_ids: Vec::new(),
        })
        .expect("创建群聊");
    let events = wait_event(&handle, Duration::from_secs(5), |event| {
        matches!(
            event,
            WorkerEvent::GroupActionFailed {
                action: GroupActionKind::Create,
                ..
            }
        )
    });
    assert!(events.iter().any(|event| matches!(
        event,
        WorkerEvent::GroupActionFailed { error, .. }
            if error.contains("invalid_group_name") && error.contains("群名不合法")
    )));
    let _ = handle.shutdown();
}

/// 联系人页群聊栏：快照包含隐藏群；`OpenGroupConversation` 恢复显示并推快照再发事件；
/// 解散后 `ContactGroups` 不再包含已解散群（不靠 hidden 字段误判活跃）。
#[test]
fn contact_groups_snapshot_includes_hidden_then_excludes_dissolved_and_open_unhides() {
    let transport = Arc::new(ScriptTransport::new());
    let (mut worker, rx) = manual_worker(Arc::clone(&transport));
    login_worker(&mut worker, &transport, &rx);

    transport.respond_ok(serde_json::json!({"group": group_json("三人小组", &["a1"], true)}));
    worker.handle_create_group("三人小组".to_owned(), vec!["a1".to_owned()]);
    worker.pump_core_events();
    let events = drain_events(&rx);
    let contacts = events
        .iter()
        .find_map(|event| match event {
            WorkerEvent::ContactGroups(list) => Some(list),
            _ => None,
        })
        .expect("create 后应推 ContactGroups");
    assert_eq!(
        contacts.len(),
        1,
        "登录响应 active groups 为空 + 新建群即时加入"
    );
    let snapshot = &contacts[0];
    assert_eq!(snapshot.protocol_id, "g99");
    assert!(!snapshot.hidden, "新建群未隐藏");
    assert_eq!(snapshot.view.title, "三人小组");
    assert_eq!(snapshot.view.members.len(), 2);
    assert_eq!(
        snapshot.view.settings.as_ref().map(|s| s.max_members),
        Some(50)
    );

    // 隐藏会话：可见 Conversations 不再含该群，但联系人群聊栏仍含它并标 hidden。
    worker.handle_hide_conversation(view::view_id("g99"), "g99".to_owned(), 100);
    worker.pump_core_events();
    let events = drain_events(&rx);
    let visible = events.iter().find_map(|event| match event {
        WorkerEvent::Conversations(list) => Some(list),
        _ => None,
    });
    assert!(
        visible.is_some_and(|list| list.iter().all(|s| s.protocol_id != "g99")),
        "隐藏后主会话列表不含 g99"
    );
    let hidden_contacts = events
        .iter()
        .rev()
        .find_map(|event| match event {
            WorkerEvent::ContactGroups(list) => Some(list),
            _ => None,
        })
        .expect("hide 后应推 ContactGroups");
    assert_eq!(hidden_contacts.len(), 1);
    assert!(
        hidden_contacts[0].hidden,
        "ContactGroups 仍包含隐藏群并标 hidden"
    );
    assert_eq!(hidden_contacts[0].view.title, "三人小组");

    // 点隐藏群行：unhide → 先推可见会话/联系人群聊快照 → 再发 GroupConversation。
    worker.handle_open_group_conversation("g99");
    let events = drain_events(&rx);
    let visible_idx = events
        .iter()
        .position(|event| matches!(event, WorkerEvent::Conversations(list) if list.iter().any(|s| s.protocol_id == "g99")))
        .expect("open 后 Conversations 应含 g99（恢复显示）");
    let group_event_idx = events
        .iter()
        .position(|event| matches!(event, WorkerEvent::GroupConversation { protocol_id, result } if protocol_id == "g99" && result.is_ok()))
        .expect("GroupConversation Ok");
    assert!(visible_idx < group_event_idx, "先有快照再通知 UI 选中");
    let open_contacts = events
        .iter()
        .find_map(|event| match event {
            WorkerEvent::ContactGroups(list) => Some(list),
            _ => None,
        })
        .expect("open 后 ContactGroups");
    assert!(
        open_contacts
            .iter()
            .any(|s| s.protocol_id == "g99" && !s.hidden)
    );

    // 解散：core 本地只置 hidden（不是删除），但 active 集合即时剔除 → 群聊栏移除。
    transport.respond_ok(serde_json::json!({}));
    worker.handle_dissolve_group("g99".to_owned());
    worker.pump_core_events();
    let events = drain_events(&rx);
    let after = events
        .iter()
        .rev()
        .find_map(|event| match event {
            WorkerEvent::ContactGroups(list) => Some(list),
            _ => None,
        })
        .expect("dissolve 后仍有 ContactGroups 快照（空列表清除 UI）");
    assert!(
        after.iter().all(|s| s.protocol_id != "g99"),
        "已解散群不得留在群聊栏"
    );
}

fn group_quote_send_json(
    message_id: &str,
    seq: i64,
    text: &str,
    reply: Option<(&str, i64)>,
) -> serde_json::Value {
    let mut message = serde_json::json!({
        "messageId": message_id,
        "conversationId": "g99",
        "seq": seq,
        "sender": {"kind": "account", "id": ACCOUNT_ID, "name": "阿岚"},
        "text": text,
        "at": 1_766_580_000_000_i64 + seq,
        "attachments": [],
        "mentions": []
    });
    if let Some((target_id, target_seq)) = reply {
        message["replyTo"] = serde_json::json!({"messageId": target_id, "seq": target_seq});
    }
    serde_json::json!({"duplicate": false, "message": message})
}

/// task-124：群聊 quote 全流程的后半段（core/worker）：群内先发自己的原文，再带
/// reply_to_message_id 发引用回复 → 乐观行/结算行双字段、is_mine→author「我」、群会话
/// quote_preview 的 sender/time/summary 均正确；群与 DM 共用发送/引用路径，无群专用遗漏。
#[test]
fn group_quote_reply_send_roundtrip_and_own_message_author_is_me() {
    use pod_core::db::MessageState;
    use pod_core::runtime::Event;

    let transport = Arc::new(ScriptTransport::new());
    let handle = spawn_worker(Arc::clone(&transport), Duration::from_secs(2));
    login_and_sync(&handle, &transport);

    transport.respond_ok(serde_json::json!({
        "group": group_json("引用回归群", &["a1"], true)
    }));
    handle
        .command(UiCommand::CreateGroup {
            name: "引用回归群".to_owned(),
            agent_ids: vec!["a1".to_owned()],
        })
        .expect("创建群聊");
    let _ = wait_event(&handle, Duration::from_secs(5), |event| {
        matches!(
            event,
            WorkerEvent::GroupActionDone {
                action: GroupActionKind::Create,
                ..
            }
        )
    });
    let _ = wait_event(&handle, Duration::from_secs(5), |event| match event {
        WorkerEvent::Conversations(list) => list
            .iter()
            .any(|snapshot| snapshot.view.id == view::view_id("g99")),
        _ => false,
    });

    // 群内自己的原文：正常发送并确认 is_mine→我。
    transport.respond_ok(group_quote_send_json("gm1", 1, "群里的原文", None));
    handle
        .command(UiCommand::Send {
            view_id: view::view_id("g99"),
            protocol_id: "g99".to_owned(),
            text: "群里的原文".to_owned(),
            client_msg_id: "cm-group-target".to_owned(),
            at_ms: 1_766_580_000_000,
            reply_to_message_id: None,
        })
        .expect("入队群目标发送");
    let target_events = wait_event(&handle, Duration::from_secs(5), |event| {
        matches!(
            event,
            WorkerEvent::SendSettled { client_msg_id, .. }
                if client_msg_id == "cm-group-target"
        )
    });
    let target = target_events
        .iter()
        .find_map(|event| match event {
            WorkerEvent::Core(inner) => inner.iter().find_map(|inner| match inner {
                Event::MessageUpdated { message, .. }
                    if message.message_id.as_deref() == Some("gm1")
                        && message.state == MessageState::Synced =>
                {
                    Some((**message).clone())
                }
                _ => None,
            }),
            _ => None,
        })
        .expect("群的原文应已结算");
    assert!(target.is_mine);
    assert_eq!(target.conversation_id, "g99");
    assert_eq!(crate::view::message(&target).author, "我");

    // 群内引用回复：reply_to_message_id 走 core local resolver → optimistic/settled pointer。
    transport.respond_ok(group_quote_send_json(
        "gm2",
        2,
        "群里的引用回复",
        Some(("gm1", 1)),
    ));
    handle
        .command(UiCommand::Send {
            view_id: view::view_id("g99"),
            protocol_id: "g99".to_owned(),
            text: "群里的引用回复".to_owned(),
            client_msg_id: "cm-group-reply".to_owned(),
            at_ms: 1_766_580_001_000,
            reply_to_message_id: Some("gm1".to_owned()),
        })
        .expect("入队群引用发送");
    let reply_events = wait_event(&handle, Duration::from_secs(5), |event| {
        matches!(
            event,
            WorkerEvent::SendSettled { client_msg_id, .. }
                if client_msg_id == "cm-group-reply"
        )
    });
    let optimistic = reply_events
        .iter()
        .find_map(|event| match event {
            WorkerEvent::Core(inner) => inner.iter().find_map(|inner| match inner {
                Event::MessageAppended { message, .. }
                    if message.client_msg_id.as_deref() == Some("cm-group-reply") =>
                {
                    Some((**message).clone())
                }
                _ => None,
            }),
            _ => None,
        })
        .expect("群引用发送的乐观行");
    assert!(optimistic.is_mine);
    assert_eq!(optimistic.reply_to_id.as_deref(), Some("gm1"));
    assert_eq!(optimistic.reply_to_seq, Some(1));
    let settled_reply = reply_events
        .iter()
        .find_map(|event| match event {
            WorkerEvent::Core(inner) => inner.iter().find_map(|inner| match inner {
                Event::MessageUpdated { message, .. }
                    if message.message_id.as_deref() == Some("gm2")
                        && message.state == MessageState::Synced =>
                {
                    Some((**message).clone())
                }
                _ => None,
            }),
            _ => None,
        })
        .expect("群引用回复应已结算");
    assert_eq!(settled_reply.conversation_id, "g99");
    assert_eq!(settled_reply.is_mine, optimistic.is_mine);
    assert_eq!(settled_reply.reply_to_id.as_deref(), Some("gm1"));
    assert_eq!(settled_reply.reply_to_seq, Some(1));
    assert_eq!(crate::view::message(&settled_reply).author, "我");

    // 群 id 下 enrich_quotes 解析：引用块 sender 必须是自己「我」，不是「对方」。
    let mut window = vec![
        crate::view::message(&target),
        crate::view::message(&settled_reply),
    ];
    crate::quote::enrich_quotes(
        &mut window,
        view::view_id("g99"),
        &std::collections::HashMap::new(),
    );
    let preview = window[1]
        .quote_preview
        .as_ref()
        .expect("群引用回复应有 quote_preview");
    assert!(preview.available, "自己消息引用应可用：{preview:?}");
    assert_eq!(preview.sender, "我", "自己消息的 quote sender 必须是「我」");
    assert!(preview.summary.contains("群里的原文"));
}
