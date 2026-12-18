//! Backfill（`Core::backfill_conversation`）测试：mock transport，不联网。
//!
//! 覆盖 `docs/pod-app-android/10-Backfill契约与记录.md` §3/§7：
//! live 缺口（DB 已有 seq2/3 补 seq1 → 落库/事件/DB recv_seq/内存 cursors）、多页、`until_seq`
//! 截断、10 页上限 + `complete=false` 续调、空页、重复幂等、`after_seq` 起点、404、Transport/
//! 5xx 失败不产生 `Event::Error`、401 → `AuthRequired`、参数校验（`invalid_seq`/`invalid_limit`/
//! 短路顺序）、冲突走既有 `sync.message` 诊断。
//!
//! 放在 `runtime::core` 的子模块：可访问 `Core` 的私有 `db`/`sync` 字段做精确断言（DB `recv_seq`、
//! 内存 `Cursors`）。

use std::path::PathBuf;
use std::sync::{Arc, Mutex};

use crate::config::{CoreConfig, ServerProfile};
use crate::crypto::{InMemoryKeyStore, InMemorySecretStore};
use crate::db::{ConversationUpsert, MessageState};
use crate::error::{AuthRequiredReason, CoreError, TransportKind};
use crate::net::{HttpMethod, HttpTransport, MemoryTransport};
use crate::protocol::types::{
    ConversationType, MemberRef, Message, MessageAttachment, Role, Sender, SenderKind,
};
use crate::runtime::backfill::{BackfillOutcome, MAX_BACKFILL_PAGES};
use crate::runtime::{Core, CoreIdentity, Event};
use crate::sync::{
    AppendAll, BackfillReason, Cursors, MemorySink, SseClientConfig, StaticToken, SyncDeps,
    SyncEvent, SyncPhase as ConnectionPhase, SyncStatus,
};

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

/// 内存 Core + mock 传输 + 内存 store；已注册并登录（本地身份 `acc0000000001`/`d1`）。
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
    Harness { core, transport }
}

fn register_conversation(core: &mut Core, last_seq: i64) {
    let mut upsert = ConversationUpsert::new("c1", ConversationType::DmAgent);
    upsert.last_seq = last_seq;
    core.upsert_conversation(&upsert).expect("登记会话 c1");
}

/// 构造协议 `Message`（agent 或 account 发送）。
fn protocol_message(
    message_id: &str,
    seq: i64,
    kind: SenderKind,
    sender_id: &str,
    text: &str,
) -> Message {
    Message {
        message_id: message_id.to_owned(),
        conversation_id: "c1".to_owned(),
        seq,
        sender: Sender {
            kind,
            id: Some(sender_id.to_owned()),
            name: None,
        },
        text: text.to_owned(),
        at: SERVER_TIME + seq,
        attachments: Vec::<MessageAttachment>::new(),
        mentions: Vec::<MemberRef>::new(),
        reply_to: None,
    }
}

/// 构造 `GET .../messages` 响应页 JSON（core 只消费 `messages`；`hasMore` 按是否还有后续近似填）。
fn page_json(messages: Vec<serde_json::Value>, last_seq: i64) -> serde_json::Value {
    let has_more = messages
        .last()
        .and_then(|message| message.get("seq"))
        .and_then(serde_json::Value::as_i64)
        .is_some_and(|last| last < last_seq);
    serde_json::json!({
        "ok": true,
        "conversationId": "c1",
        "messages": messages,
        "hasMore": has_more,
        "lastSeq": last_seq
    })
}

fn message_json(
    message_id: &str,
    seq: i64,
    kind: &str,
    sender_id: &str,
    text: &str,
) -> serde_json::Value {
    serde_json::json!({
        "messageId": message_id,
        "conversationId": "c1",
        "seq": seq,
        "sender": {"kind": kind, "id": sender_id},
        "text": text,
        "at": SERVER_TIME + seq,
        "attachments": [],
        "mentions": []
    })
}

/// 取 mock 记录里所有 `.../messages` 请求的 URL（按顺序）。
fn message_page_urls(transport: &MemoryTransport) -> Vec<String> {
    transport
        .requests()
        .into_iter()
        .filter(|request| request.url.contains("/messages"))
        .map(|request| request.url)
        .collect()
}

fn expected_page_url(after_seq: i64, limit: u32) -> String {
    format!("{ORIGIN}/conversations/c1/messages?limit={limit}&afterSeq={after_seq}")
}

/// 断言事件是 `MessageAppended{seq, replay:true}` 序列（按出现顺序）。
fn assert_appended(events: &[Event], expected_seqs: &[i64]) {
    let seqs: Vec<i64> = events
        .iter()
        .filter_map(|event| match event {
            Event::MessageAppended { message, replay } => {
                assert!(*replay, "补回消息事件必须 replay:true：{event:?}");
                Some(message.seq)
            }
            _ => None,
        })
        .collect();
    assert_eq!(
        seqs, expected_seqs,
        "MessageAppended(seq, replay:true) 序列"
    );
    assert_eq!(
        events.len(),
        expected_seqs.len(),
        "除补回消息事件外不应有其它事件：{events:?}"
    );
}

// ---------------------------------------------------------------------
// 参数校验 / 短路（契约 §3 语义 1）
// ---------------------------------------------------------------------

