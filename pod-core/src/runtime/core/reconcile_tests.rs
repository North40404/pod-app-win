//! D-BF10 本地缺口对账测试（`docs/pod-app-android/14-M4契约.md` §1.2）。
//!
//! 覆盖：重启后头部缺口（本地 seq2..N + recv=0、无新帧）→ 强制对账 `(0,N]`；补拉后
//! recv_seq=N 再次对账为 0；无缺口不投递；>500 回放 last_seq 差；>100 会话按 last_seq
//! 对账；未认证/停止/无 sync 不投递；重复调用节流（全局 30s + 同缺口 30s）；
//! `if_due` 仅在线；`start_sync_authenticated` 成功后强制对账。
//!
//! 放在 `runtime::core` 子模块：可访问 `Core` 私有字段（`last_phase`/`sync`/节流时间戳）。

use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant};

use crate::config::{CoreConfig, ServerProfile};
use crate::crypto::{DeviceKey, TokenRecord};
use crate::db::ConversationUpsert;
use crate::net::{HttpTransport, MemoryTransport};
use crate::protocol::types::{ConversationType, Message, Role, Sender, SenderKind};
use crate::runtime::{CoreIdentity, Event};
use crate::sync::{BackfillReason, BackfillRequest, SyncEvent, SyncPhase as ConnectionPhase};

use super::{BACKFILL_RECONCILE_INTERVAL, Core};

const ACCOUNT: &str = "acc0000000001";
const ORIGIN: &str = "http://127.0.0.1:1";
const TOKEN: &str = "AAECAwQFBgcICQoLDA0ODxAREhMUFRYXGBkaGxwdHh8";
const SERVER_TIME: i64 = 1_766_580_000_000;

fn block_on<F: std::future::Future>(future: F) -> F::Output {
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("测试 runtime")
        .block_on(future)
}

fn temp_dir(tag: &str) -> PathBuf {
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |delta| delta.as_nanos());
    let dir = std::env::temp_dir().join(format!("pod-core-{tag}-{}-{nanos}", std::process::id()));
    std::fs::create_dir_all(&dir).expect("创建临时目录");
    dir
}

