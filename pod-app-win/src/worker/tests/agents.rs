//! agent 列表 / 新建 / 更新 / 失败码测试。

use super::*;

/// 联系人页链路（1.0.0 UI-A）：`RefreshAgents` → `Agents` 快照；
/// `OpenAgentConversation` → 先推会话快照、再推 `AgentConversation(Ok(c1))`。
#[test]
fn agents_refresh_and_open_dm_agent_conversation() {
    let transport = Arc::new(ScriptTransport::new());
    let handle = spawn_worker(Arc::clone(&transport), Duration::from_secs(2));
    login_and_sync(&handle, &transport);

    // GET /agents：一个已接入且在线、但本地还没有 dm_agent 会话的 agent。
    transport.respond_ok(serde_json::json!({
        "agents": [{
            "agentId": "a1",
            "ownerAccountId": ACCOUNT_ID,
            "name": "Pod 助手",
            "avatar": "🤖",
            "visibility": "private",
            "online": true,
            "attachment": {"harnessId": "h1", "status": "attached", "attachedAt": 1}
        }]
    }));
    handle
        .command(UiCommand::RefreshAgents)
        .expect("入队刷新 agent");
    let events = wait_event(&handle, Duration::from_secs(5), |event| {
        matches!(event, WorkerEvent::Agents(_))
    });
    let agents = events
        .iter()
        .find_map(|event| match event {
            WorkerEvent::Agents(agents) => Some(agents.clone()),
            _ => None,
        })
        .expect("应收到 Agents 快照");
    assert_eq!(agents.len(), 1);
    assert_eq!(agents[0].agent_id, "a1");
    assert_eq!(agents[0].name, "Pod 助手");
    assert!(
        agents[0].is_attached(),
        "attachment.status=attached + 服务端 online"
    );
    assert_eq!(
        agents[0].conversation_id, None,
        "本地无成员含 a1 的 dm_agent 会话 → 不臆造会话 id"
    );
    assert!(
        transport.urls().iter().any(|url| url.ends_with("/agents")),
        "应发起 GET /agents：{:?}",
        transport.urls()
    );

    // POST /conversations：服务端返回（幂等命中）dm_agent 会话 c1。
    transport.respond_ok(serde_json::json!({
        "created": false,
        "conversation": {
            "conversationId": "c1",
            "type": "dm_agent",
            "title": "Pod 助手",
            "members": [
                {"kind": "account", "id": ACCOUNT_ID, "role": "owner", "displayName": "我"},
                {"kind": "agent", "id": "a1", "role": "member", "displayName": "Pod 助手"}
            ],
            "lastSeq": 0,
            "updatedAt": 1_766_580_000_000_i64
        }
    }));
    handle
        .command(UiCommand::OpenAgentConversation {
            agent_id: "a1".to_owned(),
        })
        .expect("入队打开会话");
    let events = wait_event(&handle, Duration::from_secs(5), |event| {
        matches!(event, WorkerEvent::AgentConversation { .. })
    });
    let opened = events.iter().find_map(|event| match event {
        WorkerEvent::AgentConversation { agent_id, result } => {
            Some((agent_id.clone(), result.clone()))
        }
        _ => None,
    });
    assert_eq!(
        opened,
        Some(("a1".to_owned(), Ok("c1".to_owned()))),
        "打开 agent 会话应返回 c1"
    );
    // 顺序：会话快照必须先到（UI 收到 AgentConversation 时就能选中该会话）。
    assert!(
            events
                .iter()
                .any(|event| matches!(event, WorkerEvent::Conversations(rows) if rows.iter().any(|row| row.protocol_id == "c1"))),
            "打开会话前应先推含 c1 的会话快照：{events:?}"
        );
    assert!(
        transport
            .urls()
            .iter()
            .any(|url| url.ends_with("/conversations")),
        "应发起 POST /conversations：{:?}",
        transport.urls()
    );
    assert_eq!(transport.pending(), 0, "脚本响应应全部消费");
}

