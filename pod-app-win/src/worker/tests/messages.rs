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
            reply_to_message_id: None,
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
                reply_to_message_id: None,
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
            reply_to_message_id: None,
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
            reply_to_message_id: None,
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
            reply_to_message_id: None,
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
            reply_to_message_id: None,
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

/// H5：Windows Send 把 reply_to_message_id 传入 core；乐观行/结算行回复双字段来自 core
/// local resolver（不是 UI 另算）。附件发送走同一 handle_send 参数（compile-time 共享）。
#[test]
fn reply_send_carries_reply_to_message_id_into_optimistic_and_settled_rows() {
    let transport = Arc::new(ScriptTransport::new());
    let handle = spawn_worker(Arc::clone(&transport), Duration::from_secs(2));
    login_and_sync(&handle, &transport);

    transport.respond_ok(send_json(1));
    handle
        .command(UiCommand::Send {
            view_id: view::view_id("c1"),
            protocol_id: "c1".to_owned(),
            text: "被引用的原文".to_owned(),
            client_msg_id: "cm-target".to_owned(),
            at_ms: 1_766_580_000_000,
            reply_to_message_id: None,
        })
        .expect("入队目标发送");
    let _ = wait_event(&handle, Duration::from_secs(5), |event| {
        matches!(event, WorkerEvent::SendSettled { .. })
    });

    let mut reply_response = send_json(2);
    reply_response["message"]["replyTo"] = serde_json::json!({"messageId": "m1", "seq": 1});
    transport.respond_ok(reply_response);
    handle
        .command(UiCommand::Send {
            view_id: view::view_id("c1"),
            protocol_id: "c1".to_owned(),
            text: "引用回复".to_owned(),
            client_msg_id: "cm-reply".to_owned(),
            at_ms: 1_766_580_001_000,
            reply_to_message_id: Some("m1".to_owned()),
        })
        .expect("入队引用发送");
    let events = wait_event(&handle, Duration::from_secs(5), |event| {
        matches!(event, WorkerEvent::SendSettled { .. })
    });
    let optimistic = events.iter().find_map(|event| match event {
        WorkerEvent::Core(inner) => inner.iter().find_map(|inner| match inner {
            Event::MessageAppended { message, .. }
                if message.client_msg_id.as_deref() == Some("cm-reply") =>
            {
                Some(message.clone())
            }
            _ => None,
        }),
        _ => None,
    });
    let optimistic = optimistic.expect("引用发送的乐观行");
    assert_eq!(optimistic.reply_to_id.as_deref(), Some("m1"));
    assert_eq!(
        optimistic.reply_to_seq,
        Some(1),
        "core local resolver 必须写 reply_to_seq"
    );
    let settled = events.iter().any(|event| match event {
        WorkerEvent::Core(inner) => inner.iter().any(|inner| {
            matches!(
                inner,
                Event::MessageUpdated { message, .. }
                    if message.seq == 2
                        && message.state == pod_core::db::MessageState::Synced
                        && message.reply_to_id.as_deref() == Some("m1")
                        && message.reply_to_seq == Some(1)
            )
        }),
        _ => false,
    });
    assert!(settled, "结算行应保留/权威回显 reply_to 双字段：{events:?}");
}

