//! M4 D-BF10 本地缺口对账的 worker 接线测试（`14-M4契约.md` §1.2）。
//!
//! 覆盖：`pump_core_events` 在 `apply_pending_sync_events` 之后、`poll_events` 之前调用
//! `reconcile_backfill_gaps_if_due`；对账合成的 `BackfillNeeded` 与同步事件**同批**取出，
//! 由既有 Backfill 流程在同一轮 pump 内补拉（下一轮 pump 再转发补回的消息）；在线前 `if_due`
//! 不制造噪声；即使 apply 批次为空也不提前 return；对账错误 → Notice 且不阻断同批 poll。

use super::*;

use pod_core::db::ConversationUpsert;
use pod_core::protocol::types::ConversationType;
use pod_core::sync::{AppendAll, MemorySink, SseClientConfig, StaticToken, SyncDeps};

/// 挂载一个「只登记、不驱动」的同步监督器（测试自持 runtime，不跑任务、不联网）。
///
/// `Core::reconcile_backfill_gaps_if_due` 的前置之一是 `sync.is_some()`；真实宿主由
/// `start_sse` → `start_sync_authenticated` 提供，测试用同一公共入口 `Core::start_sync`。
fn attach_test_sync(worker: &mut Worker, runtime: &tokio::runtime::Runtime) {
    let core = worker.core.as_mut().expect("core 应已打开");
    let deps = SyncDeps::new(
        SseClientConfig::new("http://127.0.0.1:8800", Role::App, ACCOUNT_ID, "d1"),
        Arc::new(MemorySink::new()),
        Arc::new(AppendAll),
        Arc::new(StaticToken::new("worker-test-token".to_owned())),
    );
    core.start_sync(runtime.handle(), deps)
        .expect("start_sync（测试夹具，不驱动 runtime）");
}

/// 让 core 认为同步已上线（`last_phase = Online`），并把 `ConnectionChanged` 事件入队。
fn apply_online(worker: &mut Worker) {
    worker
        .core
        .as_mut()
        .expect("core")
        .apply_sync_event(SyncEvent::ConnectionChanged {
            phase: SyncPhase::Online,
            reconnect_attempt: 0,
        })
        .expect("apply ConnectionChanged(Online)");
}

/// 在本地库登记一个会话并设置高水位（`recv_seq` 保持 0 → 形成 `(0, last_seq]` 缺口）。
fn seed_gap(worker: &mut Worker, conversation_id: &str, last_seq: i64) {
    let mut upsert = ConversationUpsert::new(conversation_id, ConversationType::DmAgent);
    upsert.last_seq = last_seq;
    worker
        .core
        .as_mut()
        .expect("core")
        .upsert_conversation(&upsert)
        .expect("upsert conversation");
}

/// 一条补拉分页消息（`GET /conversations/{id}/messages?afterSeq=` 的响应元素）。
fn page_message_json(conversation_id: &str, seq: i64) -> serde_json::Value {
    serde_json::json!({
        "messageId": format!("m{conversation_id}{seq}"),
        "conversationId": conversation_id,
        "seq": seq,
        "sender": {"kind": "agent", "id": "a1", "name": "助手"},
        "text": format!("补回消息 {seq}"),
        "at": 1_766_580_000_000_i64 + seq,
        "attachments": [],
        "mentions": []
    })
}

/// `MessagePage` 响应（`seqs` 升序；`hasMore=false` 表示服务端无更多）。
fn message_page_json(conversation_id: &str, seqs: &[i64], last_seq: i64) -> serde_json::Value {
    let messages: Vec<serde_json::Value> = seqs
        .iter()
        .map(|seq| page_message_json(conversation_id, *seq))
        .collect();
    serde_json::json!({
        "conversationId": conversation_id,
        "messages": messages,
        "hasMore": false,
        "headSeq": seqs.first(),
        "tailSeq": seqs.last(),
        "lastSeq": last_seq
    })
}

/// 从 `WorkerEvent` 序列里抽出被 `WorkerEvent::Core` 转发的 `MessageAppended` seq。
fn forwarded_appended_seqs(events: &[WorkerEvent]) -> Vec<i64> {
    events
        .iter()
        .flat_map(|event| match event {
            WorkerEvent::Core(inner) => inner
                .iter()
                .filter_map(|event| match event {
                    Event::MessageAppended { message, .. } => Some(message.seq),
                    _ => None,
                })
                .collect::<Vec<_>>(),
            _ => Vec::new(),
        })
        .collect()
}

