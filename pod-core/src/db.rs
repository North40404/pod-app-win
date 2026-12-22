//! 本地 SQLite 存储（core/02 §2–§5）。
//!
//! # 定位
//!
//! `db` 是 **唯一执行 SQL 的模块**：协议/同步/消息等其它模块只通过本模块暴露的
//! 仓储 API 访问本地库（core/02 §2.2「不向外暴露 `Connection`」）。
//!
//! # 库布局与连接模型
//!
//! - 路径由宿主注入（[`CoreConfig::profile_db_path`] / `account_db_path`），
//!   本模块不猜平台目录（core/01 §10）；打开时自动创建父目录；
//! - 每个 `(server, account)` 一个库文件；P1 单连接 [`LocalDb`]（UI 单线程持有），
//!   写操作走 `&mut self`（`write` 包一层 `BEGIN IMMEDIATE` 事务），
//!   读走 `&self`（`read`）；
//!   专用 writer 线程 + 只读连接池是 core/02 §2.2 的 P2 性能演进，不改本模块 API；
//! - PRAGMA：`journal_mode=WAL`、`synchronous=NORMAL`、`foreign_keys=ON`、
//!   `busy_timeout`（来自配置）、`temp_store=MEMORY`、`wal_autocheckpoint=1000`
//!   （core/02 §2.1）；
//! - 打开后先执行迁移（`PRAGMA user_version`，`schema`），再 `quick_check`；
//!   损坏库文件不改静默使用：改名为 `*.corrupt-<ts>` 留存后新建库并置
//!   `full_resync_needed`（core/02 §2.1、§12）。
//!
//! # 内容
//!
//! - `schema`：`0001_init.sql`（core/02 §3 DDL，STRICT 表）与迁移器；
//! - `conversations`：会话 upsert/列表、每设备游标、未读派生；
//! - `messages`：消息插入/去重/分页、乐观发送与结算；
//! - `outbox`：离线发送队列（claim/retry/failed/done、启动修复）；
//! - `settings`：`meta` / `settings` / `sync_state`；
//! - `files`：文件元数据与消息附件引用；
//! - `moments`：本地动态（1.0.0 本地动态；`0002_moments.sql`，实现
//!   `moments::MomentStore` 端口，每账号一个动态空间、软删/游标分页）。
//!
//! 事务边界：跨表的组合写在 [`LocalDb`] 的高层方法里用单事务完成（例如
//! 「乐观消息 + outbox 入队」「结算 + 摘要 + outbox」），**提交后**才由上层发事件
//! （core/02 §2.1、D-C2-10）。

mod conversations;
mod error;
mod files;
mod messages;
mod model;
mod moments;
mod outbox;
mod schema;
mod settings;
#[cfg(test)]
mod tests;
mod window_state;

use std::fmt;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use rusqlite::{Connection, TransactionBehavior, params};

use crate::config::{CoreConfig, DEFAULT_DB_BUSY_TIMEOUT_MS};
use crate::protocol::types::Message;

pub use error::DbError;
pub use model::{
    ApplySummary, AttachmentRecord, Conversation, ConversationGap, ConversationUpsert, Cursor,
    FileRecord, FileState, InsertKind, InsertOutcome, MessageAnchor, MessageInsert, MessagePage,
    MessageRow, MessageState, OptimisticMessage, OutboxInput, OutboxRecord, OutboxState,
    PendingMessage, Settlement, SyncPhase, SyncState, sender, sender_is_me,
};
pub use window_state::{
    WINDOW_CLEARED, WINDOW_UNINITIALIZED, WINDOW_WARM_PENDING, WINDOW_WINDOWED, WindowStateRow,
};

/// 账号库文件名（core/02 §2.1：`accounts/<hash>/profile.db`）。
pub const DB_FILE_NAME: &str = crate::config::DB_FILE_NAME;

/// 本客户端支持的本地 schema 版本（`PRAGMA user_version`）。
pub const SCHEMA_VERSION: u32 = schema::LATEST_SCHEMA_VERSION;

/// 一次成功 warm-start 的原子提交结果（core 用来更新内存 cursors/index）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WarmStartCommit {
    pub applied: u32,
    pub head_seq: Option<i64>,
    pub recv_seq: i64,
    pub synced_seq: i64,
    pub local_floor_seq: i64,
    pub last_seq: i64,
}

/// 当前 Unix 毫秒时间戳（仅供本地行时间戳；业务时间一律由调用方传入）。
#[must_use]
pub(crate) fn now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |delta| {
            i64::try_from(delta.as_millis()).unwrap_or(i64::MAX)
        })
}

/// 打开本地库的选项（PRAGMA 与损坏隔离策略）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DbOptions {
    /// `PRAGMA busy_timeout`（毫秒）；默认取 [`DEFAULT_DB_BUSY_TIMEOUT_MS`]。
    pub busy_timeout_ms: u64,
    /// 是否设置 `PRAGMA synchronous = NORMAL`（WAL 下的推荐值）。
    pub synchronous_normal: bool,
    /// 打开后是否执行 `PRAGMA quick_check`。
    pub quick_check: bool,
    /// 检测到损坏时是否把库文件重新命名留存并新建空库。
    pub quarantine_on_corrupt: bool,
}

impl DbOptions {
    /// 默认选项（PRAGMA 按 core/02 §2.1，打开即隔离损坏库）。
    #[must_use]
    pub const fn new() -> Self {
        Self {
            busy_timeout_ms: DEFAULT_DB_BUSY_TIMEOUT_MS,
            synchronous_normal: true,
            quick_check: true,
            quarantine_on_corrupt: true,
        }
    }