fn config(data_dir: PathBuf) -> CoreConfig {
    CoreConfig::new(ServerProfile::new(ORIGIN), data_dir)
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
fn authed_in_memory() -> (Core, Arc<MemoryTransport>) {
    let mut core = Core::start_in_memory(
        config(PathBuf::from("unused-in-memory")),
        CoreIdentity::new(ACCOUNT, "d1"),
    )
    .expect("启动内核");
    let transport = Arc::new(MemoryTransport::new());
    core.install_transport(transport.clone() as Arc<dyn HttpTransport>)
        .expect("注入 mock transport");
    core.session.set(token_record());
    let _ = core.drain_events();
    (core, transport)
}

fn upsert(core: &mut Core, conversation_id: &str, last_seq: i64) {
    let mut upsert = ConversationUpsert::new(conversation_id, ConversationType::DmAgent);
    upsert.last_seq = last_seq;
    core.upsert_conversation(&upsert)
        .expect("upsert conversation");
}

fn protocol_message(conversation_id: &str, seq: i64) -> Message {
    Message {
        message_id: format!("m{conversation_id}{seq}"),
        conversation_id: conversation_id.to_owned(),
        seq,
        sender: Sender {
            kind: SenderKind::Agent,
            id: Some("a1".to_owned()),
            name: None,
        },
        text: format!("第{seq}条"),
        at: SERVER_TIME + seq,
        attachments: Vec::new(),
        mentions: Vec::new(),
        reply_to: None,
    }
}

fn apply_message(core: &mut Core, conversation_id: &str, seq: i64, replay: bool) -> Vec<Event> {
    core.apply_sync_event(SyncEvent::MessageAppended {
        conversation_id: conversation_id.to_owned(),
        message: protocol_message(conversation_id, seq),
        replay,
    })
    .expect("apply message")
}

fn page_json(conversation_id: &str, seqs: &[i64], last_seq: i64) -> serde_json::Value {
    let messages: Vec<serde_json::Value> = seqs
        .iter()
        .map(|seq| {
            serde_json::json!({
                "messageId": format!("m{conversation_id}{seq}"),
                "conversationId": conversation_id,
                "seq": seq,
                "sender": {"kind": "agent", "id": "a1"},
                "text": format!("第{seq}条"),
                "at": SERVER_TIME + seq,
                "attachments": [],
                "mentions": []
            })
        })
        .collect();
    serde_json::json!({
        "ok": true,
        "conversationId": conversation_id,
        "messages": messages,
        "hasMore": false,
        "lastSeq": last_seq
    })
}

fn backfill_requests(events: &[Event]) -> Vec<BackfillRequest> {
    events
        .iter()
        .filter_map(|event| match event {
            Event::BackfillNeeded(request) => Some(request.clone()),
            _ => None,
        })
        .collect()
}

fn reconcile_request(conversation_id: &str, after_seq: i64, until_seq: i64) -> BackfillRequest {
    BackfillRequest {
        conversation_id: conversation_id.to_owned(),
        after_seq,
        until_seq,
        reason: BackfillReason::Reconcile,
    }
}

/// 把对账节流时间戳回拨到 `now - (30s + 1s)`，使下一次 `if_due`/同缺口投递「已到期」。
///
/// 真实 30s 等待过慢；测试直接用 `Instant` 回拨（Windows 的 `Instant` 基于开机计时，
/// 机器运行时间足够长）。若 `checked_sub` 失败说明开机不足 31s，直接 panic 提示。
fn rewind_reconcile_clock(core: &mut Core) {
    let target = Instant::now()
        .checked_sub(BACKFILL_RECONCILE_INTERVAL + Duration::from_secs(1))
        .expect("测试机运行时间需 >31s 才能回拨 Instant 时钟");
    if core.reconcile_last_scan.is_some() {
        core.reconcile_last_scan = Some(target);
    }
    for emitted_at in core.reconcile_gap_emitted.values_mut() {
        *emitted_at = target;
    }
}

// ---------------------------------------------------------------------
// 重启头部缺口 → 强制对账 → Backfill worker 补拉 → 再次对账为 0
// ---------------------------------------------------------------------

#[test]
fn restart_head_gap_reconciles_then_backfill_closes_it() {
    let dir = temp_dir("reconcile-restart");

    // ---- 第一次进程：本地有 seq2..=5（旧包遗留/live 落库），缺 seq1 → recv_seq 停在 0。
    {
        let mut core =
            Core::start(config(dir.clone()), CoreIdentity::new(ACCOUNT, "d1")).expect("start #1");
        let _ = core.drain_events();
        upsert(&mut core, "c1", 5);
        for seq in 2..=5 {
            let produced = apply_message(&mut core, "c1", seq, true);
            assert!(produced.iter().any(|event| matches!(
                event,
                Event::MessageAppended { message, .. } if message.seq == seq
            )));
        }
        let _ = core.drain_events();
        assert_eq!(
            core.db
                .get_conversation("c1")
                .expect("读会话")
                .expect("会话")
                .last_seq,
            5
        );
        let saved_cursor = core
            .db
            .cursor("c1")
            .expect("读游标")
            .expect("task-4 起 synced_seq 持久化会建行");
        assert_eq!(
            saved_cursor.recv_seq, 0,
            "缺 seq1 → 连续水位停 0（after 按 0）"
        );
        assert_eq!(
            saved_cursor.synced_seq, 5,
            "synced_seq 取已见最大 seq，重启 since 可恢复"
        );
        assert_eq!(core.db.message_count("c1").expect("计数"), 4);
    } // 模拟进程被杀：直接 drop（不 stop）。

    // ---- 重启：同一账号库重新打开；无新帧、尚未认证。
    let mut core =
        Core::start(config(dir.clone()), CoreIdentity::new(ACCOUNT, "d1")).expect("start #2");
    let transport = Arc::new(MemoryTransport::new());
    core.install_transport(transport.clone() as Arc<dyn HttpTransport>)
        .expect("注入 mock transport");
    let _ = core.drain_events();
    assert_eq!(
        core.db
            .cursor("c1")
            .expect("读游标")
            .map_or(0, |cursor| cursor.recv_seq),
        0,
        "重启恢复后 recv_seq=0"
    );

    // 未认证：强制对账不投递（gate）。
    assert_eq!(core.reconcile_backfill_gaps().expect("未认证 forced"), 0);
    assert!(core.drain_events().is_empty(), "未认证不投递");

    // 认证会话恢复（真实宿主为 autoLogin 成功）：token 记录 + 身份。
    core.session.set(token_record());

    // start_sync_authenticated 成功后**强制**对账（此时未在线/无新帧，不等 ConnectionChanged）。
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("sync runtime");
    core.start_sync_authenticated(runtime.handle())
        .expect("start sync authenticated");
    let events = core.drain_events();
    assert_eq!(
        backfill_requests(&events),
        vec![reconcile_request("c1", 0, 5)],
        "重启后无新帧 → 对账合成 (0,5]（reason=gap_reconcile）：{events:?}"
    );
    assert_eq!(
        events.len(),
        1,
        "启动强制对账只产出 BackfillNeeded：{events:?}"
    );

    // 宿主 Backfill worker 执行：GET .../messages?limit=100&afterSeq=0 → 补回 seq1..=5。
    transport.respond_ok(page_json("c1", &[1, 2, 3, 4, 5], 5));
    let outcome = block_on(core.backfill_conversation("c1", 0, 5, 100)).expect("补拉");
    assert_eq!(outcome.last_seq, 5);
    assert!(outcome.complete, "覆盖 until → complete：{outcome:?}");
    let _ = core.drain_events();

    let cursor = core
        .db
        .cursor("c1")
        .expect("读游标")
        .expect("补拉后有游标行");
    assert_eq!(cursor.recv_seq, 5, "补拉后 recv_seq=N=5");
    assert_eq!(
        core.db.message_count("c1").expect("计数"),
        5,
        "seq1 补回，无重复"
    );
    let synced = core.sync.as_ref().expect("sync handle").cursors();
    let memory = synced.lock().expect("lock").conversation("c1");
    assert_eq!(memory.recv_seq, 5, "内存游标 recv_seq 回填到 5");
    assert_eq!(memory.synced_seq, 5);

    // 再次对账：无缺口 → 0，不投递。
    assert_eq!(core.reconcile_backfill_gaps().expect("再次强制对账"), 0);
    assert!(
        backfill_requests(&core.drain_events()).is_empty(),
        "补拉后再次对账不再投递"
    );

    // 即使在线 + 已过 30s，if_due 也不再报（recv_seq 已前移）。
    core.last_phase = ConnectionPhase::Online;
    rewind_reconcile_clock(&mut core);
    assert_eq!(core.reconcile_backfill_gaps_if_due().expect("if_due"), 0);
    assert!(backfill_requests(&core.drain_events()).is_empty());

    core.stop_sync();
    drop(runtime);
    let _ = std::fs::remove_dir_all(&dir);
}

// ---------------------------------------------------------------------
// 无缺口 / gate（运行中 + 已认证 + 有 sync）
// ---------------------------------------------------------------------

#[test]
fn reconcile_does_not_emit_without_a_gap() {
    let (mut core, transport) = authed_in_memory();
    upsert(&mut core, "c1", 0);
    for seq in 1..=3 {
        let _ = apply_message(&mut core, "c1", seq, false);
    }
    let _ = core.drain_events();
    assert_eq!(core.db.message_count("c1").expect("计数"), 3);

    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("sync runtime");
    core.start_sync_authenticated(runtime.handle())
        .expect("start sync");
    assert!(
        core.drain_events().is_empty(),
        "连续会话（recv_seq=3=last_seq）无缺口：启动强制对账不投递"
    );
    assert_eq!(core.reconcile_backfill_gaps().expect("强制对账"), 0);
    assert!(core.drain_events().is_empty());

    core.last_phase = ConnectionPhase::Online;
    rewind_reconcile_clock(&mut core);
    assert_eq!(core.reconcile_backfill_gaps_if_due().expect("if_due"), 0);
    assert!(core.drain_events().is_empty());
    assert_eq!(transport.request_count(), 0, "对账不触发网络");

    core.stop_sync();
    drop(runtime);
}

#[test]
fn reconcile_gates_on_running_authenticated_and_sync() {
    let mut core = Core::start_in_memory(
        config(PathBuf::from("unused-in-memory")),
        CoreIdentity::new(ACCOUNT, "d1"),
    )
    .expect("启动内核");
    let transport = Arc::new(MemoryTransport::new());
    core.install_transport(transport.clone() as Arc<dyn HttpTransport>)
        .expect("注入 mock transport");
    let _ = core.drain_events();
    upsert(&mut core, "c1", 5); // 有本地缺口

    // 1) 未认证、无 sync → 不投递。
    assert_eq!(core.reconcile_backfill_gaps().expect("未认证 forced"), 0);
    assert_eq!(
        core.reconcile_backfill_gaps_if_due()
            .expect("未认证 if_due"),
        0
    );
    assert!(core.drain_events().is_empty());

    // 2) 已认证、无 sync → 不投递。
    core.session.set(token_record());
    core.last_phase = ConnectionPhase::Online;
    assert_eq!(core.reconcile_backfill_gaps().expect("无 sync forced"), 0);
    assert_eq!(
        core.reconcile_backfill_gaps_if_due()
            .expect("无 sync if_due"),
        0
    );
    assert!(core.drain_events().is_empty(), "无 sync 不投递");

    // 3) 已认证 + sync → 启动强制对账投递缺口。
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("sync runtime");
    core.start_sync_authenticated(runtime.handle())
        .expect("start sync");
    assert_eq!(
        backfill_requests(&core.drain_events()),
        vec![reconcile_request("c1", 0, 5)],
        "有缺口时启动强制对账投递一次"
    );

    // 4) 已认证 + sync 但会话被清（未认证）→ 即使在线 + 到期也不投递。
    core.session.clear();
    rewind_reconcile_clock(&mut core);
    assert_eq!(
        core.reconcile_backfill_gaps().expect("清 token 后 forced"),
        0
    );
    assert_eq!(
        core.reconcile_backfill_gaps_if_due()
            .expect("清 token 后 if_due"),
        0
    );
    assert!(core.drain_events().is_empty(), "未认证不投递");

    // 5) 恢复认证后停同步 → 不投递。
    core.session.set(token_record());
    core.stop_sync();
    rewind_reconcile_clock(&mut core);
    assert_eq!(
        core.reconcile_backfill_gaps().expect("停 sync 后 forced"),
        0
    );
    assert_eq!(
        core.reconcile_backfill_gaps_if_due()
            .expect("停 sync 后 if_due"),
        0
    );
    assert!(core.drain_events().is_empty(), "停止同步后不投递");

    // 6) 已停止（running=false）→ 不投递。
    core.stop().expect("停止内核");
    let _ = core.drain_events();
    assert_eq!(core.reconcile_backfill_gaps().expect("已停止 forced"), 0);
    assert_eq!(
        core.reconcile_backfill_gaps_if_due()
            .expect("已停止 if_due"),
        0
    );
    assert!(core.drain_events().is_empty(), "已停止不投递");

    drop(runtime);
}

// ---------------------------------------------------------------------
// >500 回放 last_seq 差 / since>100 会话 / 节流 / if_due
// ---------------------------------------------------------------------

#[test]
fn reconcile_uses_last_seq_for_replay_truncation_and_many_conversations_and_throttles() {
    let (mut core, transport) = authed_in_memory();
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("sync runtime");
    core.start_sync_authenticated(runtime.handle())
        .expect("start sync");
    assert!(core.drain_events().is_empty(), "空库启动无缺口");

    // c_big：回放被截断（>500 条）后会话 last_seq=700，本地只落了一段尾部 seq=650；recv=0。
    upsert(&mut core, "c_big", 700);
    let _ = apply_message(&mut core, "c_big", 650, true);

    // since 只带前 100 个会话：其余 120 个会话无本地消息/游标，由 conversations.last_seq 对账。
    let mut expected: Vec<(String, i64)> = vec![("c_big".to_owned(), 700)];
    for index in 0..120 {
        let id = format!("c{index:03}");
        let last_seq = i64::from(index) + 1;
        upsert(&mut core, &id, last_seq);
        expected.push((id, last_seq));
    }
    expected.sort_by(|left, right| left.0.cmp(&right.0));
    let _ = core.drain_events();
    let before_requests = transport.request_count();

    let emitted = core.reconcile_backfill_gaps().expect("强制对账");
    assert_eq!(emitted, 121, "120 个 last_seq 缺口会话 + c_big");
    let events = core.drain_events();
    assert_eq!(events.len(), 121, "只产出 BackfillNeeded：{events:?}");
    let actual: Vec<(String, i64, i64, BackfillReason)> = backfill_requests(&events)
        .into_iter()
        .map(|request| {
            (
                request.conversation_id,
                request.after_seq,
                request.until_seq,
                request.reason,
            )
        })
        .collect();
    let expected_full: Vec<(String, i64, i64, BackfillReason)> = expected
        .iter()
        .map(|(id, until)| (id.clone(), 0, *until, BackfillReason::Reconcile))
        .collect();
    assert_eq!(
        actual, expected_full,
        "按 conversation_id 升序；after=0（无游标）；until=max(last_seq, MAX(seq))；reason=gap_reconcile"
    );
    assert_eq!(
        actual
            .iter()
            .find(|item| item.0 == "c_big")
            .map(|item| item.2),
        Some(700),
        "回放截断：until 取 last_seq=700（不是本地尾部 seq=650）"
    );
    assert_eq!(
        transport.request_count(),
        before_requests,
        "对账只读本地库，不触发网络"
    );

    // 同一缺口 30s 内不重复投递（强制调用也受同缺口节流）。
    assert_eq!(core.reconcile_backfill_gaps().expect("重复强制"), 0);
    assert!(
        core.drain_events().is_empty(),
        "同一缺口 30s 内最多投递一次"
    );

    // if_due：离线（尚未 ConnectionChanged(Online)）不执行；在线但未满 30s 不执行。
    assert_eq!(
        core.reconcile_backfill_gaps_if_due().expect("离线 if_due"),
        0
    );
    core.last_phase = ConnectionPhase::Online;
    assert_eq!(
        core.reconcile_backfill_gaps_if_due()
            .expect("未到期 if_due"),
        0
    );
    assert!(core.drain_events().is_empty());

    // 回拨 30s → 在线兜底重新投递全部仍未闭合的缺口。
    rewind_reconcile_clock(&mut core);
    assert_eq!(
        core.reconcile_backfill_gaps_if_due().expect("到期 if_due"),
        121
    );
    assert_eq!(
        backfill_requests(&core.drain_events()).len(),
        121,
        "30s 后在线兜底重新投递"
    );
    assert_eq!(
        core.reconcile_backfill_gaps_if_due()
            .expect("刚投递后 if_due"),
        0
    );
    assert_eq!(
        core.reconcile_backfill_gaps().expect("刚投递后 forced"),
        0,
        "重新投递后 30s 内同缺口不再重复"
    );
    assert!(core.drain_events().is_empty());
    assert_eq!(
        transport.request_count(),
        before_requests,
        "全程对账零网络请求"
    );

    core.stop_sync();
    drop(runtime);
}

#[test]
fn start_sync_authenticated_forces_reconcile_and_if_due_requires_online_and_interval() {
    let (mut core, transport) = authed_in_memory();
    let _ = transport;
    upsert(&mut core, "c1", 4);

    // 无 sync：不投递。
    assert_eq!(core.reconcile_backfill_gaps().expect("无 sync forced"), 0);
    assert_eq!(
        core.reconcile_backfill_gaps_if_due()
            .expect("无 sync if_due"),
        0
    );
    assert!(core.drain_events().is_empty());

    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("sync runtime");
    core.start_sync_authenticated(runtime.handle())
        .expect("start sync authenticated");
    let events = core.drain_events();
    assert_eq!(
        backfill_requests(&events),
        vec![reconcile_request("c1", 0, 4)],
        "start_sync_authenticated 成功后强制对账一次：{events:?}"
    );
    assert!(
        core.reconcile_last_scan.is_some(),
        "强制对账计入全局 30s 节流窗口"
    );

    // 刚启动尚未在线（last_phase 仍 Offline）→ if_due 不执行、不制造离线重试噪声。
    assert_eq!(
        core.reconcile_backfill_gaps_if_due().expect("离线 if_due"),
        0
    );
    assert!(
        backfill_requests(&core.drain_events()).is_empty(),
        "离线期间 if_due 不投递"
    );

    // 在线但距上次扫描 <30s → 全局节流，不投递。
    core.last_phase = ConnectionPhase::Online;
    assert_eq!(
        core.reconcile_backfill_gaps_if_due()
            .expect("未到期 if_due"),
        0
    );
    assert!(backfill_requests(&core.drain_events()).is_empty());

    // 在线 + 超过 30s → 同一缺口重新投递（兜底重试）。
    rewind_reconcile_clock(&mut core);
    assert_eq!(
        core.reconcile_backfill_gaps_if_due().expect("到期 if_due"),
        1
    );
    assert_eq!(
        backfill_requests(&core.drain_events()),
        vec![reconcile_request("c1", 0, 4)],
        "30s 后在线兜底重试同一缺口"
    );

    // 停同步（无 sync）→ 不投递（即便回拨 + 在线）。
    core.stop_sync();
    rewind_reconcile_clock(&mut core);
    assert_eq!(core.reconcile_backfill_gaps().expect("停 sync forced"), 0);
    assert_eq!(
        core.reconcile_backfill_gaps_if_due()
            .expect("停 sync if_due"),
        0
    );
    assert!(core.drain_events().is_empty());
    drop(runtime);

    // start_sync_authenticated 失败（未配置网络）→ 不对账、不投递。
    let mut bare = Core::start_in_memory(
        config(PathBuf::from("unused-in-memory")),
        CoreIdentity::new(ACCOUNT, "d1"),
    )
    .expect("启动内核");
    bare.session.set(token_record());
    upsert(&mut bare, "c1", 3);
    let _ = bare.drain_events();
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("sync runtime");
    assert!(
        bare.start_sync_authenticated(runtime.handle()).is_err(),
        "未配置网络时启动同步失败"
    );
    assert!(
        backfill_requests(&bare.drain_events()).is_empty(),
        "start_sync_authenticated 失败不得对账/投递"
    );
    drop(runtime);
}
