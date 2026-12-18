//! 消息分页 / 乐观发送 / 失败重试 / 等待桥接测试。

use super::*;

#[test]
fn send_is_optimistic_then_settles() {
    let transport = Arc::new(ScriptTransport::new());
    let handle = spawn_worker(Arc::clone(&transport), Duration::from_secs(2));
    login_and_sync(&handle, &transport);

    transport.respond_ok(send_json(1));
    handle
        .command(UiCommand::Send {
            view_id: view::view_id("c1"),
            protocol_id: "c1".to_owned(),
            text: "你好".to_owned(),
            client_msg_id: "cm-1-1".to_owned(),
            at_ms: 1_766_580_000_000,
        })
        .expect("入队发送");

    // 乐观行先到（pending），随后结算成功。
    let events = wait_event(&handle, Duration::from_secs(5), |event| {
        matches!(event, WorkerEvent::SendSettled { .. })
    });
    let appended = events.iter().find_map(|event| match event {
        WorkerEvent::Core(inner) => inner.iter().find_map(|inner| match inner {
            Event::MessageAppended { message, .. } => Some(message.clone()),
            _ => None,
        }),
        _ => None,
    });
    let appended = appended.expect("应有乐观 MessageAppended");
    assert_eq!(appended.client_msg_id.as_deref(), Some("cm-1-1"));
    assert_eq!(appended.state, pod_core::db::MessageState::Pending);

    let settled = events.iter().find_map(|event| match event {
        WorkerEvent::SendSettled { result, .. } => Some(result.clone()),
        _ => None,
    });
    assert_eq!(settled, Some(Ok(1)), "乐观→结算 seq=1");

    let settled_update = events.iter().any(|event| match event {
            WorkerEvent::Core(inner) => inner.iter().any(|inner| matches!(
                inner,
                Event::MessageUpdated { message, .. } if message.state == pod_core::db::MessageState::Synced
            )),
            _ => false,
        });
    assert!(
        settled_update,
        "结算应发 MessageUpdated(synced)：{events:?}"
    );
}

#[test]
fn load_earlier_messages_returns_before_seq_page() {
    let transport = Arc::new(ScriptTransport::new());
    let handle = spawn_worker(Arc::clone(&transport), Duration::from_secs(2));
    login_and_sync(&handle, &transport);

    // 发 3 条 → 本地 3 行已确认消息（seq 1/2/3，同一 clientMsgId 乐观行结算）。
    for seq in 1..=3 {
        transport.respond_ok(send_json(seq));
        handle
            .command(UiCommand::Send {
                view_id: view::view_id("c1"),
                protocol_id: "c1".to_owned(),
                text: "你好".to_owned(),
                client_msg_id: format!("cm-{seq}"),
                at_ms: 1_766_580_000_000,
            })
            .expect("入队发送");
        wait_event(&handle, Duration::from_secs(5), |event| {
            matches!(event, WorkerEvent::SendSettled { .. })
        });
    }

    handle
        .command(UiCommand::LoadEarlierMessages {
            view_id: view::view_id("c1"),
            protocol_id: "c1".to_owned(),
            before_seq: 3,
            limit: 50,
        })
        .expect("入队更早页");
    let events = wait_event(&handle, Duration::from_secs(5), |event| {
        matches!(event, WorkerEvent::EarlierMessages { .. })
    });
    let page = events
        .iter()
        .rev()
        .find_map(|event| match event {
            WorkerEvent::EarlierMessages {
                before_seq,
                rows,
                has_more,
                head_seq,
                ..
            } => Some((
                *before_seq,
                rows.iter().map(|row| row.seq).collect::<Vec<_>>(),
                *has_more,
                *head_seq,
            )),
            _ => None,
        })
        .expect("EarlierMessages");
    assert_eq!(page.0, 3, "事件应回显请求锚点（UI 丢弃陈旧结果用）");
    assert_eq!(page.1, vec![1, 2], "seq<3 的升序页");
    assert!(!page.2, "seq=1 之前本地无更早");
    assert_eq!(page.3, Some(1));

    // 未知会话：失败事件（UI 清在途 + 提示），不 panic。
    handle
        .command(UiCommand::LoadEarlierMessages {
            view_id: view::view_id("c404"),
            protocol_id: "c404".to_owned(),
            before_seq: 3,
            limit: 50,
        })
        .expect("入队更早页");
    let events = wait_event(&handle, Duration::from_secs(5), |event| {
        matches!(event, WorkerEvent::EarlierMessagesFailed { .. })
    });
    assert!(
        events.iter().any(|event| matches!(
            event,
            WorkerEvent::EarlierMessagesFailed { error, .. } if error.contains("读取更早消息失败")
        )),
        "失败应带可读文案：{events:?}"
    );
}