    /// 由内核配置派生（`busy_timeout` 可配，其余取默认）。
    #[must_use]
    pub fn from_config(config: &CoreConfig) -> Self {
        Self {
            busy_timeout_ms: config.db_busy_timeout_ms,
            ..Self::new()
        }
    }
}

impl Default for DbOptions {
    fn default() -> Self {
        Self::new()
    }
}

/// 本地账号库句柄（单连接；UI 单线程持有）。
///
/// 打开即完成：PRAGMA → 迁移（`user_version`）→ `quick_check`。
pub struct LocalDb {
    conn: Connection,
    path: PathBuf,
    in_memory: bool,
    schema_version: u32,
}

impl fmt::Debug for LocalDb {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("LocalDb")
            .field("path", &self.path)
            .field("in_memory", &self.in_memory)
            .field("schema_version", &self.schema_version)
            .finish_non_exhaustive()
    }
}

impl LocalDb {
    /// 打开（或创建）指定路径的本地库，使用默认 [`DbOptions`]。
    pub fn open(path: impl AsRef<Path>) -> Result<Self, DbError> {
        Self::open_with_options(path, &DbOptions::default())
    }

    /// 打开（或创建）指定路径的本地库。
    ///
    /// 父目录不存在时自动创建；检测到损坏且 [`DbOptions::quarantine_on_corrupt`]
    /// 为真时把旧库改名为 `<name>.corrupt-<ts>` 留存、新建空库，并置
    /// `sync_state.full_resync_needed = 1`。
    pub fn open_with_options(path: impl AsRef<Path>, options: &DbOptions) -> Result<Self, DbError> {
        let path = path.as_ref().to_path_buf();
        if let Some(parent) = path
            .parent()
            .filter(|parent| !parent.as_os_str().is_empty())
        {
            std::fs::create_dir_all(parent)?;
        }
        match Self::open_file(&path, options) {
            Ok(db) => Ok(db),
            Err(error) if options.quarantine_on_corrupt && error.is_corruption() => {
                quarantine(&path)?;
                let mut db = Self::open_file(&path, options)?;
                db.write(|conn| settings::set_full_resync_needed(conn, true, now_ms()))?;
                Ok(db)
            }
            Err(error) => Err(error),
        }
    }

    /// 按宿主注入的 [`CoreConfig`] 打开 `profile.db`（`data_dir/profile.db`）。
    pub fn open_for_config(config: &CoreConfig) -> Result<Self, DbError> {
        Self::open_with_options(config.profile_db_path(), &DbOptions::from_config(config))
    }

    /// 打开内存库（单元测试/临时会话；不做损坏隔离）。
    pub fn open_in_memory() -> Result<Self, DbError> {
        Self::open_in_memory_with_options(&DbOptions::default())
    }

    /// 按选项打开内存库。
    pub fn open_in_memory_with_options(options: &DbOptions) -> Result<Self, DbError> {
        let conn = Connection::open_in_memory()?;
        Self::finish_open(conn, PathBuf::from(":memory:"), true, options)
    }

    fn open_file(path: &Path, options: &DbOptions) -> Result<Self, DbError> {
        let conn = Connection::open(path)?;
        Self::finish_open(conn, path.to_path_buf(), false, options)
    }

    fn finish_open(
        mut conn: Connection,
        path: PathBuf,
        in_memory: bool,
        options: &DbOptions,
    ) -> Result<Self, DbError> {
        apply_pragmas(&conn, options)?;
        let schema_version = schema::migrate(&mut conn)?;
        if options.quick_check {
            check_quick(&conn)?;
        }
        Ok(Self {
            conn,
            path,
            in_memory,
            schema_version,
        })
    }

    /// 库文件路径（内存库为 `:memory:`）。
    #[must_use]
    pub fn path(&self) -> &Path {
        &self.path
    }

    /// 是否内存库。
    #[must_use]
    pub fn is_in_memory(&self) -> bool {
        self.in_memory
    }

    /// 已应用的 schema 版本。
    #[must_use]
    pub fn schema_version(&self) -> u32 {
        self.schema_version
    }

    /// 显式执行一次 `PRAGMA quick_check`（启动检查之外的诊断入口）。
    pub fn quick_check(&self) -> Result<(), DbError> {
        check_quick(&self.conn)
    }

    /// 只读执行闭包（不包事务；多条语句需自洽时由调用方聚合）。
    pub(crate) fn read<T, F>(&self, f: F) -> Result<T, DbError>
    where
        F: FnOnce(&Connection) -> Result<T, DbError>,
    {
        f(&self.conn)
    }

    /// 写事务执行闭包：`BEGIN IMMEDIATE` → `f` → `COMMIT`；`f` 出错自动回滚。
    pub(crate) fn write<T, F>(&mut self, f: F) -> Result<T, DbError>
    where
        F: FnOnce(&Connection) -> Result<T, DbError>,
    {
        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        let value = f(&tx)?;
        tx.commit()?;
        Ok(value)
    }

    // ---------------------------------------------------------------------
    // 会话与游标
    // ---------------------------------------------------------------------

    /// 会话 upsert（结构同步；不覆盖本地已读/未读/草稿/置顶/隐藏）。
    pub fn upsert_conversation(&mut self, input: &ConversationUpsert) -> Result<(), DbError> {
        self.write(|conn| conversations::upsert(conn, input))
    }

    /// I-03：同一事务内 upsert 会话并在“首次插入且 last_seq>0”时 seed warm_pending。
    /// 返回是否新建；fresh 判定不依赖调用方 list 截断。
    pub fn upsert_conversation_seed_window(
        &mut self,
        input: &ConversationUpsert,
    ) -> Result<bool, DbError> {
        let now = now_ms();
        self.write(|conn| {
            let existed: bool = conn.query_row(
                "SELECT EXISTS(SELECT 1 FROM conversations WHERE conversation_id = ?1)",
                params![input.conversation_id],
                |row| row.get(0),
            )?;
            conversations::upsert(conn, input)?;
            if !existed && input.last_seq > 0 {
                window_state::mark_warm_pending(conn, &input.conversation_id, input.last_seq, now)?;
            }
            Ok(!existed)
        })
    }