/// 在线 + 有缺口：`pump_core_events` 同批取出 `ConnectionChanged` 与对账合成的
/// `BackfillNeeded(gap_reconcile)` → 同一轮 pump 内由既有 Backfill 补拉 → 下一轮转发补回消息。
#[test]
fn worker_pump_reconciles_gap_after_online_in_same_batch() {
    let transport = Arc::new(ScriptTransport::new());
    let (mut worker, rx) = manual_worker(Arc::clone(&transport));
    login_worker(&mut worker, &transport, &rx);

    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("test runtime");
    attach_test_sync(&mut worker, &runtime);
    seed_gap(&mut worker, "c1", 5);
    let urls_before = transport.urls().len();

    // 离线：`if_due` 不执行（不制造补拉噪声），不联网、不弹错。
    worker.pump_core_events();
    let offline_events = drain_events(&rx);
    assert!(
        !offline_events
            .iter()
            .any(|event| matches!(event, WorkerEvent::Notice(_))),
        "离线 if_due 不应弹 Notice：{offline_events:?}"
    );
    assert_eq!(
        transport.urls().len(),
        urls_before,
        "离线时 if_due 不应触发任何网络请求：{:?}",
        transport.urls()
    );

    // SSE 监督器上线（经 core 公共 apply_sync_event 入队，等同 sync_sink emit）。
    apply_online(&mut worker);
    transport.respond_ok(message_page_json("c1", &[1, 2, 3, 4, 5], 5));

    // 这一轮 pump：apply 无待应用帧 → reconcile_if_due（在线、尚未扫描 → 合成 (0,5]）→ poll
    // 把 ConnectionChanged 与 BackfillNeeded 同批取出 → 收集 → 循环结束后立即补拉。
    worker.pump_core_events();
    let first = drain_events(&rx);
    assert!(
        first.iter().any(|event| matches!(
            event,
            WorkerEvent::State { state, .. } if *state == ConnState::Online
        )),
        "应处理 ConnectionChanged(Online) → 状态 Online：{first:?}"
    );
    let urls = transport.urls();
    let backfill_url = urls
        .iter()
        .skip(urls_before)
        .find(|url| url.contains("/conversations/c1/messages"))
        .unwrap_or_else(|| panic!("应对对账缺口发起补拉，实际请求：{urls:?}"));
    assert!(
        backfill_url.contains("afterSeq=0"),
        "对账缺口应从 recv_seq=0 起补：{backfill_url}"
    );
    assert_eq!(transport.pending(), 0, "补拉脚本应全部消费");

    // 下一轮 pump：补回消息的 MessageAppended 才被转发（成功静默，无 Notice）。
    worker.pump_core_events();
    let second = drain_events(&rx);
    assert_eq!(
        forwarded_appended_seqs(&second),
        vec![1, 2, 3, 4, 5],
        "下一轮 pump 应转发补回的消息事件：{second:?}"
    );
    assert!(
        !first
            .iter()
            .chain(second.iter())
            .any(|event| matches!(event, WorkerEvent::Notice(_))),
        "对账 + 补拉成功应静默（无 Notice）：first={first:?} second={second:?}"
    );

    // 补拉后 recv_seq 前移 → 再次强制对账为 0（缺口已闭合，不再投递）。
    assert_eq!(
        worker
            .core
            .as_mut()
            .expect("core")
            .reconcile_backfill_gaps()
            .expect("强制对账"),
        0,
        "补拉闭合后再次对账不应再产生 BackfillNeeded"
    );
}

/// 关键回归：`apply_pending_sync_events` 没有任何新事件时，pump 也不能提前 return——
/// 对账合成的 `BackfillNeeded` 是这一轮唯一的事件，必须在 `poll_events` 之前加入同批并补拉。
#[test]
fn worker_pump_reconciles_gap_even_when_apply_batch_is_empty() {
    let transport = Arc::new(ScriptTransport::new());
    let (mut worker, rx) = manual_worker(Arc::clone(&transport));
    login_worker(&mut worker, &transport, &rx);

    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("test runtime");
    attach_test_sync(&mut worker, &runtime);
    apply_online(&mut worker);
    {
        // 清空 core 事件队列（ConnectionChanged 已应用：last_phase=Online）→ 下一轮 apply 批次为空。
        let core = worker.core.as_mut().expect("core");
        assert!(core.event_queue_len() > 0, "上线事件应已入队");
        let _ = core.drain_events();
        assert_eq!(core.event_queue_len(), 0, "事件队列应已清空");
    }
    seed_gap(&mut worker, "c1", 3);
    transport.respond_ok(message_page_json("c1", &[1, 2, 3], 3));

    // 本轮 apply 无帧可应用（events 为空）→ 仍须先对账、再 poll 出 BackfillNeeded 并补拉。
    worker.pump_core_events();
    let first = drain_events(&rx);
    let urls = transport.urls();
    let last = urls.last().map_or("", String::as_str);
    assert!(
        last.contains("/conversations/c1/messages") && last.contains("afterSeq=0"),
        "apply 批次为空时也应在同一轮 pump 内对账并补拉：{urls:?}"
    );
    assert!(
        forwarded_appended_seqs(&first).is_empty(),
        "BackfillNeeded 由 worker 内部消费；补回消息留到下一轮 pump：{first:?}"
    );

    // 下一轮 pump 才转发补回消息。
    worker.pump_core_events();
    let second = drain_events(&rx);
    assert_eq!(forwarded_appended_seqs(&second), vec![1, 2, 3]);
    assert_eq!(transport.pending(), 0, "补拉脚本应全部消费");
    assert_eq!(
        worker
            .core
            .as_mut()
            .expect("core")
            .reconcile_backfill_gaps()
            .expect("强制对账"),
        0,
        "补拉后缺口闭合"
    );
}

