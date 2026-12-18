//! 引导信息（`meta`）、用户偏好（`settings`）与同步状态（`sync_state`）。
//!
//! core/02 §3.1、§3.6：
//! - `meta`：内核引导信息（账号/服务器/设备/已应用 rev）；**不存 token 明文**，
//!   只存 `token_present` 标记（token 由平台密钥库管理，core/03 §5）；
//! - `settings`：用户偏好（JSON 标量/对象），不做跨设备同步；
//! - `sync_state`：单行 `id = 1`，持久化 `rev`/`phase`/`since` 与 `full_resync_needed`。

use rusqlite::{Connection, OptionalExtension, Row, params};

use super::DbError;
use super::model::{SyncPhase, SyncState, bool_to_int, int_to_bool, sync_phase_from_db};

fn ensure_key(key: &str) -> Result<(), DbError> {
    if key.is_empty() {
        return Err(DbError::InvalidInput {
            field: "key",
            reason: "不能为空",
        });
    }
    Ok(())
}

/// 读取 `meta` 值。
pub(crate) fn meta_get(conn: &Connection, key: &str) -> Result<Option<String>, DbError> {
    ensure_key(key)?;
    let value = conn
        .query_row(
            "SELECT value FROM meta WHERE key = ?1",
            params![key],
            |row| row.get::<_, String>(0),
        )
        .optional()?;
    Ok(value)
}

/// 写入/覆盖 `meta` 值。
pub(crate) fn meta_set(conn: &Connection, key: &str, value: &str) -> Result<(), DbError> {
    ensure_key(key)?;
    conn.execute(
        "INSERT INTO meta (key, value) VALUES (?1, ?2) \
         ON CONFLICT(key) DO UPDATE SET value = excluded.value",
        params![key, value],
    )?;
    Ok(())
}

/// 删除 `meta` 键（`Ok(false)` = 原本不存在）。
pub(crate) fn meta_remove(conn: &Connection, key: &str) -> Result<bool, DbError> {
    ensure_key(key)?;
    let changed = conn.execute("DELETE FROM meta WHERE key = ?1", params![key])?;
    Ok(changed > 0)
}

/// 读取 `settings` 值（JSON 文本由调用方解析）。
pub(crate) fn setting_get(conn: &Connection, key: &str) -> Result<Option<String>, DbError> {
    ensure_key(key)?;
    let value = conn
        .query_row(
            "SELECT value FROM settings WHERE key = ?1",
            params![key],
            |row| row.get::<_, String>(0),
        )
        .optional()?;
    Ok(value)
}

/// 写入/覆盖 `settings` 值（`updated_at` 由调用方给毫秒时间戳）。
pub(crate) fn setting_set(
    conn: &Connection,
    key: &str,
    value: &str,
    now_ms: i64,
) -> Result<(), DbError> {
    ensure_key(key)?;
    conn.execute(
        "INSERT INTO settings (key, value, updated_at) VALUES (?1, ?2, ?3) \
         ON CONFLICT(key) DO UPDATE SET value = excluded.value, updated_at = excluded.updated_at",
        params![key, value, now_ms],
    )?;
    Ok(())
}

/// 删除 `settings` 键（`Ok(false)` = 原本不存在）。
pub(crate) fn setting_remove(conn: &Connection, key: &str) -> Result<bool, DbError> {
    ensure_key(key)?;
    let changed = conn.execute("DELETE FROM settings WHERE key = ?1", params![key])?;
    Ok(changed > 0)
}