    /// 读取单个会话。
    pub fn get_conversation(&self, conversation_id: &str) -> Result<Option<Conversation>, DbError> {
        self.read(|conn| conversations::get(conn, conversation_id))
    }

    /// 会话列表（`include_hidden` 为真时含软隐藏会话；唯一排序 owner）。
    ///
    /// 顺序：hidden_at ASC（NULL 可见在前）→ pinned 组在前（pinned_at 非 NULL）→
    /// pinned_at DESC → last_message_at DESC → conversation_id ASC；pinned 不越过 hidden 分区。
    pub fn list_conversations(
        &self,
        include_hidden: bool,
        limit: u32,
    ) -> Result<Vec<Conversation>, DbError> {
        self.read(|conn| conversations::list(conn, include_hidden, limit))
    }

    /// 软隐藏/恢复会话（`None` = 恢复可见）。
    pub fn set_conversation_hidden(
        &mut self,
        conversation_id: &str,
        hidden_at: Option<i64>,
    ) -> Result<(), DbError> {
        self.write(|conn| conversations::set_hidden(conn, conversation_id, hidden_at))
    }

    /// 保存草稿（仅本地）。
    pub fn set_conversation_draft(
        &mut self,
        conversation_id: &str,
        draft_text: &str,
        now_ms: i64,
    ) -> Result<(), DbError> {
        self.write(|conn| conversations::set_draft(conn, conversation_id, draft_text, now_ms))
    }

    /// 设置免打扰（仅本地）。
    pub fn set_conversation_muted(
        &mut self,
        conversation_id: &str,
        muted: bool,
    ) -> Result<(), DbError> {
        self.write(|conn| conversations::set_muted(conn, conversation_id, muted))
    }

    /// 置顶/取消置顶（仅本地；同一 write 事务内读当前/最大 → 决定 → UPDATE）。
    ///
    /// 返回更新后的 `pinned_at`（幂等已置顶保持原 token；nil 表示未置顶）。
    /// 新 pin 的 token 在包含 hidden 行的全局最大值之后，保证严格最前。
    pub fn set_conversation_pinned(
        &mut self,
        conversation_id: &str,
        pinned: bool,
        at_ms: i64,
    ) -> Result<Option<i64>, DbError> {
        self.write(|conn| {
            let Some(current) = conversations::get(conn, conversation_id)? else {
                return Err(DbError::NotFound {
                    entity: "conversations",
                });
            };
            if pinned {
                if current.pinned_at.is_some() {
                    return Ok(current.pinned_at);
                }
                let max = conversations::max_pinned_at(conn)?;
                let next = match max {
                    Some(max) => at_ms.max(0).max(max.saturating_add(1)),
                    None => at_ms.max(0),
                };
                conversations::set_pinned(conn, conversation_id, Some(next))?;
                Ok(Some(next))
            } else {
                if current.pinned_at.is_none() {
                    return Ok(None);
                }
                conversations::set_pinned(conn, conversation_id, None)?;
                Ok(None)
            }
        })
    }

    /// group 设置 PATCH 只返回 settings（无完整 Conversation）时，独立写本地 settings_json。
    /// 不触碰成员/标题/游标/窗口等其他列；不存在该会话 -> NotFound。
    pub fn set_conversation_settings(
        &mut self,
        conversation_id: &str,
        settings: &serde_json::Value,
    ) -> Result<(), DbError> {
        let settings_json = model::encode_json(settings, "conversations.settings_json")?;
        self.write(|conn| {
            let changed = conn.execute(
                "UPDATE conversations SET settings_json = ?2 WHERE conversation_id = ?1",
                params![conversation_id, settings_json],
            )?;
            if changed == 0 {
                return Err(DbError::NotFound {
                    entity: "conversations",
                });
            }
            Ok(())
        })
    }

    /// 用服务端 `unread` 覆盖本地派生缓存（服务端唯一权威，草案 §4.6）。
    pub fn set_conversation_unread(
        &mut self,
        conversation_id: &str,
        unread: i64,
    ) -> Result<(), DbError> {
        self.write(|conn| conversations::set_unread(conn, conversation_id, unread))
    }

    /// 按 core/02 §7 公式重算单会话未读。
    pub fn recompute_conversation_unread(&mut self, conversation_id: &str) -> Result<i64, DbError> {
        self.write(|conn| conversations::recompute_unread(conn, conversation_id))
    }

    /// 启动自愈：重算最近 `recent` 个会话未读。
    pub fn recompute_recent_unread(&mut self, recent: u32) -> Result<usize, DbError> {
        self.write(|conn| conversations::recompute_recent_unread(conn, recent))
    }

    /// 推进本地可提供的最早连续 `seq`（回源后调用）。
    pub fn set_local_floor_seq(
        &mut self,
        conversation_id: &str,
        local_floor_seq: i64,
    ) -> Result<(), DbError> {
        self.write(|conn| {
            conversations::set_local_floor_seq(conn, conversation_id, local_floor_seq)
        })
    }

    /// 读取本设备游标（无行返回 `None`）。
    pub fn cursor(&self, conversation_id: &str) -> Result<Option<Cursor>, DbError> {
        self.read(|conn| conversations::cursor(conn, conversation_id))
    }

