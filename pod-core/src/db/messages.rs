//! 消息插入、分页与乐观发送结算（core/02 §3.3、§4、§5）。
//!
//! 本模块实现 core/02 §4.3 的「先查后写 + 唯一约束」判定顺序（全部在同一写事务内由
//! 调用方保证）：
//!
//! 1. `message_id` 命中 → 只更新可变字段（text/attachments/mentions/sender_name）；
//! 2. `client_msg_id` 命中 → 原地结算乐观行（**不改本地行 id**，I1）；
//! 3. `(conversation_id, seq)` 命中且身份不同 → 丢弃 + 置 `full_resync_needed`
//!    （疑似服务端不变量破坏，草案 §4.4）；
//! 4. 新消息 → INSERT，尾插时维护会话摘要/未读/`recv_seq`。
//!
//! 排序唯一权威是 `seq`；乐观行（`seq = 0`）恒排末尾，展示升序：
//! `CASE WHEN seq > 0 THEN 0 ELSE 1 END, seq, at_ms, id`（core/02 §4.2）。

use rusqlite::{Connection, OptionalExtension, Params, Row, params};

use crate::protocol::MAX_PAGE_LIMIT;
use crate::protocol::types::SenderKind;

use super::DbError;
use super::conversations;
use super::files;
use super::model::{
    InsertKind, InsertOutcome, MessageAnchor, MessageInsert, MessagePage, MessageRow, MessageState,
    OptimisticMessage, Settlement, bool_to_int, decode_json, encode_json, int_to_bool,
    is_failure_state, message_state_from_db, sender_from_columns, sender_to_columns,
};
use super::settings;

const MESSAGE_COLUMNS: &str = "id, conversation_id, message_id, client_msg_id, seq, at_ms, \
     sender_kind, sender_id, sender_name, text, attachments_json, mentions_json, reply_to_id, \
     reply_to_seq, state, is_mine, created_at";

struct RawMessage {
    id: i64,
    conversation_id: String,
    message_id: Option<String>,
    client_msg_id: Option<String>,
    seq: i64,
    at_ms: i64,
    sender_kind: String,
    sender_id: String,
    sender_name: Option<String>,
    text: String,
    attachments_json: String,
    mentions_json: String,
    reply_to_id: Option<String>,
    reply_to_seq: Option<i64>,
    state: String,
    is_mine: i64,
    created_at: i64,
}

fn raw_from_row(row: &Row<'_>) -> rusqlite::Result<RawMessage> {
    Ok(RawMessage {
        id: row.get(0)?,
        conversation_id: row.get(1)?,
        message_id: row.get(2)?,
        client_msg_id: row.get(3)?,
        seq: row.get(4)?,
        at_ms: row.get(5)?,
        sender_kind: row.get(6)?,
        sender_id: row.get(7)?,
        sender_name: row.get(8)?,
        text: row.get(9)?,
        attachments_json: row.get(10)?,
        mentions_json: row.get(11)?,
        reply_to_id: row.get(12)?,
        reply_to_seq: row.get(13)?,
        state: row.get(14)?,
        is_mine: row.get(15)?,
        created_at: row.get(16)?,
    })
}

fn from_raw(raw: RawMessage) -> Result<MessageRow, DbError> {
    Ok(MessageRow {
        id: raw.id,
        conversation_id: raw.conversation_id,
        message_id: raw.message_id,
        client_msg_id: raw.client_msg_id,
        seq: raw.seq,
        at_ms: raw.at_ms,
        sender: sender_from_columns(&raw.sender_kind, &raw.sender_id, raw.sender_name)?,
        text: raw.text,
        attachments: decode_json(&raw.attachments_json, "messages.attachments_json")?,
        mentions: decode_json(&raw.mentions_json, "messages.mentions_json")?,
        reply_to_id: raw.reply_to_id,
        reply_to_seq: raw.reply_to_seq,
        state: message_state_from_db(&raw.state)?,
        is_mine: int_to_bool(raw.is_mine),
        created_at: raw.created_at,
    })
}