/// task-115：invalid_reply 是 prepare 本地失败，但 Send 已先落 optimistic pending+outbox。
/// 必须把本次 pending 行置 failed（MessageUpdated）、保留 quote pointer、不发网络；
/// 之后 RetrySend 可进入（不是永久 pending），且 invalid 仍在时保持 failed / 不 requeue。
#[test]
fn invalid_reply_fails_optimistic_row_keeps_pointer_and_is_retryable() {
    let transport = Arc::new(ScriptTransport::new());
    let handle = spawn_worker(Arc::clone(&transport), Duration::from_secs(2));
    login_and_sync(&handle, &transport);
    let urls_before = transport.urls().len();

    handle
        .command(UiCommand::Send {
            view_id: view::view_id("c1"),
            protocol_id: "c1".to_owned(),
            text: "引用不存在".to_owned(),
            client_msg_id: "cm-invalid-reply".to_owned(),
            at_ms: 1_766_580_000_000,
            reply_to_message_id: Some("m404".to_owned()),
        })
        .expect("入队 invalid_reply 发送");
    let events = wait_event(&handle, Duration::from_secs(5), |event| {
        matches!(event, WorkerEvent::SendSettled { .. })
    });
    assert_eq!(
        transport.urls().len(),
        urls_before,
        "invalid_reply 不得联网"
    );
    let settled = events
        .iter()
        .find_map(|event| match event {
            WorkerEvent::SendSettled {
                result, error_code, ..
            } => Some((result.clone(), error_code.clone())),
            _ => None,
        })
        .expect("SendSettled");
    assert!(settled.0.is_err());
    assert_eq!(
        settled.1.as_deref(),
        Some("invalid_reply"),
        "本地准备失败保留 invalid_reply 机读码"
    );

    let pending = events.iter().find_map(|event| match event {
        WorkerEvent::Core(inner) => inner.iter().find_map(|inner| match inner {
            Event::MessageAppended { message, .. }
                if message.client_msg_id.as_deref() == Some("cm-invalid-reply") =>
            {
                Some(message.clone())
            }
            _ => None,
        }),
        _ => None,
    });
    let pending = pending.expect("应先有 optimistic MessageAppended");
    assert_eq!(pending.state, pod_core::db::MessageState::Pending);
    assert_eq!(pending.reply_to_id.as_deref(), Some("m404"));
    assert_eq!(pending.reply_to_seq, None);

    let failed = events.iter().find_map(|event| match event {
        WorkerEvent::Core(inner) => inner.iter().find_map(|inner| match inner {
            Event::MessageUpdated { message, .. }
                if message.client_msg_id.as_deref() == Some("cm-invalid-reply")
                    && message.state == pod_core::db::MessageState::Failed =>
            {
                Some(message.clone())
            }
            _ => None,
        }),
        _ => None,
    });
    let failed = failed
        .expect("prepare 本地错误后必须有 MessageUpdated(failed)：不能永久 pending（task-115）");
    assert_eq!(
        failed.reply_to_id.as_deref(),
        Some("m404"),
        "失败行必须保留 quote pointer（可显示 quote block）"
    );
    assert_eq!(failed.reply_to_seq, None, "invalid target 不伪造 seq");

    // RetrySend 可用：不因 pending 永久化而被忽略；invalid 仍在时返回错误并保持 failed。
    let urls_before_retry = transport.urls().len();
    handle
        .command(UiCommand::RetrySend {
            protocol_id: "c1".to_owned(),
            text: "引用不存在".to_owned(),
            client_msg_id: "cm-invalid-reply".to_owned(),
        })
        .expect("入队重试");
    let retry_events = wait_event(&handle, Duration::from_secs(5), |event| {
        matches!(event, WorkerEvent::RetrySettled(_))
    });
    let retry = retry_events
        .iter()
        .find_map(|event| match event {
            WorkerEvent::RetrySettled(result) => Some(result.clone()),
            _ => None,
        })
        .expect("RetrySettled");
    assert!(retry.is_err(), "invalid pointer 仍存在时重试应失败而非成功");
    assert_eq!(
        transport.urls().len(),
        urls_before_retry,
        "重试 invalid_reply 不得联网"
    );
    assert!(
        !retry_events.iter().any(|event| match event {
            WorkerEvent::Core(inner) => inner.iter().any(|inner| matches!(
                inner,
                Event::MessageUpdated { message, .. }
                    if message.client_msg_id.as_deref() == Some("cm-invalid-reply")
                        && message.state == pod_core::db::MessageState::Pending
            )),
            _ => false,
        }),
        "invalid_reply 不得把 failed 行重新 reqqueue 成 pending：{retry_events:?}"
    );
}
