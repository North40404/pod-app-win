//! 显式远端 `load_older_messages`：只在 UI 命令触发后发 beforeSeq 网络请求，与本地 `messages_before` 区分。

use super::*;

fn older_page_json(seqs: &[i64], has_more: bool, last_seq: i64) -> serde_json::Value {
    let messages: Vec<serde_json::Value> = seqs
        .iter()
        .map(|seq| {
            serde_json::json!({
                "messageId": format!("m{seq}"),
                "conversationId": "c1",
                "seq": seq,
                "sender": {"kind": "agent", "id": "a1", "name": "助手"},
                "text": format!("更早 {seq}"),
                "at": 1_766_580_000_000_i64 + seq,
                "attachments": [],
                "mentions": []
            })
        })
        .collect();
    serde_json::json!({
        "conversationId": "c1",
        "messages": messages,
        "hasMore": has_more,
        "headSeq": seqs.first(),
        "tailSeq": seqs.last(),
        "lastSeq": last_seq,
        "retainedFromSeq": 1,
    })
}

fn before_urls(transport: &ScriptTransport) -> Vec<String> {
    transport
        .urls()
        .into_iter()
        .filter(|url| url.contains("/conversations/c1/messages") && url.contains("beforeSeq="))
        .collect()
}

#[test]
fn explicit_older_command_fetches_before_seq_and_reports_server_has_more() {
    let transport = Arc::new(ScriptTransport::new());
    let mut handle = spawn_worker(Arc::clone(&transport), Duration::from_secs(2));
    login_and_sync(&handle, &transport);
    transport.respond_ok(older_page_json(&[1, 2, 3, 4, 5], true, 10));
    handle
        .command(UiCommand::LoadOlderMessages {
            view_id: view::view_id("c1"),
            protocol_id: "c1".to_owned(),
            before_seq: 6,
            limit: 50,
        })
        .expect("入队显式远端更早消息");
    let events = wait_event(&handle, Duration::from_secs(5), |event| {
        matches!(event, WorkerEvent::OlderMessages { .. })
    });
    let (view_id, before_seq, fetched, head_seq, server_has_more) = events
        .iter()
        .find_map(|event| match event {
            WorkerEvent::OlderMessages {
                view_id,
                before_seq,
                fetched,
                head_seq,
                server_has_more,
            } => Some((*view_id, *before_seq, *fetched, *head_seq, *server_has_more)),
            _ => None,
        })
        .expect("应收到 OlderMessages");
    assert_eq!(view_id, view::view_id("c1"));
    assert_eq!(before_seq, 6);
    assert_eq!(fetched, 5);
    assert_eq!(head_seq, Some(1));
    assert!(
        server_has_more,
        "server_has_more 必须来自 core 结果（独立于本地 has_more）"
    );
    let urls = before_urls(&transport);
    assert_eq!(urls.len(), 1, "一次上滑只发一页 beforeSeq：{urls:?}");
    assert!(urls[0].contains("limit=50"), "{}", urls[0]);
    assert!(urls[0].contains("beforeSeq=6"), "{}", urls[0]);
    assert!(
        !urls[0].contains("afterSeq"),
        "不得复用 backfill afterSeq：{}",
        urls[0]
    );

    // 成功行由 core MessageAppended 同一 dispatch 的 pump 转发（历史重放，不产生新消息通知）。
    let events = wait_event(&handle, Duration::from_secs(5), |event| match event {
        WorkerEvent::Core(inner) => inner.iter().any(
            |inner| matches!(inner, Event::MessageAppended { message, .. } if message.seq == 1),
        ),
        _ => false,
    });
    assert!(events.iter().any(|event| matches!(
        event,
        WorkerEvent::Core(inner) if inner.iter().any(|inner| matches!(
            inner,
            Event::MessageAppended { message, replay } if *replay && message.seq == 1
        ))
    )));
    let _ = handle.shutdown();
}

#[test]
fn explicit_older_failure_emits_failed_with_anchor_and_retryable_message() {
    let transport = Arc::new(ScriptTransport::new());
    let mut handle = spawn_worker(Arc::clone(&transport), Duration::from_secs(2));
    login_and_sync(&handle, &transport);
    transport.respond_error(503, "service_unavailable", "暂时不可用");
    handle
        .command(UiCommand::LoadOlderMessages {
            view_id: view::view_id("c1"),
            protocol_id: "c1".to_owned(),
            before_seq: 6,
            limit: 50,
        })
        .expect("入队显式远端更早消息");
    let events = wait_event(&handle, Duration::from_secs(5), |event| {
        matches!(event, WorkerEvent::OlderMessagesFailed { .. })
    });
    let (view_id, before_seq, error) = events
        .iter()
        .find_map(|event| match event {
            WorkerEvent::OlderMessagesFailed {
                view_id,
                before_seq,
                error,
            } => Some((*view_id, *before_seq, error.clone())),
            _ => None,
        })
        .expect("应收到 OlderMessagesFailed");
    assert_eq!(view_id, view::view_id("c1"));
    assert_eq!(before_seq, 6);
    assert!(error.contains("加载更早消息失败"), "{error}");
    assert!(
        error.contains("service_unavailable"),
        "保留服务端码：{error}"
    );
    assert_eq!(before_urls(&transport).len(), 1);
    let _ = handle.shutdown();
}