fn query_optional(
    conn: &Connection,
    sql: &str,
    param: impl Params,
) -> Result<Option<MessageRow>, DbError> {
    let raw = conn.query_row(sql, param, raw_from_row).optional()?;
    raw.map(from_raw).transpose()
}

/// 读取单条消息（本地行 id）。
pub(crate) fn get(conn: &Connection, row_id: i64) -> Result<Option<MessageRow>, DbError> {
    query_optional(
        conn,
        &format!("SELECT {MESSAGE_COLUMNS} FROM messages WHERE id = ?1"),
        params![row_id],
    )
}

pub(crate) fn find_by_message_id(
    conn: &Connection,
    message_id: &str,
) -> Result<Option<MessageRow>, DbError> {
    query_optional(
        conn,
        &format!("SELECT {MESSAGE_COLUMNS} FROM messages WHERE message_id = ?1"),
        params![message_id],
    )
}

pub(crate) fn find_by_client_msg_id(
    conn: &Connection,
    client_msg_id: &str,
) -> Result<Option<MessageRow>, DbError> {
    query_optional(
        conn,
        &format!("SELECT {MESSAGE_COLUMNS} FROM messages WHERE client_msg_id = ?1"),
        params![client_msg_id],
    )
}

fn find_by_seq(
    conn: &Connection,
    conversation_id: &str,
    seq: i64,
) -> Result<Option<MessageRow>, DbError> {
    query_optional(
        conn,
        &format!("SELECT {MESSAGE_COLUMNS} FROM messages WHERE conversation_id = ?1 AND seq = ?2"),
        params![conversation_id, seq],
    )
}

/// 校验客户端幂等键（草案 §4.3：1–64 个 `[A-Za-z0-9_-]`）。
pub(crate) fn validate_client_msg_id(client_msg_id: &str) -> Result<(), DbError> {
    let valid_len = !client_msg_id.is_empty() && client_msg_id.len() <= 64;
    let valid_chars = client_msg_id
        .bytes()
        .all(|byte| byte.is_ascii_alphanumeric() || byte == b'_' || byte == b'-');
    if valid_len && valid_chars {
        Ok(())
    } else {
        Err(DbError::InvalidInput {
            field: "messages.client_msg_id",
            reason: "须为 1–64 个 [A-Za-z0-9_-]（草案 §4.3）",
        })
    }
}

fn validate_common(
    conversation_id: &str,
    text: &str,
    has_attachments: bool,
) -> Result<(), DbError> {
    if conversation_id.is_empty() {
        return Err(DbError::InvalidInput {
            field: "messages.conversation_id",
            reason: "不能为空",
        });
    }
    if text.is_empty() && !has_attachments {
        return Err(DbError::InvalidInput {
            field: "messages.text",
            reason: "text 与 attachments 至少一个非空（草案 §4.2）",
        });
    }
    Ok(())
}

/// 更新已存在消息的可变字段（`id/seq/at` 不动，core/02 §4.3 步骤 1）。
fn update_mutable(
    conn: &Connection,
    row_id: i64,
    conversation_id: &str,
    input: &MessageInsert,
) -> Result<(), DbError> {
    let attachments_json = encode_json(&input.attachments, "messages.attachments_json")?;
    let mentions_json = encode_json(&input.mentions, "messages.mentions_json")?;
    conn.execute(
        "UPDATE messages SET text = ?2, attachments_json = ?3, mentions_json = ?4, \
             reply_to_id = ?5, reply_to_seq = ?6, sender_name = ?7 WHERE id = ?1",
        params![
            row_id,
            input.text,
            attachments_json,
            mentions_json,
            input.reply_to_id,
            input.reply_to_seq,
            input.sender.name,
        ],
    )?;
    files::replace_attachments(conn, row_id, conversation_id, &input.attachments)?;
    Ok(())
}