    /// 窗口状态（无行 = 旧/未初始化，legacy 路径）。
    pub fn window_state(&self, conversation_id: &str) -> Result<Option<WindowStateRow>, DbError> {
        self.read(|conn| window_state::get(conn, conversation_id))
    }

    /// 待 warm-start 的会话（state=1，core 内唯一 scheduler 读取源）。
    pub fn pending_warm_starts(&self) -> Result<Vec<WindowStateRow>, DbError> {
        self.read(window_state::list_warm_pending)
    }

    /// 进入 warm_pending：只写状态/目标/generation，不改 R/S/F。
    pub fn mark_window_warm_pending(
        &mut self,
        conversation_id: &str,
        target: i64,
        now_ms: i64,
    ) -> Result<WindowStateRow, DbError> {
        self.write(|conn| window_state::mark_warm_pending(conn, conversation_id, target, now_ms))
    }

    /// 解散群：定向清该会话 pending/remote（复用 cleared 状态；不动消息/水位）。
    pub fn mark_window_cleared(
        &mut self,
        conversation_id: &str,
        now_ms: i64,
    ) -> Result<(), DbError> {
        self.write(|conn| window_state::mark_cleared(conn, conversation_id, now_ms))
    }

    /// 消费 MessagePage 的 remote 边界；不触碰 local_floor_seq/消息。
    pub fn note_server_retention(
        &mut self,
        conversation_id: &str,
        retained_from_seq: i64,
        has_more_older: Option<bool>,
        now_ms: i64,
    ) -> Result<(), DbError> {
        self.write(|conn| {
            window_state::note_server_retention(
                conn,
                conversation_id,
                retained_from_seq,
                has_more_older,
                now_ms,
            )
        })
    }

    /// 清空 remote 缓存（仅 remote；clear 会经 clear_messages 处理本地）。
    pub fn clear_window_remote(&mut self, now_ms: i64) -> Result<(), DbError> {
        self.write(|conn| window_state::clear_remote_all(conn, now_ms))
    }

    /// 成功的按需早页/窗口回源后，可在连续证据下把 local_floor_seq 下调（不是 MAX）。
    pub fn set_local_floor_seq_lower(
        &mut self,
        conversation_id: &str,
        local_floor_seq: i64,
    ) -> Result<(), DbError> {
        if local_floor_seq < 0 {
            return Err(DbError::InvalidInput {
                field: "conversations.local_floor_seq",
                reason: "不能为负",
            });
        }
        self.write(|conn| {
            let changed = conn.execute(
                "UPDATE conversations SET local_floor_seq = MIN(local_floor_seq, ?2) WHERE conversation_id = ?1",
                params![conversation_id, local_floor_seq],
            )?;
            if changed == 0 {
                return Err(DbError::NotFound {
                    entity: "conversations",
                });
            }
            Ok(())
        })
    }

    /// 本地缺口对账（D-BF10）：返回 `until_seq > after_seq` 的会话缺口列表（只读、无网络）。
    ///
    /// 口径：`after_seq = cursors.recv_seq`（缺失按 0），
    /// `until_seq = max(conversations.last_seq, 该会话 MAX(messages.seq))`。
    /// 每会话 `MAX(messages.seq)` 走 `(conversation_id, seq)` 索引，不扫消息全表；
    /// 排序按 `conversation_id` 升序。
    pub fn backfill_gaps(&self) -> Result<Vec<ConversationGap>, DbError> {
        self.read(conversations::backfill_gaps)
    }

    /// 推进本设备已读游标（只进不退、夹取到 `last_seq`）并重算未读。
    pub fn advance_read_seq(
        &mut self,
        conversation_id: &str,
        read_seq: i64,
        now_ms: i64,
    ) -> Result<Cursor, DbError> {
        self.write(|conn| conversations::advance_read_seq(conn, conversation_id, read_seq, now_ms))
    }

    /// 用服务端返回的 readSeq 推进已读游标（只进不退、夹取），不改 unread_count。
    ///
    /// 服务端 unread 为权威；/sync 的 cursor 更新不得用本地不全消息重算覆盖它。
    pub fn apply_server_read_seq(
        &mut self,
        conversation_id: &str,
        read_seq: i64,
        now_ms: i64,
    ) -> Result<Cursor, DbError> {
        self.write(|conn| {
            conversations::apply_server_read_seq(conn, conversation_id, read_seq, now_ms)
        })
    }

    /// 记录已成功上报的 `read_seq`。
    pub fn set_reported_seq(
        &mut self,
        conversation_id: &str,
        reported_seq: i64,
        now_ms: i64,
    ) -> Result<(), DbError> {
        self.write(|conn| {
            conversations::set_reported_seq(conn, conversation_id, reported_seq, now_ms)
        })
    }

    /// 记录同账号其它设备已读最大值（仅展示）。
    pub fn set_peer_read_seq(
        &mut self,
        conversation_id: &str,
        peer_read_seq: i64,
        now_ms: i64,
    ) -> Result<(), DbError> {
        self.write(|conn| {
            conversations::set_peer_read_seq(conn, conversation_id, peer_read_seq, now_ms)
        })
    }

    /// 清空本会话本机消息（保留会话/游标/`last_seq`，floor 推进；I5）。
    pub fn clear_conversation_messages(&mut self, conversation_id: &str) -> Result<usize, DbError> {
        self.write(|conn| conversations::clear_messages(conn, conversation_id))
    }

    /// 清空全部本机会话消息（保留会话/游标/水位；本机预览/未读清零）。
    pub fn clear_all_conversation_messages(&mut self) -> Result<usize, DbError> {
        self.write(conversations::clear_all_messages)
    }

    // ---------------------------------------------------------------------
    // 消息
    // ---------------------------------------------------------------------

