//! 离线发送队列（core/02 §3.4、§8）。
//!
//! outbox 是**发送意图**，`messages(state='pending')` 是**展示事实**；
//! 二者以 `client_msg_id` 一一对应，创建/结算由 [`super::messages`] 与
//! [`super::LocalDb::create_pending_message`] 在同一事务内维护。
//!
//! 本模块只做队列读写（claim/retry/failed/done、启动修复、清理），
//! 退避策略与网络投递由 `messages`/`sync`（Batch 2 其它任务）实现。

use rusqlite::{Connection, OptionalExtension, Row, params};

use super::DbError;
use super::LocalDb;
use super::conversations;
use super::messages;
use super::model::{
    OutboxInput, OutboxRecord, OutboxState, decode_json, encode_json, outbox_state_from_db,
};
use crate::messages::{
    ClientMsgId, Outbox as MessagesOutbox, OutboxEntry, OutboxState as PortOutboxState,
};

const OUTBOX_COLUMNS: &str = "id, client_msg_id, conversation_id, text, attachments_json, \
     mentions_json, reply_to_id, reply_to_seq, local_at, attempts, next_attempt_at, state, \
     last_error_code, last_error_text, created_at";

struct RawOutbox {
    id: i64,
    client_msg_id: String,
    conversation_id: String,
    text: String,
    attachments_json: String,
    mentions_json: String,
    reply_to_id: Option<String>,
    reply_to_seq: Option<i64>,
    local_at: i64,
    attempts: i64,
    next_attempt_at: i64,
    state: String,
    last_error_code: Option<String>,
    last_error_text: Option<String>,
    created_at: i64,
}

fn raw_from_row(row: &Row<'_>) -> rusqlite::Result<RawOutbox> {
    Ok(RawOutbox {
        id: row.get(0)?,
        client_msg_id: row.get(1)?,
        conversation_id: row.get(2)?,
        text: row.get(3)?,
        attachments_json: row.get(4)?,
        mentions_json: row.get(5)?,
        reply_to_id: row.get(6)?,
        reply_to_seq: row.get(7)?,
        local_at: row.get(8)?,
        attempts: row.get(9)?,
        next_attempt_at: row.get(10)?,
        state: row.get(11)?,
        last_error_code: row.get(12)?,
        last_error_text: row.get(13)?,
        created_at: row.get(14)?,
    })
}

fn from_raw(raw: RawOutbox) -> Result<OutboxRecord, DbError> {
    let attempts = u32::try_from(raw.attempts).map_err(|_| {
        DbError::Corrupt(format!(
            "outbox.attempts 非法：{raw_attempts}",
            raw_attempts = raw.attempts
        ))
    })?;
    Ok(OutboxRecord {
        id: raw.id,
        client_msg_id: raw.client_msg_id,
        conversation_id: raw.conversation_id,
        text: raw.text,
        attachments: decode_json(&raw.attachments_json, "outbox.attachments_json")?,
        mentions: decode_json(&raw.mentions_json, "outbox.mentions_json")?,
        reply_to_id: raw.reply_to_id,
        reply_to_seq: raw.reply_to_seq,
        local_at: raw.local_at,
        attempts,
        next_attempt_at: raw.next_attempt_at,
        state: outbox_state_from_db(&raw.state)?,
        last_error_code: raw.last_error_code,
        last_error_text: raw.last_error_text,
        created_at: raw.created_at,
    })
}

/// 入队一条发送意图（`state='queued'`），返回 outbox 行 id。
pub(crate) fn enqueue(conn: &Connection, input: &OutboxInput) -> Result<i64, DbError> {
    messages::validate_client_msg_id(&input.client_msg_id)?;
    if input.conversation_id.is_empty() {
        return Err(DbError::InvalidInput {
            field: "outbox.conversation_id",
            reason: "不能为空",
        });
    }
    if input.text.is_empty() && input.attachments.is_empty() {
        return Err(DbError::InvalidInput {
            field: "outbox.text",
            reason: "text 与 attachments 至少一个非空（草案 §4.2）",
        });
    }
    if input.next_attempt_at < 0 {
        return Err(DbError::InvalidInput {
            field: "outbox.next_attempt_at",
            reason: "不能为负",
        });
    }
    conversations::last_seq(conn, &input.conversation_id)?;
    let attachments_json = encode_json(&input.attachments, "outbox.attachments_json")?;
    let mentions_json = encode_json(&input.mentions, "outbox.mentions_json")?;
    conn.execute(
        "INSERT INTO outbox \
             (client_msg_id, conversation_id, text, attachments_json, mentions_json, \
              reply_to_id, reply_to_seq, local_at, attempts, next_attempt_at, state, created_at) \
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, 0, ?9, 'queued', ?10)",
        params![
            input.client_msg_id,
            input.conversation_id,
            input.text,
            attachments_json,
            mentions_json,
            input.reply_to_id,
            input.reply_to_seq,
            input.local_at,
            input.next_attempt_at,
            input.created_at,
        ],
    )?;
    Ok(conn.last_insert_rowid())
}