/// 乐观行结算的公共实现：写 `message_id/seq/at`、置 `synced`、维护摘要/outbox/未读。
/// 发送成功响应中的服务端附件快照覆盖本地乐观行（attachment-send-contract §3.1/§5.2）。
///
/// 只更新 attachments_json + files 关联；不动文本/状态/游标。用于 upload 200 快照与
/// send 响应（服务端回填）有差异时以服务端响应为准。
pub(crate) fn update_attachments(
    conn: &Connection,
    row_id: i64,
    conversation_id: &str,
    attachments: &[crate::protocol::types::MessageAttachment],
) -> Result<MessageRow, DbError> {
    let attachments_json = encode_json(attachments, "messages.attachments_json")?;
    conn.execute(
        "UPDATE messages SET attachments_json = ?2 WHERE id = ?1",
        params![row_id, attachments_json],
    )?;
    files::replace_attachments(conn, row_id, conversation_id, attachments)?;
    get(conn, row_id)?.ok_or(DbError::NotFound { entity: "messages" })
}

///
/// 返回 `(结算后的行, 未读增量)`。
fn settle_row(
    conn: &Connection,
    existing: &MessageRow,
    message_id: &str,
    seq: i64,
    at_ms: i64,
    reply_to: Option<(&str, i64)>,
    now_ms: i64,
) -> Result<(MessageRow, i64), DbError> {
    let conversation_id = existing.conversation_id.as_str();
    let old_last_seq = conversations::last_seq(conn, conversation_id)?;
    let is_new_tail = seq > old_last_seq;
    // 只有成为当前尾消息（seq 不小于旧高水位）的结算才能改摘要/排序；
    // 重试/崩溃恢复后的旧 seq 结算不能覆盖期间到达的更新消息预览。
    let is_tail = seq >= old_last_seq;
    conn.execute(
        "UPDATE messages SET message_id = ?2, seq = ?3, at_ms = ?4, reply_to_id = ?5, \
             reply_to_seq = ?6, state = 'synced' WHERE id = ?1",
        params![
            existing.id,
            message_id,
            seq,
            at_ms,
            reply_to.map(|(message_id, _)| message_id),
            reply_to.map(|(_, seq)| seq),
        ],
    )?;
    if is_tail {
        conversations::bump_last_message(conn, conversation_id, seq, at_ms, &existing.text)?;
    }
    conversations::advance_recv_seq(conn, conversation_id, seq, now_ms)?;
    if let Some(client_msg_id) = existing.client_msg_id.as_deref() {
        conn.execute(
            "UPDATE outbox SET state = 'done' WHERE client_msg_id = ?1",
            params![client_msg_id],
        )?;
    }
    let mut unread_delta = 0;
    if is_new_tail {
        // 新消息让隐藏会话重新出现（补拉旧历史 seq <= last_seq 不触发）。
        conversations::set_hidden(conn, conversation_id, None)?;
    }
    if is_new_tail && !existing.is_mine && existing.sender.kind != SenderKind::System {
        let read_seq = conversations::read_seq(conn, conversation_id)?;
        if seq > read_seq {
            conversations::add_unread(conn, conversation_id, 1)?;
            unread_delta = 1;
        }
    }
    let updated = get(conn, existing.id)?.ok_or(DbError::NotFound { entity: "messages" })?;
    Ok((updated, unread_delta))
}

/// 删除一条本地行（仅用于结算合并：SSE 回显先到导致的同消息双行）。
fn delete_row(conn: &Connection, row_id: i64) -> Result<(), DbError> {
    conn.execute("DELETE FROM messages WHERE id = ?1", params![row_id])?;
    Ok(())
}