/// 新建 agent 链路（1.0.0-rc2）：`CreateAgent` → `AgentCreated` → 自动刷新 `Agents`。
#[test]
fn create_agent_emits_created_then_refreshes_agent_list() {
    let transport = Arc::new(ScriptTransport::new());
    let handle = spawn_worker(Arc::clone(&transport), Duration::from_secs(2));
    login_and_sync(&handle, &transport);

    // POST /agents：新 agent（attachment=null → 未接入）。
    transport.respond_ok(serde_json::json!({
        "ok": true,
        "agent": {
            "agentId": "a2",
            "ownerAccountId": ACCOUNT_ID,
            "name": "我的助手",
            "avatar": "",
            "visibility": "private",
            "createdAt": 1_766_580_000_000_i64,
            "deletedAt": null,
            "online": false,
            "attachment": null
        }
    }));
    // worker 随后自动 GET /agents：列表里出现已创建 agent。
    transport.respond_ok(serde_json::json!({
        "agents": [{
            "agentId": "a2",
            "ownerAccountId": ACCOUNT_ID,
            "name": "我的助手",
            "avatar": "",
            "visibility": "private",
            "online": false,
            "attachment": null
        }]
    }));
    handle
        .command(UiCommand::CreateAgent {
            name: "  我的助手  ".to_owned(),
            visibility: Some("private".to_owned()),
        })
        .expect("入队新建 agent");
    let events = wait_event(&handle, Duration::from_secs(5), |event| {
        matches!(event, WorkerEvent::AgentCreated(_))
    });
    let created = events
        .iter()
        .find_map(|event| match event {
            WorkerEvent::AgentCreated(agent) => Some(agent.clone()),
            _ => None,
        })
        .expect("应收到 AgentCreated");
    assert_eq!(created.agent_id, "a2");
    assert_eq!(created.name, "我的助手", "名字由 core trim 后创建");
    assert!(
        !created.is_attached(),
        "新建 agent 未接入：UI 提示等待桥接 attach"
    );

    // 之后必须自动刷新列表（同一批事件里已含新快照，或等到下一条 Agents）。
    let events = wait_event(
        &handle,
        Duration::from_secs(5),
        |event| matches!(event, WorkerEvent::Agents(agents) if agents.iter().any(|agent| agent.agent_id == "a2")),
    );
    assert!(
        events.iter().any(|event| matches!(
            event,
            WorkerEvent::Agents(agents) if agents.len() == 1 && agents[0].agent_id == "a2"
        )),
        "创建后应推新的 Agents 快照：{events:?}"
    );
    let urls = transport.urls();
    assert_eq!(
        urls.iter().filter(|url| url.ends_with("/agents")).count(),
        2,
        "创建应发 1 次 POST /agents + 自动刷新 1 次 GET /agents：{urls:?}"
    );
    assert_eq!(transport.pending(), 0, "脚本响应应全部消费");
}

/// 新建 agent 失败：把服务端错误码/文案带回 UI（R1 弹窗错误条）。
#[test]
fn create_agent_failure_reports_server_code() {
    let transport = Arc::new(ScriptTransport::new());
    let handle = spawn_worker(Arc::clone(&transport), Duration::from_secs(2));
    login_and_sync(&handle, &transport);

    transport.respond_error(409, "agent_limit_reached", "agent 数量已达上限");
    handle
        .command(UiCommand::CreateAgent {
            name: "我的助手".to_owned(),
            visibility: None,
        })
        .expect("入队新建 agent");
    let events = wait_event(&handle, Duration::from_secs(5), |event| {
        matches!(event, WorkerEvent::AgentCreateFailed(_))
    });
    let error = events
        .iter()
        .find_map(|event| match event {
            WorkerEvent::AgentCreateFailed(error) => Some(error.clone()),
            _ => None,
        })
        .expect("应收到 AgentCreateFailed");
    assert!(
        error.contains("agent_limit_reached"),
        "失败文案必须带服务端错误码：{error}"
    );
    assert!(
        error.contains("上限") || error.contains("已达"),
        "失败文案应可操作：{error}"
    );
    // 失败不触发列表刷新（只剩创建请求的脚本被消费，无残留响应）。
    assert_eq!(transport.pending(), 0, "脚本响应应全部消费");
}