#[test]
fn backfill_short_circuits_before_runtime_network_and_login() {
    let mut core = Core::start_in_memory(config(), CoreIdentity::new(ACCOUNT, "d1")).expect("启动");
    let _ = core.drain_events();

    // until <= after：未配置网络/未登录/未 register 也立即 Ok（不要求运行中/网络/登录）。
    assert_eq!(
        block_on(core.backfill_conversation("c1", 5, 5, 100)).expect("until==after"),
        BackfillOutcome {
            fetched: 0,
            applied: 0,
            last_seq: 5,
            complete: true
        }
    );
    assert_eq!(
        block_on(core.backfill_conversation("c1", 5, 3, 100)).expect("until<after"),
        BackfillOutcome {
            fetched: 0,
            applied: 0,
            last_seq: 5,
            complete: true
        }
    );
    assert_eq!(
        block_on(core.backfill_conversation("c1", 0, 0, 1)).expect("0/0"),
        BackfillOutcome {
            fetched: 0,
            applied: 0,
            last_seq: 0,
            complete: true
        }
    );
    assert!(core.drain_events().is_empty(), "短路不发事件");
    assert!(!core.session().has_token(), "短路无需登录");

    // 已 stop 的 core：until<=after 仍立即 Ok（短路在校验之后、ensure_running 之前）。
    core.stop().expect("停止");
    let _ = core.drain_events();
    let outcome = block_on(core.backfill_conversation("c1", 7, 7, 100)).expect("stopped 短路");
    assert_eq!(
        outcome,
        BackfillOutcome {
            fetched: 0,
            applied: 0,
            last_seq: 7,
            complete: true
        }
    );
    assert!(core.drain_events().is_empty(), "短路不发事件");
}

#[test]
fn backfill_validates_arguments_before_network_and_short_circuit() {
    // 顺序固定：after_seq >= 0 → limit 1..=200 → until_seq<=after_seq 短路 → ensure_running →
    // 网络 → 登录。以下都在「未配置网络」的空 core 上验证，证明校验先于网络/登录。
    let mut bare = Core::start_in_memory(config(), CoreIdentity::new(ACCOUNT, "d1")).expect("启动");
    let _ = bare.drain_events();

    // after_seq < 0 → 400 invalid_seq（草案 §1.5：beforeSeq/afterSeq 非法；不是 invalid_request）。
    let error = block_on(bare.backfill_conversation("c1", -1, 5, 100)).expect_err("after_seq<0");
    match &error {
        CoreError::Protocol {
            status,
            code,
            retryable,
            details,
            ..
        } => {
            assert_eq!(status, &400);
            assert_eq!(code, "invalid_seq");
            assert!(!retryable);
            assert!(details.is_none());
        }
        other => panic!("期望 Protocol 400 invalid_seq，实际 {other:?}"),
    }

    // limit 非法 → 400 invalid_limit（契约 §3；沿用 1..=200 范围，不沿用 validate_limit 的 code）。
    for limit in [0_u32, 201, u32::MAX] {
        let error =
            block_on(bare.backfill_conversation("c1", 0, 5, limit)).expect_err("limit 非法");
        match &error {
            CoreError::Protocol {
                status,
                code,
                retryable,
                ..
            } => {
                assert_eq!(status, &400);
                assert_eq!(code, "invalid_limit", "limit={limit}");
                assert!(!retryable);
            }
            other => panic!("期望 Protocol 400 invalid_limit，实际 {other:?}"),
        }
    }

    // 优先级：after_seq 先于 limit；limit 先于 until<=after 短路。
    assert_eq!(
        block_on(bare.backfill_conversation("c1", -1, 5, 0))
            .expect_err("after 优先")
            .code(),
        Some("invalid_seq")
    );
    assert_eq!(
        block_on(bare.backfill_conversation("c1", 5, 5, 0))
            .expect_err("limit 优先于短路")
            .code(),
        Some("invalid_limit")
    );
    assert!(bare.drain_events().is_empty(), "参数校验不发事件");
    assert!(!bare.session().has_token());

    // 已注册 core：非法参数 / 短路均不发网络请求、不发事件。
    let mut h = start_registered();
    let before = h.transport.request_count();
    for (after, until, limit, expected_code) in [
        (-1_i64, 5_i64, 100_u32, "invalid_seq"),
        (0, 5, 0, "invalid_limit"),
        (0, 5, 201, "invalid_limit"),
    ] {
        let error = block_on(h.core.backfill_conversation("c1", after, until, limit))
            .expect_err("非法参数");
        assert_eq!(error.code(), Some(expected_code));
    }
    let outcome = block_on(h.core.backfill_conversation("c1", 5, 5, 100)).expect("短路");
    assert_eq!(
        outcome,
        BackfillOutcome {
            fetched: 0,
            applied: 0,
            last_seq: 5,
            complete: true
        }
    );
    assert_eq!(h.transport.request_count(), before, "参数错误/短路不得联网");
    assert!(h.core.drain_events().is_empty(), "参数错误/短路不得发事件");
}

#[test]
fn backfill_preconditions_match_send_path() {
    // 未配置网络 → NotReady（先 api_client 后 require_token，与发送路径同序）。
    let mut bare = Core::start_in_memory(config(), CoreIdentity::new(ACCOUNT, "d1")).expect("启动");
    let error = block_on(bare.backfill_conversation("c1", 0, 5, 100)).expect_err("未配置网络");
    assert!(
        matches!(&error, CoreError::NotReady { reason } if reason.contains("网络层未配置")),
        "未配置网络应 NotReady：{error:?}"
    );
    let _ = bare.drain_events();

    // 已停止 → NotReady("内核已停止")。
    let mut h = start_registered();
    h.core.stop().expect("停止");
    let _ = h.core.drain_events();
    let error = block_on(h.core.backfill_conversation("c1", 0, 5, 100)).expect_err("已停止");
    assert!(
        matches!(&error, CoreError::NotReady { reason } if reason.contains("内核已停止")),
        "已停止应 NotReady：{error:?}"
    );

    // 已配置网络但未登录（logout 后）→ AuthRequired{LoginRequired}，不联网、不发事件。
    let mut h2 = start_registered();
    h2.transport.respond_ok(serde_json::json!({}));
    block_on(h2.core.logout()).expect("登出");
    let _ = h2.core.drain_events();
    let before = h2.transport.request_count();
    let error = block_on(h2.core.backfill_conversation("c1", 0, 5, 100)).expect_err("未登录");
    assert!(
        matches!(
            error,
            CoreError::AuthRequired {
                reason: AuthRequiredReason::LoginRequired
            }
        ),
        "未登录应 AuthRequired{{LoginRequired}}"
    );
    assert_eq!(h2.transport.request_count(), before, "未登录不得联网");
    assert!(
        h2.core.drain_events().is_empty(),
        "未登录不发事件（与发送路径一致）"
    );
}

