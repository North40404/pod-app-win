//! 本地库单元测试（core/02 §13 的 migration / dedupe / pagination / outbox 对拍基线）。
//!
//! 测试用临时目录或内存库，不依赖网络与 UI；时间戳全部显式传入，保证可重复。

use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

use rusqlite::{Connection, params};

use super::schema;
use super::*;
use crate::protocol::types::{
    AttachmentKind, ConversationType, Message, MessageAttachment, SenderKind,
};

// -------------------------------------------------------------------------
// 测试基础设施
// -------------------------------------------------------------------------

/// 临时目录（Drop 时清理；路径带进程号/计数器/纳秒防并行冲突）。
struct TestDir {
    path: PathBuf,
}

impl TestDir {
    fn new(label: &str) -> Self {
        static COUNTER: AtomicU64 = AtomicU64::new(0);
        let sequence = COUNTER.fetch_add(1, Ordering::Relaxed);
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |delta| delta.as_nanos());
        let pid = std::process::id();
        let path =
            std::env::temp_dir().join(format!("pod-core-db-{label}-{pid}-{sequence}-{nanos}"));
        std::fs::create_dir_all(&path).expect("创建临时测试目录失败");
        Self { path }
    }

    fn db_path(&self) -> PathBuf {
        self.path.join(DB_FILE_NAME)
    }
}

impl Drop for TestDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.path);
    }
}

fn memory_db() -> LocalDb {
    LocalDb::open_in_memory().expect("打开内存库失败")
}

fn rich_sender(kind: SenderKind, id: &str, name: &str) -> crate::protocol::types::Sender {
    sender(kind, Some(id), Some(name))
}

fn account_sender(id: &str) -> crate::protocol::types::Sender {
    rich_sender(SenderKind::Account, id, "Alice")
}

fn agent_sender(id: &str) -> crate::protocol::types::Sender {
    rich_sender(SenderKind::Agent, id, "Agent")
}

fn system_sender() -> crate::protocol::types::Sender {
    sender(SenderKind::System, None, None)
}

fn new_conversation(db: &mut LocalDb, conversation_id: &str) {
    db.upsert_conversation(&ConversationUpsert::new(
        conversation_id,
        ConversationType::DmAgent,
    ))
    .expect("会话 upsert 失败");
}

/// H4 测试专用：直接设置排序 key（生产暂无 pin setter；排序-only 仅消费 pinned_at）。
fn seed_order_row(
    db: &mut LocalDb,
    conversation_id: &str,
    last_message_at: i64,
    pinned_at: Option<i64>,
    hidden_at: Option<i64>,
) {
    new_conversation(db, conversation_id);
    db.write(|conn| {
        conn.execute(
            "UPDATE conversations SET last_message_at = ?2, pinned_at = ?3, hidden_at = ?4 \
             WHERE conversation_id = ?1",
            params![conversation_id, last_message_at, pinned_at, hidden_at],
        )?;
        Ok(())
    })
    .expect("设置测试排序 key 失败");
}

fn set_pinned_for_test(db: &mut LocalDb, conversation_id: &str, pinned_at: Option<i64>) {
    db.write(|conn| {
        conn.execute(
            "UPDATE conversations SET pinned_at = ?2 WHERE conversation_id = ?1",
            params![conversation_id, pinned_at],
        )?;
        Ok(())
    })
    .expect("设置测试 pinned_at 失败");
}

fn ids_of(conversations: &[Conversation]) -> Vec<&str> {
    conversations
        .iter()
        .map(|conversation| conversation.conversation_id.as_str())
        .collect()
}

fn insert_row(
    db: &mut LocalDb,
    conversation_id: &str,
    message_id: &str,
    seq: i64,
    from: crate::protocol::types::Sender,
    text: &str,
    is_mine: bool,
) -> InsertOutcome {
    let input = MessageInsert::synced(message_id, conversation_id, seq, 1_000 + seq, from, text)
        .with_is_mine(is_mine);
    db.insert_message(&input).expect("插入消息失败")
}

/// 单会话测试的简写：`message_id = m{seq}`、`at_ms = 1000 + seq`。
fn seed_message(
    db: &mut LocalDb,
    conversation_id: &str,
    seq: i64,
    from: crate::protocol::types::Sender,
    text: &str,
    is_mine: bool,
) -> InsertOutcome {
    insert_row(
        db,
        conversation_id,
        &format!("m{seq}"),
        seq,
        from,
        text,
        is_mine,
    )
}

fn protocol_message(
    message_id: &str,
    conversation_id: &str,
    seq: i64,
    from: crate::protocol::types::Sender,
    text: &str,
) -> Message {
    Message {
        message_id: message_id.to_owned(),
        conversation_id: conversation_id.to_owned(),
        seq,
        sender: from,
        text: text.to_owned(),
        at: 1_000 + seq,
        attachments: Vec::new(),
        mentions: Vec::new(),
        reply_to: None,
    }
}

fn seqs(page: &MessagePage) -> Vec<i64> {
    page.messages.iter().map(|row| row.seq).collect()
}

fn unread(db: &LocalDb, conversation_id: &str) -> i64 {
    db.get_conversation(conversation_id)
        .expect("读取会话失败")
        .expect("会话不存在")
        .unread_count
}

// -------------------------------------------------------------------------
// 迁移与重启
// -------------------------------------------------------------------------

#[test]
fn migration_creates_full_schema_and_is_idempotent() {
    let dir = TestDir::new("migration");
    let path = dir.db_path();
    let db = LocalDb::open(&path).expect("打开本地库失败");
    assert_eq!(db.schema_version(), SCHEMA_VERSION);
    assert_eq!(db.path(), path.as_path());
    assert!(!db.is_in_memory());
    db.quick_check().expect("新库 quick_check 应通过");

    let (tables, indexes, migrations) = db
        .read(|conn| {
            let tables: i64 = conn
                .query_row(
                    "SELECT COUNT(*) FROM sqlite_master \
                     WHERE type = 'table' AND name NOT LIKE 'sqlite_%'",
                    params![],
                    |row| row.get(0),
                )
                .map_err(DbError::from)?;
            let indexes: i64 = conn
                .query_row(
                    "SELECT COUNT(*) FROM sqlite_master \
                     WHERE type = 'index' AND name NOT LIKE 'sqlite_%'",
                    params![],
                    |row| row.get(0),
                )
                .map_err(DbError::from)?;
            let migrations: i64 = conn
                .query_row("SELECT COUNT(*) FROM schema_migrations", params![], |row| {
                    row.get(0)
                })
                .map_err(DbError::from)?;
            Ok((tables, indexes, migrations))
        })
        .expect("查询 schema 失败");
    assert_eq!(
        tables, 12,
        "11 张业务表（含 v2 moments + v3 window_state）+ schema_migrations"
    );
    assert_eq!(
        indexes, 15,
        "0001 的 11 个索引 + 0002 的 2 个动态索引 + 0003 window_state 索引 + 0004 重建 idx_conv_order + 0005 idx_msg_message_id_conv"
    );
    assert_eq!(migrations, 5);
    drop(db);

    // 二次打开：不重复执行迁移。
    let db = LocalDb::open(&path).expect("二次打开失败");
    assert_eq!(db.schema_version(), SCHEMA_VERSION);
    drop(db);

    // 迁移器自身幂等（重复 migrate 不报错、版本不变）。
    let mut conn = Connection::open(&path).expect("直连失败");
    let version = schema::migrate(&mut conn).expect("重复迁移应幂等");
    assert_eq!(version, SCHEMA_VERSION);
}

#[test]
fn schema_newer_than_client_is_rejected() {
    let dir = TestDir::new("schema-too-new");
    let path = dir.db_path();
    {
        let conn = Connection::open(&path).expect("直连失败");
        conn.pragma_update(None, "user_version", 99_i64)
            .expect("写 user_version 失败");
    }
    let error = LocalDb::open(&path).expect_err("高版本库应被拒绝");
    assert!(matches!(
        error,
        DbError::SchemaTooNew {
            found: 99,
            supported: SCHEMA_VERSION
        }
    ));
}

#[test]
fn corrupt_database_is_quarantined_and_recreated() {
    let dir = TestDir::new("corrupt");
    let path = dir.db_path();
    std::fs::write(&path, b"this is definitely not a sqlite database").expect("写入坏库失败");
    let mut db = LocalDb::open(&path).expect("隔离损坏库后应能打开");
    assert!(
        db.sync_state().expect("同步状态").full_resync_needed,
        "损坏重建后必须要求全量重同步"
    );
    db.meta_set("account_id", "acc0000000001")
        .expect("新库应可写");
    assert_eq!(
        db.meta_get("account_id").expect("读 meta").as_deref(),
        Some("acc0000000001")
    );
    let names: Vec<String> = std::fs::read_dir(&dir.path)
        .expect("列目录失败")
        .filter_map(Result::ok)
        .map(|entry| entry.file_name().to_string_lossy().into_owned())
        .collect();
    assert!(
        names.iter().any(|name| name.contains(".corrupt-")),
        "损坏库应改名留存：{names:?}"
    );
}

