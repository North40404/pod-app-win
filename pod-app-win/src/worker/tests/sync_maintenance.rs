//! H1 S2 Windows adapter tests: SyncMaintenanceScheduler triggers/action/report/wake/effects.

use super::*;
use pod_core::runtime::SyncTrigger;
use pod_core::sync::{BackfillReason, BackfillRequest};

fn page_message_json(conversation_id: &str, seq: i64) -> serde_json::Value {
    serde_json::json!({
        "messageId": format!("m{seq}"),
        "conversationId": conversation_id,
        "seq": seq,
        "sender": {"kind": "agent", "id": "a1", "name": "助手"},
        "text": format!("补回消息 {seq}"),
        "at": 1_766_580_000_000_i64 + seq,
        "attachments": [],
        "mentions": []
    })
}

fn message_page_json(
    conversation_id: &str,
    seqs: &[i64],
    has_more: bool,
    last_seq: i64,
) -> serde_json::Value {
    let messages: Vec<serde_json::Value> = seqs
        .iter()
        .map(|seq| page_message_json(conversation_id, *seq))
        .collect();
    serde_json::json!({
        "conversationId": conversation_id,
        "messages": messages,
        "hasMore": has_more,
        "headSeq": seqs.first(),
        "tailSeq": seqs.last(),
        "lastSeq": last_seq
    })
}

fn page_json(
    conversation_id: &str,
    from: i64,
    to: i64,
    has_more: bool,
    last_seq: i64,
) -> serde_json::Value {
    let messages: Vec<serde_json::Value> = (from..=to)
        .map(|seq| page_message_json(conversation_id, seq))
        .collect();
    serde_json::json!({
        "conversationId": conversation_id,
        "messages": messages,
        "hasMore": has_more,
        "headSeq": from,
        "tailSeq": to,
        "lastSeq": last_seq,
    })
}

fn sync_doc_with(conversations: &[(&str, i64)]) -> serde_json::Value {
    let conversations: Vec<serde_json::Value> = conversations
        .iter()
        .map(|(id, last_seq)| {
            serde_json::json!({
                "conversationId": id,
                "type": "dm_agent",
                "title": format!("会话{id}"),
                "lastSeq": last_seq,
            })
        })
        .collect();
    serde_json::json!({
        "rev": 2,
        "doc": { "rev": 2, "conversations": conversations }
    })
}

fn message_urls(transport: &ScriptTransport) -> Vec<String> {
    transport
        .urls()
        .into_iter()
        .filter(|url| url.contains("/conversations/") && url.contains("/messages"))
        .collect()
}

fn inject_backfill(worker: &mut Worker, conversation_id: &str, after_seq: i64, until_seq: i64) {
    let core = worker.core.as_mut().expect("core 应已打开");
    let produced = core
        .apply_sync_event(SyncEvent::BackfillNeeded(BackfillRequest {
            conversation_id: conversation_id.to_owned(),
            after_seq,
            until_seq,
            reason: BackfillReason::GapOnLiveFrame,
        }))
        .expect("apply_sync_event(BackfillNeeded)");
    assert!(
        produced
            .iter()
            .any(|event| matches!(event, Event::BackfillNeeded(_))),
        "BackfillNeeded 应进入 core 事件队列"
    );
}

/// 开始一次登录（脚本含 warm candidates）；不 poll 同步结果，由测试自行设置 active 后再 pump。
fn begin_login_with_sync_doc(
    worker: &mut Worker,
    transport: &ScriptTransport,
    conversations: &[(&str, i64)],
) {
    transport.respond_ok(info_json());
    transport.respond_ok(register_json());
    transport.respond_ok(sync_doc_with(conversations));
    transport.respond_ok(serde_json::json!({"conversations": []}));
    worker.handle_login(login_request(true), LoginMode::Manual);
}

#[test]
fn scheduler_config_maps_worker_backfill_compat_fields() {
    let mut config = WorkerConfig::in_memory(Arc::new(ScriptTransport::new()));
    config.backfill_max_attempts = 5;
    config.backfill_backoff = [Duration::from_millis(7), Duration::from_millis(9)];
    let mapped = crate::worker::sync_maintenance::scheduler_config_for_worker(&config);
    assert_eq!(mapped.backfill_limit, 100);
    assert_eq!(mapped.backfill_max_rounds, 10);
    assert_eq!(mapped.backfill_max_attempts, 5);
    assert_eq!(mapped.backfill_retry_ms, [7, 9]);
    assert_eq!(mapped.warm_retry_base_ms, 500);
    assert_eq!(mapped.warm_retry_cap_ms, 30_000);
    assert_eq!(mapped.warm_background_burst, 4);
    assert_eq!(
        crate::worker::sync_maintenance::default_backfill_max_attempts(),
        3
    );
    assert_eq!(
        crate::worker::sync_maintenance::default_backfill_backoff(),
        [Duration::from_millis(500), Duration::from_millis(1_000)]
    );
    let (worker, _rx) = manual_worker(Arc::new(ScriptTransport::new()));
    assert_eq!(worker.sync_scheduler.config().backfill_max_attempts, 3);
    assert_eq!(worker.sync_scheduler.config().backfill_retry_ms, [1, 2]);
}