/// 编辑 agent 链路（1.0.0-rc3）：`UpdateAgent` → `AgentUpdated` → 自动刷新 `Agents`。
#[test]
fn update_agent_emits_updated_then_refreshes_agent_list() {
    let transport = Arc::new(ScriptTransport::new());
    let handle = spawn_worker(Arc::clone(&transport), Duration::from_secs(2));
    login_and_sync(&handle, &transport);

    // PATCH /agents/a1：服务端返回改名后的 agent（已接入且在线）。
    transport.respond_ok(serde_json::json!({
        "ok": true,
        "agent": {
            "agentId": "a1",
            "ownerAccountId": ACCOUNT_ID,
            "name": "新名字",
            "avatar": "",
            "visibility": "private",
            "createdAt": 1_766_580_000_000_i64,
            "deletedAt": null,
            "online": true,
            "attachment": {"harnessId": "h1", "status": "attached", "attachedAt": 1}
        }
    }));
    // 随后自动 GET /agents：列表里是改名后的行。
    transport.respond_ok(serde_json::json!({
        "agents": [{
            "agentId": "a1",
            "ownerAccountId": ACCOUNT_ID,
            "name": "新名字",
            "avatar": "",
            "visibility": "private",
            "online": true,
            "attachment": {"harnessId": "h1", "status": "attached", "attachedAt": 1}
        }]
    }));
    handle
        .command(UiCommand::UpdateAgent {
            agent_id: "a1".to_owned(),
            name: "  新名字  ".to_owned(),
            avatar: None,
            visibility: None,
        })
        .expect("入队编辑 agent");
    let events = wait_event(&handle, Duration::from_secs(5), |event| {
        matches!(event, WorkerEvent::AgentUpdated(_))
    });
    let updated = events
        .iter()
        .find_map(|event| match event {
            WorkerEvent::AgentUpdated(agent) => Some(agent.clone()),
            _ => None,
        })
        .expect("应收到 AgentUpdated");
    assert_eq!(updated.agent_id, "a1");
    assert_eq!(updated.name, "新名字", "名字由 core trim 后上送");
    assert!(updated.is_attached(), "attachment 由服务端确认");

    let events = wait_event(
        &handle,
        Duration::from_secs(5),
        |event| matches!(event, WorkerEvent::Agents(agents) if agents.iter().any(|agent| agent.name == "新名字")),
    );
    assert!(
        events.iter().any(|event| matches!(
            event,
            WorkerEvent::Agents(agents)
                if agents.len() == 1
                    && agents[0].agent_id == "a1"
                    && agents[0].name == "新名字"
        )),
        "编辑后应推新的 Agents 快照：{events:?}"
    );
    let urls = transport.urls();
    assert!(
        urls.iter().any(|url| url.ends_with("/agents/a1")),
        "应发 PATCH /agents/a1：{urls:?}"
    );
    assert_eq!(
        urls.iter().filter(|url| url.ends_with("/agents")).count(),
        1,
        "编辑成功后再拉一次 GET /agents：{urls:?}"
    );
    assert_eq!(transport.pending(), 0, "脚本响应应全部消费");
}

/// 编辑 agent 失败：把服务端错误码/文案带回 UI；空名字本地失败不联网。
#[test]
fn update_agent_failure_reports_server_code() {
    let transport = Arc::new(ScriptTransport::new());
    let handle = spawn_worker(Arc::clone(&transport), Duration::from_secs(2));
    login_and_sync(&handle, &transport);
    let requests_before = transport.urls().len();

    transport.respond_error(403, "forbidden_owner", "只有 owner 能修改该 agent");
    handle
        .command(UiCommand::UpdateAgent {
            agent_id: "a1".to_owned(),
            name: "新名字".to_owned(),
            avatar: None,
            visibility: Some("private".to_owned()),
        })
        .expect("入队编辑 agent");
    let events = wait_event(&handle, Duration::from_secs(5), |event| {
        matches!(event, WorkerEvent::AgentUpdateFailed { .. })
    });
    let (agent_id, error) = events
        .iter()
        .find_map(|event| match event {
            WorkerEvent::AgentUpdateFailed { agent_id, error } => {
                Some((agent_id.clone(), error.clone()))
            }
            _ => None,
        })
        .expect("应收到 AgentUpdateFailed");
    assert_eq!(agent_id, "a1", "失败事件必须带 agent_id 供弹窗定位");
    assert!(
        error.contains("forbidden_owner"),
        "失败文案必须带服务端错误码：{error}"
    );
    assert!(error.contains("owner"), "失败文案应可操作：{error}");
    assert!(
        !error.contains("保存 agent 失败：网络"),
        "403 是业务错误，不是网络错误：{error}"
    );

    // 空名字：worker 本地失败，不浪费网络往返。
    let urls_after_403 = transport.urls();
    handle
        .command(UiCommand::UpdateAgent {
            agent_id: "a1".to_owned(),
            name: "   ".to_owned(),
            avatar: None,
            visibility: None,
        })
        .expect("入队空名字编辑");
    let events = wait_event(&handle, Duration::from_secs(5), |event| {
        matches!(
            event,
            WorkerEvent::AgentUpdateFailed { error, .. } if error.contains("invalid_agent_name")
        )
    });
    assert!(
        events.iter().any(|event| matches!(
            event,
            WorkerEvent::AgentUpdateFailed { error, .. } if error.contains("invalid_agent_name")
        )),
        "空名字必须映射为 invalid_agent_name：{events:?}"
    );
    assert_eq!(
        transport.urls().len(),
        urls_after_403.len(),
        "空名字本地失败不得联网"
    );
    // 失败不触发列表刷新（login 后只有本测试的 PATCH 请求）。
    assert!(
        !transport
            .urls()
            .iter()
            .skip(requests_before)
            .any(|url| url.ends_with("/agents")),
        "失败不应触发 GET /agents：{:?}",
        transport.urls()
    );
    assert_eq!(transport.pending(), 0, "脚本响应应全部消费");
}