#[test]
fn data_survives_reopen() {
    let dir = TestDir::new("restart");
    let path = dir.db_path();
    {
        let mut db = LocalDb::open(&path).expect("打开失败");
        new_conversation(&mut db, "c1");
        seed_message(
            &mut db,
            "c1",
            1,
            account_sender("acc0000000002"),
            "hello",
            false,
        );
        db.setting_set("page_size", "50", 1_000)
            .expect("写偏好失败");
        db.meta_set("account_id", "acc0000000001")
            .expect("写 meta 失败");
    }
    let db = LocalDb::open(&path).expect("重启打开失败");
    let conversation = db
        .get_conversation("c1")
        .expect("读会话失败")
        .expect("会话应保留");
    assert_eq!(conversation.last_seq, 1);
    assert_eq!(conversation.unread_count, 1);
    assert_eq!(db.message_count("c1").expect("计数失败"), 1);
    assert_eq!(
        db.setting_get("page_size").expect("读偏好").as_deref(),
        Some("50")
    );
    assert_eq!(
        db.meta_get("account_id").expect("读 meta").as_deref(),
        Some("acc0000000001")
    );
}

#[test]
fn config_paths_and_dirs_match_core_layout() {
    let dir = TestDir::new("config");
    let config = crate::config::CoreConfig::new(
        crate::config::ServerProfile::new("https://pod.example.com"),
        dir.path.clone(),
    );
    config.ensure_data_dirs().expect("创建数据目录失败");
    assert!(config.data_dir_exists());
    assert!(config.accounts_dir().is_dir());
    assert!(config.files_cache_dir().is_dir());
    assert!(config.tmp_cache_dir().is_dir());
    assert_eq!(config.profile_db_path(), dir.path.join(DB_FILE_NAME));
    assert_eq!(
        config.account_db_path("abc123"),
        dir.path.join("accounts").join("abc123").join(DB_FILE_NAME)
    );
    let db = LocalDb::open_for_config(&config).expect("按配置打开库失败");
    assert_eq!(db.schema_version(), SCHEMA_VERSION);
}

// -------------------------------------------------------------------------
// 会话 / 游标 / 未读
// -------------------------------------------------------------------------

#[test]
fn conversation_upsert_keeps_local_state_and_monotonic_watermark() {
    let mut db = memory_db();
    new_conversation(&mut db, "c1");
    db.set_conversation_draft("c1", "未发送草稿", 100)
        .expect("写草稿失败");
    db.set_conversation_muted("c1", true)
        .expect("设置免打扰失败");
    db.set_conversation_unread("c1", 3).expect("写未读失败");
    db.set_conversation_hidden("c1", Some(500))
        .expect("隐藏会话失败");

    let mut upsert = ConversationUpsert::new("c1", ConversationType::Group);
    upsert.title = "群标题".to_owned();
    upsert.last_seq = 5;
    upsert.updated_at = 1_000;
    db.upsert_conversation(&upsert).expect("结构同步失败");
    let conversation = db
        .get_conversation("c1")
        .expect("读会话失败")
        .expect("会话不存在");
    assert_eq!(conversation.title, "群标题");
    assert_eq!(conversation.conversation_type, ConversationType::Group);
    assert_eq!(conversation.last_seq, 5);
    assert_eq!(conversation.draft_text, "未发送草稿");
    assert!(conversation.muted);
    assert_eq!(conversation.unread_count, 3);
    assert!(conversation.is_hidden());

    // last_seq 只进不退。
    let mut stale = ConversationUpsert::new("c1", ConversationType::Group);
    stale.last_seq = 2;
    db.upsert_conversation(&stale).expect("过期结构同步失败");
    assert_eq!(
        db.get_conversation("c1")
            .expect("读会话失败")
            .expect("会话不存在")
            .last_seq,
        5
    );
}

#[test]
fn unread_derivation_matches_core02_formula() {
    let mut db = memory_db();
    new_conversation(&mut db, "c1");
    seed_message(
        &mut db,
        "c1",
        1,
        account_sender("acc0000000002"),
        "对方消息",
        false,
    );
    seed_message(
        &mut db,
        "c1",
        2,
        account_sender("acc0000000001"),
        "本人消息",
        true,
    );
    seed_message(&mut db, "c1", 3, agent_sender("a1"), "自己的 agent", false);
    seed_message(&mut db, "c1", 4, system_sender(), "系统消息", false);
    assert_eq!(unread(&db, "c1"), 2, "对方消息 + 自己的 agent 计入");

    // 服务端 unread 为权威，覆盖本地缓存。
    db.set_conversation_unread("c1", 7).expect("写未读失败");
    assert_eq!(unread(&db, "c1"), 7);
    // 本地可重算修复。
    assert_eq!(db.recompute_conversation_unread("c1").expect("重算失败"), 2);

    // 已读推进后重算（只进不退、夹取到 last_seq）。
    let cursor = db.advance_read_seq("c1", 2, 2_000).expect("推进已读失败");
    assert_eq!(cursor.read_seq, 2);
    assert_eq!(unread(&db, "c1"), 1);
    let cursor = db.advance_read_seq("c1", 1, 2_100).expect("回退应被忽略");
    assert_eq!(cursor.read_seq, 2);
    let cursor = db.advance_read_seq("c1", 999, 2_200).expect("越界应夹取");
    assert_eq!(cursor.read_seq, 4);
    assert_eq!(unread(&db, "c1"), 0);

    // 批量自愈入口不报错。
    db.recompute_recent_unread(10).expect("批量重算失败");
    assert_eq!(unread(&db, "c1"), 0);
}

#[test]
fn cursor_fields_are_independent_and_monotonic() {
    let mut db = memory_db();
    new_conversation(&mut db, "c1");
    seed_message(
        &mut db,
        "c1",
        1,
        account_sender("acc0000000002"),
        "a",
        false,
    );
    seed_message(
        &mut db,
        "c1",
        2,
        account_sender("acc0000000002"),
        "b",
        false,
    );

    db.set_reported_seq("c1", 2, 1_000).expect("写上报游标失败");
    db.set_reported_seq("c1", 1, 1_100).expect("过期上报失败");
    db.set_peer_read_seq("c1", 2, 1_200)
        .expect("写 peer 游标失败");
    let cursor = db.cursor("c1").expect("读游标失败").expect("游标不存在");
    assert_eq!(cursor.read_seq, 0, "peer/reported 不推进本设备 read_seq");
    assert_eq!(cursor.reported_seq, 2);
    assert_eq!(cursor.peer_read_seq, 2);

    // reported_seq 同样夹取到 last_seq。
    db.set_reported_seq("c1", 999, 1_300).expect("上报越界失败");
    let cursor = db.cursor("c1").expect("读游标失败").expect("游标不存在");
    assert_eq!(cursor.reported_seq, 2);
}

#[test]
fn conversation_list_orders_and_hides() {
    let mut db = memory_db();
    new_conversation(&mut db, "c1");
    new_conversation(&mut db, "c2");
    new_conversation(&mut db, "c3");
    insert_row(
        &mut db,
        "c1",
        "m1",
        1,
        account_sender("acc0000000002"),
        "a",
        false,
    );
    insert_row(
        &mut db,
        "c2",
        "m2",
        2,
        account_sender("acc0000000002"),
        "b",
        false,
    );
    insert_row(
        &mut db,
        "c3",
        "m3",
        3,
        account_sender("acc0000000002"),
        "c",
        false,
    );
    db.set_conversation_hidden("c3", Some(4_000))
        .expect("隐藏会话失败");

    let visible = db.list_conversations(false, 10).expect("列会话失败");
    let ids: Vec<&str> = visible
        .iter()
        .map(|conversation| conversation.conversation_id.as_str())
        .collect();
    assert_eq!(ids, vec!["c2", "c1"]);

    let all = db.list_conversations(true, 10).expect("列全部会话失败");
    assert_eq!(all.len(), 3);
    assert_eq!(all.last().expect("最后一行").conversation_id, "c3");
}

#[test]
fn conversation_list_orders_pinned_groups_hidden_and_ties() {
    let mut db = memory_db();
    // visible: pinned group first (pinned_at DESC), then unpinned (last_message_at DESC, id ASC).
    seed_order_row(&mut db, "c1", 900, None, None);
    seed_order_row(&mut db, "c2", 500, None, None);
    seed_order_row(&mut db, "c3", 500, None, None);
    seed_order_row(&mut db, "c4", 0, None, None);
    seed_order_row(&mut db, "c5", 100, Some(200), None);
    seed_order_row(&mut db, "c6", 500, Some(100), None);
    seed_order_row(&mut db, "c7", 0, Some(150), None);
    seed_order_row(&mut db, "c8", 400, Some(150), None);
    seed_order_row(&mut db, "c9", 400, Some(150), None);
    seed_order_row(&mut db, "c10", 400, Some(150), None);
    // hidden: hidden_at ASC is first; within equal hidden_at the same pinned key applies.
    seed_order_row(&mut db, "h1", 1000, Some(300), Some(500));
    seed_order_row(&mut db, "h2", 2000, None, Some(400));
    seed_order_row(&mut db, "h3", 900, Some(50), Some(500));
    seed_order_row(&mut db, "h4", 1500, None, Some(500));

    let visible = db.list_conversations(false, 200).expect("列可见会话失败");
    assert_eq!(
        ids_of(&visible),
        vec!["c5", "c10", "c8", "c9", "c7", "c6", "c1", "c2", "c3", "c4"],
        "pinned_at DESC before last_message_at; pinned_at ties use last_message_at DESC then id ASC; pinned without messages stays pinned"
    );
    assert!(visible.iter().all(|row| row.hidden_at.is_none()));

    let all = db.list_conversations(true, 200).expect("列全部会话失败");
    assert_eq!(
        ids_of(&all),
        vec![
            "c5", "c10", "c8", "c9", "c7", "c6", "c1", "c2", "c3", "c4", "h2", "h1", "h3", "h4"
        ],
        "hidden_at first: visible block before hidden; hidden pinned cannot cross visible rows"
    );
    assert_eq!(all.len(), 14);

    assert_eq!(
        ids_of(&db.list_conversations(false, 1).expect("limit 1")),
        vec!["c5"]
    );
    assert_eq!(
        ids_of(&db.list_conversations(false, 3).expect("limit 3")),
        vec!["c5", "c10", "c8"]
    );
    assert_eq!(
        ids_of(&db.list_conversations(true, 2).expect("limit 2 all")),
        vec!["c5", "c10"],
        "include_hidden limit still takes the visible prefix first"
    );
    let limit_12 = db.list_conversations(true, 12).expect("limit 12 all");
    assert_eq!(
        ids_of(&limit_12),
        vec![
            "c5", "c10", "c8", "c9", "c7", "c6", "c1", "c2", "c3", "c4", "h2", "h1"
        ]
    );
}