// ---------------------------------------------------------------------
// 主链路：live 缺口（DB 已有 seq2/3，补 seq1）
// ---------------------------------------------------------------------

#[test]
fn backfill_live_gap_applies_missing_seq_and_advances_watermarks() {
    let mut h = start_registered();
    register_conversation(&mut h.core, 3);

    // 模拟「锁屏期间」：seq2/seq3 已到（DB 与内存游标都缺 seq1）。
    let m2 = protocol_message("m2", 2, SenderKind::Agent, "a2", "第二条");
    let m3 = protocol_message("m3", 3, SenderKind::Account, ACCOUNT, "第三条");
    for message in [&m2, &m3] {
        let produced = h
            .core
            .apply_sync_event(SyncEvent::MessageAppended {
                conversation_id: "c1".to_owned(),
                message: message.clone(),
                replay: false,
            })
            .expect("应用 seq2/seq3");
        assert!(produced.iter().any(|event| matches!(
            event,
            Event::MessageAppended { message: row, .. } if row.seq == message.seq
        )));
    }
    let _ = h.core.drain_events();
    // DB recv_seq 仍为 0（缺 seq1，advance_recv_seq 只在连续时前进）。
    assert_eq!(
        h.core
            .db
            .cursor("c1")
            .expect("读游标")
            .map_or(0, |c| c.recv_seq),
        0,
        "缺口期间 DB recv_seq 保持 0"
    );
    assert_eq!(h.core.db.message_count("c1").expect("计数"), 2);

    // 内存游标：observe seq2 → 产生 BackfillNeeded(after=0, until=1)；observe seq3 仍缺 1。
    let mut cursors = Cursors::new();
    let gap = cursors
        .observe_message("c1", &m2, BackfillReason::GapOnLiveFrame)
        .expect("应产生缺口");
    assert_eq!(
        (gap.after_seq, gap.until_seq),
        (0, 1),
        "BackfillNeeded(after=0, until=1)"
    );
    assert!(
        cursors
            .observe_message("c1", &m3, BackfillReason::GapOnLiveFrame)
            .is_some()
    );
    assert_eq!(
        cursors.conversation("c1").recv_seq,
        0,
        "缺口期间内存 recv_seq 保持 0"
    );
    let shared = Arc::new(Mutex::new(cursors));

    // 挂同步监督器以提供 cursors 句柄（SSE 指向 127.0.0.1:1，连接被拒，不访问外部网络）。
    let deps = SyncDeps::new(
        SseClientConfig::new("http://127.0.0.1:1", Role::App, ACCOUNT, "d1"),
        Arc::new(MemorySink::new()),
        Arc::new(AppendAll),
        Arc::new(StaticToken::new(Some(TOKEN.to_owned()))),
    )
    .with_cursors(Arc::clone(&shared));

    // 服务端 afterSeq=0 返回 [seq1, seq2, seq3]（2/3 本地已有；until=1 只处理 seq1）。
    h.transport.respond_ok(page_json(
        vec![
            message_json("m1", 1, "agent", "a2", "第一条（锁屏期间到达）"),
            message_json("m2", 2, "agent", "a2", "第二条"),
            message_json("m3", 3, "account", ACCOUNT, "第三条"),
        ],
        3,
    ));

    let outcome = block_on(async {
        let handle = tokio::runtime::Handle::current();
        h.core
            .start_sync(&handle, deps)
            .expect("挂同步监督器（仅提供 cursors 句柄）");
        let outcome = h
            .core
            .backfill_conversation("c1", 0, 1, 100)
            .await
            .expect("补拉 seq1");
        h.core.stop_sync();
        outcome
    });
    assert_eq!(
        outcome,
        BackfillOutcome {
            fetched: 3,
            applied: 1,
            last_seq: 1,
            complete: true
        },
        "gap seq1：读 3 条（含已存在 2/3）、应用 1 条、覆盖 until=1"
    );

    // 事件：仅补回 seq1 的 MessageAppended(replay:true)；补回消息走既有事件（D-BF3）。
    let events = h.core.drain_events();
    assert_eq!(events.len(), 1, "补回 seq1 只产生一条事件：{events:?}");
    match &events[0] {
        Event::MessageAppended { message, replay } => {
            assert_eq!(message.seq, 1);
            assert_eq!(message.message_id.as_deref(), Some("m1"));
            assert_eq!(message.conversation_id, "c1");
            assert_eq!(message.text, "第一条（锁屏期间到达）");
            assert!(*replay, "补回事件必须 replay:true");
        }
        other => panic!("期望 MessageAppended(seq1, replay:true)，实际 {other:?}"),
    }

    // DB：seq1 已落库（共 3 条、无重复），recv_seq 从 0 推进到 3（连续段 1..=3）。
    assert_eq!(h.core.db.message_count("c1").expect("计数"), 3);
    let row1 = h
        .core
        .db
        .message_by_message_id("m1")
        .expect("读 m1")
        .expect("m1 已落库");
    assert_eq!(row1.seq, 1);
    assert_eq!(row1.state, MessageState::Synced);
    let cursor = h.core.db.cursor("c1").expect("读游标").expect("已有游标");
    assert_eq!(cursor.recv_seq, 3, "DB recv_seq 由 apply_messages 推进到 3");
    // D-BF10 补回的 gap 消息也按未读公式计入：seq1、seq2 为对方 agent，seq3 是自己。
    let conversation = h
        .core
        .db
        .get_conversation("c1")
        .expect("读会话")
        .expect("会话");
    assert_eq!(conversation.last_seq, 3);
    assert_eq!(conversation.unread_count, 2);

    // 内存同步水位：apply_backfilled_message 吞掉 pending 中的 2/3 → recv_seq=3、synced_seq=3。
    let read = shared.lock().expect("锁").conversation("c1");
    assert_eq!(read.recv_seq, 3, "内存 cursors recv_seq 回填到 3");
    assert_eq!(read.synced_seq, 3, "内存 cursors synced_seq = 3");

    // 请求构造：GET .../messages?limit=100&afterSeq=0，带 Bearer；单页覆盖 → 只 1 次。
    let urls = message_page_urls(&h.transport);
    assert_eq!(urls, vec![expected_page_url(0, 100)]);
    let request = h.transport.last_request().expect("补拉请求");
    assert_eq!(request.method, HttpMethod::Get);
    assert!(request.has_bearer_auth(), "补拉使用当前登录 token");
}