/// 删除联系人（M4 §3.2）：`DeleteAgent` → `DELETE /agents/a1` → `AgentDeleted` → 自动刷新
/// `Agents` 快照；**不** detach（无额外请求）、不删会话/历史（删除后不再推 Conversations）。
#[test]
fn delete_agent_emits_deleted_then_refreshes_agents_without_detach_or_conversation_changes() {
    let transport = Arc::new(ScriptTransport::new());
    let handle = spawn_worker(Arc::clone(&transport), Duration::from_secs(2));
    login_and_sync(&handle, &transport);
    // 登录收尾可能还会推一次会话快照（与删除无关）：先等它落定并排空，后续事件才都归属本命令。
    thread::sleep(Duration::from_millis(30));
    let _ = drain_handle_events(&handle);
    let base = transport.urls().len();
    let methods_base = transport.methods().len();

    // DELETE /agents/a1 成功（2xx 即成功），随后自动 GET /agents 返回已不含 a1 的列表。
    transport.respond_ok(serde_json::json!({"ok": true}));
    transport.respond_ok(serde_json::json!({"agents": []}));

    handle
        .command(UiCommand::DeleteAgent {
            agent_id: "a1".to_owned(),
        })
        .expect("入队删除联系人");
    let events = wait_event(&handle, Duration::from_secs(5), |event| {
        matches!(event, WorkerEvent::Agents(_))
    });
    let deleted = events
        .iter()
        .position(
            |event| matches!(event, WorkerEvent::AgentDeleted { agent_id } if agent_id == "a1"),
        )
        .unwrap_or_else(|| panic!("成功应推 AgentDeleted{{agent_id:\"a1\"}}：{events:?}"));
    let agents = events
        .iter()
        .position(|event| matches!(event, WorkerEvent::Agents(_)))
        .expect("随后应推新的 Agents 快照");
    assert!(
        deleted < agents,
        "顺序应为 AgentDeleted → Agents 快照：{events:?}"
    );
    let snapshot = events
        .iter()
        .find_map(|event| match event {
            WorkerEvent::Agents(agents) => Some(agents.clone()),
            _ => None,
        })
        .expect("应有 Agents 快照");
    assert!(snapshot.is_empty(), "刷新后列表应以服务端为准（a1 已消失）");
    assert!(
        !events
            .iter()
            .any(|event| matches!(event, WorkerEvent::AgentDeleteFailed { .. })),
        "成功不应发 AgentDeleteFailed：{events:?}"
    );
    assert!(
        !events
            .iter()
            .skip(deleted)
            .any(|event| matches!(event, WorkerEvent::Conversations(_))),
        "删除联系人不得删除/改写本地会话（AgentDeleted 之后不得再推 Conversations 快照）：{events:?}"
    );
    assert!(
        !events
            .iter()
            .any(|event| matches!(event, WorkerEvent::AgentConversation { .. })),
        "删除联系人不得触发会话创建/切换：{events:?}"
    );

    // 只发 DELETE /agents/a1 + GET /agents；没有 detach、没有会话/消息删除请求。
    let urls = transport.urls();
    let new_urls: Vec<&String> = urls.iter().skip(base).collect();
    assert_eq!(
        new_urls.len(),
        2,
        "删除联系人只应发 DELETE /agents/a1 与一次 GET /agents（不 detach）：{new_urls:?}"
    );
    assert!(
        new_urls[0].ends_with("/agents/a1"),
        "应 DELETE /agents/a1：{new_urls:?}"
    );
    assert!(
        new_urls[1].ends_with("/agents"),
        "随后 GET /agents 刷新：{new_urls:?}"
    );
    let methods = transport.methods();
    assert_eq!(methods[methods_base], HttpMethod::Delete);
    assert_eq!(methods[methods_base + 1], HttpMethod::Get);
    assert_eq!(transport.pending(), 0, "脚本响应应全部消费");
}