    /// 插入/合并一条已确认消息（去重判定见 `messages` 模块文档）。
    pub fn insert_message(&mut self, input: &MessageInsert) -> Result<InsertOutcome, DbError> {
        self.write(|conn| messages::insert(conn, input))
    }

    /// 批量应用协议消息（SSE 帧 / 分页回源）；单事务提交，返回汇总。
    pub fn apply_messages(
        &mut self,
        me_account_id: &str,
        messages_to_apply: &[Message],
        now_ms: i64,
    ) -> Result<ApplySummary, DbError> {
        self.write(|conn| {
            let mut summary = ApplySummary::default();
            for message in messages_to_apply {
                let is_mine = sender_is_me(&message.sender, me_account_id);
                let input = MessageInsert::from_protocol(message, is_mine, now_ms);
                let outcome = messages::insert(conn, &input)?;
                summary.record(&outcome);
            }
            Ok(summary)
        })
    }

    /// task-4：warm-start 成功一次性提交（同一 DB 事务）：按实际 head h 删旧行 <h（空页删全部 seq>0）、
    /// 写窗口消息、R=S=max(R,U)、F=h-1 或 U，window_state=windowed；不改变 read_seq，恢复旧 unread，
    /// 并（若有）消费 retainedFromSeq 进 remote 状态。generation 不符则返回 Invariant，stale 响应不得写入。
    #[allow(clippy::too_many_arguments)]
    pub fn commit_warm_start(
        &mut self,
        conversation_id: &str,
        expected_generation: i64,
        messages_to_apply: &[Message],
        head_seq: Option<i64>,
        retained_from_seq: Option<i64>,
        remote_has_more: bool,
        me_account_id: &str,
        now_ms: i64,
    ) -> Result<WarmStartCommit, DbError> {
        self.write(|conn| {
            let state = window_state::get(conn, conversation_id)?
                .ok_or_else(|| DbError::Invariant(format!("warm_state missing: {conversation_id}")))?;
            if state.state != WINDOW_WARM_PENDING || state.generation != expected_generation {
                return Err(DbError::Invariant("warm_start generation stale".to_owned()));
            }
            let old_unread: i64 = conn.query_row(
                "SELECT unread_count FROM conversations WHERE conversation_id = ?1",
                params![conversation_id], |row| row.get(0),
            )?;
            if let Some(head) = head_seq {
                conn.execute(
                    "DELETE FROM messages WHERE conversation_id = ?1 AND seq > 0 AND seq < ?2",
                    params![conversation_id, head],
                )?;
            } else {
                conn.execute(
                    "DELETE FROM messages WHERE conversation_id = ?1 AND seq > 0",
                    params![conversation_id],
                )?;
            }
            let mut applied: u32 = 0;
            for message in messages_to_apply {
                let is_mine = sender_is_me(&message.sender, me_account_id);
                let input = MessageInsert::from_protocol(message, is_mine, now_ms);
                messages::insert(conn, &input)?;
                applied = applied.saturating_add(1);
            }
            let current_last: i64 = conn.query_row(
                "SELECT last_seq FROM conversations WHERE conversation_id = ?1",
                params![conversation_id], |row| row.get(0),
            )?;
            let max_msg: i64 = conn.query_row(
                "SELECT COALESCE(MAX(seq), 0) FROM messages WHERE conversation_id = ?1 AND seq > 0",
                params![conversation_id], |row| row.get(0),
            )?;
            let u = current_last.max(max_msg);
            let current_recv: i64 = conversations::cursor(conn, conversation_id)?.map_or(0, |c| c.recv_seq);
            let new_recv = current_recv.max(u);
            let new_floor = head_seq.map_or(u, |head| (head - 1).max(0));
            conn.execute(
                "INSERT INTO cursors (conversation_id, read_seq, reported_seq, peer_read_seq, recv_seq, synced_seq, updated_at) \
                 VALUES (?1, 0, 0, 0, ?2, ?2, ?3) \
                 ON CONFLICT(conversation_id) DO UPDATE SET \
                     recv_seq = MAX(recv_seq, excluded.recv_seq), \
                     synced_seq = MAX(synced_seq, excluded.synced_seq), \
                     updated_at = excluded.updated_at",
                params![conversation_id, new_recv, now_ms],
            )?;
            conn.execute(
                "UPDATE conversations SET local_floor_seq = ?2, unread_count = ?3 WHERE conversation_id = ?1",
                params![conversation_id, new_floor, old_unread],
            )?;
            let retained = retained_from_seq.unwrap_or(0);
            conn.execute(
                "UPDATE window_state SET state = 2, target_seq = 0, \
                     server_retained_from_seq = CASE WHEN ?2 > 0 THEN MAX(server_retained_from_seq, ?2) ELSE server_retained_from_seq END, \
                     remote_has_more = ?3, updated_at = ?4 WHERE conversation_id = ?1",
                params![conversation_id, retained, if remote_has_more { 1_i64 } else { 0_i64 }, now_ms],
            )?;
            Ok(WarmStartCommit {
                applied,
                head_seq,
                recv_seq: new_recv,
                synced_seq: new_recv,
                local_floor_seq: new_floor,
                last_seq: u,
            })
        })
    }

    /// 读取单条消息（本地行 id）。
    pub fn get_message(&self, row_id: i64) -> Result<Option<MessageRow>, DbError> {
        self.read(|conn| messages::get(conn, row_id))
    }

    /// 本地分页查询（草案 §4.5 语义；`has_more` 为「本请求方向上还有更多」）。
    pub fn page_messages(
        &self,
        conversation_id: &str,
        anchor: MessageAnchor,
        limit: u32,
    ) -> Result<MessagePage, DbError> {
        self.read(|conn| messages::page(conn, conversation_id, anchor, limit))
    }