/// 插入/合并一条已确认消息（core/02 §4.3 五步判定）。
pub(crate) fn insert(conn: &Connection, input: &MessageInsert) -> Result<InsertOutcome, DbError> {
    if input.message_id.is_empty() {
        return Err(DbError::InvalidInput {
            field: "messages.message_id",
            reason: "不能为空",
        });
    }
    if input.seq <= 0 {
        return Err(DbError::InvalidInput {
            field: "messages.seq",
            reason: "已确认消息 seq 必须 ≥ 1",
        });
    }
    if input.is_mine && input.sender.kind != SenderKind::Account {
        return Err(DbError::Invariant(
            "is_mine 只允许用于 sender.kind = account 的消息".to_owned(),
        ));
    }
    validate_common(
        &input.conversation_id,
        &input.text,
        !input.attachments.is_empty(),
    )?;
    if let Some(client_msg_id) = input.client_msg_id.as_deref() {
        validate_client_msg_id(client_msg_id)?;
    }

    // 1. message_id 命中：只更新可变字段。
    if let Some(existing) = find_by_message_id(conn, &input.message_id)? {
        if existing.conversation_id != input.conversation_id {
            return Err(DbError::Invariant(
                "同一 message_id 出现在不同会话（服务端不变量破坏）".to_owned(),
            ));
        }
        update_mutable(conn, existing.id, &input.conversation_id, input)?;
        return Ok(InsertOutcome {
            kind: InsertKind::UpdatedExisting,
            row_id: existing.id,
            unread_delta: 0,
        });
    }

    // 2. client_msg_id 命中：原地结算乐观行。
    if let Some(client_msg_id) = input.client_msg_id.as_deref()
        && let Some(existing) = find_by_client_msg_id(conn, client_msg_id)?
    {
        if existing.conversation_id != input.conversation_id {
            return Err(DbError::Invariant(
                "同一 client_msg_id 出现在不同会话".to_owned(),
            ));
        }
        if existing.state == MessageState::Synced {
            let same_message = existing.message_id.as_deref() == Some(input.message_id.as_str());
            if same_message {
                return Ok(InsertOutcome {
                    kind: InsertKind::DuplicateIgnored,
                    row_id: existing.id,
                    unread_delta: 0,
                });
            }
            return Ok(InsertOutcome {
                kind: InsertKind::ReplayConflict,
                row_id: existing.id,
                unread_delta: 0,
            });
        }
        let (row, unread_delta) = settle_row(
            conn,
            &existing,
            &input.message_id,
            input.seq,
            input.at_ms,
            input.reply_to_id.as_deref().zip(input.reply_to_seq),
            input.created_at,
        )?;
        return Ok(InsertOutcome {
            kind: InsertKind::SettledOptimistic,
            row_id: row.id,
            unread_delta,
        });
    }

    // 3. (conversation_id, seq) 命中且身份不同：丢弃并标记全量重同步。
    if let Some(existing) = find_by_seq(conn, &input.conversation_id, input.seq)? {
        if existing.message_id.as_deref() != Some(input.message_id.as_str()) {
            settings::set_full_resync_needed(conn, true, input.created_at)?;
        }
        return Ok(InsertOutcome {
            kind: InsertKind::ReplayConflict,
            row_id: existing.id,
            unread_delta: 0,
        });
    }

    // 4. 新插入。
    let (sender_kind, sender_id, sender_name) = sender_to_columns(&input.sender)?;
    let attachments_json = encode_json(&input.attachments, "messages.attachments_json")?;
    let mentions_json = encode_json(&input.mentions, "messages.mentions_json")?;
    let old_last_seq = conversations::last_seq(conn, &input.conversation_id)?;
    conn.execute(
        "INSERT INTO messages \
             (conversation_id, message_id, client_msg_id, seq, at_ms, sender_kind, sender_id, \
              sender_name, text, attachments_json, mentions_json, reply_to_id, reply_to_seq, \
              state, is_mine, created_at) \
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, 'synced', ?14, ?15)",
        params![
            input.conversation_id,
            input.message_id,
            input.client_msg_id,
            input.seq,
            input.at_ms,
            sender_kind,
            sender_id,
            sender_name,
            input.text,
            attachments_json,
            mentions_json,
            input.reply_to_id,
            input.reply_to_seq,
            bool_to_int(input.is_mine),
            input.created_at,
        ],
    )?;
    let row_id = conn.last_insert_rowid();
    files::replace_attachments(conn, row_id, &input.conversation_id, &input.attachments)?;

    let is_new_tail = input.seq > old_last_seq;
    // 全量重同步后 D-BF10 补回的最后一条 seq 会等于 last_seq；它仍是尾部摘要来源，
    // 但只有 seq > 旧高水位才是“新尾”（才触发取消隐藏/未读）。
    if input.seq >= old_last_seq {
        conversations::bump_last_message(
            conn,
            &input.conversation_id,
            input.seq,
            input.at_ms,
            &input.text,
        )?;
    }
    if is_new_tail {
        // 新消息让隐藏会话重新出现（补拉旧历史 seq <= last_seq 不触发）。
        conversations::set_hidden(conn, &input.conversation_id, None)?;
    }
    conversations::advance_recv_seq(conn, &input.conversation_id, input.seq, input.created_at)?;

    let mut unread_delta = 0;
    // 未读按公式（seq > read_seq、非 system、非本人；自己 agent 计入）对每条**新插入**
    // 消息计数，不只限尾部：D-BF10 补回的 gap 消息同样是用户没见过的未读。
    if !input.is_mine && input.sender.kind != SenderKind::System {
        let read_seq = conversations::read_seq(conn, &input.conversation_id)?;
        if input.seq > read_seq {
            conversations::add_unread(conn, &input.conversation_id, 1)?;
            unread_delta = 1;
        }
    }
    Ok(InsertOutcome {
        kind: InsertKind::Inserted,
        row_id,
        unread_delta,
    })
}