/// H5：LoadMessageContext 两阶段：beforeSeq=T+1 → afterSeq=T（≤2 GET），只回 transient
/// MessageContextLoaded；不产生 Messages/消息事件、不写主窗口/DB。
#[test]
fn load_message_context_fetches_before_then_after_and_emits_transient_window() {
    let transport = Arc::new(ScriptTransport::new());
    let handle = spawn_worker(Arc::clone(&transport), Duration::from_secs(2));
    login_and_sync(&handle, &transport);
    transport.respond_ok(older_page_json(&[1, 2, 3, 4, 5], true, 5));
    transport.respond_ok(older_page_json(&[6, 7], false, 7));
    handle
        .command(UiCommand::LoadMessageContext {
            view_id: view::view_id("c1"),
            protocol_id: "c1".to_owned(),
            target_message_id: "m5".to_owned(),
            target_seq: 5,
            limit: 50,
        })
        .expect("入队引用上下文");
    let events = wait_event(&handle, Duration::from_secs(5), |event| {
        matches!(event, WorkerEvent::MessageContextLoaded { .. })
    });
    let loaded = events
        .iter()
        .find_map(|event| match event {
            WorkerEvent::MessageContextLoaded {
                view_id,
                target_message_id,
                target_seq,
                messages,
                target_found,
                after_loaded,
                after_error_code,
            } => Some((
                *view_id,
                target_message_id.clone(),
                *target_seq,
                messages.iter().map(|m| m.seq).collect::<Vec<_>>(),
                *target_found,
                *after_loaded,
                after_error_code.clone(),
            )),
            _ => None,
        })
        .expect("MessageContextLoaded");
    assert_eq!(loaded.0, view::view_id("c1"));
    assert_eq!(loaded.1, "m5");
    assert_eq!(loaded.2, 5);
    assert_eq!(
        loaded.3,
        vec![1, 2, 3, 4, 5, 6, 7],
        "before∪after 按 seq 升序去重"
    );
    assert!(loaded.4 && loaded.5);
    assert_eq!(loaded.6, None);
    let urls: Vec<String> = transport
        .urls()
        .into_iter()
        .filter(|url| url.contains("/conversations/c1/messages"))
        .collect();
    let before = urls
        .iter()
        .position(|url| url.contains("beforeSeq=6"))
        .expect("beforeSeq=T+1");
    let after = urls
        .iter()
        .position(|url| url.contains("afterSeq=5"))
        .expect("afterSeq=T");
    assert!(before < after, "先 before 后 after：{urls:?}");
    assert_eq!(
        urls.iter()
            .filter(|url| url.contains("beforeSeq=6") || url.contains("afterSeq=5"))
            .count(),
        2,
        "只允许两阶段各一次：{urls:?}"
    );
    assert!(
        !events
            .iter()
            .any(|event| matches!(event, WorkerEvent::Messages { .. })),
        "context 不得当主窗口 Messages 投递"
    );
    let context_seq = events
        .iter()
        .filter_map(|event| match event {
            WorkerEvent::Core(inner) => Some(
                inner
                    .iter()
                    .filter(|e| matches!(e, Event::MessageAppended { .. }))
                    .count(),
            ),
            _ => None,
        })
        .sum::<usize>();
    assert_eq!(context_seq, 0, "context 不得产生 MessageAppended");
}

/// H5 / A-2：MessageContext fetch 在独立 net task 上等两次延迟 GET；worker 主循环的
/// LoadMessages 仍立即回包、不被阻塞（不占用 Core 锁/不跨网络持锁）。
#[test]
fn load_message_context_delayed_network_does_not_block_worker_events() {
    let transport = Arc::new(ScriptTransport::new());
    let handle = spawn_worker(Arc::clone(&transport), Duration::from_secs(5));
    login_and_sync(&handle, &transport);
    transport.respond_ok_after(
        Duration::from_millis(250),
        older_page_json(&[1, 2, 3, 4, 5], true, 5),
    );
    transport.respond_ok_after(
        Duration::from_millis(250),
        older_page_json(&[6, 7], false, 7),
    );
    handle
        .command(UiCommand::LoadMessageContext {
            view_id: view::view_id("c1"),
            protocol_id: "c1".to_owned(),
            target_message_id: "m5".to_owned(),
            target_seq: 5,
            limit: 50,
        })
        .expect("入队引用上下文");
    let started = Instant::now();
    handle
        .command(UiCommand::LoadMessages {
            view_id: view::view_id("c1"),
            protocol_id: "c1".to_owned(),
        })
        .expect("入队本地 LoadMessages");
    let events = wait_event(&handle, Duration::from_millis(450), |event| {
        matches!(event, WorkerEvent::Messages { .. })
    });
    assert!(
        started.elapsed() < Duration::from_millis(450),
        "延迟 context 网络期间 LoadMessages 必须及时回包（{:?}）",
        started.elapsed()
    );
    assert!(
        !events
            .iter()
            .any(|event| matches!(event, WorkerEvent::MessageContextLoaded { .. })),
        "LoadMessages 先回包时 context 仍在等待网络：{events:?}"
    );
    let context_events = wait_event(&handle, Duration::from_secs(3), |event| {
        matches!(event, WorkerEvent::MessageContextLoaded { .. })
    });
    assert!(context_events.iter().any(|event| matches!(
        event,
        WorkerEvent::MessageContextLoaded {
            target_found: true,
            after_loaded: true,
            ..
        }
    )));
}