#[test]
fn pinned_order_is_stable_under_messages_and_hide_round_trip() {
    let mut db = memory_db();
    seed_order_row(&mut db, "c1", 500, Some(100), None);
    seed_order_row(&mut db, "c2", 100, Some(200), None);
    assert_eq!(
        ids_of(&db.list_conversations(false, 10).expect("list")),
        vec!["c2", "c1"]
    );

    // A newer message only changes last_message_at; the pinned_at order stays stable.
    seed_message(
        &mut db,
        "c1",
        1,
        account_sender("acc0000000002"),
        "new",
        false,
    );
    let c1 = db.get_conversation("c1").expect("get c1").expect("c1");
    assert_eq!(c1.pinned_at, Some(100));
    assert_eq!(
        ids_of(&db.list_conversations(false, 10).expect("list")),
        vec!["c2", "c1"],
        "new message must not change pinned group order"
    );

    // Unpin both returns to unpinned order by last_message_at; re-pin with a larger token returns first.
    set_pinned_for_test(&mut db, "c1", None);
    set_pinned_for_test(&mut db, "c2", None);
    assert_eq!(
        ids_of(&db.list_conversations(false, 10).expect("list")),
        vec!["c1", "c2"]
    );
    set_pinned_for_test(&mut db, "c1", Some(300));
    assert_eq!(
        ids_of(&db.list_conversations(false, 10).expect("list")),
        vec!["c1", "c2"]
    );

    // hide keeps pinned_at; unhide restores the pinned group (hidden rows never leak to visible).
    db.set_conversation_hidden("c1", Some(4_000))
        .expect("hide c1");
    assert_eq!(
        ids_of(&db.list_conversations(false, 10).expect("list")),
        vec!["c2"]
    );
    assert_eq!(
        ids_of(&db.list_conversations(true, 10).expect("list all")),
        vec!["c2", "c1"]
    );
    assert_eq!(
        db.get_conversation("c1")
            .expect("get c1")
            .expect("c1")
            .pinned_at,
        Some(300),
        "hide must not clear pinned_at"
    );
    db.set_conversation_hidden("c1", None).expect("unhide c1");
    assert_eq!(
        ids_of(&db.list_conversations(false, 10).expect("list")),
        vec!["c1", "c2"]
    );

    // A new tail message auto-unhides and returns to the pinned group with its original token.
    db.set_conversation_hidden("c1", Some(5_000))
        .expect("hide c1 again");
    assert_eq!(
        ids_of(&db.list_conversations(false, 10).expect("list")),
        vec!["c2"]
    );
    seed_message(
        &mut db,
        "c1",
        2,
        account_sender("acc0000000002"),
        "again",
        false,
    );
    assert_eq!(
        ids_of(&db.list_conversations(false, 10).expect("list")),
        vec!["c1", "c2"]
    );
    assert_eq!(
        db.get_conversation("c1")
            .expect("get c1")
            .expect("c1")
            .pinned_at,
        Some(300)
    );
}

#[test]
fn pinned_at_survives_upsert_local_updates_and_reopen() {
    let dir = TestDir::new("pinned-persist");
    let path = dir.db_path();
    {
        let mut db = LocalDb::open(&path).expect("open pinned persistence db");
        seed_order_row(&mut db, "c1", 100, Some(777), None);
        seed_order_row(&mut db, "c2", 900, None, None);

        let mut upsert = ConversationUpsert::new("c1", ConversationType::DmAgent);
        upsert.title = "renamed".to_owned();
        upsert.last_seq = 3;
        upsert.updated_at = 9_999;
        db.upsert_conversation(&upsert).expect("upsert c1");
        db.set_conversation_muted("c1", true).expect("mute c1");
        db.set_conversation_unread("c1", 5).expect("unread c1");
        db.set_conversation_draft("c1", "draft", 8_000)
            .expect("draft c1");
        db.set_conversation_hidden("c1", Some(7_000))
            .expect("hide c1");
        db.set_conversation_hidden("c1", None).expect("unhide c1");

        let c1 = db.get_conversation("c1").expect("get c1").expect("c1");
        assert_eq!(
            c1.pinned_at,
            Some(777),
            "local metadata writes must not clear pin"
        );
        assert_eq!(
            ids_of(&db.list_conversations(false, 10).expect("list")),
            vec!["c1", "c2"]
        );
    }

    let db = LocalDb::open(&path).expect("reopen pinned persistence db");
    let c1 = db.get_conversation("c1").expect("get c1").expect("c1");
    assert_eq!(c1.pinned_at, Some(777), "pinned_at persists across reopen");
    assert_eq!(
        ids_of(&db.list_conversations(false, 10).expect("list after reopen")),
        vec!["c1", "c2"]
    );
}

#[test]
fn pinned_order_migration_v3_to_v5_preserves_rows_and_rebuilds_index() {
    let dir = TestDir::new("pinned-migration");
    let path = dir.db_path();
    {
        let mut db = LocalDb::open(&path).expect("create v4 db");
        seed_order_row(&mut db, "c1", 100, Some(50), None);
        seed_order_row(&mut db, "c2", 900, None, None);
        seed_order_row(&mut db, "c3", 300, Some(300), None);
    }
    {
        let conn = Connection::open(&path).expect("direct connection");
        conn.execute_batch(
            "DROP INDEX idx_conv_order; \
             CREATE INDEX idx_conv_order ON conversations (hidden_at, last_message_at DESC); \
             DROP INDEX idx_msg_message_id_conv; \
             ALTER TABLE messages DROP COLUMN reply_to_seq; \
             ALTER TABLE outbox DROP COLUMN reply_to_seq; \
             DELETE FROM schema_migrations WHERE version = 4; \
             DELETE FROM schema_migrations WHERE version = 5; \
             PRAGMA user_version = 3;",
        )
        .expect("simulate v3 database with pinned rows");
    }

    let db = LocalDb::open(&path).expect("v3 -> v5 migration");
    assert_eq!(db.schema_version(), SCHEMA_VERSION);
    assert_eq!(db.schema_version(), 5);
    assert_eq!(
        ids_of(
            &db.list_conversations(false, 10)
                .expect("list after migration")
        ),
        vec!["c3", "c1", "c2"]
    );
    let c1 = db.get_conversation("c1").expect("get c1").expect("c1");
    assert_eq!(c1.pinned_at, Some(50));
    assert_eq!(c1.last_message_at, 100);

    let index_sql: String = db
        .read(|conn| {
            conn.query_row(
                "SELECT sql FROM sqlite_master WHERE type = 'index' AND name = 'idx_conv_order'",
                params![],
                |row| row.get(0),
            )
            .map_err(DbError::from)
        })
        .expect("read idx_conv_order sql");
    let lower = index_sql.to_lowercase();
    assert!(
        lower.contains("pinned_at is not null"),
        "index sql: {index_sql}"
    );
    assert!(lower.contains("pinned_at desc"), "index sql: {index_sql}");
    assert!(
        lower.contains("last_message_at desc"),
        "index sql: {index_sql}"
    );
    assert!(
        lower.contains("conversation_id asc"),
        "index sql: {index_sql}"
    );

    let plan = db
        .read(|conn| {
            let mut stmt = conn
                .prepare(
                    "EXPLAIN QUERY PLAN SELECT conversation_id FROM conversations \
                     WHERE (?1 = 1 OR hidden_at IS NULL) \
                     ORDER BY hidden_at ASC, (pinned_at IS NOT NULL) DESC, pinned_at DESC, \
                              last_message_at DESC, conversation_id ASC LIMIT ?2",
                )
                .map_err(DbError::from)?;
            let rows = stmt
                .query_map(params![0_i64, 10_i64], |row| row.get::<_, String>(3))
                .map_err(DbError::from)?
                .collect::<Result<Vec<_>, _>>()
                .map_err(DbError::from)?;
            Ok(rows)
        })
        .expect("explain pinned order plan");
    assert!(
        plan.iter().any(|detail| detail.contains("idx_conv_order")),
        "expected idx_conv_order in plan: {plan:?}"
    );
    assert!(
        !plan
            .iter()
            .any(|detail| detail.to_uppercase().contains("TEMP B-TREE")),
        "expected no temp b-tree for ORDER BY: {plan:?}"
    );
}