    /// 会话内已落库消息条数（测试/诊断）。
    pub fn message_count(&self, conversation_id: &str) -> Result<i64, DbError> {
        self.read(|conn| messages::count(conn, conversation_id))
    }

    /// 启动重建 `MessageIndex` 的已确认消息身份清单（message_id, conversation_id, seq）。
    pub fn message_index_entries(&self) -> Result<Vec<(String, String, i64)>, DbError> {
        self.read(messages::index_entries)
    }

    /// 创建乐观发送：单事务写 `messages(pending)` + `outbox(queued)`（core/02 §4.4 步骤 2）。
    pub fn create_pending_message(
        &mut self,
        input: &OptimisticMessage,
    ) -> Result<PendingMessage, DbError> {
        self.write(|conn| {
            let message_row_id = messages::insert_optimistic(conn, input)?;
            let outbox_input = OutboxInput::from_optimistic(input);
            let outbox_id = outbox::enqueue(conn, &outbox_input)?;
            let message = messages::get(conn, message_row_id)?
                .ok_or(DbError::NotFound { entity: "messages" })?;
            Ok(PendingMessage {
                message_row_id,
                outbox_id,
                message,
            })
        })
    }

    /// 发送响应附件快照覆盖本地乐观行（服务端回填 name/size/mime 为准）。
    pub fn update_message_attachments(
        &mut self,
        row_id: i64,
        conversation_id: &str,
        attachments: &[crate::protocol::types::MessageAttachment],
    ) -> Result<MessageRow, DbError> {
        self.write(|conn| messages::update_attachments(conn, row_id, conversation_id, attachments))
    }

    /// 结算乐观行（发送成功响应）：本地行 id 不变（I1），outbox 置 `done`。
    pub fn settle_optimistic(
        &mut self,
        settlement: &Settlement,
        now_ms: i64,
    ) -> Result<MessageRow, DbError> {
        self.write(|conn| messages::settle(conn, settlement, now_ms))
    }

    /// 乐观发送失败：消息置 `failed`/`abandoned`，outbox 置 `failed`。
    pub fn fail_optimistic(
        &mut self,
        client_msg_id: &str,
        state: MessageState,
        code: Option<&str>,
        text: Option<&str>,
    ) -> Result<MessageRow, DbError> {
        self.write(|conn| messages::fail(conn, client_msg_id, state, code, text))
    }

    /// 按服务端 `messageId`（`m{n}`）读取本地行。
    ///
    /// 供 `runtime::Core::apply_sync_event` 在批量应用协议消息后取回最终行（发事件用）；
    /// 只读单行，不扫全表。
    pub fn message_by_message_id(&self, message_id: &str) -> Result<Option<MessageRow>, DbError> {
        self.read(|conn| messages::find_by_message_id(conn, message_id))
    }

    /// 按客户端幂等键读取本地行（含乐观行）。
    pub fn message_by_client_msg_id(
        &self,
        client_msg_id: &str,
    ) -> Result<Option<MessageRow>, DbError> {
        self.read(|conn| messages::find_by_client_msg_id(conn, client_msg_id))
    }

    /// 失败发送重试入口：`failed → pending` 并把 outbox 重新置 `queued`（core/02 §4.4）。
    ///
    /// - `synced` 行原样返回（幂等，不重投）；
    /// - `pending` 行原样返回（已在队列）；
    /// - `abandoned` 行拒绝（须换新 `clientMsgId`，core/02 §4.4）；
    /// - 单事务内同时更新 `messages.state` 与 `outbox.state`（崩溃一致性）。
    pub fn requeue_failed_send(&mut self, client_msg_id: &str) -> Result<MessageRow, DbError> {
        self.write(|conn| {
            let existing =
                messages::find_by_client_msg_id(conn, client_msg_id)?.ok_or(DbError::NotFound {
                    entity: "messages.client_msg_id",
                })?;
            match existing.state {
                MessageState::Synced | MessageState::Pending => return Ok(existing),
                MessageState::Abandoned => {
                    return Err(DbError::Invariant(
                        "放弃态消息需新的 clientMsgId（core/02 §4.4）".to_owned(),
                    ));
                }
                MessageState::Failed => {}
            }
            conn.execute(
                "UPDATE messages SET state = 'pending' WHERE id = ?1",
                params![existing.id],
            )?;
            conn.execute(
                "UPDATE outbox SET state = 'queued', next_attempt_at = 0 \
                 WHERE client_msg_id = ?1",
                params![client_msg_id],
            )?;
            messages::get(conn, existing.id)?.ok_or(DbError::NotFound { entity: "messages" })
        })
    }

    // ---------------------------------------------------------------------
    // outbox
    // ---------------------------------------------------------------------

    /// 入队一条发送意图。
    pub fn enqueue_outbox(&mut self, input: &OutboxInput) -> Result<i64, DbError> {
        self.write(|conn| outbox::enqueue(conn, input))
    }

    /// 按客户端幂等键读取发送意图。
    pub fn outbox_entry(&self, client_msg_id: &str) -> Result<Option<OutboxRecord>, DbError> {
        self.read(|conn| outbox::get_by_client_msg_id(conn, client_msg_id))
    }

    /// 取到期可发送的一批并置 `sending`（`attempts+1`）。
    pub fn claim_due_outbox(
        &mut self,
        now_ms: i64,
        limit: u32,
    ) -> Result<Vec<OutboxRecord>, DbError> {
        self.write(|conn| outbox::claim_due(conn, now_ms, limit))
    }

    /// 记录可重试失败（置 `retry` + 退避时间）。
    pub fn mark_outbox_retry(
        &mut self,
        id: i64,
        next_attempt_at: i64,
        code: Option<&str>,
        text: Option<&str>,
    ) -> Result<(), DbError> {
        self.write(|conn| outbox::mark_retry(conn, id, next_attempt_at, code, text))
    }