/// 写入乐观消息行（`state='pending'`、`seq=0`、`is_mine=1`），返回本地行 id。
///
/// 与 outbox 入队在同一事务由 [`super::LocalDb::create_pending_message`] 保证。
pub(crate) fn insert_optimistic(
    conn: &Connection,
    input: &OptimisticMessage,
) -> Result<i64, DbError> {
    validate_client_msg_id(&input.client_msg_id)?;
    validate_common(
        &input.conversation_id,
        &input.text,
        !input.attachments.is_empty(),
    )?;
    let (sender_kind, sender_id, sender_name) = sender_to_columns(&input.sender)?;
    if sender_kind != SenderKind::Account.as_str() {
        return Err(DbError::InvalidInput {
            field: "messages.sender",
            reason: "乐观发送只允许 account 身份（harness 走 agent 发送通道）",
        });
    }
    let attachments_json = encode_json(&input.attachments, "messages.attachments_json")?;
    let mentions_json = encode_json(&input.mentions, "messages.mentions_json")?;
    // 先确认会话存在（FK 之外给出可读错误）。
    conversations::last_seq(conn, &input.conversation_id)?;
    conn.execute(
        "INSERT INTO messages \
             (conversation_id, message_id, client_msg_id, seq, at_ms, sender_kind, sender_id, \
              sender_name, text, attachments_json, mentions_json, reply_to_id, reply_to_seq, \
              state, is_mine, created_at) \
         VALUES (?1, NULL, ?2, 0, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, 'pending', 1, ?3)",
        params![
            input.conversation_id,
            input.client_msg_id,
            input.at_ms,
            sender_kind,
            sender_id,
            sender_name,
            input.text,
            attachments_json,
            mentions_json,
            input.reply_to_id,
            input.reply_to_seq,
        ],
    )?;
    let row_id = conn.last_insert_rowid();
    files::replace_attachments(conn, row_id, &input.conversation_id, &input.attachments)?;
    conversations::bump_last_message(conn, &input.conversation_id, 0, input.at_ms, &input.text)?;
    Ok(row_id)
}