/// 列出全部 `settings`（按 key 升序；启动时读取偏好用）。
pub(crate) fn setting_list(conn: &Connection) -> Result<Vec<(String, String)>, DbError> {
    let mut stmt = conn.prepare("SELECT key, value FROM settings ORDER BY key ASC")?;
    let rows = stmt
        .query_map(params![], |row| {
            Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    Ok(rows)
}

struct RawSyncState {
    rev: i64,
    phase: String,
    since_cursor: Option<String>,
    last_hello_at: Option<i64>,
    last_sync_at: Option<i64>,
    last_error_code: Option<String>,
    full_resync_needed: i64,
}

fn raw_from_row(row: &Row<'_>) -> rusqlite::Result<RawSyncState> {
    Ok(RawSyncState {
        rev: row.get(0)?,
        phase: row.get(1)?,
        since_cursor: row.get(2)?,
        last_hello_at: row.get(3)?,
        last_sync_at: row.get(4)?,
        last_error_code: row.get(5)?,
        full_resync_needed: row.get(6)?,
    })
}

/// 保证单行 `sync_state` 存在（迁移已落种子，兼容旧库/手工删行）。
pub(crate) fn ensure_sync_state(conn: &Connection) -> Result<(), DbError> {
    conn.execute(
        "INSERT OR IGNORE INTO sync_state (id) VALUES (1)",
        params![],
    )?;
    Ok(())
}

/// 读取同步状态（缺行时自动补种子并返回默认值）。
pub(crate) fn sync_state(conn: &Connection) -> Result<SyncState, DbError> {
    ensure_sync_state(conn)?;
    let raw = conn.query_row(
        "SELECT rev, phase, since_cursor, last_hello_at, last_sync_at, last_error_code, \
             full_resync_needed FROM sync_state WHERE id = 1",
        params![],
        raw_from_row,
    )?;
    Ok(SyncState {
        rev: raw.rev,
        phase: sync_phase_from_db(&raw.phase)?,
        since_cursor: raw.since_cursor,
        last_hello_at: raw.last_hello_at,
        last_sync_at: raw.last_sync_at,
        last_error_code: raw.last_error_code,
        full_resync_needed: int_to_bool(raw.full_resync_needed),
    })
}

/// 推进已应用的服务器 `rev`（只进不退；`state`/`/sync` 同源，草案 §6）。
pub(crate) fn set_rev(conn: &Connection, rev: i64, now_ms: i64) -> Result<(), DbError> {
    if rev < 0 {
        return Err(DbError::InvalidInput {
            field: "sync_state.rev",
            reason: "不能为负",
        });
    }
    ensure_sync_state(conn)?;
    conn.execute(
        "UPDATE sync_state SET rev = MAX(rev, ?1), last_sync_at = ?2 WHERE id = 1",
        params![rev, now_ms],
    )?;
    Ok(())
}

/// 全量重同步专用：把本地 `rev` 归零（正常 `set_rev` 只进不退，这是唯一例外）。
pub(crate) fn reset_rev_for_full_resync(conn: &Connection) -> Result<(), DbError> {
    ensure_sync_state(conn)?;
    conn.execute("UPDATE sync_state SET rev = 0 WHERE id = 1", params![])?;
    Ok(())
}

/// 持久化同步状态机阶段（重启从 `Idle` 进入，core/02 §9）。
pub(crate) fn set_phase(conn: &Connection, phase: SyncPhase) -> Result<(), DbError> {
    ensure_sync_state(conn)?;
    conn.execute(
        "UPDATE sync_state SET phase = ?1 WHERE id = 1",
        params![phase.as_str()],
    )?;
    Ok(())
}

/// 写入/清除 `/stream?since=` 游标（`conversationId:seq,...` ≤100 项）。
pub(crate) fn set_since_cursor(conn: &Connection, since: Option<&str>) -> Result<(), DbError> {
    ensure_sync_state(conn)?;
    conn.execute(
        "UPDATE sync_state SET since_cursor = ?1 WHERE id = 1",
        params![since],
    )?;
    Ok(())
}

/// 记录最近一次 `hello` 时间。
pub(crate) fn touch_hello(conn: &Connection, at_ms: i64) -> Result<(), DbError> {
    ensure_sync_state(conn)?;
    conn.execute(
        "UPDATE sync_state SET last_hello_at = ?1 WHERE id = 1",
        params![at_ms],
    )?;
    Ok(())
}

/// 记录最近一次 `/sync` 应用时间。
pub(crate) fn touch_sync(conn: &Connection, at_ms: i64) -> Result<(), DbError> {
    ensure_sync_state(conn)?;
    conn.execute(
        "UPDATE sync_state SET last_sync_at = ?1 WHERE id = 1",
        params![at_ms],
    )?;
    Ok(())
}

/// 记录/清除最近同步错误码（只存 code，不存文案/正文）。
pub(crate) fn set_sync_error(conn: &Connection, code: Option<&str>) -> Result<(), DbError> {
    ensure_sync_state(conn)?;
    conn.execute(
        "UPDATE sync_state SET last_error_code = ?1 WHERE id = 1",
        params![code],
    )?;
    Ok(())
}

/// 设置 `full_resync_needed`（库损坏重建 / 服务端不变量破坏 / 清空本地数据后置 1）。
pub(crate) fn set_full_resync_needed(
    conn: &Connection,
    needed: bool,
    _now_ms: i64,
) -> Result<(), DbError> {
    ensure_sync_state(conn)?;
    conn.execute(
        "UPDATE sync_state SET full_resync_needed = ?1 WHERE id = 1",
        params![bool_to_int(needed)],
    )?;
    Ok(())
}