    /// 记录不可重试失败（置 `failed`）。
    pub fn mark_outbox_failed(
        &mut self,
        id: i64,
        code: Option<&str>,
        text: Option<&str>,
    ) -> Result<(), DbError> {
        self.write(|conn| outbox::mark_failed(conn, id, code, text))
    }

    /// 发送成功：按 `client_msg_id` 置 `done`。
    pub fn mark_outbox_done(&mut self, client_msg_id: &str) -> Result<(), DbError> {
        self.write(|conn| outbox::mark_done(conn, client_msg_id))
    }

    /// 启动恢复：`sending` → `retry` 且 `attempts+1`。
    pub fn repair_outbox_on_startup(&mut self) -> Result<usize, DbError> {
        self.write(outbox::repair_on_startup)
    }

    /// 启动恢复（FLOW-PERF-04）：上次进程中断留在 `pending` 的消息 + outbox 置 `failed`
    /// （可重试），返回条数。
    pub fn fail_interrupted_sends_on_startup(&mut self) -> Result<usize, DbError> {
        self.write(outbox::fail_interrupted_on_startup)
    }

    /// 清理早于 `created_before_ms` 的 `done` 行（保留期由调用方决定，默认 24h）。
    pub fn purge_done_outbox(&mut self, created_before_ms: i64) -> Result<usize, DbError> {
        self.write(|conn| outbox::purge_done(conn, created_before_ms))
    }

    /// 队列计数：`(pending, failed)`。
    pub fn outbox_counts(&self) -> Result<(i64, i64), DbError> {
        self.read(outbox::counts)
    }

    /// 按状态列出 outbox 行。
    pub fn list_outbox_by_state(
        &self,
        state: OutboxState,
        limit: u32,
    ) -> Result<Vec<OutboxRecord>, DbError> {
        self.read(|conn| outbox::list_by_state(conn, state, limit))
    }

    /// 删除一条发送意图。
    pub fn remove_outbox(&mut self, id: i64) -> Result<(), DbError> {
        self.write(|conn| outbox::remove(conn, id))
    }

    // ---------------------------------------------------------------------
    // meta / settings / sync_state
    // ---------------------------------------------------------------------

    /// 读取 `meta` 值。
    pub fn meta_get(&self, key: &str) -> Result<Option<String>, DbError> {
        self.read(|conn| settings::meta_get(conn, key))
    }

    /// 写入 `meta` 值。
    pub fn meta_set(&mut self, key: &str, value: &str) -> Result<(), DbError> {
        self.write(|conn| settings::meta_set(conn, key, value))
    }

    /// 删除 `meta` 键。
    pub fn meta_remove(&mut self, key: &str) -> Result<bool, DbError> {
        self.write(|conn| settings::meta_remove(conn, key))
    }

    /// 读取偏好值（JSON 文本）。
    pub fn setting_get(&self, key: &str) -> Result<Option<String>, DbError> {
        self.read(|conn| settings::setting_get(conn, key))
    }

    /// 写入偏好值（JSON 文本）。
    pub fn setting_set(&mut self, key: &str, value: &str, now_ms: i64) -> Result<(), DbError> {
        self.write(|conn| settings::setting_set(conn, key, value, now_ms))
    }

    /// 删除偏好键。
    pub fn setting_remove(&mut self, key: &str) -> Result<bool, DbError> {
        self.write(|conn| settings::setting_remove(conn, key))
    }

    /// 列出全部偏好（按 key 升序）。
    pub fn settings_list(&self) -> Result<Vec<(String, String)>, DbError> {
        self.read(settings::setting_list)
    }

    /// 读取同步状态。
    pub fn sync_state(&self) -> Result<SyncState, DbError> {
        self.read(settings::sync_state)
    }

    /// 推进已应用的服务器 `rev`（只进不退）。
    pub fn set_rev(&mut self, rev: i64, now_ms: i64) -> Result<(), DbError> {
        self.write(|conn| settings::set_rev(conn, rev, now_ms))
    }

    /// 持久化同步状态机阶段。
    pub fn set_sync_phase(&mut self, phase: SyncPhase) -> Result<(), DbError> {
        self.write(|conn| settings::set_phase(conn, phase))
    }

    /// 写入/清除 `/stream?since=` 游标。
    pub fn set_since_cursor(&mut self, since: Option<&str>) -> Result<(), DbError> {
        self.write(|conn| settings::set_since_cursor(conn, since))
    }

    /// 记录最近一次 `hello` 时间。
    pub fn touch_hello(&mut self, at_ms: i64) -> Result<(), DbError> {
        self.write(|conn| settings::touch_hello(conn, at_ms))
    }

    /// 记录最近一次 `/sync` 应用时间。
    pub fn touch_sync(&mut self, at_ms: i64) -> Result<(), DbError> {
        self.write(|conn| settings::touch_sync(conn, at_ms))
    }

    /// 记录/清除最近同步错误码。
    pub fn set_sync_error(&mut self, code: Option<&str>) -> Result<(), DbError> {
        self.write(|conn| settings::set_sync_error(conn, code))
    }

    /// 设置 `full_resync_needed`（损坏重建/不变量破坏/清空本地数据后置 1）。
    pub fn set_full_resync_needed(&mut self, needed: bool, now_ms: i64) -> Result<(), DbError> {
        self.write(|conn| settings::set_full_resync_needed(conn, needed, now_ms))
    }