// ---------------------------------------------------------------------
// 分页 / until 截断 / 10 页上限 / 空页 / after 起点
// ---------------------------------------------------------------------

#[test]
fn backfill_multipage_paginates_and_covers_until() {
    let mut h = start_registered();
    register_conversation(&mut h.core, 5);
    // limit=2：页1 [1,2]（满页）、页2 [3,4]（满页）、页3 [5]（不满一页 → 服务端无更多）。
    h.transport.respond_ok(page_json(
        vec![
            message_json("m1", 1, "agent", "a2", "第一条"),
            message_json("m2", 2, "account", ACCOUNT, "第二条"),
        ],
        5,
    ));
    h.transport.respond_ok(page_json(
        vec![
            message_json("m3", 3, "agent", "a2", "第三条"),
            message_json("m4", 4, "account", ACCOUNT, "第四条"),
        ],
        5,
    ));
    h.transport.respond_ok(page_json(
        vec![message_json("m5", 5, "account", ACCOUNT, "第五条")],
        5,
    ));

    let outcome = block_on(h.core.backfill_conversation("c1", 0, 5, 2)).expect("多页补拉");
    assert_eq!(
        outcome,
        BackfillOutcome {
            fetched: 5,
            applied: 5,
            last_seq: 5,
            complete: true
        }
    );
    assert_eq!(
        message_page_urls(&h.transport),
        vec![
            expected_page_url(0, 2),
            expected_page_url(2, 2),
            expected_page_url(4, 2),
        ],
        "按 last_seq 续页（afterSeq=0,2,4）"
    );
    let events = h.core.drain_events();
    assert_appended(&events, &[1, 2, 3, 4, 5]);
    assert_eq!(h.core.db.message_count("c1").expect("计数"), 5);
    assert_eq!(
        h.core
            .db
            .cursor("c1")
            .expect("游标")
            .expect("有游标")
            .recv_seq,
        5,
        "多页落库后 DB recv_seq=5"
    );
}

#[test]
fn backfill_until_truncates_page_and_marks_complete() {
    let mut h = start_registered();
    register_conversation(&mut h.core, 4);
    // after=0, until=3, limit=2：页1 [1,2]；页2 [3,4]（4>until → 停止处理；仍计入 fetched）。
    h.transport.respond_ok(page_json(
        vec![
            message_json("m1", 1, "agent", "a2", "第一条"),
            message_json("m2", 2, "account", ACCOUNT, "第二条"),
        ],
        4,
    ));
    h.transport.respond_ok(page_json(
        vec![
            message_json("m3", 3, "agent", "a2", "第三条"),
            message_json("m4", 4, "account", ACCOUNT, "第四条"),
        ],
        4,
    ));

    let outcome = block_on(h.core.backfill_conversation("c1", 0, 3, 2)).expect("until 截断");
    assert_eq!(
        outcome,
        BackfillOutcome {
            fetched: 4,
            applied: 3,
            last_seq: 3,
            complete: true
        },
        "fetched 为原始读取量（含页内越过 until 的 seq4），applied 仅 (after,until] 内 3 条"
    );
    assert_eq!(
        message_page_urls(&h.transport),
        vec![expected_page_url(0, 2), expected_page_url(2, 2)],
        "覆盖 until=3 后不再拉第 3 页"
    );
    let events = h.core.drain_events();
    assert_appended(&events, &[1, 2, 3]);
    assert_eq!(
        h.core.db.message_count("c1").expect("计数"),
        3,
        "seq4 不落库"
    );
    assert!(
        h.core
            .db
            .message_by_message_id("m4")
            .expect("读 m4")
            .is_none(),
        "seq > until_seq 的消息不得落库"
    );
    assert_eq!(
        h.core
            .db
            .cursor("c1")
            .expect("游标")
            .expect("有游标")
            .recv_seq,
        3
    );
}

#[test]
fn backfill_caps_at_ten_pages_and_host_continuation_completes() {
    let mut h = start_registered();
    register_conversation(&mut h.core, 21);
    // until=21, limit=2：10 页各 2 条（seq1..=20）仍差 seq21 → complete=false（D-BF4）。
    for page in 0..MAX_BACKFILL_PAGES {
        let first = page as i64 * 2 + 1;
        h.transport.respond_ok(page_json(
            vec![
                message_json(&format!("m{first}"), first, "agent", "a2", "消息"),
                message_json(
                    &format!("m{}", first + 1),
                    first + 1,
                    "account",
                    ACCOUNT,
                    "消息",
                ),
            ],
            21,
        ));
    }

    let outcome = block_on(h.core.backfill_conversation("c1", 0, 21, 2)).expect("10 页");
    assert_eq!(MAX_BACKFILL_PAGES, 10);
    assert_eq!(
        outcome,
        BackfillOutcome {
            fetched: 20,
            applied: 20,
            last_seq: 20,
            complete: false
        },
        "10 页上限仍未覆盖 until=21 → complete=false（host 以 after_seq=last_seq 续调）"
    );
    let expected_urls: Vec<String> = (0..MAX_BACKFILL_PAGES)
        .map(|page| expected_page_url(page as i64 * 2, 2))
        .collect();
    assert_eq!(
        message_page_urls(&h.transport),
        expected_urls,
        "10 页 afterSeq=0,2,..,18"
    );
    let events = h.core.drain_events();
    let expected_seqs: Vec<i64> = (1..=20).collect();
    assert_appended(&events, &expected_seqs);
    assert_eq!(h.core.db.message_count("c1").expect("计数"), 20);
    assert_eq!(
        h.core
            .db
            .cursor("c1")
            .expect("游标")
            .expect("有游标")
            .recv_seq,
        20
    );

    // host 续调：after_seq=last_seq=20 → 最后一页仅 seq21（不满一页）→ complete=true。
    h.transport.respond_ok(page_json(
        vec![message_json("m21", 21, "account", ACCOUNT, "第 21 条")],
        21,
    ));
    let outcome = block_on(h.core.backfill_conversation("c1", 20, 21, 2)).expect("续调完成");
    assert_eq!(
        outcome,
        BackfillOutcome {
            fetched: 1,
            applied: 1,
            last_seq: 21,
            complete: true
        }
    );
    let last_url = message_page_urls(&h.transport).pop().expect("续调请求");
    assert_eq!(last_url, expected_page_url(20, 2));
    let events = h.core.drain_events();
    assert_appended(&events, &[21]);
    assert_eq!(h.core.db.message_count("c1").expect("计数"), 21);
    assert_eq!(
        h.core
            .db
            .cursor("c1")
            .expect("游标")
            .expect("有游标")
            .recv_seq,
        21
    );
}