#[test]
fn load_messages_reports_local_earlier_availability() {
    let transport = Arc::new(ScriptTransport::new());
    let handle = spawn_worker(Arc::clone(&transport), Duration::from_secs(2));
    login_and_sync(&handle, &transport);
    handle
        .command(UiCommand::LoadMessages {
            view_id: view::view_id("c1"),
            protocol_id: "c1".to_owned(),
        })
        .expect("入队装载");
    let events = wait_event(&handle, Duration::from_secs(5), |event| {
        matches!(event, WorkerEvent::Messages { .. })
    });
    let has_more = events
        .iter()
        .rev()
        .find_map(|event| match event {
            WorkerEvent::Messages { rows, has_more, .. } => Some((rows.len(), *has_more)),
            _ => None,
        })
        .expect("Messages");
    assert_eq!(has_more, (0, false), "空窗口没有更早页");
}

#[test]
fn send_failure_marks_failed_and_retry_reuses_idempotency_key() {
    let transport = Arc::new(ScriptTransport::new());
    let handle = spawn_worker(Arc::clone(&transport), Duration::from_secs(2));
    login_and_sync(&handle, &transport);

    transport.respond_error(500, "internal", "服务端内部错误");
    handle
        .command(UiCommand::Send {
            view_id: view::view_id("c1"),
            protocol_id: "c1".to_owned(),
            text: "你好".to_owned(),
            client_msg_id: "cm-1-2".to_owned(),
            at_ms: 1_766_580_000_000,
        })
        .expect("入队发送");
    let events = wait_event(&handle, Duration::from_secs(5), |event| {
        matches!(event, WorkerEvent::SendSettled { .. })
    });
    let settled = events
        .iter()
        .find_map(|event| match event {
            WorkerEvent::SendSettled { result, .. } => Some(result.clone()),
            _ => None,
        })
        .expect("SendSettled");
    assert!(settled.is_err(), "失败应有错误文案：{settled:?}");
    let failed_row = events.iter().any(|event| match event {
            WorkerEvent::Core(inner) => inner.iter().any(|inner| matches!(
                inner,
                Event::MessageUpdated { message, .. } if message.state == pod_core::db::MessageState::Failed
            )),
            _ => false,
        });
    assert!(failed_row, "失败应发 MessageUpdated(failed)：{events:?}");

    // 重试复用同 clientMsgId（不新增行）：Worker 侧走 send_message 幂等分支。
    transport.respond_ok(send_json(2));
    handle
        .command(UiCommand::RetrySend {
            protocol_id: "c1".to_owned(),
            text: "你好".to_owned(),
            client_msg_id: "cm-1-2".to_owned(),
        })
        .expect("入队重试");
    let events = wait_event(&handle, Duration::from_secs(5), |event| {
        matches!(event, WorkerEvent::RetrySettled(_))
    });
    let retried = events
        .iter()
        .find_map(|event| match event {
            WorkerEvent::RetrySettled(result) => Some(result.clone()),
            _ => None,
        })
        .expect("RetrySettled");
    assert_eq!(retried, Ok(()));
}