    /// CORE-06 全量重同步前的本地消息层重置：删全部 messages、`cursors.recv_seq` 归零、
    /// 会话摘要派生字段（`unread_count`/`last_preview`/`last_message_at`）归零、
    /// `sync_state.rev` 归零（下一次 `begin_refresh_sync` 必须 sinceRev=0）。
    ///
    /// 保留 conversations（由完整 /sync doc 重建）、read_seq/草稿/隐藏/置顶等本地状态；
    /// full_resync_needed 仍由调用方在完整 doc 成功应用后清除（失败则保持 1，可重新全量）。
    pub fn reset_messages_for_full_resync(&mut self) -> Result<usize, DbError> {
        self.write(|conn| {
            let deleted = conn.execute("DELETE FROM messages", [])?;
            // C-05：full resync 不得静默清 unread/last_preview；readSeq/reported/peer 保留。
            // recv/synced/local_floor 也保持旧值（C-03：pre-state 统一，成功 warm-start 后才提交）。
            settings::reset_rev_for_full_resync(conn)?;
            Ok(deleted)
        })
    }

    // ---------------------------------------------------------------------
    // 文件元数据与附件引用
    // ---------------------------------------------------------------------

    /// 文件元数据 upsert。
    pub fn upsert_file(&mut self, file: &FileRecord) -> Result<(), DbError> {
        self.write(|conn| files::upsert_file(conn, file))
    }

    /// 读取文件元数据。
    pub fn get_file(&self, file_id: &str) -> Result<Option<FileRecord>, DbError> {
        self.read(|conn| files::get_file(conn, file_id))
    }

    /// 更新文件缓存状态（行不存在返回 `false`）。
    pub fn set_file_state(&mut self, file_id: &str, state: FileState) -> Result<bool, DbError> {
        self.write(|conn| files::set_file_state(conn, file_id, state))
    }

    /// 标记下载完成（写相对路径/字节数/完成时间，状态置 `cached`）。
    pub fn set_file_cached(
        &mut self,
        file_id: &str,
        rel_path: &str,
        bytes_done: i64,
        fetched_at: i64,
    ) -> Result<(), DbError> {
        self.write(|conn| files::set_file_cached(conn, file_id, rel_path, bytes_done, fetched_at))
    }

    /// 更新下载进度（只进不退）。
    pub fn set_file_progress(&mut self, file_id: &str, bytes_done: i64) -> Result<(), DbError> {
        self.write(|conn| files::set_file_progress(conn, file_id, bytes_done))
    }

    /// 刷新文件 LRU 使用时间。
    pub fn mark_file_used(&mut self, file_id: &str, now_ms: i64) -> Result<(), DbError> {
        self.write(|conn| files::mark_file_used(conn, file_id, now_ms))
    }

    /// 设置/解除文件 pin。
    pub fn set_file_pinned(&mut self, file_id: &str, pinned: bool) -> Result<(), DbError> {
        self.write(|conn| files::set_file_pinned(conn, file_id, pinned))
    }

    /// 按 LRU 列出可淘汰的已缓存文件（跳过 pinned）。
    pub fn list_cached_files_lru(&self, limit: u32) -> Result<Vec<FileRecord>, DbError> {
        self.read(|conn| files::list_cached_lru(conn, limit))
    }

    /// 已缓存字节总量。
    pub fn total_cached_bytes(&self) -> Result<i64, DbError> {
        self.read(files::total_cached_bytes)
    }

    /// 删除文件元数据行（`Ok(false)` = 行不存在）。
    pub fn delete_file(&mut self, file_id: &str) -> Result<bool, DbError> {
        self.write(|conn| files::delete_file(conn, file_id))
    }

    /// 列出消息的附件引用行（按 `position` 升序）。
    pub fn attachments_for_message(
        &self,
        message_row_id: i64,
    ) -> Result<Vec<AttachmentRecord>, DbError> {
        self.read(|conn| files::attachments_for_message(conn, message_row_id))
    }
}

/// PRAGMA 初始化（core/02 §2.1）。
fn apply_pragmas(conn: &Connection, options: &DbOptions) -> Result<(), DbError> {
    conn.busy_timeout(Duration::from_millis(options.busy_timeout_ms))?;
    conn.execute_batch(
        "PRAGMA journal_mode = WAL;
         PRAGMA foreign_keys = ON;
         PRAGMA temp_store = MEMORY;
         PRAGMA wal_autocheckpoint = 1000;",
    )?;
    if options.synchronous_normal {
        conn.execute_batch("PRAGMA synchronous = NORMAL;")?;
    }
    Ok(())
}

/// `PRAGMA quick_check`（core/02 §2.1 启动检查）。
fn check_quick(conn: &Connection) -> Result<(), DbError> {
    let result: String = conn.query_row("PRAGMA quick_check", params![], |row| row.get(0))?;
    if result == "ok" {
        Ok(())
    } else {
        Err(DbError::Corrupt(format!("quick_check 失败：{result}")))
    }
}

/// 把损坏库（含 `-wal`/`-shm` 边车）改名为 `<name>.corrupt-<ts>` 留存。
fn quarantine(path: &Path) -> Result<(), DbError> {
    let stamp = now_ms();
    let file_name = path
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or(DB_FILE_NAME);
    let target = path.with_file_name(format!("{file_name}.corrupt-{stamp}"));
    if path.exists() {
        std::fs::rename(path, &target)?;
    }
    for suffix in ["-wal", "-shm"] {
        let sidecar = with_suffix(path, suffix);
        if sidecar.exists() {
            std::fs::rename(&sidecar, with_suffix(&target, suffix))?;
        }
    }
    Ok(())
}

fn with_suffix(path: &Path, suffix: &str) -> PathBuf {
    let mut value = path.as_os_str().to_owned();
    value.push(suffix);
    PathBuf::from(value)
}