#[test]
fn backfill_empty_page_is_complete_and_emits_nothing() {
    let mut h = start_registered();
    register_conversation(&mut h.core, 0);
    h.transport.respond_ok(page_json(Vec::new(), 0));

    let outcome = block_on(h.core.backfill_conversation("c1", 0, 5, 50)).expect("空页");
    assert_eq!(
        outcome,
        BackfillOutcome {
            fetched: 0,
            applied: 0,
            last_seq: 0,
            complete: true
        },
        "空页 → 无更多 → complete=true，last_seq 保持 after_seq"
    );
    assert_eq!(
        message_page_urls(&h.transport),
        vec![expected_page_url(0, 50)]
    );
    assert!(h.core.drain_events().is_empty(), "空页不产生事件");
    assert!(
        h.core.db.cursor("c1").expect("游标").is_none(),
        "空页不创建游标"
    );
    assert_eq!(h.core.db.message_count("c1").expect("计数"), 0);
}

#[test]
fn backfill_starts_after_given_after_seq_and_advances_existing_cursor() {
    let mut h = start_registered();
    register_conversation(&mut h.core, 5);
    // 本地已有 seq1/2（连续段 1..=2 → DB recv_seq=2）；补 (2,5]。
    for seq in 1..=2_i64 {
        let message = protocol_message(
            &format!("m{seq}"),
            seq,
            SenderKind::Account,
            ACCOUNT,
            &format!("已有 {seq}"),
        );
        h.core
            .apply_sync_event(SyncEvent::MessageAppended {
                conversation_id: "c1".to_owned(),
                message,
                replay: false,
            })
            .expect("应用已有消息");
    }
    let _ = h.core.drain_events();
    assert_eq!(
        h.core
            .db
            .cursor("c1")
            .expect("游标")
            .expect("有游标")
            .recv_seq,
        2
    );

    // after=2, until=5, limit=2：页1 [3,4]；页2 [5]。
    h.transport.respond_ok(page_json(
        vec![
            message_json("m3", 3, "agent", "a2", "第三条"),
            message_json("m4", 4, "account", ACCOUNT, "第四条"),
        ],
        5,
    ));
    h.transport.respond_ok(page_json(
        vec![message_json("m5", 5, "agent", "a2", "第五条")],
        5,
    ));

    let outcome = block_on(h.core.backfill_conversation("c1", 2, 5, 2)).expect("从 after=2 补拉");
    assert_eq!(
        outcome,
        BackfillOutcome {
            fetched: 3,
            applied: 3,
            last_seq: 5,
            complete: true
        }
    );
    assert_eq!(
        message_page_urls(&h.transport),
        vec![expected_page_url(2, 2), expected_page_url(4, 2)],
        "从 after_seq=2 开始（不重拉 1/2）"
    );
    let events = h.core.drain_events();
    assert_appended(&events, &[3, 4, 5]);
    assert_eq!(h.core.db.message_count("c1").expect("计数"), 5);
    assert_eq!(
        h.core
            .db
            .cursor("c1")
            .expect("游标")
            .expect("有游标")
            .recv_seq,
        5,
        "续接已有连续段 1..=2 → 回填后 recv_seq=5"
    );
}

// ---------------------------------------------------------------------
// 重复幂等 / 冲突
// ---------------------------------------------------------------------

#[test]
fn backfill_repeat_is_idempotent_without_duplicate_rows() {
    let mut h = start_registered();
    register_conversation(&mut h.core, 3);
    let page = page_json(
        vec![
            message_json("m1", 1, "agent", "a2", "第一条"),
            message_json("m2", 2, "account", ACCOUNT, "第二条"),
            message_json("m3", 3, "agent", "a2", "第三条"),
        ],
        3,
    );
    h.transport.respond_ok(page.clone());
    h.transport.respond_ok(page.clone());
    h.transport.respond_ok(page);

    // 第一次：3 条新落库 → MessageAppended ×3。
    let first = block_on(h.core.backfill_conversation("c1", 0, 3, 50)).expect("首次补拉");
    assert_eq!(
        first,
        BackfillOutcome {
            fetched: 3,
            applied: 3,
            last_seq: 3,
            complete: true
        }
    );
    let events = h.core.drain_events();
    assert_appended(&events, &[1, 2, 3]);
    assert_eq!(h.core.db.message_count("c1").expect("计数"), 3);

    // 第二次（重复补拉）：已存在幂等命中 → 不新增行；每条形如 MessageUpdated(replay:true)，
    // applied 仍计 3（契约：含已存在幂等命中）。
    let second = block_on(h.core.backfill_conversation("c1", 0, 3, 50)).expect("重复补拉");
    assert_eq!(
        second,
        BackfillOutcome {
            fetched: 3,
            applied: 3,
            last_seq: 3,
            complete: true
        }
    );
    let events = h.core.drain_events();
    let updated: Vec<i64> = events
        .iter()
        .filter_map(|event| match event {
            Event::MessageUpdated { message, replay } => {
                assert!(*replay, "重复补回必须 replay:true");
                Some(message.seq)
            }
            _ => None,
        })
        .collect();
    assert_eq!(
        updated,
        vec![1, 2, 3],
        "已存在消息走 MessageUpdated(replay:true)"
    );
    assert_eq!(events.len(), 3, "重复补拉不产生其它事件：{events:?}");
    assert_eq!(
        h.core.db.message_count("c1").expect("计数"),
        3,
        "不得产生重复行"
    );
    assert_eq!(
        h.core
            .db
            .cursor("c1")
            .expect("游标")
            .expect("有游标")
            .recv_seq,
        3
    );
    // 行 id 稳定（I1：既有行原地更新）。
    let row1 = h
        .core
        .db
        .message_by_message_id("m1")
        .expect("读")
        .expect("m1");
    assert_eq!(row1.seq, 1);
}