/// 按 outbox 行 id 读取。
pub(crate) fn get(conn: &Connection, id: i64) -> Result<Option<OutboxRecord>, DbError> {
    let raw = conn
        .query_row(
            &format!("SELECT {OUTBOX_COLUMNS} FROM outbox WHERE id = ?1"),
            params![id],
            raw_from_row,
        )
        .optional()?;
    raw.map(from_raw).transpose()
}

/// 按客户端幂等键读取。
pub(crate) fn get_by_client_msg_id(
    conn: &Connection,
    client_msg_id: &str,
) -> Result<Option<OutboxRecord>, DbError> {
    let raw = conn
        .query_row(
            &format!("SELECT {OUTBOX_COLUMNS} FROM outbox WHERE client_msg_id = ?1"),
            params![client_msg_id],
            raw_from_row,
        )
        .optional()?;
    raw.map(from_raw).transpose()
}

fn get_required(conn: &Connection, id: i64) -> Result<OutboxRecord, DbError> {
    get(conn, id)?.ok_or(DbError::NotFound { entity: "outbox" })
}

/// 取到期可发送的一批（`queued`/`retry` 且 `next_attempt_at <= now`）并置 `sending`。
///
/// 单连接单写者下「先查后改」等价原子；若多连接需调用方包事务（core/02 §2.2）。
pub(crate) fn claim_due(
    conn: &Connection,
    now_ms: i64,
    limit: u32,
) -> Result<Vec<OutboxRecord>, DbError> {
    if limit == 0 {
        return Err(DbError::InvalidInput {
            field: "outbox.limit",
            reason: "不能为 0",
        });
    }
    let ids = {
        let mut stmt = conn.prepare(
            "SELECT id FROM outbox \
             WHERE state IN ('queued','retry') AND next_attempt_at <= ?1 \
             ORDER BY next_attempt_at ASC, id ASC LIMIT ?2",
        )?;
        stmt.query_map(params![now_ms, i64::from(limit)], |row| {
            row.get::<_, i64>(0)
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?
    };
    for id in &ids {
        conn.execute(
            "UPDATE outbox SET state = 'sending', attempts = attempts + 1 \
             WHERE id = ?1 AND state IN ('queued','retry')",
            params![id],
        )?;
    }
    ids.into_iter().map(|id| get_required(conn, id)).collect()
}

/// 记录一次可重试失败：置 `retry` + `next_attempt_at`。
pub(crate) fn mark_retry(
    conn: &Connection,
    id: i64,
    next_attempt_at: i64,
    code: Option<&str>,
    text: Option<&str>,
) -> Result<(), DbError> {
    if next_attempt_at < 0 {
        return Err(DbError::InvalidInput {
            field: "outbox.next_attempt_at",
            reason: "不能为负",
        });
    }
    let changed = conn.execute(
        "UPDATE outbox SET state = 'retry', next_attempt_at = ?2, \
             last_error_code = ?3, last_error_text = ?4 WHERE id = ?1",
        params![id, next_attempt_at, code, text],
    )?;
    if changed == 0 {
        return Err(DbError::NotFound { entity: "outbox" });
    }
    Ok(())
}

/// 记录不可重试失败：置 `failed`（消息行由 [`super::messages::fail`] 同步置失败）。
pub(crate) fn mark_failed(
    conn: &Connection,
    id: i64,
    code: Option<&str>,
    text: Option<&str>,
) -> Result<(), DbError> {
    let changed = conn.execute(
        "UPDATE outbox SET state = 'failed', last_error_code = ?2, last_error_text = ?3 \
         WHERE id = ?1",
        params![id, code, text],
    )?;
    if changed == 0 {
        return Err(DbError::NotFound { entity: "outbox" });
    }
    Ok(())
}

/// 发送成功：按 `client_msg_id` 置 `done`（不存在则忽略，保证幂等）。
pub(crate) fn mark_done(conn: &Connection, client_msg_id: &str) -> Result<(), DbError> {
    messages::validate_client_msg_id(client_msg_id)?;
    conn.execute(
        "UPDATE outbox SET state = 'done' WHERE client_msg_id = ?1",
        params![client_msg_id],
    )?;
    Ok(())
}

/// 启动恢复：残留 `sending` → `retry` 且 `attempts+1`（core/02 §12 步骤 2）。
pub(crate) fn repair_on_startup(conn: &Connection) -> Result<usize, DbError> {
    let changed = conn.execute(
        "UPDATE outbox SET state = 'retry', attempts = attempts + 1, next_attempt_at = 0 \
         WHERE state = 'sending'",
        params![],
    )?;
    Ok(changed)
}

/// 启动恢复（FLOW-PERF-04）：把上次进程中断（崩溃/断电）留在 `pending` 的消息及其
/// outbox 行明确置 `failed` —— 让既有「重试」入口（同 clientMsgId 幂等重发）可用，
/// 不再永久显示「发送中」。
///
/// 只处理 `messages.state = 'pending'` 的行（正常流程里 pending 只会在发送途中存在；
/// 启动后若还有 pending，就是上次进程没机会结算的残留）。返回置 failed 的条数。
pub(crate) fn fail_interrupted_on_startup(conn: &Connection) -> Result<usize, DbError> {
    let pending: Vec<String> = {
        let mut stmt = conn.prepare(
            "SELECT client_msg_id FROM messages \
             WHERE state = 'pending' AND client_msg_id IS NOT NULL \
             ORDER BY id ASC",
        )?;
        let rows = stmt.query_map([], |row| row.get::<_, String>(0))?;
        rows.collect::<rusqlite::Result<Vec<_>>>()?
    };
    for client_msg_id in &pending {
        // messages::fail 同步把 outbox 置 failed 并写 last_error_code/text（同一事务由
        // LocalDb::write 包住）。消息行由 pending → failed（UI 的失败重试入口）。
        let _ = messages::fail(
            conn,
            client_msg_id,
            super::model::MessageState::Failed,
            Some("interrupted"),
            Some("上次发送中断，请重试"),
        )?;
    }
    Ok(pending.len())
}

/// 清理超过保留期的 `done` 行（草案/设计：`done` 保留 24h 供对账）。
pub(crate) fn purge_done(conn: &Connection, created_before_ms: i64) -> Result<usize, DbError> {
    let changed = conn.execute(
        "DELETE FROM outbox WHERE state = 'done' AND created_at < ?1",
        params![created_before_ms],
    )?;
    Ok(changed)
}

/// 队列计数：`(pending, failed)`，`pending` = `queued|sending|retry`。
pub(crate) fn counts(conn: &Connection) -> Result<(i64, i64), DbError> {
    let pending = conn.query_row(
        "SELECT COUNT(*) FROM outbox WHERE state IN ('queued','sending','retry')",
        params![],
        |row| row.get::<_, i64>(0),
    )?;
    let failed = conn.query_row(
        "SELECT COUNT(*) FROM outbox WHERE state = 'failed'",
        params![],
        |row| row.get::<_, i64>(0),
    )?;
    Ok((pending, failed))
}

/// 按状态列出（测试/诊断；按入队顺序）。
pub(crate) fn list_by_state(
    conn: &Connection,
    state: OutboxState,
    limit: u32,
) -> Result<Vec<OutboxRecord>, DbError> {
    if limit == 0 {
        return Err(DbError::InvalidInput {
            field: "outbox.limit",
            reason: "不能为 0",
        });
    }
    let mut stmt = conn.prepare(&format!(
        "SELECT {OUTBOX_COLUMNS} FROM outbox WHERE state = ?1 ORDER BY id ASC LIMIT ?2"
    ))?;
    let raws = stmt
        .query_map(params![state.as_str(), i64::from(limit)], raw_from_row)?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    raws.into_iter().map(from_raw).collect()
}

/// 删除一条发送意图（用户放弃发送时使用；消息行由调用方决定保留/删除）。
pub(crate) fn remove(conn: &Connection, id: i64) -> Result<(), DbError> {
    conn.execute("DELETE FROM outbox WHERE id = ?1", params![id])?;
    Ok(())
}

// ===========================================================================
// `messages::Outbox` 端口适配（db 是 SQLite 适配器；trait 定义在 messages）
// ===========================================================================

/// `messages::OutboxEntry` 全量 UPSERT（按 `client_msg_id` 幂等；重投复用同键）。
///
/// 与 [`enqueue`] 的区别：已存在同键行时更新可变字段（状态/退避/错误/正文快照），
/// 不改变 `id`/`created_at`（行生命周期内稳定）——对应
/// [`crate::messages::Outbox::put`] 语义。
fn upsert_entry(conn: &Connection, entry: &OutboxEntry) -> Result<(), DbError> {
    let client_msg_id = entry.client_msg_id.as_str();
    messages::validate_client_msg_id(client_msg_id)?;
    if entry.conversation_id.is_empty() {
        return Err(DbError::InvalidInput {
            field: "outbox.conversation_id",
            reason: "不能为空",
        });
    }
    if entry.text.is_empty() && entry.attachments.is_empty() {
        return Err(DbError::InvalidInput {
            field: "outbox.text",
            reason: "text 与 attachments 至少一个非空（草案 §4.2）",
        });
    }
    if entry.next_attempt_at < 0 {
        return Err(DbError::InvalidInput {
            field: "outbox.next_attempt_at",
            reason: "不能为负",
        });
    }
    conversations::last_seq(conn, &entry.conversation_id)?;
    let attachments_json = encode_json(&entry.attachments, "outbox.attachments_json")?;
    let mentions_json = encode_json(&entry.mentions, "outbox.mentions_json")?;
    conn.execute(
        "INSERT INTO outbox \
             (client_msg_id, conversation_id, text, attachments_json, mentions_json, \
              reply_to_id, reply_to_seq, local_at, attempts, next_attempt_at, state, \
              last_error_code, last_error_text, created_at) \
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14) \
         ON CONFLICT(client_msg_id) DO UPDATE SET \
             conversation_id = excluded.conversation_id, \
             text = excluded.text, \
             attachments_json = excluded.attachments_json, \
             mentions_json = excluded.mentions_json, \
             reply_to_id = excluded.reply_to_id, \
             reply_to_seq = excluded.reply_to_seq, \
             local_at = excluded.local_at, \
             attempts = excluded.attempts, \
             next_attempt_at = excluded.next_attempt_at, \
             state = excluded.state, \
             last_error_code = excluded.last_error_code, \
             last_error_text = excluded.last_error_text",
        params![
            client_msg_id,
            entry.conversation_id,
            entry.text,
            attachments_json,
            mentions_json,
            entry.reply_to_id,
            entry.reply_to_seq,
            entry.local_at,
            i64::from(entry.attempts),
            entry.next_attempt_at,
            port_state_to_db(entry.state).as_str(),
            entry.last_error_code,
            entry.last_error_text,
            entry.created_at,
        ],
    )?;
    Ok(())
}

/// 只读到期条目（`queued`/`retry` 且 `next_attempt_at <= now`），按到期时间升序。
///
/// 与 [`claim_due`] 的区别：不改状态、不增加 `attempts`
/// （[`crate::messages::Outbox::due`] 语义）。
fn due_entries(conn: &Connection, now_ms: i64, limit: usize) -> Result<Vec<OutboxRecord>, DbError> {
    if limit == 0 {
        return Err(DbError::InvalidInput {
            field: "outbox.limit",
            reason: "不能为 0",
        });
    }
    let limit = i64::try_from(limit).unwrap_or(i64::MAX);
    let mut stmt = conn.prepare(&format!(
        "SELECT {OUTBOX_COLUMNS} FROM outbox \
         WHERE state IN ('queued','retry') AND next_attempt_at <= ?1 \
         ORDER BY next_attempt_at ASC, local_at ASC, client_msg_id ASC LIMIT ?2"
    ))?;
    let raws = stmt
        .query_map(params![now_ms, limit], raw_from_row)?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    raws.into_iter().map(from_raw).collect()
}

/// 全量快照（重启恢复/对账），按入队时间升序。
fn all_entries(conn: &Connection, limit: usize) -> Result<Vec<OutboxRecord>, DbError> {
    let limit = i64::try_from(limit).unwrap_or(i64::MAX);
    let mut stmt = conn.prepare(&format!(
        "SELECT {OUTBOX_COLUMNS} FROM outbox \
         ORDER BY created_at ASC, client_msg_id ASC LIMIT ?1"
    ))?;
    let raws = stmt
        .query_map(params![limit], raw_from_row)?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    raws.into_iter().map(from_raw).collect()
}

/// db 行状态 → `messages` 端口状态（枚举取值一一对应）。
fn db_state_to_port(state: OutboxState) -> PortOutboxState {
    match state {
        OutboxState::Queued => PortOutboxState::Queued,
        OutboxState::Sending => PortOutboxState::Sending,
        OutboxState::Retry => PortOutboxState::Retry,
        OutboxState::Failed => PortOutboxState::Failed,
        OutboxState::Done => PortOutboxState::Done,
    }
}

/// `messages` 端口状态 → db 行状态。
fn port_state_to_db(state: PortOutboxState) -> OutboxState {
    match state {
        PortOutboxState::Queued => OutboxState::Queued,
        PortOutboxState::Sending => OutboxState::Sending,
        PortOutboxState::Retry => OutboxState::Retry,
        PortOutboxState::Failed => OutboxState::Failed,
        PortOutboxState::Done => OutboxState::Done,
    }
}

/// db 行 → `messages::OutboxEntry`（`clientMsgId` 解析失败视为库损坏）。
fn record_to_entry(record: OutboxRecord) -> Result<OutboxEntry, DbError> {
    let client_msg_id = ClientMsgId::parse(&record.client_msg_id).map_err(|error| {
        DbError::Corrupt(format!(
            "outbox.client_msg_id 非法（{}）：{error}",
            record.client_msg_id
        ))
    })?;
    Ok(OutboxEntry {
        id: Some(record.id),
        client_msg_id,
        conversation_id: record.conversation_id,
        text: record.text,
        attachments: record.attachments,
        mentions: record.mentions,
        reply_to_id: record.reply_to_id,
        reply_to_seq: record.reply_to_seq,
        local_at: record.local_at,
        attempts: record.attempts,
        next_attempt_at: record.next_attempt_at,
        state: db_state_to_port(record.state),
        last_error_code: record.last_error_code,
        last_error_text: record.last_error_text,
        created_at: record.created_at,
    })
}

/// `messages::Outbox` 的 SQLite 适配器（`LocalDb` 单连接；写走 `BEGIN IMMEDIATE` 事务）。
///
/// 端口语义见 `messages::outbox` 模块文档：`put` = 按 `clientMsgId` UPSERT；
/// `due` = 只读到期条目；`all` = 全量快照。行状态与 `messages::OutboxState` 一一映射。
impl MessagesOutbox for LocalDb {
    type Error = DbError;

    fn put(&mut self, entry: &OutboxEntry) -> Result<(), Self::Error> {
        self.write(|conn| upsert_entry(conn, entry))
    }

    fn find(&self, client_msg_id: &ClientMsgId) -> Result<Option<OutboxEntry>, Self::Error> {
        let record = self.read(|conn| get_by_client_msg_id(conn, client_msg_id.as_str()))?;
        record.map(record_to_entry).transpose()
    }

    fn remove(&mut self, client_msg_id: &ClientMsgId) -> Result<Option<OutboxEntry>, Self::Error> {
        self.write(|conn| {
            let Some(record) = get_by_client_msg_id(conn, client_msg_id.as_str())? else {
                return Ok(None);
            };
            remove(conn, record.id)?;
            record_to_entry(record).map(Some)
        })
    }

    fn due(&self, now_ms: i64, limit: usize) -> Result<Vec<OutboxEntry>, Self::Error> {
        let records = self.read(|conn| due_entries(conn, now_ms, limit))?;
        records.into_iter().map(record_to_entry).collect()
    }

    fn all(&self) -> Result<Vec<OutboxEntry>, Self::Error> {
        let records = self.read(|conn| all_entries(conn, usize::MAX))?;
        records.into_iter().map(record_to_entry).collect()
    }
}
