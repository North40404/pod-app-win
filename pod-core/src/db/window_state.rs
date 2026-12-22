//! 同步窗口 / warm-start 的持久状态（task-4）。
//!
//! 单独放 window_state 表（不改 Conversation 公共 struct）。没有行的会话 = 旧/未初始化，
//! runtime 按 legacy 处理；新会话由 finish_refresh_sync/full-resync/clear 显式转移。
use rusqlite::{Connection, OptionalExtension, Row, params};

use super::DbError;

pub const WINDOW_UNINITIALIZED: i64 = 0;
pub const WINDOW_WARM_PENDING: i64 = 1;
pub const WINDOW_WINDOWED: i64 = 2;
pub const WINDOW_CLEARED: i64 = 3;

/// 一行窗口状态（含 conversation_id）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WindowStateRow {
    pub conversation_id: String,
    pub state: i64,
    pub target_seq: i64,
    pub generation: i64,
    pub server_retained_from_seq: i64,
    pub remote_has_more: i64,
    pub updated_at: i64,
}

impl WindowStateRow {
    #[must_use]
    pub fn is_warm_pending(&self) -> bool {
        self.state == WINDOW_WARM_PENDING
    }
    #[must_use]
    pub fn is_windowed(&self) -> bool {
        self.state == WINDOW_WINDOWED
    }
    #[must_use]
    pub fn is_cleared(&self) -> bool {
        self.state == WINDOW_CLEARED
    }
}

fn from_row(row: &Row<'_>) -> rusqlite::Result<WindowStateRow> {
    Ok(WindowStateRow {
        conversation_id: row.get(0)?,
        state: row.get(1)?,
        target_seq: row.get(2)?,
        generation: row.get(3)?,
        server_retained_from_seq: row.get(4)?,
        remote_has_more: row.get(5)?,
        updated_at: row.get(6)?,
    })
}

const COLUMNS: &str = "conversation_id, state, target_seq, generation, \
    server_retained_from_seq, remote_has_more, updated_at";

pub(crate) fn get(
    conn: &Connection,
    conversation_id: &str,
) -> Result<Option<WindowStateRow>, DbError> {
    let row = conn
        .query_row(
            &format!("SELECT {COLUMNS} FROM window_state WHERE conversation_id = ?1"),
            params![conversation_id],
            from_row,
        )
        .optional()?;
    Ok(row)
}

pub(crate) fn list_warm_pending(conn: &Connection) -> Result<Vec<WindowStateRow>, DbError> {
    let mut stmt = conn.prepare(&format!(
        "SELECT {COLUMNS} FROM window_state WHERE state = 1 ORDER BY conversation_id ASC"
    ))?;
    let rows = stmt.query_map([], from_row)?;
    let mut out = Vec::new();
    for row in rows {
        out.push(row?);
    }
    Ok(out)
}

/// 进入 warm_pending：generation+1，target=U 仅 hint；不触碰 R/S/F/messages。
pub(crate) fn mark_warm_pending(
    conn: &Connection,
    conversation_id: &str,
    target: i64,
    now_ms: i64,
) -> Result<WindowStateRow, DbError> {
    conn.execute(
        "INSERT INTO window_state (conversation_id, state, target_seq, generation, \
            server_retained_from_seq, remote_has_more, updated_at) \
         VALUES (?1, 1, ?2, 1, 0, -1, ?3) \
         ON CONFLICT(conversation_id) DO UPDATE SET \
            state = 1, target_seq = ?2, generation = window_state.generation + 1, \
            remote_has_more = -1, updated_at = ?3",
        params![conversation_id, target, now_ms],
    )?;
    get(conn, conversation_id)?.ok_or(DbError::NotFound {
        entity: "window_state",
    })
}

/// 收到 MessagePage 的 server 权威边界：retainedFromSeq=server floor+1；
/// 只写 remote 字段，绝不改 local_floor_seq / 消息。
pub(crate) fn note_server_retention(
    conn: &Connection,
    conversation_id: &str,
    retained_from_seq: i64,
    has_more_older: Option<bool>,
    now_ms: i64,
) -> Result<(), DbError> {
    if retained_from_seq < 1 {
        return Ok(());
    }
    // I-05：只有 before/latest 方向的 page.has_more 才是 remote“更早还有”。
    // after 方向（backfill）传 None，不得污染 remote_has_more。
    let hm: Option<i64> = has_more_older.map(|value| if value { 1 } else { 0 });
    conn.execute(
        "INSERT INTO window_state (conversation_id, state, target_seq, generation, \
            server_retained_from_seq, remote_has_more, updated_at) \
         VALUES (?1, 0, 0, 0, ?2, COALESCE(?3, -1), ?4) \
         ON CONFLICT(conversation_id) DO UPDATE SET \
            server_retained_from_seq = MAX(server_retained_from_seq, excluded.server_retained_from_seq), \
            remote_has_more = CASE WHEN ?3 IS NULL THEN remote_has_more ELSE ?3 END, \
            updated_at = excluded.updated_at",
        params![conversation_id, retained_from_seq, hm, now_ms],
    )?;
    Ok(())
}

/// 清空/清全部：state=cleared，generation+1，清 remote 状态（旧窗口响应必 stale）。
pub(crate) fn mark_cleared(
    conn: &Connection,
    conversation_id: &str,
    now_ms: i64,
) -> Result<(), DbError> {
    conn.execute(
        "INSERT INTO window_state (conversation_id, state, target_seq, generation, \
            server_retained_from_seq, remote_has_more, updated_at) \
         VALUES (?1, 3, 0, 1, 0, -1, ?2) \
         ON CONFLICT(conversation_id) DO UPDATE SET \
            state = 3, target_seq = 0, generation = window_state.generation + 1, \
            server_retained_from_seq = 0, remote_has_more = -1, updated_at = ?2",
        params![conversation_id, now_ms],
    )?;
    Ok(())
}

pub(crate) fn mark_cleared_all(conn: &Connection, now_ms: i64) -> Result<(), DbError> {
    conn.execute(
        "INSERT INTO window_state (conversation_id, state, target_seq, generation, \
            server_retained_from_seq, remote_has_more, updated_at) \
        SELECT conversation_id, 3, 0, 1, 0, -1, ?1 FROM conversations \
        WHERE 1 = 1 \
        ON CONFLICT(conversation_id) DO UPDATE SET \
            state = 3, target_seq = 0, generation = window_state.generation + 1, \
            server_retained_from_seq = 0, remote_has_more = -1, updated_at = ?1",
        params![now_ms],
    )?;
    Ok(())
}

/// 清空 remote 缓存（logout / 换号边缘）：不改本地 window state。
pub(crate) fn clear_remote_all(conn: &Connection, now_ms: i64) -> Result<(), DbError> {
    conn.execute(
        "UPDATE window_state SET server_retained_from_seq = 0, remote_has_more = -1, updated_at = ?1",
        params![now_ms],
    )?;
    Ok(())
}