/// BackfillNeeded → scheduler action → core.backfill_conversation → 成功静默；下一轮 pump 才转发。
#[test]
fn backfill_needed_drives_action_then_next_pump_forwards_messages_silently() {
    let transport = Arc::new(ScriptTransport::new());
    let (mut worker, rx) = manual_worker(Arc::clone(&transport));
    login_worker(&mut worker, &transport, &rx);
    inject_backfill(&mut worker, "c1", 0, 2);
    transport.respond_ok(message_page_json("c1", &[1, 2], false, 2));
    worker.pump_core_events();
    let first = drain_events(&rx);
    assert!(
        !first
            .iter()
            .any(|event| matches!(event, WorkerEvent::Notice(_))),
        "成功补拉应静默：{first:?}"
    );
    assert!(
        !first.iter().any(|event| matches!(event, WorkerEvent::Core(inner) if inner.iter().any(|inner| matches!(inner, Event::MessageAppended { .. })))),
        "不得在本次调用内递归转发补回消息：{first:?}"
    );
    let urls = transport.urls();
    let backfill_url = urls
        .iter()
        .find(|url| url.contains("/conversations/c1/messages") && url.contains("afterSeq="))
        .unwrap_or_else(|| panic!("应有 afterSeq 补拉：{urls:?}"));
    assert!(backfill_url.contains("limit=100"), "{backfill_url}");
    assert!(backfill_url.contains("afterSeq=0"), "{backfill_url}");
    assert_eq!(
        urls.iter()
            .filter(|url| url.contains("/conversations/c1/messages") && url.contains("afterSeq="))
            .count(),
        1
    );
    let page = worker
        .core
        .as_ref()
        .unwrap()
        .messages_page("c1", MessageAnchor::Latest, 50)
        .unwrap();
    assert_eq!(
        page.messages.iter().map(|row| row.seq).collect::<Vec<_>>(),
        vec![1, 2]
    );
    worker.pump_core_events();
    let second = drain_events(&rx);
    let appended: Vec<(i64, bool)> = second
        .iter()
        .filter_map(|event| match event {
            WorkerEvent::Core(inner) => Some(inner),
            _ => None,
        })
        .flatten()
        .filter_map(|event| match event {
            Event::MessageAppended { message, replay } => Some((message.seq, *replay)),
            _ => None,
        })
        .collect();
    assert_eq!(appended, vec![(1, true), (2, true)]);
    assert!(
        second
            .iter()
            .any(|event| matches!(event, WorkerEvent::Conversations(_)))
    );
    assert!(
        !second
            .iter()
            .any(|event| matches!(event, WorkerEvent::Notice(_)))
    );
    assert_eq!(transport.pending(), 0);
}

/// 同会话的新 gap 在 host 不建本地队列：全部丢给 scheduler merge（[0,1]+[2,3]→[0,3]）。
#[test]
fn backfill_needed_same_conversation_gaps_merge_before_action() {
    let transport = Arc::new(ScriptTransport::new());
    let (mut worker, rx) = manual_worker(Arc::clone(&transport));
    login_worker(&mut worker, &transport, &rx);
    inject_backfill(&mut worker, "c1", 0, 1);
    inject_backfill(&mut worker, "c1", 2, 3);
    transport.respond_ok(message_page_json("c1", &[1, 2, 3], false, 3));
    worker.pump_core_events();
    let urls: Vec<String> = transport
        .urls()
        .into_iter()
        .filter(|url| url.contains("afterSeq="))
        .collect();
    assert_eq!(
        urls.len(),
        1,
        "同会话 queue gap 应合并成一次 action：{urls:?}"
    );
    assert!(urls[0].contains("afterSeq=0"), "{:?}", urls);
    let page = worker
        .core
        .as_ref()
        .unwrap()
        .messages_page("c1", MessageAnchor::Latest, 50)
        .unwrap();
    assert_eq!(
        page.messages.iter().map(|row| row.seq).collect::<Vec<_>>(),
        vec![1, 2, 3]
    );
    assert!(
        !drain_events(&rx)
            .iter()
            .any(|event| matches!(event, WorkerEvent::Notice(_)))
    );
}

