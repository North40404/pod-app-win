//! 已读上报测试。

use super::*;

#[test]
fn mark_read_reports_and_emits_event() {
    let transport = Arc::new(ScriptTransport::new());
    let handle = spawn_worker(Arc::clone(&transport), Duration::from_secs(2));
    login_and_sync(&handle, &transport);

    transport.respond_ok(serde_json::json!({
        "conversationId": "c1",
        "readSeq": 5,
        "lastSeq": 5,
        "unread": 0
    }));
    handle
        .command(UiCommand::MarkRead {
            view_id: view::view_id("c1"),
            protocol_id: "c1".to_owned(),
            read_seq: 5,
            at_ms: 1_766_580_000_000,
        })
        .expect("入队已读");
    let events = wait_event(&handle, Duration::from_secs(5), |event| {
        matches!(event, WorkerEvent::ReadReported { .. })
    });
    let reported = events.iter().find_map(|event| match event {
        WorkerEvent::ReadReported {
            read_seq, error, ..
        } => Some((*read_seq, error.clone())),
        _ => None,
    });
    assert_eq!(reported, Some((5, None)), "已读上报成功");
    assert!(
        transport.urls().iter().any(|url| url.ends_with("/read")),
        "应发起 POST /read：{:?}",
        transport.urls()
    );
}

/// FLOW-PERF-01 回归：慢 RefreshSync（/sync 在途）时本地 LoadMessages 仍应尽快回包，
/// 不得被 worker 线程里的网络等待堵住（旧实现最长等 COMMAND_TIMEOUT=10s）。
#[test]
fn load_messages_returns_while_refresh_sync_is_in_flight() {
    let transport = Arc::new(ScriptTransport::new());
    let handle = spawn_worker(Arc::clone(&transport), Duration::from_secs(5));
    login_and_sync(&handle, &transport);

    // 慢网络：/sync 与 /conversations 各 800ms，远超给 LoadMessages 的 600ms 期限。
    transport.respond_ok_after(Duration::from_millis(800), sync_doc_json());
    transport.respond_ok_after(
        Duration::from_millis(800),
        serde_json::json!({"conversations": []}),
    );
    let before = transport.urls().len();
    handle.command(UiCommand::RefreshSync).expect("入队同步");
    wait_until(Duration::from_secs(2), "慢 /sync 请求已开始", || {
        transport.urls().len() > before
    });

    let started = Instant::now();
    handle
        .command(UiCommand::LoadMessages {
            view_id: view::view_id("c1"),
            protocol_id: "c1".to_owned(),
        })
        .expect("入队 LoadMessages");
    let events = wait_event(&handle, Duration::from_millis(600), |event| {
        matches!(event, WorkerEvent::Messages { .. })
    });
    assert!(
        started.elapsed() < Duration::from_millis(600),
        "RefreshSync 慢网络在途时 LoadMessages 仍应立即回包（{:?}）：{events:?}",
        started.elapsed()
    );
}

/// FLOW-PERF-01 回归：已读上报（POST /read）慢网络在途时，本地 LoadMessages 仍要立即回包。
#[test]
fn load_messages_returns_while_mark_read_report_is_in_flight() {
    let transport = Arc::new(ScriptTransport::new());
    let handle = spawn_worker(Arc::clone(&transport), Duration::from_secs(5));
    login_and_sync(&handle, &transport);

    transport.respond_ok_after(
        Duration::from_millis(800),
        serde_json::json!({
            "conversationId": "c1",
            "readSeq": 5,
            "lastSeq": 5,
            "unread": 0
        }),
    );
    let before = transport.urls().len();
    handle
        .command(UiCommand::MarkRead {
            view_id: view::view_id("c1"),
            protocol_id: "c1".to_owned(),
            read_seq: 5,
            at_ms: 1_766_580_000_000,
        })
        .expect("入队 MarkRead");
    wait_until(Duration::from_secs(2), "慢 /read 请求已开始", || {
        transport.urls().len() > before
    });

    let started = Instant::now();
    handle
        .command(UiCommand::LoadMessages {
            view_id: view::view_id("c1"),
            protocol_id: "c1".to_owned(),
        })
        .expect("入队 LoadMessages");
    wait_event(&handle, Duration::from_millis(600), |event| {
        matches!(event, WorkerEvent::Messages { .. })
    });
    assert!(
        started.elapsed() < Duration::from_millis(600),
        "MarkRead 慢网络在途时 LoadMessages 仍应立即回包（{:?}）",
        started.elapsed()
    );
}