/// 向未接入 agent 发送：409 `agent_not_attached` 是协议语义 → 提示等待桥接接入。
#[test]
fn send_to_detached_agent_reports_waiting_for_bridge() {
    let transport = Arc::new(ScriptTransport::new());
    let handle = spawn_worker(Arc::clone(&transport), Duration::from_secs(2));
    login_and_sync(&handle, &transport);

    transport.respond_error(409, "agent_not_attached", "agent 未接入（detached）");
    handle
        .command(UiCommand::Send {
            view_id: view::view_id("c1"),
            protocol_id: "c1".to_owned(),
            text: "你好".to_owned(),
            client_msg_id: "cm-detached-1".to_owned(),
            at_ms: 1_766_580_000_000,
        })
        .expect("入队发送");
    let events = wait_event(&handle, Duration::from_secs(5), |event| {
        matches!(event, WorkerEvent::SendSettled { .. })
    });
    let settled = events
        .iter()
        .find_map(|event| match event {
            WorkerEvent::SendSettled { result, .. } => Some(result.clone()),
            _ => None,
        })
        .expect("SendSettled");
    let error_code = events
        .iter()
        .find_map(|event| match event {
            WorkerEvent::SendSettled { error_code, .. } => Some(error_code.clone()),
            _ => None,
        })
        .expect("SendSettled");
    assert_eq!(error_code.as_deref(), Some("agent_not_attached"));
    let error = settled.expect_err("未接入必须结算为失败");
    assert!(
        error.contains("等待桥接"),
        "未接入不得报成网络错误，应提示等待桥接接入：{error}"
    );
    assert!(
        error.contains("agent_not_attached"),
        "保留协议机读码便于排障：{error}"
    );
    assert!(
        !error.contains("网络错误"),
        "409 未接入不是网络错误：{error}"
    );
}

/// FLOW-PERF-01 回归：发送 HTTP 在途（慢网络）时，本地 LoadMessages 仍要立即回包，
/// 不能因为 worker 线程在 net.block_on(发送) 里而排队。
#[test]
fn load_messages_returns_while_send_is_in_flight() {
    let transport = Arc::new(ScriptTransport::new());
    let handle = spawn_worker(Arc::clone(&transport), Duration::from_secs(5));
    login_and_sync(&handle, &transport);

    transport.respond_ok_after(Duration::from_millis(800), send_json(1));
    let before = transport.urls().len();
    handle
        .command(UiCommand::Send {
            view_id: view::view_id("c1"),
            protocol_id: "c1".to_owned(),
            text: "你好".to_owned(),
            client_msg_id: "cm-slow-1".to_owned(),
            at_ms: 1_766_580_000_000,
        })
        .expect("入队发送");
    wait_until(Duration::from_secs(2), "慢发送请求已开始", || {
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
        "Send 慢网络在途时 LoadMessages 仍应立即回包（{:?}）",
        started.elapsed()
    );
}

/// FLOW-PERF-04 相邻回归：发送超时（中断）后消息必须明确置 FAILED（可重试），
/// 不能停在 pending「发送中」——修复前 interrupt 分支调的是 `send_failed`（它只做
/// failed→pending 的 requeue，对 pending 无操作）。
#[test]
fn send_timeout_marks_failed_so_retry_is_available() {
    let transport = Arc::new(ScriptTransport::new());
    // 命令总时限 150ms；发送响应 800ms 后才到 → guard 以 Interrupt::Timeout 结束。
    let handle = spawn_worker(Arc::clone(&transport), Duration::from_millis(150));
    login_and_sync(&handle, &transport);

    transport.respond_ok_after(Duration::from_millis(800), send_json(1));
    handle
        .command(UiCommand::Send {
            view_id: view::view_id("c1"),
            protocol_id: "c1".to_owned(),
            text: "你好".to_owned(),
            client_msg_id: "cm-timeout-1".to_owned(),
            at_ms: 1_766_580_000_000,
        })
        .expect("入队发送");
    let events = wait_event(&handle, Duration::from_secs(5), |event| {
        matches!(event, WorkerEvent::SendSettled { .. })
    });
    let settled = events
        .iter()
        .find_map(|event| match event {
            WorkerEvent::SendSettled { result, .. } => Some(result.clone()),
            _ => None,
        })
        .expect("SendSettled");
    assert!(
        settled.as_ref().is_err_and(|error| error.contains("超时")),
        "发送超时应有可读错误：{settled:?}"
    );
    let failed = events.iter().any(|event| match event {
        WorkerEvent::Core(inner) => inner.iter().any(|inner| matches!(
            inner,
            Event::MessageUpdated { message, .. } if message.state == pod_core::db::MessageState::Failed
        )),
        _ => false,
    });
    assert!(
        failed,
        "发送超时后必须有 MessageUpdated(failed)（可重试入口）：{events:?}"
    );
}