/// 404 → 一次 Notice、无重试；后续新 gap 仍正常工作。
#[test]
fn backfill_404_emits_notice_once_and_next_gap_still_works() {
    let transport = Arc::new(ScriptTransport::new());
    let (mut worker, rx) = manual_worker(Arc::clone(&transport));
    login_worker(&mut worker, &transport, &rx);
    inject_backfill(&mut worker, "c1", 0, 3);
    transport.respond_error(404, "not_found", "会话不存在或已删除");
    worker.pump_core_events();
    let events = drain_events(&rx);
    let notices: Vec<String> = events
        .iter()
        .filter_map(|event| match event {
            WorkerEvent::Notice(text) => Some(text.clone()),
            _ => None,
        })
        .collect();
    assert_eq!(notices.len(), 1, "404 恰好一条 Notice：{events:?}");
    assert!(
        notices[0].contains("消息补拉失败") && notices[0].contains("404"),
        "{}",
        notices[0]
    );
    assert!(
        events
            .iter()
            .all(|event| !matches!(event, WorkerEvent::Core(_)))
    );
    assert_eq!(
        transport
            .urls()
            .iter()
            .filter(|url| url.contains("afterSeq="))
            .count(),
        1
    );
    assert_eq!(transport.pending(), 0);
    inject_backfill(&mut worker, "c1", 0, 1);
    transport.respond_ok(message_page_json("c1", &[1], false, 1));
    worker.pump_core_events();
    assert!(
        !drain_events(&rx)
            .iter()
            .any(|event| matches!(event, WorkerEvent::Notice(_)))
    );
}

/// retryable 失败由 scheduler 用 report now_ms + wake_at 驱动（不睡真实时间）；3 次后 deferred + 一次 Notice；
/// trigger 后 fresh 预算重试成功。
#[test]
fn backfill_retryable_uses_scheduler_now_wake_then_deferred_recovers_on_trigger() {
    let transport = Arc::new(ScriptTransport::new());
    let (mut worker, rx) = manual_worker(Arc::clone(&transport));
    login_worker(&mut worker, &transport, &rx);
    worker.sync_set_test_now_ms(1_000);
    inject_backfill(&mut worker, "c1", 0, 4);
    transport.respond_error(500, "internal", "服务端临时错误");
    transport.respond_error(500, "internal", "服务端临时错误");
    transport.respond_error(500, "internal", "服务端临时错误");
    worker.pump_core_events();
    let first = drain_events(&rx);
    assert!(
        !first
            .iter()
            .any(|event| matches!(event, WorkerEvent::Notice(_))),
        "第一次 transient 只退避：{first:?}"
    );
    assert_eq!(worker.sync_wake_at_ms, Some(1_001));
    assert_eq!(
        transport
            .urls()
            .iter()
            .filter(|url| url.contains("afterSeq="))
            .count(),
        1
    );
    worker.pump_core_events();
    assert_eq!(
        transport
            .urls()
            .iter()
            .filter(|url| url.contains("afterSeq="))
            .count(),
        1,
        "未到 wake 不消费 next"
    );
    worker.sync_set_test_now_ms(1_001);
    worker.pump_core_events();
    assert_eq!(worker.sync_wake_at_ms, Some(1_003));
    assert_eq!(
        transport
            .urls()
            .iter()
            .filter(|url| url.contains("afterSeq="))
            .count(),
        2
    );
    worker.sync_set_test_now_ms(1_002);
    worker.pump_core_events();
    assert_eq!(
        transport
            .urls()
            .iter()
            .filter(|url| url.contains("afterSeq="))
            .count(),
        2
    );
    worker.sync_set_test_now_ms(1_003);
    worker.pump_core_events();
    let events = drain_events(&rx);
    let notices: Vec<_> = events
        .iter()
        .filter_map(|event| match event {
            WorkerEvent::Notice(text) => Some(text.clone()),
            _ => None,
        })
        .collect();
    assert_eq!(notices.len(), 1, "RetryExhausted 只提示一次：{events:?}");
    assert!(
        notices[0].contains("消息补拉失败") && notices[0].contains("重试已用尽"),
        "{}",
        notices[0]
    );
    assert_eq!(
        transport
            .urls()
            .iter()
            .filter(|url| url.contains("afterSeq="))
            .count(),
        3
    );
    assert_eq!(worker.sync_scheduler.queue_len(), 0);
    assert_eq!(worker.sync_scheduler.deferred_len(), 1);
    assert_eq!(worker.sync_wake_at_ms, None, "deferred 无自动 timer");
    worker.pump_core_events();
    assert_eq!(
        transport
            .urls()
            .iter()
            .filter(|url| url.contains("afterSeq="))
            .count(),
        3,
        "deferred 无 trigger 不重试"
    );
    assert_eq!(
        drain_events(&rx)
            .iter()
            .filter(|event| matches!(event, WorkerEvent::Notice(_)))
            .count(),
        0
    );
    worker.sync_trigger(SyncTrigger::RefreshSucceeded);
    assert_eq!(worker.sync_scheduler.queue_len(), 1);
    transport.respond_ok(message_page_json("c1", &[1, 2, 3, 4], false, 4));
    worker.sync_set_test_now_ms(1_005);
    worker.pump_core_events();
    assert_eq!(
        transport
            .urls()
            .iter()
            .filter(|url| url.contains("afterSeq="))
            .count(),
        4,
        "trigger promote 后 fresh 预算重试"
    );
    assert!(
        !drain_events(&rx)
            .iter()
            .any(|event| matches!(event, WorkerEvent::Notice(_)))
    );
    assert_eq!(worker.sync_scheduler.queue_len(), 0);
    assert_eq!(worker.sync_scheduler.deferred_len(), 0);
}