#[test]
fn backfill_conflict_uses_existing_diagnostic_and_is_not_counted_as_applied() {
    let mut h = start_registered();
    register_conversation(&mut h.core, 2);
    // 本地已有 seq2 但 messageId=mX（与回填页 m2 冲突）→ 既有 replay_conflict 诊断；不覆盖原行。
    let local = protocol_message("mX", 2, SenderKind::Account, ACCOUNT, "本地已有");
    h.core
        .apply_sync_event(SyncEvent::MessageAppended {
            conversation_id: "c1".to_owned(),
            message: local,
            replay: false,
        })
        .expect("应用本地 seq2");
    let _ = h.core.drain_events();

    h.transport.respond_ok(page_json(
        vec![message_json("m2", 2, "account", ACCOUNT, "服务端 seq2")],
        2,
    ));
    let outcome = block_on(h.core.backfill_conversation("c1", 1, 2, 50)).expect("补拉冲突消息");
    assert_eq!(
        outcome,
        BackfillOutcome {
            fetched: 1,
            applied: 0,
            last_seq: 2,
            complete: true
        },
        "replay_conflict 不落库/不更新 → 不计 applied；仍推进 last_seq/complete"
    );
    let events = h.core.drain_events();
    assert!(
        events.iter().any(|event| matches!(
            event,
            Event::Error {
                scope: "sync.message",
                ..
            }
        )),
        "冲突走既有 sync.message 诊断事件：{events:?}"
    );
    assert!(
        !events.iter().any(|event| matches!(
            event,
            Event::MessageAppended { .. } | Event::MessageUpdated { .. }
        )),
        "冲突不得产生消息事件：{events:?}"
    );
    let row = h
        .core
        .db
        .message_by_message_id("mX")
        .expect("读")
        .expect("原行保留");
    assert_eq!(row.text, "本地已有");
    assert!(
        h.core.db.message_by_message_id("m2").expect("读").is_none(),
        "冲突消息不得落库"
    );
    assert!(
        h.core.db.sync_state().expect("同步状态").full_resync_needed,
        "replay_conflict 沿用既有 full_resync_needed 标记"
    );
}

// ---------------------------------------------------------------------
// 失败语义（D-BF5）：404 / Transport / 5xx 不发 Event::Error；401 → AuthRequired
// ---------------------------------------------------------------------

#[test]
fn backfill_404_returns_protocol_error_without_event() {
    let mut h = start_registered();
    let _ = h.core.drain_events();
    let before = h.transport.request_count();
    h.transport
        .respond_error(404, "conversation_not_found", "会话不存在或不可见");
    let error = block_on(h.core.backfill_conversation("c404", 0, 5, 50)).expect_err("404");
    match &error {
        CoreError::Protocol {
            status,
            code,
            retryable,
            ..
        } => {
            assert_eq!(status, &404);
            assert_eq!(code, "conversation_not_found");
            assert!(!retryable);
        }
        other => panic!("期望 Protocol 404 conversation_not_found，实际 {other:?}"),
    }
    assert!(
        h.core.drain_events().is_empty(),
        "404 不得产生 Event::Error/AuthRequired（host 按非重试处理）：{:?}",
        h.core.drain_events()
    );
    assert!(h.core.session().has_token(), "非 401 不清 token");
    assert_eq!(
        h.transport.request_count(),
        before + 1,
        "单页失败立即返回，不重试/不续页"
    );
}

#[test]
fn backfill_transport_failure_returns_err_without_event_and_retry_succeeds() {
    let mut h = start_registered();
    register_conversation(&mut h.core, 2);
    let _ = h.core.drain_events();
    h.transport.fail_next(CoreError::Transport {
        kind: TransportKind::Timeout,
        message: "连接超时".to_owned(),
        retryable: true,
    });
    let error = block_on(h.core.backfill_conversation("c1", 0, 2, 50)).expect_err("超时");
    assert!(matches!(
        &error,
        CoreError::Transport {
            kind: TransportKind::Timeout,
            retryable: true,
            ..
        }
    ));
    assert!(
        h.core.drain_events().is_empty(),
        "Transport 失败不产生 Event::Error（由 host 重试，D-BF5）"
    );
    assert!(h.core.session().has_token(), "Transport 失败不清 token");
    assert!(
        h.core.stored_identity().expect("身份").is_some(),
        "非 401 不清身份"
    );
    assert_eq!(
        h.core.db.message_count("c1").expect("计数"),
        0,
        "失败无落库"
    );

    // host 重试同一调用：成功补回。
    h.transport.respond_ok(page_json(
        vec![
            message_json("m1", 1, "agent", "a2", "第一条"),
            message_json("m2", 2, "account", ACCOUNT, "第二条"),
        ],
        2,
    ));
    let outcome = block_on(h.core.backfill_conversation("c1", 0, 2, 50)).expect("重试成功");
    assert_eq!(
        outcome,
        BackfillOutcome {
            fetched: 2,
            applied: 2,
            last_seq: 2,
            complete: true
        }
    );
    let events = h.core.drain_events();
    assert_appended(&events, &[1, 2]);
    assert_eq!(h.core.db.message_count("c1").expect("计数"), 2);
}