#[test]
fn clear_messages_keeps_watermark_and_floor() {
    let mut db = memory_db();
    new_conversation(&mut db, "c1");
    for seq in 1..=3 {
        seed_message(
            &mut db,
            "c1",
            seq,
            account_sender("acc0000000002"),
            "x",
            false,
        );
    }
    let deleted = db.clear_conversation_messages("c1").expect("清空失败");
    assert_eq!(deleted, 3);
    assert_eq!(db.message_count("c1").expect("计数失败"), 0);
    assert_eq!(unread(&db, "c1"), 0, "清空本机消息后未读清零");
    let conversation = db
        .get_conversation("c1")
        .expect("读会话失败")
        .expect("会话不存在");
    assert_eq!(conversation.last_seq, 3, "清空不重置水位（I5）");
    assert_eq!(conversation.local_floor_seq, 3);
    assert_eq!(conversation.last_preview, None, "清空后列表预览清空");
}

#[test]
fn clear_messages_closes_backfill_gap_by_advancing_recv_seq() {
    let mut db = memory_db();
    new_conversation(&mut db, "c1");
    seed_message(
        &mut db,
        "c1",
        1,
        account_sender("acc0000000002"),
        "x",
        false,
    );
    let mut upsert = ConversationUpsert::new("c1", ConversationType::DmAgent);
    upsert.last_seq = 10;
    db.upsert_conversation(&upsert).expect("构造缺口");
    assert_eq!(db.backfill_gaps().expect("缺口").len(), 1, "清空前有缺口");

    db.clear_conversation_messages("c1").expect("清空失败");
    let cursor = db.cursor("c1").expect("读游标").expect("游标行");
    assert_eq!(
        cursor.recv_seq, 10,
        "清空必须把 recv_seq 推进到已清空高水位"
    );
    assert_eq!(cursor.read_seq, 0, "清空不改已读游标");
    assert!(
        db.backfill_gaps().expect("读缺口").is_empty(),
        "已清空区间不得再作为 D-BF10 缺口"
    );
}

#[test]
fn new_tail_unhides_but_old_history_does_not() {
    let mut db = memory_db();
    new_conversation(&mut db, "c1");
    for seq in [1, 3] {
        seed_message(
            &mut db,
            "c1",
            seq,
            account_sender("acc0000000002"),
            "x",
            false,
        );
    }
    db.set_conversation_hidden("c1", Some(4_000))
        .expect("隐藏会话失败");
    assert!(
        db.list_conversations(false, 10).expect("列会话").is_empty(),
        "隐藏后不可见"
    );
    // 补拉更早的空洞消息（seq <= last_seq）不改变隐藏状态。
    seed_message(
        &mut db,
        "c1",
        2,
        account_sender("acc0000000002"),
        "old",
        false,
    );
    assert!(
        db.get_conversation("c1")
            .expect("读会话")
            .unwrap()
            .is_hidden(),
        "旧历史不触发恢复"
    );
    // 新尾消息（seq > last_seq）让隐藏会话重新出现。
    seed_message(
        &mut db,
        "c1",
        4,
        account_sender("acc0000000002"),
        "new",
        false,
    );
    assert!(
        !db.get_conversation("c1")
            .expect("读会话")
            .unwrap()
            .is_hidden(),
        "新消息应恢复显示"
    );
    assert_eq!(db.list_conversations(false, 10).expect("列会话").len(), 1);
}

#[test]
fn clear_all_messages_clears_preview_unread_and_keeps_watermarks() {
    let mut db = memory_db();
    for conversation_id in ["c1", "c2"] {
        new_conversation(&mut db, conversation_id);
        for seq in 1..=2 {
            insert_row(
                &mut db,
                conversation_id,
                &format!("{conversation_id}-m{seq}"),
                seq,
                account_sender("acc0000000002"),
                "x",
                false,
            );
        }
    }
    db.set_conversation_hidden("c2", Some(4_000))
        .expect("隐藏 c2 失败");
    let deleted = db.clear_all_conversation_messages().expect("清空全部失败");
    assert_eq!(deleted, 4);
    for conversation_id in ["c1", "c2"] {
        assert_eq!(db.message_count(conversation_id).expect("计数"), 0);
        let conversation = db
            .get_conversation(conversation_id)
            .expect("读会话")
            .expect("会话存在");
        assert_eq!(conversation.last_seq, 2);
        assert_eq!(conversation.local_floor_seq, 2);
        assert_eq!(conversation.last_preview, None);
        assert_eq!(conversation.unread_count, 0);
    }
    assert!(
        db.get_conversation("c2")
            .expect("读 c2")
            .unwrap()
            .is_hidden(),
        "清空消息不改变隐藏状态"
    );
}

#[test]
fn clear_all_messages_advances_recv_seq_for_every_conversation() {
    let mut db = memory_db();
    for conversation_id in ["c1", "c2"] {
        new_conversation(&mut db, conversation_id);
        insert_row(
            &mut db,
            conversation_id,
            &format!("{conversation_id}-m1"),
            1,
            account_sender("acc0000000002"),
            "x",
            false,
        );
        let mut upsert = ConversationUpsert::new(conversation_id, ConversationType::DmAgent);
        upsert.last_seq = 10;
        db.upsert_conversation(&upsert).expect("构造缺口");
    }
    assert_eq!(db.backfill_gaps().expect("缺口").len(), 2);
    db.clear_all_conversation_messages().expect("清空全部失败");
    for conversation_id in ["c1", "c2"] {
        let cursor = db.cursor(conversation_id).expect("读游标").expect("游标行");
        assert_eq!(cursor.recv_seq, 10, "clear_all 应同步每个会话的 recv_seq");
        let conversation = db
            .get_conversation(conversation_id)
            .expect("读会话")
            .expect("会话存在");
        assert_eq!(conversation.local_floor_seq, 10);
        assert_eq!(conversation.last_seq, 10);
    }
    assert!(db.backfill_gaps().expect("读缺口").is_empty());
}

// -------------------------------------------------------------------------
// 消息去重 / 分页 / 乐观发送
// -------------------------------------------------------------------------

#[test]
fn dedupe_updates_by_message_id_and_conflicts_on_seq() {
    let mut db = memory_db();
    new_conversation(&mut db, "c1");
    let first = seed_message(
        &mut db,
        "c1",
        1,
        account_sender("acc0000000002"),
        "hello",
        false,
    );
    assert_eq!(first.kind, InsertKind::Inserted);

    let updated = db
        .insert_message(&MessageInsert::synced(
            "m1",
            "c1",
            1,
            9_000,
            account_sender("acc0000000002"),
            "hello edited",
        ))
        .expect("重复 message_id 应更新");
    assert_eq!(updated.kind, InsertKind::UpdatedExisting);
    assert_eq!(updated.row_id, first.row_id);
    assert_eq!(db.message_count("c1").expect("计数失败"), 1);
    let row = db
        .get_message(first.row_id)
        .expect("读消息失败")
        .expect("消息不存在");
    assert_eq!(row.text, "hello edited");
    assert_eq!(row.at_ms, 1_001, "message_id 命中不改 at");

    let conflict = db
        .insert_message(&MessageInsert::synced(
            "m-other",
            "c1",
            1,
            9_500,
            account_sender("acc0000000003"),
            "conflict",
        ))
        .expect("seq 冲突应被丢弃");
    assert_eq!(conflict.kind, InsertKind::ReplayConflict);
    assert_eq!(db.message_count("c1").expect("计数失败"), 1);
    assert!(db.sync_state().expect("读同步状态").full_resync_needed);
    assert_eq!(
        db.get_message(first.row_id)
            .expect("读消息失败")
            .expect("消息不存在")
            .text,
        "hello edited",
        "重放不得覆盖历史（I4）"
    );
}

#[test]
fn pagination_uses_seq_order_and_has_more_direction() {
    let mut db = memory_db();
    new_conversation(&mut db, "c1");
    for seq in 1..=10 {
        seed_message(
            &mut db,
            "c1",
            seq,
            account_sender("acc0000000002"),
            "msg",
            false,
        );
    }

    let latest = db
        .page_messages("c1", MessageAnchor::Latest, 3)
        .expect("最新页失败");
    assert_eq!(seqs(&latest), vec![8, 9, 10]);
    assert!(latest.has_more);
    assert_eq!(latest.head_seq, Some(8));
    assert_eq!(latest.tail_seq, Some(10));
    assert_eq!(latest.last_seq, 10);

    let before = db
        .page_messages("c1", MessageAnchor::Before(8), 3)
        .expect("before 页失败");
    assert_eq!(seqs(&before), vec![5, 6, 7]);
    assert!(before.has_more);

    let oldest = db
        .page_messages("c1", MessageAnchor::Before(3), 50)
        .expect("最旧页失败");
    assert_eq!(seqs(&oldest), vec![1, 2]);
    assert!(!oldest.has_more);

    let after = db
        .page_messages("c1", MessageAnchor::After(7), 2)
        .expect("after 页失败");
    assert_eq!(seqs(&after), vec![8, 9]);
    assert!(after.has_more, "tail 之后仍有消息");
    assert_eq!(after.last_seq, 10);

    let tail = db
        .page_messages("c1", MessageAnchor::After(9), 2)
        .expect("尾页失败");
    assert_eq!(seqs(&tail), vec![10]);
    assert!(!tail.has_more);

    let empty = db
        .page_messages("c1", MessageAnchor::After(100), 2)
        .expect("空页失败");
    assert!(empty.messages.is_empty());
    assert!(!empty.has_more, "空页 hasMore 恒 false");

    assert!(matches!(
        db.page_messages("c1", MessageAnchor::Latest, 0),
        Err(DbError::InvalidInput { .. })
    ));
    assert!(matches!(
        db.page_messages("c1", MessageAnchor::Latest, 201),
        Err(DbError::InvalidInput { .. })
    ));
}