/// NotReady → 静默 deferred（无 attempt/Notice/timer）；RefreshSucceeded trigger 后 fresh 重试成功。
#[test]
fn backfill_not_ready_is_silent_deferred_without_timer_and_recovers_on_trigger() {
    let transport = Arc::new(ScriptTransport::new());
    let (mut worker, rx) = manual_worker(Arc::clone(&transport));
    login_worker(&mut worker, &transport, &rx);
    worker.sync_set_test_now_ms(2_000);
    inject_backfill(&mut worker, "c1", 0, 3);
    transport.push(
        Duration::ZERO,
        Err(CoreError::NotReady {
            reason: "maintenance".to_owned(),
        }),
    );
    worker.pump_core_events();
    let events = drain_events(&rx);
    assert!(
        !events
            .iter()
            .any(|event| matches!(event, WorkerEvent::Notice(_))),
        "NotReady 应静默：{events:?}"
    );
    assert_eq!(
        transport
            .urls()
            .iter()
            .filter(|url| url.contains("afterSeq="))
            .count(),
        1
    );
    assert_eq!(worker.sync_scheduler.queue_len(), 0);
    assert_eq!(worker.sync_scheduler.deferred_len(), 1);
    assert_eq!(worker.sync_wake_at_ms, None, "NotReady backfill 无 timer");
    worker.pump_core_events();
    assert_eq!(
        transport
            .urls()
            .iter()
            .filter(|url| url.contains("afterSeq="))
            .count(),
        1
    );
    worker.sync_trigger(SyncTrigger::RefreshSucceeded);
    transport.respond_ok(message_page_json("c1", &[1, 2, 3], false, 3));
    worker.pump_core_events();
    assert_eq!(
        transport
            .urls()
            .iter()
            .filter(|url| url.contains("afterSeq="))
            .count(),
        2
    );
    assert!(
        !drain_events(&rx)
            .iter()
            .any(|event| matches!(event, WorkerEvent::Notice(_)))
    );
    assert_eq!(worker.sync_scheduler.queue_len(), 0);
}

/// host 单次调用超时 → Transient facts → scheduler attempt2 重试；不 Notice，active 不悬挂。
#[test]
fn backfill_timeout_maps_to_transient_without_notice_and_action_is_not_stuck() {
    let transport = Arc::new(ScriptTransport::new());
    let (mut worker, rx) = manual_worker(Arc::clone(&transport));
    login_worker(&mut worker, &transport, &rx);
    worker.sync_set_test_now_ms(5_000);
    worker.config.command_timeout = Duration::from_millis(20);
    inject_backfill(&mut worker, "c1", 0, 2);
    transport.respond_ok_after(
        Duration::from_millis(100),
        message_page_json("c1", &[1, 2], false, 2),
    );
    worker.pump_core_events();
    let events = drain_events(&rx);
    assert!(
        !events
            .iter()
            .any(|event| matches!(event, WorkerEvent::Notice(_))),
        "timeout transient 不应 Notice：{events:?}"
    );
    assert_eq!(worker.sync_wake_at_ms, Some(5_001));
    assert_eq!(
        transport
            .urls()
            .iter()
            .filter(|url| url.contains("afterSeq="))
            .count(),
        1
    );
    worker.sync_set_test_now_ms(5_001);
    transport.respond_ok(message_page_json("c1", &[1, 2], false, 2));
    worker.pump_core_events();
    assert_eq!(
        transport
            .urls()
            .iter()
            .filter(|url| url.contains("afterSeq="))
            .count(),
        2,
        "active 必须已释放，重试可执行"
    );
    assert_eq!(worker.sync_scheduler.queue_len(), 0);
    assert!(
        !drain_events(&rx)
            .iter()
            .any(|event| matches!(event, WorkerEvent::Notice(_)))
    );
}