/// 结算乐观行（发送成功响应）：保持本地行 id 不变（I1）。
///
/// 防御性合并：若同 `message_id`/`(conversation_id, seq)` 已被 SSE 回显先插入另一行，
/// 删除该重复行再结算乐观行（保证 I3「不出现两条同 seq 消息」）。
pub(crate) fn settle(
    conn: &Connection,
    settlement: &Settlement,
    now_ms: i64,
) -> Result<MessageRow, DbError> {
    validate_client_msg_id(&settlement.client_msg_id)?;
    if settlement.message_id.is_empty() {
        return Err(DbError::InvalidInput {
            field: "messages.message_id",
            reason: "不能为空",
        });
    }
    if settlement.seq <= 0 {
        return Err(DbError::InvalidInput {
            field: "messages.seq",
            reason: "结算 seq 必须 ≥ 1",
        });
    }
    let existing = find_by_client_msg_id(conn, &settlement.client_msg_id)?;
    let Some(existing) = existing else {
        // 幂等：已有同 message_id 的行（例如先走 SSE 落库）则直接返回。
        if let Some(row) = find_by_message_id(conn, &settlement.message_id)? {
            return Ok(row);
        }
        return Err(DbError::NotFound {
            entity: "messages.client_msg_id",
        });
    };
    if existing.state == MessageState::Synced {
        return Ok(existing);
    }
    if existing.conversation_id.is_empty() {
        return Err(DbError::Invariant("乐观行缺少会话 id".to_owned()));
    }
    if let Some(duplicate) = find_by_message_id(conn, &settlement.message_id)?
        && duplicate.id != existing.id
    {
        delete_row(conn, duplicate.id)?;
    }
    if let Some(duplicate) = find_by_seq(conn, &existing.conversation_id, settlement.seq)?
        && duplicate.id != existing.id
    {
        let same_message = duplicate.message_id.as_deref() == Some(settlement.message_id.as_str());
        if !same_message {
            return Err(DbError::Invariant(
                "结算目标 seq 已被另一条消息占用（服务端不变量破坏）".to_owned(),
            ));
        }
        delete_row(conn, duplicate.id)?;
    }
    let (row, _unread_delta) = settle_row(
        conn,
        &existing,
        &settlement.message_id,
        settlement.seq,
        settlement.at_ms,
        settlement
            .reply_to
            .as_ref()
            .map(|reply| (reply.message_id.as_str(), reply.seq)),
        now_ms,
    )?;
    Ok(row)
}

/// 乐观发送失败落库：消息置 `failed`/`abandoned`，outbox 置 `failed` 并记错误码。
pub(crate) fn fail(
    conn: &Connection,
    client_msg_id: &str,
    state: MessageState,
    code: Option<&str>,
    text: Option<&str>,
) -> Result<MessageRow, DbError> {
    validate_client_msg_id(client_msg_id)?;
    if !is_failure_state(state) {
        return Err(DbError::InvalidInput {
            field: "messages.state",
            reason: "失败结算只接受 failed / abandoned",
        });
    }
    let existing = find_by_client_msg_id(conn, client_msg_id)?.ok_or(DbError::NotFound {
        entity: "messages.client_msg_id",
    })?;
    if existing.state == MessageState::Synced {
        return Ok(existing);
    }
    conn.execute(
        "UPDATE messages SET state = ?2 WHERE id = ?1",
        params![existing.id, state.as_str()],
    )?;
    conn.execute(
        "UPDATE outbox SET state = 'failed', last_error_code = ?2, last_error_text = ?3 \
         WHERE client_msg_id = ?1",
        params![client_msg_id, code, text],
    )?;
    get(conn, existing.id)?.ok_or(DbError::NotFound { entity: "messages" })
}

/// `MessageAnchor::Latest` 的已确认（seq>0）分支：走 idx_msg_page(conversation_id, seq DESC)，
/// `ORDER BY seq DESC LIMIT` 可由索引直接满足（无 TEMP B-TREE / 无全表扫）。
fn latest_confirmed_sql() -> String {
    format!(
        "SELECT {MESSAGE_COLUMNS} FROM messages \
         WHERE conversation_id = ?1 AND seq > 0 ORDER BY seq DESC LIMIT ?2"
    )
}

/// `MessageAnchor::Latest` 的未确认（seq=0）分支：走 idx_msg_tail(conversation_id, at_ms DESC, id)
/// 的 conversation_id 前缀；at_ms 相等时仍按原 `id DESC` 尾项（只对少量 pending 做小范围
/// TEMP B-TREE，不是全表排序）。
fn latest_pending_sql() -> String {
    format!(
        "SELECT {MESSAGE_COLUMNS} FROM messages \
         WHERE conversation_id = ?1 AND seq = 0 ORDER BY at_ms DESC, id DESC LIMIT ?2"
    )
}