/// FLOW-PERF-02 证明性回归（红→绿）：Latest 消息页不得全表 SCAN messages + 临时 B-TREE；
/// 已确认走 idx_msg_page，未确认走 idx_msg_tail（都在 conversation_id 范围内）。
#[test]
fn latest_page_uses_message_indexes_not_full_scan() {
    let db = memory_db();
    let plan = super::messages::explain_latest_page_plans(&db.conn).expect("EXPLAIN");
    let joined = plan.join("\n");
    let upper = joined.to_uppercase();
    assert!(
        upper.contains("IDX_MSG_PAGE"),
        "Latest 已确认分支应走 idx_msg_page(conversation_id, seq DESC)：\n{joined}"
    );
    assert!(
        upper.contains("IDX_MSG_TAIL"),
        "Latest 未确认分支应走 idx_msg_tail(conversation_id, at_ms DESC, id)：\n{joined}"
    );
    assert!(
        !upper.contains("SCAN MESSAGES") && !upper.contains("SCAN M "),
        "Latest 分页不得全表扫 messages：\n{joined}"
    );
}

/// FLOW-PERF-02 语义基线：旧实现里 Latest 选「最新 limit 条」时 **pending 优先**
/// （CASE ... END DESC），剩余名额取 seq DESC 的 confirmed；最终展示 confirmed 升序在前、
/// pending 按 at_ms/id 升序在后。改写查询后必须逐项相同。
#[test]
fn latest_page_keeps_pending_first_selection_and_display_order() {
    let mut db = memory_db();
    new_conversation(&mut db, "c1");
    for seq in 1..=10 {
        seed_message(
            &mut db,
            "c1",
            seq,
            account_sender("acc0000000002"),
            "msg",
            false,
        );
    }
    for (client_msg_id, at_ms, text) in [("p-early", 2_000, "early"), ("p-late", 3_000, "late")] {
        let optimistic =
            OptimisticMessage::new("c1", client_msg_id, account_sender("acc0000000001"), at_ms)
                .with_text(text);
        db.create_pending_message(&optimistic)
            .expect("创建 pending 失败");
    }

    let latest = db
        .page_messages("c1", MessageAnchor::Latest, 5)
        .expect("最新页失败");
    assert_eq!(
        seqs(&latest),
        vec![8, 9, 10, 0, 0],
        "pending 先占最新页名额（2 条）→ 剩余 3 条 confirmed(10,9,8) → 展示时 confirmed 升序在前"
    );
    assert_eq!(latest.messages[3].text, "early", "pending 展示 at_ms ASC");
    assert_eq!(latest.messages[4].text, "late", "pending 展示 at_ms ASC");
    assert!(latest.has_more, "head_seq=8 > 1");

    let one = db
        .page_messages("c1", MessageAnchor::Latest, 1)
        .expect("最新 1 条失败");
    assert_eq!(one.messages.len(), 1);
    assert_eq!(
        one.messages[0].text, "late",
        "最新 1 个名额给 pending（at_ms DESC）"
    );
    assert_eq!(one.head_seq, None);
    assert!(
        !one.has_more,
        "页内没有已确认行 → head_seq=None → has_more=false"
    );
}

#[test]
fn optimistic_send_settles_in_place_and_marks_outbox_done() {
    let mut db = memory_db();
    new_conversation(&mut db, "c1");
    let optimistic =
        OptimisticMessage::new("c1", "client-1", account_sender("acc0000000001"), 1_000)
            .with_text("hi");
    let pending = db
        .create_pending_message(&optimistic)
        .expect("创建乐观消息失败");
    assert_eq!(pending.message.state, MessageState::Pending);
    assert!(pending.message.is_mine);
    assert_eq!(pending.message.seq, 0);
    assert_eq!(pending.message.client_msg_id.as_deref(), Some("client-1"));
    let outbox = db
        .outbox_entry("client-1")
        .expect("读 outbox 失败")
        .expect("outbox 不存在");
    assert_eq!(outbox.id, pending.outbox_id);
    assert_eq!(outbox.state, OutboxState::Queued);
    let conversation = db
        .get_conversation("c1")
        .expect("读会话失败")
        .expect("会话不存在");
    assert_eq!(conversation.last_message_at, 1_000);
    assert_eq!(conversation.last_preview.as_deref(), Some("hi"));
    assert_eq!(conversation.unread_count, 0);

    // 乐观行恒排末尾。
    let latest = db
        .page_messages("c1", MessageAnchor::Latest, 10)
        .expect("最新页失败");
    assert_eq!(latest.messages.len(), 1);
    assert_eq!(latest.messages[0].id, pending.message_row_id);
    assert_eq!(latest.head_seq, None);

    let settlement = Settlement {
        client_msg_id: "client-1".to_owned(),
        message_id: "m1".to_owned(),
        seq: 1,
        at_ms: 2_000,
        reply_to: None,
    };
    let settled = db.settle_optimistic(&settlement, 2_100).expect("结算失败");
    assert_eq!(
        settled.id, pending.message_row_id,
        "结算不改本地行 id（I1）"
    );
    assert_eq!(settled.state, MessageState::Synced);
    assert_eq!(settled.seq, 1);
    assert_eq!(settled.at_ms, 2_000);
    assert_eq!(settled.message_id.as_deref(), Some("m1"));
    assert_eq!(
        db.outbox_entry("client-1")
            .expect("读 outbox 失败")
            .expect("outbox 不存在")
            .state,
        OutboxState::Done
    );
    assert_eq!(
        db.get_conversation("c1")
            .expect("读会话失败")
            .expect("会话不存在")
            .last_seq,
        1
    );

    // 重复结算幂等。
    let again = db
        .settle_optimistic(&settlement, 2_200)
        .expect("重复结算应幂等");
    assert_eq!(again.id, pending.message_row_id);
    assert_eq!(db.message_count("c1").expect("计数失败"), 1);

    // 未知 clientMsgId 结算报 NotFound。
    let unknown = Settlement {
        client_msg_id: "no-such".to_owned(),
        message_id: "m9".to_owned(),
        seq: 9,
        at_ms: 9_000,
        reply_to: None,
    };
    assert!(matches!(
        db.settle_optimistic(&unknown, 9_100),
        Err(DbError::InvalidInput { .. } | DbError::NotFound { .. })
    ));
}

#[test]
fn old_seq_settlement_does_not_overwrite_newer_preview() {
    let mut db = memory_db();
    new_conversation(&mut db, "c1");
    let optimistic =
        OptimisticMessage::new("c1", "client-old", account_sender("acc0000000001"), 1_000)
            .with_text("old pending");
    db.create_pending_message(&optimistic)
        .expect("创建乐观消息失败");
    // 期间已有更新的尾消息 seq10。
    insert_row(
        &mut db,
        "c1",
        "m10",
        10,
        agent_sender("a1"),
        "newer message",
        false,
    );
    let before = db.get_conversation("c1").unwrap().unwrap();
    assert_eq!(before.last_seq, 10);
    assert_eq!(before.last_preview.as_deref(), Some("newer message"));

    let settled = db
        .settle_optimistic(
            &Settlement {
                client_msg_id: "client-old".to_owned(),
                message_id: "m1".to_owned(),
                seq: 1,
                at_ms: 2_000,
                reply_to: None,
            },
            2_100,
        )
        .expect("旧 seq 结算");
    assert_eq!(settled.seq, 1);
    let after = db.get_conversation("c1").unwrap().unwrap();
    assert_eq!(after.last_seq, 10, "旧结算不改尾部高水位");
    assert_eq!(
        after.last_preview.as_deref(),
        Some("newer message"),
        "旧 seq 结算不得覆盖更新消息的 last_preview"
    );
}

#[test]
fn fail_optimistic_marks_message_and_outbox() {
    let mut db = memory_db();
    new_conversation(&mut db, "c1");
    let pending = db
        .create_pending_message(
            &OptimisticMessage::new("c1", "client-fail", account_sender("acc0000000001"), 1_000)
                .with_text("fail me"),
        )
        .expect("创建乐观消息失败");
    let failed = db
        .fail_optimistic(
            "client-fail",
            MessageState::Failed,
            Some("rate_limited"),
            Some("发送过于频繁"),
        )
        .expect("失败结算失败");
    assert_eq!(failed.id, pending.message_row_id);
    assert_eq!(failed.state, MessageState::Failed);
    let outbox = db
        .outbox_entry("client-fail")
        .expect("读 outbox 失败")
        .expect("outbox 不存在");
    assert_eq!(outbox.state, OutboxState::Failed);
    assert_eq!(outbox.last_error_code.as_deref(), Some("rate_limited"));
    assert!(matches!(
        db.fail_optimistic("client-fail", MessageState::Synced, None, None),
        Err(DbError::InvalidInput { .. })
    ));
}