/// Online gate：Offline 后 timer 到点也不发 action；Online 后已到期 retry 立即执行（保留 queued）。
#[test]
fn online_gate_blocks_due_retry_until_online_then_runs_immediately() {
    let transport = Arc::new(ScriptTransport::new());
    let (mut worker, rx) = manual_worker(Arc::clone(&transport));
    login_worker(&mut worker, &transport, &rx);
    worker.sync_set_test_now_ms(2_000);
    inject_backfill(&mut worker, "c1", 0, 2);
    transport.respond_error(500, "internal", "临时错误");
    worker.pump_core_events();
    assert_eq!(worker.sync_wake_at_ms, Some(2_001));
    worker.sync_set_test_now_ms(2_001);
    worker.on_connection_phase(SyncPhase::Offline);
    let _ = drain_events(&rx);
    worker.pump_core_events();
    assert_eq!(
        transport
            .urls()
            .iter()
            .filter(|url| url.contains("afterSeq="))
            .count(),
        1,
        "Offline 不消费 next"
    );
    assert_eq!(
        worker.sync_scheduler.queue_len(),
        1,
        "Offline 只关 gate，保留 queue/retry_at"
    );
    worker.sync_set_test_now_ms(2_100);
    worker.pump_core_events();
    assert_eq!(
        transport
            .urls()
            .iter()
            .filter(|url| url.contains("afterSeq="))
            .count(),
        1
    );
    transport.respond_ok(message_page_json("c1", &[1, 2], false, 2));
    worker.on_connection_phase(SyncPhase::Online);
    worker.pump_core_events();
    assert_eq!(
        transport
            .urls()
            .iter()
            .filter(|url| url.contains("afterSeq="))
            .count(),
        2,
        "Online 后已到期 retry 立即可执行"
    );
    assert_eq!(worker.sync_scheduler.queue_len(), 0);
    assert!(
        !drain_events(&rx)
            .iter()
            .any(|event| matches!(event, WorkerEvent::Notice(_)))
    );
}

/// 登录成功：旧 scheduler queue 被 reset；AuthSucceeded/Online 的顺序不能被后置 reset 抹掉。
#[test]
fn login_resets_old_scheduler_state_and_ends_online() {
    let transport = Arc::new(ScriptTransport::new());
    let (mut worker, rx) = manual_worker(Arc::clone(&transport));
    worker.sync_scheduler.enqueue_backfill("old", 0, 99);
    assert_eq!(worker.sync_scheduler.queue_len(), 1);
    login_worker(&mut worker, &transport, &rx);
    assert_eq!(
        worker.sync_scheduler.queue_len(),
        0,
        "登录 reset 清掉旧 gap"
    );
    assert!(
        worker.sync_scheduler.is_online(),
        "登录成功后 Online trigger 生效且无后置 reset"
    );
    assert!(
        !transport.urls().iter().any(|url| url.contains("afterSeq=")),
        "旧 gap 不得被执行：{:?}",
        transport.urls()
    );
}

/// warm transient（503）：默认 500ms 退避由 report now_ms 算、只日志不 Notice；到 wake 后成功。
#[test]
fn warm_transient_backoff_is_timer_driven_and_logs_only() {
    let transport = Arc::new(ScriptTransport::new());
    let (mut worker, rx) = manual_worker(Arc::clone(&transport));
    worker.sync_set_test_now_ms(2_000);
    begin_login_with_sync_doc(&mut worker, &transport, &[("c1", 1000)]);
    transport.respond_error(503, "service_unavailable", "暂时不可用");
    pump_net_until(&mut worker, Duration::from_secs(5), |worker| {
        !worker.sync_in_flight
    });
    let events = drain_events(&rx);
    assert!(
        !events
            .iter()
            .any(|event| matches!(event, WorkerEvent::Notice(_))),
        "warm transient 不 Notice：{events:?}"
    );
    assert_eq!(message_urls(&transport).len(), 1);
    assert_eq!(
        worker.sync_wake_at_ms,
        Some(2_500),
        "warm 首次 transient 500ms 退避"
    );
    worker.pump_core_events();
    assert_eq!(message_urls(&transport).len(), 1, "未到 wake 不重复 warm");
    worker.sync_set_test_now_ms(2_499);
    worker.pump_core_events();
    assert_eq!(message_urls(&transport).len(), 1);
    worker.sync_set_test_now_ms(2_500);
    transport.respond_ok(page_json("c1", 801, 1000, false, 1000));
    worker.pump_core_events();
    assert_eq!(message_urls(&transport).len(), 2, "到 wake 后重试成功");
    assert!(
        worker
            .core
            .as_ref()
            .unwrap()
            .pending_warm_starts()
            .unwrap()
            .is_empty()
    );
    assert!(
        !drain_events(&rx)
            .iter()
            .any(|event| matches!(event, WorkerEvent::Notice(_)))
    );
    assert_eq!(worker.sync_wake_at_ms, None);
}