/// 对账返回错误 → `Notice("本地缺口对账失败：…")`；错误不阻断同批 `poll_events`（事件仍转发），
/// 且注入错误只生效一次（下一轮不再重复 Notice）。
#[test]
fn worker_pump_reports_reconcile_error_as_notice_and_still_polls() {
    let transport = Arc::new(ScriptTransport::new());
    let (mut worker, rx) = manual_worker(Arc::clone(&transport));
    login_worker(&mut worker, &transport, &rx);

    worker.test_reconcile_error = Some(CoreError::Internal {
        incident_id: "reconcile-boom".to_owned(),
    });
    worker
        .core
        .as_mut()
        .expect("core")
        .apply_sync_event(device_request_sync_event(
            "dr-reconcile-error",
            DeviceRequestEvent::Created,
            "pending",
        ))
        .expect("apply DeviceRequest");

    worker.pump_core_events();
    let events = drain_events(&rx);
    let notice = events
        .iter()
        .find_map(|event| match event {
            WorkerEvent::Notice(text) => Some(text.clone()),
            _ => None,
        })
        .expect("对账错误应发 Notice");
    assert!(
        notice.contains("本地缺口对账失败") && notice.contains("reconcile-boom"),
        "对账错误 Notice 文案：{notice}"
    );
    assert!(
        events.iter().any(|event| matches!(
            event,
            WorkerEvent::Core(inner)
                if inner.iter().any(|inner| matches!(
                    inner,
                    Event::DeviceRequest { request_id, .. } if request_id == "dr-reconcile-error"
                ))
        )),
        "对账失败后仍应 poll 并转发同批事件：{events:?}"
    );

    // 注入错误只生效一次：下一轮不再重复 Notice。
    worker.pump_core_events();
    let next = drain_events(&rx);
    assert!(
        !next.iter().any(|event| matches!(
            event,
            WorkerEvent::Notice(text) if text.contains("本地缺口对账失败")
        )),
        "对账错误不应每轮重复 Notice：{next:?}"
    );
}

/// `if_due` 的 30s 全局节流：一次扫描（哪怕补拉失败、缺口仍在）之后，紧接着的轮询不再重复
/// 投递 `BackfillNeeded` / 不再重复补拉；等下一个 due 窗口才有机会重试。
#[test]
fn worker_pump_does_not_reemit_reconcile_gap_before_due() {
    let transport = Arc::new(ScriptTransport::new());
    let (mut worker, rx) = manual_worker(Arc::clone(&transport));
    login_worker(&mut worker, &transport, &rx);

    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("test runtime");
    attach_test_sync(&mut worker, &runtime);
    seed_gap(&mut worker, "c1", 5);
    apply_online(&mut worker);
    let base = transport.urls().len();
    // 补拉失败（404）：缺口保持未闭合，但本轮扫描已用掉 in_due 的 30s 窗口。
    transport.respond_error(404, "conversation_not_found", "会话不存在");

    worker.pump_core_events();
    let first = drain_events(&rx);
    let urls = transport.urls();
    assert_eq!(
        urls.len(),
        base + 1,
        "首轮 pump 应在同一批对账并补拉一次：{urls:?}"
    );
    assert!(
        first.iter().any(|event| matches!(
            event,
            WorkerEvent::Notice(text)
                if text.contains("消息补拉失败") && text.contains("c1")
        )),
        "404 补拉失败应按既有 Backfill 路径发 Notice：{first:?}"
    );

    // 紧接着的轮询（远小于 30s）：if_due 节流命中，不再合成缺口、不再发请求。
    for round in 0..3 {
        worker.pump_core_events();
        let events = drain_events(&rx);
        assert!(
            !events
                .iter()
                .any(|event| matches!(event, WorkerEvent::Notice(_))),
            "第 {round} 轮：节流期内不应重复补拉/重复 Notice：{events:?}"
        );
    }
    assert_eq!(
        transport.urls().len(),
        base + 1,
        "30s 内同一缺口不应重复投递/重复补拉：{:?}",
        transport.urls()
    );
}