#[test]
fn settle_merges_sse_echo_inserted_before_post_response() {
    let mut db = memory_db();
    new_conversation(&mut db, "c1");
    let pending = db
        .create_pending_message(
            &OptimisticMessage::new("c1", "client-echo", account_sender("acc0000000001"), 1_000)
                .with_text("echo"),
        )
        .expect("创建乐观消息失败");

    // SSE 回显先到：协议 Message 不带 clientMsgId，按 message_id 落库。
    let echo = protocol_message("m5", "c1", 5, account_sender("acc0000000001"), "echo");
    let summary = db
        .apply_messages("acc0000000001", std::slice::from_ref(&echo), 1_500)
        .expect("应用回显失败");
    assert_eq!(summary.inserted, 1);
    assert_eq!(db.message_count("c1").expect("计数失败"), 2);

    // POST 响应后结算：删除重复回显行，保留乐观行 id（I1/I3）。
    let settled = db
        .settle_optimistic(
            &Settlement {
                client_msg_id: "client-echo".to_owned(),
                message_id: "m5".to_owned(),
                seq: 5,
                at_ms: 1_600,
                reply_to: None,
            },
            1_700,
        )
        .expect("结算失败");
    assert_eq!(settled.id, pending.message_row_id);
    assert_eq!(db.message_count("c1").expect("计数失败"), 1);
    let page = db
        .page_messages("c1", MessageAnchor::Latest, 10)
        .expect("最新页失败");
    assert_eq!(seqs(&page), vec![5]);
    assert_eq!(
        page.messages[0].client_msg_id.as_deref(),
        Some("client-echo")
    );

    // 再收到同一消息回显：只更新可变字段。
    let again = db
        .apply_messages("acc0000000001", std::slice::from_ref(&echo), 1_800)
        .expect("重复回显失败");
    assert_eq!(again.updated, 1);
    assert_eq!(db.message_count("c1").expect("计数失败"), 1);
}

#[test]
fn apply_messages_batches_and_counts_unread() {
    let mut db = memory_db();
    new_conversation(&mut db, "c1");
    let messages = vec![
        protocol_message("m1", "c1", 1, account_sender("acc0000000002"), "一"),
        protocol_message("m2", "c1", 2, account_sender("acc0000000001"), "二"),
        protocol_message("m3", "c1", 3, agent_sender("a1"), "三"),
    ];
    let summary = db
        .apply_messages("acc0000000001", &messages, 2_000)
        .expect("批量应用失败");
    assert_eq!(summary.inserted, 3);
    assert_eq!(summary.unread_delta, 2, "本人消息不计未读");
    assert_eq!(unread(&db, "c1"), 2);
    assert_eq!(db.message_count("c1").expect("计数失败"), 3);
    let conversation = db
        .get_conversation("c1")
        .expect("读会话失败")
        .expect("会话不存在");
    assert_eq!(conversation.last_seq, 3);
    assert_eq!(conversation.last_preview.as_deref(), Some("三"));
}

#[test]
fn non_tail_message_insert_counts_unread_by_formula() {
    let mut db = memory_db();
    let mut upsert = ConversationUpsert::new("c1", ConversationType::DmAgent);
    upsert.last_seq = 10;
    db.upsert_conversation(&upsert).expect("登记高水位");
    // seq1 远小于 last_seq=10（D-BF10 补 gap 的形态），仍满足未读公式。
    let outcome = seed_message(
        &mut db,
        "c1",
        1,
        account_sender("acc0000000002"),
        "gap",
        false,
    );
    assert_eq!(outcome.unread_delta, 1, "非尾部 gap 消息也应计未读");
    assert_eq!(unread(&db, "c1"), 1);
}

#[test]
fn recv_seq_advances_contiguously_and_stops_at_gap() {
    let mut db = memory_db();
    new_conversation(&mut db, "c1");
    seed_message(
        &mut db,
        "c1",
        1,
        account_sender("acc0000000002"),
        "1",
        false,
    );
    seed_message(
        &mut db,
        "c1",
        2,
        account_sender("acc0000000002"),
        "2",
        false,
    );
    assert_eq!(db.cursor("c1").expect("读游标").expect("游标").recv_seq, 2);
    seed_message(
        &mut db,
        "c1",
        4,
        account_sender("acc0000000002"),
        "4",
        false,
    );
    assert_eq!(
        db.cursor("c1").expect("读游标").expect("游标").recv_seq,
        2,
        "缺口期间 recv_seq 不前进"
    );
    seed_message(
        &mut db,
        "c1",
        3,
        account_sender("acc0000000002"),
        "3",
        false,
    );
    assert_eq!(
        db.cursor("c1").expect("读游标").expect("游标").recv_seq,
        4,
        "补洞后连续推进到 4"
    );
}

// -------------------------------------------------------------------------
// outbox
// -------------------------------------------------------------------------

#[test]
fn outbox_claim_retry_repair_and_purge() {
    let mut db = memory_db();
    new_conversation(&mut db, "c1");
    let first = db
        .create_pending_message(
            &OptimisticMessage::new("c1", "client-a", account_sender("acc0000000001"), 1_000)
                .with_text("a"),
        )
        .expect("创建乐观消息失败");
    db.create_pending_message(
        &OptimisticMessage::new("c1", "client-b", account_sender("acc0000000001"), 1_100)
            .with_text("b"),
    )
    .expect("创建乐观消息失败");

    let due = db.claim_due_outbox(0, 10).expect("claim 失败");
    assert_eq!(due.len(), 2);
    assert_eq!(due[0].state, OutboxState::Sending);
    assert_eq!(due[0].attempts, 1);
    assert!(db.claim_due_outbox(0, 10).expect("claim 失败").is_empty());

    db.mark_outbox_retry(due[0].id, 5_000, Some("internal"), Some("稍后再试"))
        .expect("标记重试失败");
    assert!(
        db.claim_due_outbox(4_999, 10)
            .expect("claim 失败")
            .is_empty()
    );
    let retried = db.claim_due_outbox(5_000, 10).expect("claim 失败");
    assert_eq!(retried.len(), 1);
    assert_eq!(retried[0].attempts, 2);

    // 重启：残留 sending → retry，attempts+1。
    db.repair_outbox_on_startup().expect("启动修复失败");
    let entry = db
        .outbox_entry("client-a")
        .expect("读 outbox 失败")
        .expect("outbox 不存在");
    assert_eq!(entry.state, OutboxState::Retry);
    assert_eq!(entry.attempts, 3);

    db.mark_outbox_failed(first.outbox_id, Some("idempotency_conflict"), Some("冲突"))
        .expect("标记失败失败");
    assert_eq!(db.outbox_counts().expect("计数失败"), (1, 1));
    db.mark_outbox_done("client-a").expect("标记完成失败");
    assert_eq!(
        db.outbox_entry("client-a")
            .expect("读 outbox 失败")
            .expect("outbox 不存在")
            .state,
        OutboxState::Done
    );
    db.purge_done_outbox(10_000).expect("清理 done 失败");
    assert!(
        db.outbox_entry("client-a")
            .expect("读 outbox 失败")
            .is_none(),
        "过期 done 行应被清理"
    );
    assert_eq!(db.outbox_counts().expect("计数失败"), (1, 0));
}

/// `messages::Outbox` 端口由 `db::LocalDb` 实现：UPSERT / find / due / all / remove
/// 与仓储 API 共用同一 `outbox` 表（跨模块接线验收）。
#[test]
fn messages_outbox_port_roundtrips_through_local_db() {
    use crate::messages::{
        ClientMsgId, Outbox as MessagesOutbox, OutboxEntry, OutboxState as PortOutboxState,
    };

    let mut db = memory_db();
    new_conversation(&mut db, "c1");
    let client_id = ClientMsgId::parse("cmid-port-1").expect("合法 clientMsgId");
    let mut entry = OutboxEntry::new(
        client_id.clone(),
        "c1",
        "port",
        Vec::new(),
        Vec::new(),
        None,
        1_000,
        1_000,
    );
    entry.next_attempt_at = 0;

    MessagesOutbox::put(&mut db, &entry).expect("put 失败");
    let found = MessagesOutbox::find(&db, &client_id)
        .expect("find 失败")
        .expect("应存在");
    assert!(found.id.is_some());
    assert_eq!(found.conversation_id, "c1");
    assert_eq!(found.text, "port");
    assert_eq!(found.state, PortOutboxState::Queued);
    // db 仓储 API 看到同一行（端口与旧 API 共用 outbox 表）。
    assert!(
        db.outbox_entry("cmid-port-1")
            .expect("读 outbox 失败")
            .is_some()
    );
    assert_eq!(MessagesOutbox::due(&db, 0, 10).expect("due 失败").len(), 1);

    // 同键 UPSERT：更新状态/退避/错误，不新增行、不改 id。
    let mut retry = found.clone();
    retry.state = PortOutboxState::Retry;
    retry.attempts = 1;
    retry.next_attempt_at = 5_000;
    retry.last_error_code = Some("internal".to_owned());
    MessagesOutbox::put(&mut db, &retry).expect("put 更新失败");
    assert_eq!(db.outbox_counts().expect("计数失败").0, 1);
    assert!(
        MessagesOutbox::due(&db, 4_999, 10)
            .expect("due 失败")
            .is_empty()
    );
    let due = MessagesOutbox::due(&db, 5_000, 10).expect("due 失败");
    assert_eq!(due.len(), 1);
    assert_eq!(due[0].id, found.id);
    assert_eq!(due[0].state, PortOutboxState::Retry);
    assert_eq!(MessagesOutbox::all(&db).expect("all 失败").len(), 1);

    let removed = MessagesOutbox::remove(&mut db, &client_id)
        .expect("remove 失败")
        .expect("应移除");
    assert_eq!(removed.id, found.id);
    assert!(
        MessagesOutbox::find(&db, &client_id)
            .expect("find 失败")
            .is_none()
    );
    assert!(db.outbox_entry("cmid-port-1").expect("读库失败").is_none());
}