/// warm NotReady：独立 500ms 短退避 timer、无 Notice/WarmFailed；到 wake 后成功。
#[test]
fn warm_not_ready_has_short_timer_without_failure_notice() {
    let transport = Arc::new(ScriptTransport::new());
    let (mut worker, rx) = manual_worker(Arc::clone(&transport));
    worker.sync_set_test_now_ms(3_000);
    begin_login_with_sync_doc(&mut worker, &transport, &[("c1", 1000)]);
    transport.push(
        Duration::ZERO,
        Err(CoreError::NotReady {
            reason: "warm maintain".to_owned(),
        }),
    );
    pump_net_until(&mut worker, Duration::from_secs(5), |worker| {
        !worker.sync_in_flight
    });
    let events = drain_events(&rx);
    assert!(
        !events
            .iter()
            .any(|event| matches!(event, WorkerEvent::Notice(_))),
        "warm NotReady 不 Notice：{events:?}"
    );
    assert_eq!(message_urls(&transport).len(), 1);
    assert_eq!(
        worker.sync_wake_at_ms,
        Some(3_500),
        "warm NotReady 使用 500ms 短退避 timer"
    );
    assert_eq!(
        worker.sync_scheduler.warm_candidate_count(),
        1,
        "NotReady 不删 candidate"
    );
    worker.pump_core_events();
    assert_eq!(message_urls(&transport).len(), 1);
    worker.sync_set_test_now_ms(3_500);
    transport.respond_ok(page_json("c1", 801, 1000, false, 1000));
    worker.pump_core_events();
    assert_eq!(message_urls(&transport).len(), 2);
    assert!(
        worker
            .core
            .as_ref()
            .unwrap()
            .pending_warm_starts()
            .unwrap()
            .is_empty()
    );
    assert!(
        !drain_events(&rx)
            .iter()
            .any(|event| matches!(event, WorkerEvent::Notice(_)))
    );
}

/// warm terminal（404）：一次性只日志、无 Notice、无 timer；trigger 不解除同 (conv,gen) suppress。
#[test]
fn warm_terminal_404_logs_only_and_stays_suppressed_across_triggers() {
    let transport = Arc::new(ScriptTransport::new());
    let (mut worker, rx) = manual_worker(Arc::clone(&transport));
    worker.sync_set_test_now_ms(4_000);
    begin_login_with_sync_doc(&mut worker, &transport, &[("c1", 1000)]);
    transport.respond_error(404, "not_found", "会话不存在");
    pump_net_until(&mut worker, Duration::from_secs(5), |worker| {
        !worker.sync_in_flight
    });
    let events = drain_events(&rx);
    assert!(
        !events
            .iter()
            .any(|event| matches!(event, WorkerEvent::Notice(_))),
        "warm terminal 默认只日志：{events:?}"
    );
    assert_eq!(message_urls(&transport).len(), 1);
    assert_eq!(worker.sync_wake_at_ms, None, "terminal 无 timer");
    assert_eq!(
        worker.sync_scheduler.warm_candidate_count(),
        1,
        "候选仍 warm_pending（继续 suspend gap）"
    );
    worker.sync_set_test_now_ms(5_000);
    worker.pump_core_events();
    assert_eq!(message_urls(&transport).len(), 1, "terminal 不自动重试");
    worker.sync_trigger(SyncTrigger::RefreshSucceeded);
    worker.pump_core_events();
    assert_eq!(
        message_urls(&transport).len(),
        1,
        "trigger 不解除 terminal suppress"
    );
    assert_eq!(worker.sync_wake_at_ms, None);
    assert!(
        !drain_events(&rx)
            .iter()
            .any(|event| matches!(event, WorkerEvent::Notice(_)))
    );
}