#[test]
fn backfill_5xx_returns_retryable_protocol_error_without_event() {
    let mut h = start_registered();
    let _ = h.core.drain_events();
    h.transport.respond_error(500, "internal", "服务端内部错误");
    let error = block_on(h.core.backfill_conversation("c1", 0, 2, 50)).expect_err("500");
    match &error {
        CoreError::Protocol {
            status,
            code,
            retryable,
            ..
        } => {
            assert_eq!(status, &500);
            assert_eq!(code, "internal");
            assert!(*retryable, "5xx 应标 retryable=true 供 host 退避重试");
        }
        other => panic!("期望 Protocol 500 internal，实际 {other:?}"),
    }
    assert!(
        h.core.drain_events().is_empty(),
        "5xx 不产生 Event::Error（避免瞬时失败弹同步异常，D-BF5）"
    );
    assert!(h.core.session().has_token(), "5xx 不清 token");
}

#[test]
fn backfill_401_maps_to_auth_required_and_clears_token() {
    let mut h = start_registered();
    register_conversation(&mut h.core, 2);
    let _ = h.core.drain_events();
    h.transport
        .respond_error(401, "invalid_token", "token 已失效");
    let error = block_on(h.core.backfill_conversation("c1", 0, 2, 50)).expect_err("401");
    assert!(matches!(
        error,
        CoreError::AuthRequired {
            reason: AuthRequiredReason::TokenRejected
        }
    ));
    assert!(!h.core.session().has_token(), "401 必须清空内存 token");
    assert_eq!(
        h.core.sync_status(),
        SyncStatus::offline(),
        "401 后同步状态为 offline（note_net_error 停同步）"
    );
    assert!(
        matches!(h.core.sync_status().phase, ConnectionPhase::Offline),
        "同步阶段 Offline"
    );
    let events = h.core.drain_events();
    assert_eq!(
        events.len(),
        1,
        "401 只发 AuthRequired（不额外发 Error）：{events:?}"
    );
    assert!(matches!(
        &events[0],
        Event::AuthRequired {
            reason: AuthRequiredReason::TokenRejected
        }
    ));
    assert!(
        h.core.stored_identity().expect("身份").is_some(),
        "401 不删本地身份/设备密钥（重新登录即可）"
    );
    assert_eq!(
        h.core.db.message_count("c1").expect("计数"),
        0,
        "401 无落库"
    );

    // 后续再调：本地快速失败 AuthRequired{LoginRequired}，不发网络、不发事件（与发送路径一致）。
    let before = h.transport.request_count();
    let error = block_on(h.core.backfill_conversation("c1", 0, 2, 50)).expect_err("未登录");
    assert!(matches!(
        error,
        CoreError::AuthRequired {
            reason: AuthRequiredReason::LoginRequired
        }
    ));
    assert_eq!(h.transport.request_count(), before, "未登录不得联网");
    assert!(h.core.drain_events().is_empty(), "LoginRequired 不发事件");
}

#[test]
fn clear_conversation_messages_advances_recv_seq_and_sync_cursors() {
    let mut h = start_registered();
    register_conversation(&mut h.core, 1);
    let m1 = protocol_message("m1", 1, SenderKind::Agent, "a2", "first");
    h.core
        .apply_sync_event(SyncEvent::MessageAppended {
            conversation_id: "c1".to_owned(),
            message: m1,
            replay: false,
        })
        .expect("应用 seq1");
    let mut upsert = ConversationUpsert::new("c1", ConversationType::DmAgent);
    upsert.last_seq = 10;
    h.core.upsert_conversation(&upsert).expect("构造 gap");
    h.core.drain_events();

    let mut cursors = Cursors::new();
    let prev = protocol_message("m0", 1, SenderKind::Agent, "a2", "x");
    assert!(
        cursors
            .observe_message("c1", &prev, BackfillReason::GapOnLiveFrame)
            .is_none()
    );
    assert_eq!(cursors.conversation("c1").recv_seq, 1);
    let shared = Arc::new(Mutex::new(cursors));
    let deps = SyncDeps::new(
        SseClientConfig::new("http://127.0.0.1:1", Role::App, ACCOUNT, "d1"),
        Arc::new(MemorySink::new()),
        Arc::new(AppendAll),
        Arc::new(StaticToken::new(Some(TOKEN.to_owned()))),
    )
    .with_cursors(Arc::clone(&shared));

    block_on(async {
        let handle = tokio::runtime::Handle::current();
        h.core.start_sync(&handle, deps).expect("挂同步监督器");
        h.core.clear_conversation_messages("c1").expect("清空");
        assert_eq!(
            h.core
                .db
                .cursor("c1")
                .expect("读游标")
                .expect("游标行")
                .recv_seq,
            10,
            "清空后 DB recv_seq 应到 last_seq"
        );
        let read = shared.lock().expect("锁").conversation("c1");
        assert_eq!(read.recv_seq, 10, "清空应同步内存 recv_seq");
        assert_eq!(
            read.synced_seq, 10,
            "清空应同步内存 synced_seq（since 不再回放旧区间）"
        );
        let next = protocol_message("m11", 11, SenderKind::Agent, "a2", "new");
        let gap =
            shared
                .lock()
                .expect("锁")
                .observe_message("c1", &next, BackfillReason::GapOnLiveFrame);
        assert!(
            gap.is_none(),
            "清空后下一条 11 是连续消息，不得再报已清空 gap"
        );
        h.core.stop_sync();
    });
}