// -------------------------------------------------------------------------
// meta / settings / sync_state
// -------------------------------------------------------------------------

#[test]
fn meta_settings_and_sync_state_roundtrip() {
    let mut db = memory_db();
    assert!(db.meta_get("device_id").expect("读 meta").is_none());
    db.meta_set("device_id", "d1").expect("写 meta 失败");
    assert_eq!(
        db.meta_get("device_id").expect("读 meta").as_deref(),
        Some("d1")
    );
    assert!(db.meta_remove("device_id").expect("删 meta 失败"));
    assert!(!db.meta_remove("device_id").expect("删 meta 失败"));

    db.setting_set("notify_level", "\"all\"", 1_000)
        .expect("写偏好失败");
    db.setting_set("page_size", "50", 1_100)
        .expect("写偏好失败");
    assert_eq!(
        db.setting_get("notify_level").expect("读偏好").as_deref(),
        Some("\"all\"")
    );
    assert_eq!(db.settings_list().expect("列偏好失败").len(), 2);
    assert!(db.setting_remove("page_size").expect("删偏好失败"));
    assert_eq!(db.settings_list().expect("列偏好失败").len(), 1);

    let state = db.sync_state().expect("读同步状态失败");
    assert_eq!(state.rev, 0);
    assert_eq!(state.phase, SyncPhase::Idle);
    assert!(!state.full_resync_needed);

    db.set_rev(5, 2_000).expect("写 rev 失败");
    db.set_rev(3, 2_100).expect("过期 rev 应忽略");
    assert_eq!(db.sync_state().expect("读同步状态").rev, 5);
    db.set_sync_phase(SyncPhase::Online).expect("写 phase 失败");
    db.set_since_cursor(Some("c1:3,c2:9"))
        .expect("写 since 失败");
    db.touch_hello(2_200).expect("写 hello 失败");
    db.touch_sync(2_300).expect("写 sync 时间失败");
    db.set_sync_error(Some("invalid_since"))
        .expect("写错误码失败");
    db.set_full_resync_needed(true, 2_400)
        .expect("写 full_resync 失败");
    let state = db.sync_state().expect("读同步状态失败");
    assert_eq!(state.phase, SyncPhase::Online);
    assert_eq!(state.since_cursor.as_deref(), Some("c1:3,c2:9"));
    assert_eq!(state.last_hello_at, Some(2_200));
    assert_eq!(state.last_sync_at, Some(2_300));
    assert_eq!(state.last_error_code.as_deref(), Some("invalid_since"));
    assert!(state.full_resync_needed);
    db.set_since_cursor(None).expect("清 since 失败");
    db.set_sync_error(None).expect("清错误码失败");
    let state = db.sync_state().expect("读同步状态失败");
    assert!(state.since_cursor.is_none());
    assert!(state.last_error_code.is_none());
}

// -------------------------------------------------------------------------
// 文件元数据与附件引用
// -------------------------------------------------------------------------

fn chat_attachment(file_id: &str) -> MessageAttachment {
    MessageAttachment {
        kind: AttachmentKind::Chat,
        id: file_id.to_owned(),
        name: "a.png".to_owned(),
        size: 100,
        mime: "image/png".to_owned(),
        duration_ms: None,
    }
}

#[test]
fn file_cache_metadata_and_attachments() {
    let mut db = memory_db();
    new_conversation(&mut db, "c1");
    let file_id = "00112233445566778899aabbccddeeff";
    let mut file = FileRecord::new(file_id, AttachmentKind::Chat, "a.png");
    file.size = 100;
    file.mime = "image/png".to_owned();
    db.upsert_file(&file).expect("upsert 文件失败");
    assert_eq!(
        db.get_file(file_id)
            .expect("读文件失败")
            .expect("文件不存在")
            .state,
        FileState::Missing
    );
    db.set_file_cached(file_id, "chat/00/file", 100, 2_000)
        .expect("标记缓存失败");
    let cached = db
        .get_file(file_id)
        .expect("读文件失败")
        .expect("文件不存在");
    assert_eq!(cached.state, FileState::Cached);
    assert_eq!(cached.rel_path.as_deref(), Some("chat/00/file"));
    assert_eq!(cached.fetched_at, Some(2_000));
    db.mark_file_used(file_id, 3_000).expect("刷新 LRU 失败");
    db.set_file_pinned(file_id, true).expect("设置 pin 失败");
    assert!(
        db.list_cached_files_lru(10)
            .expect("列 LRU 失败")
            .is_empty(),
        "pinned 文件不参与淘汰"
    );
    db.set_file_pinned(file_id, false).expect("解除 pin 失败");
    assert_eq!(db.list_cached_files_lru(10).expect("列 LRU 失败").len(), 1);
    assert_eq!(db.total_cached_bytes().expect("统计失败"), 100);

    let pending = db
        .create_pending_message(
            &OptimisticMessage::new("c1", "client-att", account_sender("acc0000000001"), 4_000)
                .with_text("图片")
                .with_attachments(vec![chat_attachment(file_id)]),
        )
        .expect("创建带附件乐观消息失败");
    let rows = db
        .attachments_for_message(pending.message_row_id)
        .expect("读附件失败");
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].file_id, file_id);
    assert_eq!(rows[0].position, 0);
    assert_eq!(rows[0].conversation_id, "c1");

    // 协议上限：单条消息 ≤10 个附件。
    let too_many: Vec<MessageAttachment> = (0..11)
        .map(|index| chat_attachment(&format!("{file_id}{index:02}")))
        .collect();
    let error = db
        .create_pending_message(
            &OptimisticMessage::new("c1", "client-many", account_sender("acc0000000001"), 5_000)
                .with_text("太多")
                .with_attachments(too_many),
        )
        .expect_err("超过 10 个附件应被拒绝");
    assert!(matches!(error, DbError::InvalidInput { .. }));
}

#[test]
fn invalid_client_msg_id_is_rejected() {
    let mut db = memory_db();
    new_conversation(&mut db, "c1");
    let bad = OptimisticMessage::new("c1", "bad id!", account_sender("acc0000000001"), 1_000)
        .with_text("x");
    assert!(matches!(
        db.create_pending_message(&bad),
        Err(DbError::InvalidInput { .. })
    ));
    let empty =
        OptimisticMessage::new("c1", "", account_sender("acc0000000001"), 1_000).with_text("x");
    assert!(matches!(
        db.create_pending_message(&empty),
        Err(DbError::InvalidInput { .. })
    ));
}

#[test]
fn empty_message_without_attachments_is_rejected() {
    let mut db = memory_db();
    new_conversation(&mut db, "c1");
    let empty =
        OptimisticMessage::new("c1", "client-empty", account_sender("acc0000000001"), 1_000);
    assert!(matches!(
        db.create_pending_message(&empty),
        Err(DbError::InvalidInput { .. })
    ));
}

// -------------------------------------------------------------------------
// D-BF10 本地缺口对账（db 层查询口径 + 索引）
// -------------------------------------------------------------------------

fn upsert_last_seq(db: &mut LocalDb, conversation_id: &str, last_seq: i64) {
    let mut upsert = ConversationUpsert::new(conversation_id, ConversationType::DmAgent);
    upsert.last_seq = last_seq;
    db.upsert_conversation(&upsert).expect("会话 upsert 失败");
}

/// 多会话测试用：`message_id` 带会话前缀（`m{n}` 全局唯一，不能跨会话复用）。
fn seed_in(db: &mut LocalDb, conversation_id: &str, seq: i64) -> InsertOutcome {
    insert_row(
        db,
        conversation_id,
        &format!("{conversation_id}-m{seq}"),
        seq,
        agent_sender("a1"),
        "消息",
        false,
    )
}

#[test]
fn backfill_gaps_uses_recv_seq_and_max_of_last_seq_and_message_seq() {
    let mut db = memory_db();
    // c1：只有会话高水位（since>100 会话/回放被截断的典型形态）→ (0, 5)。
    upsert_last_seq(&mut db, "c1", 5);
    // c2：消息连续 1..=3，recv_seq=3，last_seq=3 → 无缺口。
    upsert_last_seq(&mut db, "c2", 0);
    for seq in 1..=3 {
        seed_in(&mut db, "c2", seq);
    }
    // c3：头部缺口（本地只有 seq2/seq3，recv_seq 停在 0）→ (0, 3)。
    upsert_last_seq(&mut db, "c3", 0);
    for seq in [2, 3] {
        seed_in(&mut db, "c3", seq);
    }
    // c4：连续段只到 4，但会话高水位 10 → (4, 10)。
    upsert_last_seq(&mut db, "c4", 10);
    for seq in 1..=4 {
        seed_in(&mut db, "c4", seq);
    }
    // c5：有游标行（read_seq 推进过，recv_seq=0）但无消息、last_seq=2 → (0, 2)。
    upsert_last_seq(&mut db, "c5", 2);
    db.advance_read_seq("c5", 2, 9_000).expect("推进 read_seq");
    // c6：消息最大 seq 大于 last_seq（last_seq 被回退的异常/旧库形态）→ 取 messages MAX(seq)。
    upsert_last_seq(&mut db, "c6", 0);
    for seq in [2, 3, 4] {
        seed_in(&mut db, "c6", seq);
    }
    db.conn
        .execute(
            "UPDATE conversations SET last_seq = 1 WHERE conversation_id = 'c6'",
            [],
        )
        .expect("回退 last_seq（构造 max(messages.seq) 分支）");
    // c7：空会话、无消息、last_seq=0 → 无缺口。
    upsert_last_seq(&mut db, "c7", 0);

    let gaps = db.backfill_gaps().expect("对账查询");
    let summarized: Vec<(&str, i64, i64)> = gaps
        .iter()
        .map(|gap| (gap.conversation_id.as_str(), gap.after_seq, gap.until_seq))
        .collect();
    assert_eq!(
        summarized,
        vec![
            ("c1", 0, 5),
            ("c3", 0, 3),
            ("c4", 4, 10),
            ("c5", 0, 2),
            ("c6", 0, 4),
        ],
        "只返回 until>after 的会话，按 conversation_id 升序"
    );

    // 模拟补拉完成后：c3 的 seq1 落库 → recv_seq 连续推进到 3，再次对账不再报 c3。
    seed_in(&mut db, "c3", 1);
    let gaps = db.backfill_gaps().expect("对账查询");
    assert!(
        gaps.iter().all(|gap| gap.conversation_id != "c3"),
        "补拉后 recv_seq 前移，缺口自然消失：{gaps:?}"
    );
    assert_eq!(gaps.len(), 4);
}