/// active conversation 是 foreground：先 warm c2，再 core 顺序 c1；当前会话成功 reload Messages。
#[test]
fn warm_foreground_priority_reloads_active_and_then_warms_remaining() {
    let transport = Arc::new(ScriptTransport::new());
    let (mut worker, rx) = manual_worker(Arc::clone(&transport));
    transport.respond_ok(info_json());
    transport.respond_ok(register_json());
    transport.respond_ok(sync_doc_with(&[("c1", 1000), ("c2", 500)]));
    transport.respond_ok(serde_json::json!({"conversations": []}));
    worker.handle_login(login_request(true), LoginMode::Manual);
    // 在首次 sync 结果被 poll 前记录当前会话 c2（foreground hint）。
    worker.handle_load_messages(view::view_id("c2"), "c2");
    let _ = drain_events(&rx);
    transport.respond_ok(page_json("c2", 1, 25, false, 500));
    transport.respond_ok(page_json("c1", 801, 1000, false, 1000));
    pump_net_until(&mut worker, Duration::from_secs(5), |worker| {
        !worker.sync_in_flight
    });
    let urls = message_urls(&transport);
    assert_eq!(urls.len(), 2, "loop 应先 c2（foreground）再 c1：{urls:?}");
    assert!(urls[0].contains("/conversations/c2/messages"), "{urls:?}");
    assert!(urls[1].contains("/conversations/c1/messages"), "{urls:?}");
    assert!(
        urls[0].contains("limit=200") && !urls[0].contains("afterSeq"),
        "{}",
        urls[0]
    );
    assert!(
        worker
            .core
            .as_ref()
            .unwrap()
            .pending_warm_starts()
            .unwrap()
            .is_empty()
    );
    let events = drain_events(&rx);
    let warm_success = events
        .iter()
        .rev()
        .find_map(|event| match event {
            WorkerEvent::Messages {
                rows, warm_pending, ..
            } => Some((rows.len(), *warm_pending)),
            _ => None,
        })
        .expect("c2 warm 成功后 handle_load_messages 应重发 Messages");
    assert_eq!(
        warm_success,
        (25, false),
        "当前会话 warm 成功后真实窗口清 warm_pending"
    );
    assert!(
        !events
            .iter()
            .any(|event| matches!(event, WorkerEvent::Notice(_)))
    );
}

/// warm 成功（report 后下一轮）会 crop queue gap 并按 core high-water 继续 backfill；active reload 保留。
#[test]
fn warm_completed_crops_gap_then_backfills_remaining_and_reloads_active() {
    let transport = Arc::new(ScriptTransport::new());
    let (mut worker, rx) = manual_worker(Arc::clone(&transport));
    worker.sync_set_test_now_ms(6_000);
    begin_login_with_sync_doc(&mut worker, &transport, &[("c1", 1000)]);
    transport.respond_error(503, "service_unavailable", "暂时不可用");
    pump_net_until(&mut worker, Duration::from_secs(5), |worker| {
        !worker.sync_in_flight
    });
    let _ = drain_events(&rx);
    // warm 仍在 pending 时，核心不会发 BackfillNeeded；这里直接向 scheduler 摆一个同会话宽 gap，
    // 验证 scheduler 的 warm-success crop + 剩余 gap 下一轮立即 backfill（host 无策略）。
    worker.sync_scheduler.enqueue_backfill("c1", 0, 2_000);
    assert_eq!(worker.sync_scheduler.queue_len(), 1);
    worker.sync_set_test_now_ms(6_500);
    transport.respond_ok(page_json("c1", 801, 1000, false, 1000));
    transport.respond_ok(message_page_json("c1", &[1001, 1002], false, 1002));
    worker.pump_core_events();
    let urls = message_urls(&transport);
    assert_eq!(urls.len(), 3, "warm + 剩余 gap backfill：{urls:?}");
    assert!(urls[1].contains("limit=200"), "{}", urls[1]);
    assert!(
        urls[2].contains("afterSeq=1000"),
        "warm 成功后按 high-water crop gap：{urls:?}"
    );
    assert_eq!(worker.sync_scheduler.queue_len(), 0);
    assert_eq!(worker.sync_scheduler.deferred_len(), 0);
    let events = drain_events(&rx);
    assert!(
        !events
            .iter()
            .any(|event| matches!(event, WorkerEvent::Notice(_))),
        "crop 后 backfill 成功应静默：{events:?}"
    );
    let rows = worker
        .core
        .as_ref()
        .unwrap()
        .messages_page("c1", MessageAnchor::Latest, 200)
        .unwrap();
    assert!(rows.messages.iter().any(|row| row.seq == 1002));
}

/// 未登录时 BackfillNeeded 不执行（在线门控）；登录 reset 后也不会补执行旧 gap。
#[test]
fn backfill_is_not_executed_when_not_logged_in() {
    let transport = Arc::new(ScriptTransport::new());
    let (mut worker, rx) = manual_worker(Arc::clone(&transport));
    inject_backfill(&mut worker, "c1", 0, 3);
    worker.pump_core_events();
    let events = drain_events(&rx);
    assert!(
        !events
            .iter()
            .any(|event| matches!(event, WorkerEvent::Notice(_)))
    );
    assert!(
        !transport.urls().iter().any(|url| url.contains("afterSeq=")),
        "未登录不得发补拉请求"
    );
    assert_eq!(
        worker.sync_scheduler.queue_len(),
        1,
        "scheduler 可持有 event，但 host gate 不消费 next"
    );
}