/// 测试辅助：返回 `MessageAnchor::Latest` 用的两条查询的 EXPLAIN QUERY PLAN 明细
/// （FLOW-PERF-02 的证明性回归；与 fetch_latest_page 共用 latest_*_sql()，防止测试漂移）。
#[cfg(test)]
pub(crate) fn explain_latest_page_plans(conn: &Connection) -> Result<Vec<String>, DbError> {
    let mut out = Vec::new();
    for sql in [latest_confirmed_sql(), latest_pending_sql()] {
        let mut stmt = conn.prepare(&format!("EXPLAIN QUERY PLAN {sql}"))?;
        let rows = stmt.query_map(params!["c1", 10_i64], |row| row.get::<_, String>(3))?;
        for row in rows {
            out.push(row?);
        }
    }
    Ok(out)
}

fn fetch_page(
    conn: &Connection,
    conversation_id: &str,
    anchor: MessageAnchor,
    limit: u32,
) -> Result<Vec<MessageRow>, DbError> {
    match anchor {
        MessageAnchor::Latest => fetch_latest_page(conn, conversation_id, limit),
        MessageAnchor::Before(before_seq) => {
            let sql = format!(
                "SELECT {MESSAGE_COLUMNS} FROM (\
                     SELECT {MESSAGE_COLUMNS} FROM messages \
                     WHERE conversation_id = ?1 AND seq > 0 AND seq < ?2 \
                     ORDER BY seq DESC LIMIT ?3) \
                 ORDER BY seq ASC"
            );
            let mut stmt = conn.prepare(&sql)?;
            let raws = stmt
                .query_map(
                    params![conversation_id, before_seq, i64::from(limit)],
                    raw_from_row,
                )?
                .collect::<rusqlite::Result<Vec<_>>>()?;
            raws.into_iter().map(from_raw).collect()
        }
        MessageAnchor::After(after_seq) => {
            let sql = format!(
                "SELECT {MESSAGE_COLUMNS} FROM (\
                     SELECT {MESSAGE_COLUMNS} FROM messages \
                     WHERE conversation_id = ?1 AND seq > 0 AND seq > ?2 \
                     ORDER BY seq ASC LIMIT ?3) \
                 ORDER BY seq ASC"
            );
            let mut stmt = conn.prepare(&sql)?;
            let raws = stmt
                .query_map(
                    params![conversation_id, after_seq, i64::from(limit)],
                    raw_from_row,
                )?
                .collect::<rusqlite::Result<Vec<_>>>()?;
            raws.into_iter().map(from_raw).collect()
        }
    }
}

/// FLOW-PERF-02：`MessageAnchor::Latest` 不再用 `ORDER BY CASE ...` + 全表扫描排序。
///
/// 原语义（必须保持）：
/// - 取「最新 limit 条」时**未确认（seq=0）优先**（原 `CASE ... END DESC`：pending=1 先于
///   confirmed=0），pending 内 `at_ms DESC, id DESC`；剩余名额取已确认按 `seq DESC`；
/// - 最终展示顺序：`CASE WHEN seq > 0 THEN 0 ELSE 1 END, seq ASC, at_ms ASC, id ASC`（已确认按
///   seq 升序在前，pending 按 at_ms/id 升序在后）。
///
/// 拆成两个走索引的查询（都只落在本会话）：pending 先选 `limit` 条，再用剩余名额选
/// 最新已确认；两个 DESC 结果各自 reverse 后拼接 = 原展示顺序。
fn fetch_latest_page(
    conn: &Connection,
    conversation_id: &str,
    limit: u32,
) -> Result<Vec<MessageRow>, DbError> {
    let pending_sql = latest_pending_sql();
    let mut pending_stmt = conn.prepare(&pending_sql)?;
    let mut pending = pending_stmt
        .query_map(params![conversation_id, i64::from(limit)], raw_from_row)?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    let remaining = limit.saturating_sub(u32::try_from(pending.len()).unwrap_or(u32::MAX));
    let mut confirmed = if remaining > 0 {
        let confirmed_sql = latest_confirmed_sql();
        let mut stmt = conn.prepare(&confirmed_sql)?;
        stmt.query_map(params![conversation_id, i64::from(remaining)], raw_from_row)?
            .collect::<rusqlite::Result<Vec<_>>>()?
    } else {
        Vec::new()
    };
    confirmed.reverse();
    pending.reverse();
    confirmed.extend(pending);
    confirmed.into_iter().map(from_raw).collect()
}