#[test]
fn backfill_gaps_query_uses_message_seq_index_not_full_scan() {
    let mut db = memory_db();
    upsert_last_seq(&mut db, "c1", 10);
    for seq in 1..=10 {
        seed_message(&mut db, "c1", seq, agent_sender("a1"), "x", false);
    }
    let plan = super::conversations::explain_backfill_gaps(&db.conn).expect("EXPLAIN");
    let joined = plan.join("\n");
    let upper = joined.to_uppercase();
    assert!(
        upper.contains("UX_MSG_SEQ") || upper.contains("IDX_MSG_PAGE"),
        "MAX(messages.seq) 必须走 (conversation_id, seq) 索引：\n{joined}"
    );
    assert!(
        !upper.contains("SCAN MESSAGES") && !upper.contains("SCAN M "),
        "缺口对账不得全表扫 messages：\n{joined}"
    );
    // 无缺口时空结果（不是错误）。
    let gaps = db.backfill_gaps().expect("对账查询");
    assert!(gaps.is_empty(), "连续会话无缺口：{gaps:?}");
}

#[test]
fn migration_v5_backfills_reply_to_seq_and_uses_lookup_index() {
    let dir = TestDir::new("v5-reply-backfill");
    let path = dir.db_path();
    {
        let mut db = LocalDb::open(&path).expect("create v5 db");
        upsert_last_seq(&mut db, "c1", 3);
        upsert_last_seq(&mut db, "c2", 1);
        seed_message(&mut db, "c1", 1, agent_sender("a1"), "target", false);
        let reply = MessageInsert::synced("m2", "c1", 2, 1_002, agent_sender("a1"), "reply")
            .with_reply_to("m1");
        db.insert_message(&reply).expect("insert m2");
        let missing = MessageInsert::synced("m3", "c1", 3, 1_003, agent_sender("a1"), "missing")
            .with_reply_to("m404");
        db.insert_message(&missing).expect("insert m3");
        insert_row(
            &mut db,
            "c2",
            "m90",
            1,
            agent_sender("a2"),
            "other conv",
            false,
        );
        let cross = MessageInsert::synced("m4", "c1", 4, 1_004, agent_sender("a1"), "cross")
            .with_reply_to("m90");
        db.insert_message(&cross).expect("insert m4");
        let pending = OptimisticMessage::new(
            "c1",
            "cm-v5-pending",
            account_sender("acc0000000001"),
            1_005,
        )
        .with_text("pending")
        .with_reply_to("m1");
        db.create_pending_message(&pending)
            .expect("pending + outbox");
    }
    // Simulate a real v4 DB: remove v5 columns/index and migration record.
    {
        let conn = Connection::open(&path).expect("direct v4 downgrade");
        conn.execute_batch(
            "DROP INDEX idx_msg_message_id_conv; \
             ALTER TABLE messages DROP COLUMN reply_to_seq; \
             ALTER TABLE outbox DROP COLUMN reply_to_seq; \
             DELETE FROM schema_migrations WHERE version = 5; \
             PRAGMA user_version = 4;",
        )
        .expect("downgrade to v4 schema");
    }
    let db = LocalDb::open(&path).expect("v4 -> v5 migration");
    assert_eq!(db.schema_version(), 5);
    let m2 = db.message_by_message_id("m2").expect("m2").expect("m2 row");
    assert_eq!(m2.reply_to_id.as_deref(), Some("m1"));
    assert_eq!(m2.reply_to_seq, Some(1));
    let m3 = db.message_by_message_id("m3").expect("m3").expect("m3 row");
    assert_eq!(m3.reply_to_seq, None, "missing target keeps NULL");
    let m4 = db.message_by_message_id("m4").expect("m4").expect("m4 row");
    assert_eq!(
        m4.reply_to_seq, None,
        "cross-conversation target must not backfill"
    );
    let pending = db
        .message_by_client_msg_id("cm-v5-pending")
        .expect("pending query")
        .expect("pending row");
    assert_eq!(pending.reply_to_id.as_deref(), Some("m1"));
    assert_eq!(pending.reply_to_seq, Some(1));
    let outbox = db
        .outbox_entry("cm-v5-pending")
        .expect("outbox")
        .expect("outbox row");
    assert_eq!(outbox.reply_to_seq, Some(1));

    let conn = Connection::open(&path).expect("plan connection");
    let mut stmt = conn
        .prepare(
            "EXPLAIN QUERY PLAN UPDATE messages SET reply_to_seq = (SELECT target.seq FROM messages AS target WHERE target.message_id = messages.reply_to_id AND target.conversation_id = messages.conversation_id AND target.seq > 0 ORDER BY target.seq DESC LIMIT 1) WHERE reply_to_id IS NOT NULL AND reply_to_seq IS NULL",
        )
        .expect("prepare plan");
    let plan = stmt
        .query_map(params![], |row| row.get::<_, String>(3))
        .expect("query plan")
        .collect::<rusqlite::Result<Vec<_>>>()
        .expect("collect plan")
        .join("\n");
    assert!(
        plan.contains("idx_msg_message_id_conv"),
        "backfill must use covering message-id index: {plan}"
    );
    assert!(
        !plan.to_uppercase().contains("TEMP B-TREE"),
        "no temp btree: {plan}"
    );
}

#[test]
fn reply_pointer_update_mutable_and_settlement_are_authoritative() {
    let mut db = memory_db();
    upsert_last_seq(&mut db, "c1", 5);
    seed_message(&mut db, "c1", 1, agent_sender("a1"), "m1", false);
    seed_message(&mut db, "c1", 3, agent_sender("a1"), "m3", false);
    let mut input = MessageInsert::synced("m2", "c1", 2, 1_002, agent_sender("a1"), "m2")
        .with_reply_pointer("m1", 1);
    db.insert_message(&input).expect("insert m2");
    let row = db.message_by_message_id("m2").unwrap().unwrap();
    assert_eq!(
        (row.reply_to_id.as_deref(), row.reply_to_seq),
        (Some("m1"), Some(1))
    );
    input.reply_to_id = Some("m3".to_owned());
    input.reply_to_seq = Some(3);
    db.insert_message(&input).expect("update m2 reply");
    let row = db.message_by_message_id("m2").unwrap().unwrap();
    assert_eq!(
        (row.reply_to_id.as_deref(), row.reply_to_seq),
        (Some("m3"), Some(3))
    );
    input.reply_to_id = None;
    input.reply_to_seq = None;
    db.insert_message(&input).expect("clear m2 reply");
    let row = db.message_by_message_id("m2").unwrap().unwrap();
    assert_eq!((row.reply_to_id.as_deref(), row.reply_to_seq), (None, None));

    let pending = OptimisticMessage::new("c1", "cm-settle", account_sender("acc0000000001"), 1_004)
        .with_text("settle")
        .with_reply_pointer("m1", 1);
    db.create_pending_message(&pending).expect("pending settle");
    let settlement = Settlement {
        client_msg_id: "cm-settle".to_owned(),
        message_id: "m4".to_owned(),
        seq: 4,
        at_ms: 1_004,
        reply_to: Some(crate::protocol::types::ReplyRef {
            message_id: "m3".to_owned(),
            seq: 3,
        }),
    };
    let settled = db
        .settle_optimistic(&settlement, 1_005)
        .expect("settle reply");
    assert_eq!(
        (settled.reply_to_id.as_deref(), settled.reply_to_seq),
        (Some("m3"), Some(3))
    );
    let pending = OptimisticMessage::new(
        "c1",
        "cm-settle-clear",
        account_sender("acc0000000001"),
        1_006,
    )
    .with_text("settle clear")
    .with_reply_pointer("m1", 1);
    db.create_pending_message(&pending)
        .expect("pending settle clear");
    let settlement = Settlement {
        client_msg_id: "cm-settle-clear".to_owned(),
        message_id: "m5".to_owned(),
        seq: 5,
        at_ms: 1_006,
        reply_to: None,
    };
    let settled = db
        .settle_optimistic(&settlement, 1_007)
        .expect("settle clear reply");
    assert_eq!(
        (settled.reply_to_id.as_deref(), settled.reply_to_seq),
        (None, None)
    );
}