/// reset 清空 scheduler/wake；旧 epoch 的 queue/deferred 不再可执行（R6 reset 兜底）。
#[test]
fn reset_warm_start_state_clears_all_and_bumps_epoch() {
    let transport = Arc::new(ScriptTransport::new());
    let (mut worker, _rx) = manual_worker(Arc::clone(&transport));
    login_worker(&mut worker, &transport, &_rx);
    let epoch = worker.sync_scheduler.epoch();
    worker.sync_scheduler.enqueue_backfill("c1", 0, 10);
    worker.sync_scheduler.hint_warm_start("c2", true);
    worker.sync_wake_at_ms = Some(123);
    worker.reset_warm_start_state();
    assert!(worker.sync_scheduler.epoch() > epoch);
    assert_eq!(worker.sync_scheduler.queue_len(), 0);
    assert_eq!(worker.sync_scheduler.deferred_len(), 0);
    assert_eq!(worker.sync_wake_at_ms, None);
    assert!(worker.active_conversation.is_none());
    worker.pump_core_events();
    assert!(!transport.urls().iter().any(|url| url.contains("afterSeq=")));
}

/// 401/AuthRequired：scheduler 清空、host 不发 Notice；下一轮 pump 走既有 LoggedOut 路径；
/// 认证失效后新 BackfillNeeded 不再联网（online/login gate）。
#[test]
fn backfill_auth_required_is_silent_and_next_pump_logs_out() {
    let transport = Arc::new(ScriptTransport::new());
    let (mut worker, rx) = manual_worker(Arc::clone(&transport));
    login_worker(&mut worker, &transport, &rx);
    worker.sync_set_test_now_ms(9_000);
    inject_backfill(&mut worker, "c1", 0, 3);
    transport.respond_error(401, "invalid_token", "token 已失效");
    worker.pump_core_events();
    let first = drain_events(&rx);
    assert!(
        !first
            .iter()
            .any(|event| matches!(event, WorkerEvent::Notice(_))),
        "401 不弹 Notice：{first:?}"
    );
    assert_eq!(
        transport
            .urls()
            .iter()
            .filter(|url| url.contains("afterSeq="))
            .count(),
        1
    );
    assert_eq!(
        worker.sync_scheduler.queue_len(),
        0,
        "AuthRequired 清 scheduler 状态"
    );
    assert_eq!(worker.sync_scheduler.deferred_len(), 0);
    worker.pump_core_events();
    let next = drain_events(&rx);
    assert!(
        next.iter()
            .any(|event| matches!(event, WorkerEvent::LoggedOut { .. })),
        "下一轮 pump 应走既有 AuthRequired → LoggedOut：{next:?}"
    );
    assert!(
        !next
            .iter()
            .any(|event| matches!(event, WorkerEvent::Notice(_)))
    );
    assert!(!worker.logged_in);
    inject_backfill(&mut worker, "c1", 0, 1);
    worker.pump_core_events();
    assert_eq!(
        transport
            .urls()
            .iter()
            .filter(|url| url.contains("afterSeq="))
            .count(),
        1,
        "认证失效后不得再发补拉请求"
    );
    assert!(
        !drain_events(&rx)
            .iter()
            .any(|event| matches!(event, WorkerEvent::Notice(_)))
    );
}

/// complete=false 有进展：host loop 按 action.after_seq 继续下一 round；立即续调直到 complete，静默。
#[test]
fn backfill_rounds_continue_from_last_seq_until_complete() {
    let transport = Arc::new(ScriptTransport::new());
    let (mut worker, rx) = manual_worker(Arc::clone(&transport));
    login_worker(&mut worker, &transport, &rx);
    worker.sync_set_test_now_ms(1_000);
    // core incomplete 判定 = 满页 100 且 last_seq < until；150 缺口需 100+50 两 round。
    inject_backfill(&mut worker, "c1", 0, 150);
    transport.respond_ok(page_json("c1", 1, 100, true, 100));
    transport.respond_ok(page_json("c1", 101, 150, false, 150));
    worker.pump_core_events();
    let urls: Vec<String> = transport
        .urls()
        .into_iter()
        .filter(|url| url.contains("afterSeq="))
        .collect();
    assert_eq!(
        urls.len(),
        2,
        "第一 round 满页 incomplete → 用 afterSeq=lastSeq 续调：{urls:?}"
    );
    assert!(
        urls[0].contains("afterSeq=0") && urls[0].contains("limit=100"),
        "{}",
        urls[0]
    );
    assert!(
        urls[1].contains("afterSeq=100") && urls[1].contains("limit=100"),
        "{}",
        urls[1]
    );
    let events = drain_events(&rx);
    assert!(
        !events
            .iter()
            .any(|event| matches!(event, WorkerEvent::Notice(_))),
        "续调成功应静默：{events:?}"
    );
    assert_eq!(worker.sync_scheduler.queue_len(), 0);
    let page = worker
        .core
        .as_ref()
        .unwrap()
        .messages_page("c1", MessageAnchor::Latest, 200)
        .unwrap();
    assert_eq!(page.messages.len(), 150);
    assert_eq!(page.messages.last().map(|row| row.seq), Some(150));
}