#[test]
fn clear_all_conversation_messages_advances_all_sync_cursors() {
    let mut h = start_registered();
    register_conversation(&mut h.core, 10);
    let mut c2 = ConversationUpsert::new("c2", ConversationType::DmAgent);
    c2.last_seq = 7;
    h.core.upsert_conversation(&c2).expect("c2 高水位");
    let shared = Arc::new(Mutex::new(Cursors::new()));
    let deps = SyncDeps::new(
        SseClientConfig::new("http://127.0.0.1:1", Role::App, ACCOUNT, "d1"),
        Arc::new(MemorySink::new()),
        Arc::new(AppendAll),
        Arc::new(StaticToken::new(Some(TOKEN.to_owned()))),
    )
    .with_cursors(Arc::clone(&shared));

    block_on(async {
        let handle = tokio::runtime::Handle::current();
        h.core.start_sync(&handle, deps).expect("挂同步监督器");
        h.core.clear_all_conversation_messages().expect("清空全部");
        let cursors = shared.lock().expect("锁");
        assert_eq!(cursors.conversation("c1").recv_seq, 10);
        assert_eq!(cursors.conversation("c1").synced_seq, 10);
        assert_eq!(cursors.conversation("c2").recv_seq, 7);
        assert_eq!(cursors.conversation("c2").synced_seq, 7);
        drop(cursors);
        h.core.stop_sync();
    });
}

#[test]
fn clear_conversation_messages_blocks_stale_gap_backfill() {
    let mut h = start_registered();
    register_conversation(&mut h.core, 0);
    let m1 = protocol_message("m1", 1, SenderKind::Agent, "a2", "first");
    h.core
        .apply_sync_event(SyncEvent::MessageAppended {
            conversation_id: "c1".to_owned(),
            message: m1,
            replay: false,
        })
        .expect("应用 seq1");
    let mut upsert = ConversationUpsert::new("c1", ConversationType::DmAgent);
    upsert.last_seq = 10;
    h.core.upsert_conversation(&upsert).expect("构造 gap");
    h.core.drain_events();

    h.core.clear_conversation_messages("c1").expect("清空");
    // 清空前已发出的 BackfillNeeded 仍可能让 host 调旧区间；清空后的 floor 必须挡住它。
    h.transport.respond_ok(page_json(
        vec![message_json("m2", 2, "agent", "a2", "stale")],
        10,
    ));
    let outcome = block_on(h.core.backfill_conversation("c1", 1, 10, 100)).expect("背靠背旧请求");
    assert_eq!(outcome.fetched, 0, "清空后旧 gap 不应再请求/接收消息");
    assert_eq!(outcome.applied, 0);
    assert!(outcome.complete);
    assert_eq!(
        h.core.db.message_count("c1").expect("计数"),
        0,
        "旧消息不得被补回"
    );
}

#[test]
fn full_resync_needed_is_consumed_by_full_sync_refresh() {
    let mut h = start_registered();
    register_conversation(&mut h.core, 1);
    let m1 = protocol_message("m1", 1, SenderKind::Agent, "a2", "old text");
    h.core
        .apply_sync_event(SyncEvent::MessageAppended {
            conversation_id: "c1".to_owned(),
            message: m1,
            replay: false,
        })
        .expect("应用旧消息");
    h.core.db.set_rev(50, 100).expect("设当前 rev");
    // 同一 (c1, seq1) 出现另一个 messageId → replay_conflict + full_resync_needed。
    let conflict = protocol_message("m-new", 1, SenderKind::Agent, "a2", "new text");
    let produced = h
        .core
        .apply_sync_event(SyncEvent::MessageAppended {
            conversation_id: "c1".to_owned(),
            message: conflict,
            replay: false,
        })
        .expect("应用冲突消息");
    assert!(produced.iter().any(|event| matches!(
        event,
        Event::Error { scope, .. } if *scope == "sync.message"
    )));
    assert!(
        h.core.db.sync_state().expect("同步状态").full_resync_needed,
        "seq 冲突应置 full_resync_needed"
    );
    let _ = h.core.drain_events();

    let (local_rev, _client) = h.core.begin_refresh_sync().expect("begin refresh");
    assert_eq!(
        local_rev, 0,
        "full_resync_needed 时必须从 sinceRev=0 全量拉取"
    );

    let response: crate::net::dto::SyncResponse = serde_json::from_value(serde_json::json!({
        "ok": true,
        "rev": 60,
        "doc": {
            "rev": 60,
            "conversations": [{
                "conversationId": "c1",
                "type": "dm_agent",
                "title": "恢复会话",
                "lastSeq": 5,
                "updatedAt": 1_766_580_000_000_i64,
                "members": []
            }],
            "cursors": []
        }
    }))
    .expect("SyncResponse JSON");
    let rev = h
        .core
        .finish_refresh_sync(local_rev, Ok(response))
        .expect("应用全量 sync");
    assert_eq!(rev, 60);
    let state = h.core.db.sync_state().expect("同步状态");
    assert!(
        !state.full_resync_needed,
        "成功全量 sync 后必须消费并清掉 flag"
    );
    assert_eq!(state.rev, 60);
    assert_eq!(
        h.core.db.message_count("c1").expect("计数"),
        0,
        "冲突后的本地消息应清掉，等待按新结构全量补拉"
    );
    let gaps = h.core.db.backfill_gaps().expect("核缺口");
    assert_eq!(gaps.len(), 1, "reset 后 recv_seq=0 应产生全量缺口");
    assert_eq!((gaps[0].after_seq, gaps[0].until_seq), (0, 5));
    let cleared = h
        .core
        .conversations(false, 10)
        .expect("列会话")
        .into_iter()
        .next()
        .expect("会话存在");
    assert_eq!(cleared.last_preview, None, "reset 应清掉旧预览");
    // 全量补回（从空开始）的最后一条 seq==last_seq 仍是尾部，应恢复摘要预览。
    let restored = protocol_message("m5", 5, SenderKind::Agent, "a2", "恢复最后一条");
    h.core
        .apply_sync_event(SyncEvent::MessageAppended {
            conversation_id: "c1".to_owned(),
            message: restored,
            replay: true,
        })
        .expect("补回尾消息");
    let conversation = h
        .core
        .conversations(false, 10)
        .expect("列会话")
        .into_iter()
        .next()
        .expect("会话存在");
    assert_eq!(
        conversation.last_preview.as_deref(),
        Some("恢复最后一条"),
        "全量重同步后尾部 seq==last_seq 的补回应恢复预览"
    );
    let (next_rev, _client) = h.core.begin_refresh_sync().expect("再次 begin");
    assert_eq!(next_rev, 60, "flag 清除后恢复正常 sinceRev");
}