/// 删除联系人失败：403 `forbidden_owner` / 404 `agent_not_found` → 带 `agent_id` 的可读
/// `AgentDeleteFailed`；不触发列表刷新，不联网重试。
#[test]
fn delete_agent_failure_maps_forbidden_owner_and_agent_not_found() {
    let transport = Arc::new(ScriptTransport::new());
    let handle = spawn_worker(Arc::clone(&transport), Duration::from_secs(2));
    login_and_sync(&handle, &transport);
    let base = transport.urls().len();

    let cases: [(u16, &str, &str, &[&str]); 2] = [
        (
            403,
            "forbidden_owner",
            "只有 owner 能删除该 agent",
            &["forbidden_owner", "owner"],
        ),
        (
            404,
            "agent_not_found",
            "agent 不存在或已删除",
            &["agent_not_found", "不存在"],
        ),
    ];
    for (index, (status, code, message, needles)) in cases.into_iter().enumerate() {
        let before = transport.urls().len();
        transport.respond_error(status, code, message);
        handle
            .command(UiCommand::DeleteAgent {
                agent_id: "a1".to_owned(),
            })
            .expect("入队删除联系人");
        let events = wait_event(&handle, Duration::from_secs(5), |event| {
            matches!(event, WorkerEvent::AgentDeleteFailed { .. })
        });
        let (agent_id, error) = events
            .iter()
            .rev()
            .find_map(|event| match event {
                WorkerEvent::AgentDeleteFailed { agent_id, error } => {
                    Some((agent_id.clone(), error.clone()))
                }
                _ => None,
            })
            .unwrap_or_else(|| panic!("第 {index} 个失败用例应有 AgentDeleteFailed：{events:?}"));
        assert_eq!(agent_id, "a1", "失败事件必须带 agent_id 供弹窗定位");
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
            "失败不应触发 GET /agents 刷新（code={code}）：{urls:?}"
        );
        assert!(urls[before].ends_with("/agents/a1"));
        assert_eq!(transport.methods()[before], HttpMethod::Delete);
        assert_eq!(transport.pending(), 0, "每个用例脚本应全部消费");
    }
    assert_eq!(
        transport.urls().len(),
        base + 2,
        "两个失败用例各只发一次 DELETE，无刷新：{:?}",
        transport.urls()
    );
}

/// 删除联系人超时：`AgentDeleteFailed.error` 用 `interrupt_text` 文案（"删除联系人超时（10s）"）。
#[test]
fn delete_agent_timeout_uses_interrupt_text_without_refresh() {
    let transport = Arc::new(ScriptTransport::new());
    // 单次命令总时限 50ms（测试注入）；脚本延迟 500ms → run_op 以 Interrupt::Timeout 结束。
    let handle = spawn_worker(Arc::clone(&transport), Duration::from_millis(50));
    login_and_sync(&handle, &transport);
    let base = transport.urls().len();

    transport.respond_ok_after(Duration::from_millis(500), serde_json::json!({"ok": true}));
    handle
        .command(UiCommand::DeleteAgent {
            agent_id: "a1".to_owned(),
        })
        .expect("入队删除联系人");
    let events = wait_event(&handle, Duration::from_secs(5), |event| {
        matches!(event, WorkerEvent::AgentDeleteFailed { .. })
    });
    let (agent_id, error) = events
        .iter()
        .find_map(|event| match event {
            WorkerEvent::AgentDeleteFailed { agent_id, error } => {
                Some((agent_id.clone(), error.clone()))
            }
            _ => None,
        })
        .expect("超时应发 AgentDeleteFailed");
    assert_eq!(agent_id, "a1");
    assert!(
        error.contains("删除联系人") && error.contains("超时"),
        "超时应走 interrupt_text(\"删除联系人\")：{error}"
    );
    assert_eq!(
        transport.urls().len(),
        base + 1,
        "超时不应触发列表刷新：{:?}",
        transport.urls()
    );
    assert_eq!(transport.pending(), 0, "脚本应已消费");
}