/// H5：pin/mute 命令走 core setter；worker 转发 ConversationPreferenceChanged 并置
/// conversations_changed 发全快照（pref 先、Conversations 后）；幂等 no-op 也发 pref。
#[test]
fn pin_and_mute_commands_emit_preference_then_fresh_snapshot() {
    let transport = Arc::new(ScriptTransport::new());
    let handle = spawn_worker(Arc::clone(&transport), Duration::from_secs(2));
    login_and_sync(&handle, &transport);

    handle
        .command(UiCommand::SetConversationPinned {
            view_id: view::view_id("c1"),
            protocol_id: "c1".to_owned(),
            pinned: true,
            at_ms: 1_766_580_000_123,
        })
        .expect("入队置顶");
    // login 结束可能还有遗留快照；严格等待新 pref 事件，再等其后的全快照。
    let mut events = wait_event(&handle, Duration::from_secs(5), |event| {
        matches!(event,
            WorkerEvent::Core(inner) if inner.iter().any(|inner| matches!(inner,
                Event::ConversationPreferenceChanged { conversation_id, pinned_at: Some(_), muted: false }
                    if conversation_id == "c1"
            ))
        )
    });
    let pref_index = events.iter().position(|event| matches!(event,
        WorkerEvent::Core(inner) if inner.iter().any(|inner| matches!(inner,
            Event::ConversationPreferenceChanged { conversation_id, pinned_at: Some(_), muted: false }
                if conversation_id == "c1"
        ))
    )).expect("pref pinned");
    events.extend(wait_event(&handle, Duration::from_secs(5), |event| {
        matches!(event, WorkerEvent::Conversations(_))
    }));
    let snapshot_index = events
        .iter()
        .rposition(|event| matches!(event, WorkerEvent::Conversations(_)))
        .expect("随后收到 Conversations 全快照");
    assert!(
        pref_index < snapshot_index,
        "pref 必须先于 Conversations 快照：{events:?}"
    );
    let snapshot = events
        .iter()
        .rev()
        .find_map(|event| match event {
            WorkerEvent::Conversations(snapshots) => {
                snapshots.iter().find(|snap| snap.protocol_id == "c1")
            }
            _ => None,
        })
        .expect("c1 快照");
    assert!(
        snapshot.view.pinned_at.is_some(),
        "快照应反映 core pinned_at"
    );
    assert!(!snapshot.muted && !snapshot.view.muted);

    handle
        .command(UiCommand::SetConversationMuted {
            view_id: view::view_id("c1"),
            protocol_id: "c1".to_owned(),
            muted: true,
        })
        .expect("入队免打扰");
    let mut events = wait_event(&handle, Duration::from_secs(5), |event| {
        matches!(event,
            WorkerEvent::Core(inner) if inner.iter().any(|inner| matches!(inner,
                Event::ConversationPreferenceChanged { conversation_id, pinned_at: Some(_), muted: true }
                    if conversation_id == "c1"
            ))
        )
    });
    events.extend(wait_event(&handle, Duration::from_secs(5), |event| {
        matches!(event, WorkerEvent::Conversations(_))
    }));
    assert!(events.iter().any(|event| matches!(event,
        WorkerEvent::Core(inner) if inner.iter().any(|inner| matches!(inner,
            Event::ConversationPreferenceChanged { conversation_id, pinned_at: Some(_), muted: true }
                if conversation_id == "c1"
        ))
    )), "mute pref 应带当前 pinned_at + muted=true：{events:?}");
    let snapshot = events
        .iter()
        .rev()
        .find_map(|event| match event {
            WorkerEvent::Conversations(snapshots) => {
                snapshots.iter().find(|snap| snap.protocol_id == "c1")
            }
            _ => None,
        })
        .expect("c1 mute 快照");
    assert!(snapshot.muted, "ConversationSnapshot.muted 投影");
    assert!(snapshot.view.muted, "Conversation.muted 同源投影");

    // 幂等 no-op：仍发 pref + 全快照（让在途 UI 收敛）。
    handle
        .command(UiCommand::SetConversationMuted {
            view_id: view::view_id("c1"),
            protocol_id: "c1".to_owned(),
            muted: true,
        })
        .expect("入队幂等免打扰");
    let events = wait_event(&handle, Duration::from_secs(5), |event| {
        matches!(event,
            WorkerEvent::Core(inner) if inner.iter().any(|inner| matches!(inner,
                Event::ConversationPreferenceChanged { muted: true, .. }
            ))
        )
    });
    assert!(
        events.iter().any(|event| matches!(event,
            WorkerEvent::Core(inner) if inner.iter().any(|inner| matches!(inner,
                Event::ConversationPreferenceChanged { muted: true, .. }
            ))
        )),
        "幂等 no-op 也应发 pref：{events:?}"
    );
}