/// 本地分页查询（草案 §4.5 语义；`Query::MessagesPage` 的存储实现）。
///
/// `has_more` 按 N2 #4 冻结语义：**本请求方向上还有更多**。
/// - `Latest`：`head_seq > 1` 且 `head_seq > local_floor_seq + 1`（清空后的 floor 是
///   已清除区间上界；`floor+1` 即本地最早可用，不能再说还有更早）；
/// - `Before`：`head_seq > 1`（`EarlierPage::from_page` 再按 floor 收敛）；
/// - `After`：`last_seq > tail_seq`（更新方向还有）；
/// - 空页恒 `false`。
pub(crate) fn page(
    conn: &Connection,
    conversation_id: &str,
    anchor: MessageAnchor,
    limit: u32,
) -> Result<MessagePage, DbError> {
    if limit == 0 {
        return Err(DbError::InvalidInput {
            field: "messages.limit",
            reason: "不能为 0",
        });
    }
    if limit > MAX_PAGE_LIMIT {
        return Err(DbError::InvalidInput {
            field: "messages.limit",
            reason: "超过协议上限 200（草案 §4.5）",
        });
    }
    let (last_seq, local_floor_seq) =
        conversations::summary(conn, conversation_id)?.ok_or(DbError::NotFound {
            entity: "conversations",
        })?;
    let messages = fetch_page(conn, conversation_id, anchor, limit)?;
    let head_seq = messages.iter().find(|row| row.seq > 0).map(|row| row.seq);
    let tail_seq = messages
        .iter()
        .rev()
        .find(|row| row.seq > 0)
        .map(|row| row.seq);
    let has_more = match anchor {
        MessageAnchor::Latest => {
            head_seq.is_some_and(|seq| seq > 1 && seq > local_floor_seq.saturating_add(1))
        }
        MessageAnchor::Before(_) => head_seq.is_some_and(|seq| seq > 1),
        MessageAnchor::After(_) => {
            !messages.is_empty() && tail_seq.is_some_and(|seq| last_seq > seq)
        }
    };
    Ok(MessagePage {
        messages,
        has_more,
        head_seq,
        tail_seq,
        last_seq,
        local_floor_seq,
    })
}

/// 会话内已落库消息条数（测试/诊断用）。
pub(crate) fn count(conn: &Connection, conversation_id: &str) -> Result<i64, DbError> {
    let count = conn.query_row(
        "SELECT COUNT(*) FROM messages WHERE conversation_id = ?1",
        params![conversation_id],
        |row| row.get(0),
    )?;
    Ok(count)
}

/// 启动重建 `MessageIndex` 用的已确认消息身份（`message_id`、会话 id、seq）。
/// pending（`message_id` 为 NULL / seq=0）不属于分类索引。
pub(crate) fn index_entries(conn: &Connection) -> Result<Vec<(String, String, i64)>, DbError> {
    let mut stmt = conn.prepare(
        "SELECT message_id, conversation_id, seq FROM messages \
         WHERE message_id IS NOT NULL AND seq > 0",
    )?;
    let rows = stmt.query_map([], |row| {
        Ok((
            row.get::<_, String>(0)?,
            row.get::<_, String>(1)?,
            row.get::<_, i64>(2)?,
        ))
    })?;
    let mut entries = Vec::new();
    for row in rows {
        entries.push(row?);
    }
    Ok(entries)
}