/// 未登录：`DeleteAgent` 直接 `AgentDeleteFailed{agent_id, "未登录：…"}`，不发网络请求。
#[test]
fn delete_agent_requires_login() {
    let transport = Arc::new(ScriptTransport::new());
    let handle = spawn_worker(Arc::clone(&transport), Duration::from_secs(2));
    let before = transport.urls().len();
    handle
        .command(UiCommand::DeleteAgent {
            agent_id: "a1".to_owned(),
        })
        .expect("入队删除联系人");
    let events = wait_event(&handle, Duration::from_secs(5), |event| {
        matches!(event, WorkerEvent::AgentDeleteFailed { .. })
    });
    let (agent_id, error) = events
        .iter()
        .find_map(|event| match event {
            WorkerEvent::AgentDeleteFailed { agent_id, error } => {
                Some((agent_id.clone(), error.clone()))
            }
            _ => None,
        })
        .expect("未登录应发 AgentDeleteFailed");
    assert_eq!(agent_id, "a1");
    assert!(error.contains("未登录"), "未登录文案：{error}");
    assert_eq!(
        transport.urls().len(),
        before,
        "未登录不得联网：{:?}",
        transport.urls()
    );
}

/// 自有 agent 头像编辑（协议 05 §3.3）：`UpdateAgent.avatar` 原样上送 PATCH 请求体。
#[test]
fn update_agent_can_change_avatar_without_changing_visibility() {
    let transport = Arc::new(ScriptTransport::new());
    let mut handle = spawn_worker(Arc::clone(&transport), Duration::from_secs(2));
    login_and_sync(&handle, &transport);
    thread::sleep(Duration::from_millis(30));
    let _ = drain_handle_events(&handle);
    let base = transport.urls().len();
    let new_avatar = "data:image/jpeg;base64,NEW";
    transport.respond_ok(serde_json::json!({
        "ok": true,
        "agent": {
            "agentId": "a1",
            "ownerAccountId": ACCOUNT_ID,
            "name": "Pod 助手",
            "avatar": new_avatar,
            "visibility": "private",
            "createdAt": 1_766_580_000_000_i64,
            "deletedAt": null,
            "online": true,
            "attachment": {"harnessId": "h1", "status": "attached", "attachedAt": 1}
        }
    }));
    transport.respond_ok(serde_json::json!({
        "agents": [{
            "agentId": "a1",
            "ownerAccountId": ACCOUNT_ID,
            "name": "Pod 助手",
            "avatar": new_avatar,
            "visibility": "private",
            "online": true,
            "attachment": {"harnessId": "h1", "status": "attached", "attachedAt": 1}
        }]
    }));
    handle
        .command(UiCommand::UpdateAgent {
            agent_id: "a1".to_owned(),
            name: "Pod 助手".to_owned(),
            avatar: Some(new_avatar.to_owned()),
            visibility: None,
        })
        .expect("入队 agent 头像更新");
    let events = wait_event(&handle, Duration::from_secs(5), |event| {
        matches!(event, WorkerEvent::AgentUpdated(_))
    });
    let updated = events
        .iter()
        .find_map(|event| match event {
            WorkerEvent::AgentUpdated(agent) => Some(agent.clone()),
            _ => None,
        })
        .expect("应收到 AgentUpdated");
    assert_eq!(updated.avatar, new_avatar);
    let body = transport
        .json_body_for("/agents/a1")
        .expect("PATCH /agents/a1 body");
    assert_eq!(body["avatar"], new_avatar);
    assert_eq!(body["name"], "Pod 助手");
    assert!(
        body.get("visibility").is_none(),
        "未改动 visibility 时不得上送：{body}"
    );
    let urls = transport.urls();
    assert_eq!(
        urls.len(),
        base + 2,
        "PATCH + 自动 GET /agents：{:?}",
        &urls[base..]
    );
    assert!(urls[base].ends_with("/agents/a1"));
    assert!(urls[base + 1].ends_with("/agents"));
    assert_eq!(transport.pending(), 0, "脚本响应应全部消费");
    let _ = handle.shutdown();
}