/// task-117：context guard 预算必须覆盖两次串行请求（core 默认 30s/请求），不得沿用
/// 单次命令 10s 的整段旧预算（否则 6s+5s 合法慢 before/after 会在完成前被中断丢 before）。
#[test]
fn message_context_guard_budget_covers_two_serial_requests() {
    let default_budget =
        super::super::net_jobs::message_context_guard_budget(Duration::from_secs(10), None);
    assert!(
        default_budget >= Duration::from_secs(62),
        "10s command_timeout 下 guard 仍须 >= 2×30s+2s：{default_budget:?}"
    );
    let custom_request = super::super::net_jobs::message_context_guard_budget(
        Duration::from_secs(10),
        Some(Duration::from_secs(8)),
    );
    assert!(custom_request >= Duration::from_secs(18));
    let large_command =
        super::super::net_jobs::message_context_guard_budget(Duration::from_secs(120), None);
    assert!(large_command >= Duration::from_secs(120));
}

/// task-117 慢测：before 6s + after 5s 合法慢请求。旧 guard 以 command_timeout=10s
/// 中断整段 fetch → MessageContextFailed、before 丢弃；新预算 ≥ 62s → 正常 Complete。
#[test]
fn load_message_context_slow_before_and_after_complete_without_guard_timeout() {
    let transport = Arc::new(ScriptTransport::new());
    let handle = spawn_worker(Arc::clone(&transport), Duration::from_secs(10));
    login_and_sync(&handle, &transport);
    transport.respond_ok_after(
        Duration::from_millis(6_000),
        older_page_json(&[1, 2, 3, 4, 5], true, 5),
    );
    transport.respond_ok_after(
        Duration::from_millis(5_000),
        older_page_json(&[6, 7], false, 7),
    );
    handle
        .command(UiCommand::LoadMessageContext {
            view_id: view::view_id("c1"),
            protocol_id: "c1".to_owned(),
            target_message_id: "m5".to_owned(),
            target_seq: 5,
            limit: 50,
        })
        .expect("入队慢 context");
    let events = wait_event(&handle, Duration::from_secs(20), |event| {
        matches!(event, WorkerEvent::MessageContextLoaded { .. })
    });
    let loaded = events.iter().find_map(|event| match event {
        WorkerEvent::MessageContextLoaded {
            messages,
            target_found,
            after_loaded,
            after_error_code,
            ..
        } => Some((
            messages
                .iter()
                .map(|message| message.seq)
                .collect::<Vec<_>>(),
            *target_found,
            *after_loaded,
            after_error_code.clone(),
        )),
        _ => None,
    });
    assert_eq!(
        loaded,
        Some((vec![1, 2, 3, 4, 5, 6, 7], true, true, None)),
        "6s before + 5s after 应在新 guard 预算内完成，不得丢 before/报超时"
    );
}

/// task-117：after 非 auth 失败（含 timeout code）保留 before-only partial，不整体失败。
#[test]
fn load_message_context_after_timeout_keeps_before_partial() {
    let transport = Arc::new(ScriptTransport::new());
    let handle = spawn_worker(Arc::clone(&transport), Duration::from_secs(2));
    login_and_sync(&handle, &transport);
    transport.respond_ok(older_page_json(&[1, 2, 3, 4, 5], true, 5));
    transport.respond_error(504, "transport_timeout", "后续消息请求超时");
    handle
        .command(UiCommand::LoadMessageContext {
            view_id: view::view_id("c1"),
            protocol_id: "c1".to_owned(),
            target_message_id: "m5".to_owned(),
            target_seq: 5,
            limit: 50,
        })
        .expect("入队 after 超时 context");
    let events = wait_event(&handle, Duration::from_secs(5), |event| {
        matches!(event, WorkerEvent::MessageContextLoaded { .. })
    });
    let loaded = events.iter().find_map(|event| match event {
        WorkerEvent::MessageContextLoaded {
            messages,
            target_found,
            after_loaded,
            after_error_code,
            ..
        } => Some((
            messages
                .iter()
                .map(|message| message.seq)
                .collect::<Vec<_>>(),
            *target_found,
            *after_loaded,
            after_error_code.clone(),
        )),
        _ => None,
    });
    assert_eq!(
        loaded,
        Some((
            vec![1, 2, 3, 4, 5],
            true,
            false,
            Some("transport_timeout".to_owned())
        )),
        "after timeout 只能 after_loaded=false 的 before-only partial"
    );
    assert!(
        !events
            .iter()
            .any(|event| matches!(event, WorkerEvent::MessageContextFailed { .. }))
    );
}
