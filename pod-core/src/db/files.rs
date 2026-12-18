//! 文件元数据与附件引用（core/02 §3.5、§11）。
//!
//! 本模块只维护**元数据**：字节缓存目录/下载管线属 `files` 业务模块（Batch 2 其它任务）。
//! `files` 行服务 LRU/状态；`attachments` 行是「消息 ↔ 文件」引用关系，随消息级联删除。
//!
//! 注意：删除消息只级联删 `attachments` 行，**不删字节**——文件可能被多条消息/网盘共用，
//! 由 LRU + 引用计数淘汰（core/02 §3.5、§11）。

use rusqlite::{Connection, OptionalExtension, Row, params};

use crate::protocol::MAX_ATTACHMENTS_PER_MESSAGE;
use crate::protocol::types::MessageAttachment;

use super::DbError;
use super::model::{
    AttachmentRecord, FileRecord, FileState, attachment_kind_from_db, bool_to_int,
    file_state_from_db, int_to_bool,
};

const FILE_COLUMNS: &str = "file_id, kind, name, mime, size, duration_ms, rel_path, state, \
     bytes_done, sha256, pinned, last_used_at, fetched_at";

struct RawFile {
    file_id: String,
    kind: String,
    name: String,
    mime: String,
    size: i64,
    duration_ms: Option<i64>,
    rel_path: Option<String>,
    state: String,
    bytes_done: i64,
    sha256: Option<String>,
    pinned: i64,
    last_used_at: i64,
    fetched_at: Option<i64>,
}

fn raw_from_row(row: &Row<'_>) -> rusqlite::Result<RawFile> {
    Ok(RawFile {
        file_id: row.get(0)?,
        kind: row.get(1)?,
        name: row.get(2)?,
        mime: row.get(3)?,
        size: row.get(4)?,
        duration_ms: row.get(5)?,
        rel_path: row.get(6)?,
        state: row.get(7)?,
        bytes_done: row.get(8)?,
        sha256: row.get(9)?,
        pinned: row.get(10)?,
        last_used_at: row.get(11)?,
        fetched_at: row.get(12)?,
    })
}

fn from_raw(raw: RawFile) -> Result<FileRecord, DbError> {
    Ok(FileRecord {
        file_id: raw.file_id,
        kind: attachment_kind_from_db(&raw.kind)?,
        name: raw.name,
        mime: raw.mime,
        size: raw.size,
        duration_ms: raw.duration_ms,
        rel_path: raw.rel_path,
        state: file_state_from_db(&raw.state)?,
        bytes_done: raw.bytes_done,
        sha256: raw.sha256,
        pinned: int_to_bool(raw.pinned),
        last_used_at: raw.last_used_at,
        fetched_at: raw.fetched_at,
    })
}

/// 元数据 upsert（服务端返回的 `file` 对象落库）。
///
/// 只更新元数据列；缓存状态/路径/LRU/pin 由下载管线通过
/// [`set_file_cached`]/[`set_file_state`]/[`mark_file_used`] 维护。
pub(crate) fn upsert_file(conn: &Connection, file: &FileRecord) -> Result<(), DbError> {
    if file.file_id.is_empty() {
        return Err(DbError::InvalidInput {
            field: "files.file_id",
            reason: "不能为空",
        });
    }
    if !file.kind.is_known() {
        return Err(DbError::Invariant(
            "文件 kind 为未知取值（协议容错枚举不可入库）".to_owned(),
        ));
    }
    if file.size < 0 || file.bytes_done < 0 {
        return Err(DbError::InvalidInput {
            field: "files.size",
            reason: "不能为负",
        });
    }
    conn.execute(
        "INSERT INTO files \
             (file_id, kind, name, mime, size, duration_ms, rel_path, state, bytes_done, sha256, \
              pinned, last_used_at, fetched_at) \
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13) \
         ON CONFLICT(file_id) DO UPDATE SET \
             kind = excluded.kind, \
             name = excluded.name, \
             mime = excluded.mime, \
             size = excluded.size, \
             duration_ms = excluded.duration_ms, \
             sha256 = COALESCE(excluded.sha256, sha256)",
        params![
            file.file_id,
            file.kind.as_str(),
            file.name,
            file.mime,
            file.size,
            file.duration_ms,
            file.rel_path,
            file.state.as_str(),
            file.bytes_done,
            file.sha256,
            bool_to_int(file.pinned),
            file.last_used_at,
            file.fetched_at,
        ],
    )?;
    Ok(())
}

/// 读取文件元数据。
pub(crate) fn get_file(conn: &Connection, file_id: &str) -> Result<Option<FileRecord>, DbError> {
    let raw = conn
        .query_row(
            &format!("SELECT {FILE_COLUMNS} FROM files WHERE file_id = ?1"),
            params![file_id],
            raw_from_row,
        )
        .optional()?;
    raw.map(from_raw).transpose()
}

/// 更新缓存状态（`exists = false` 时返回 `Ok(false)`，不报错，便于并发淘汰竞态）。
pub(crate) fn set_file_state(
    conn: &Connection,
    file_id: &str,
    state: FileState,
) -> Result<bool, DbError> {
    let changed = conn.execute(
        "UPDATE files SET state = ?2 WHERE file_id = ?1",
        params![file_id, state.as_str()],
    )?;
    Ok(changed > 0)
}

/// 标记下载完成：写相对路径/字节数/完成时间，状态置 `cached`。
pub(crate) fn set_file_cached(
    conn: &Connection,
    file_id: &str,
    rel_path: &str,
    bytes_done: i64,
    fetched_at: i64,
) -> Result<(), DbError> {
    if rel_path.is_empty() {
        return Err(DbError::InvalidInput {
            field: "files.rel_path",
            reason: "不能为空",
        });
    }
    if bytes_done < 0 {
        return Err(DbError::InvalidInput {
            field: "files.bytes_done",
            reason: "不能为负",
        });
    }
    let changed = conn.execute(
        "UPDATE files SET rel_path = ?2, bytes_done = ?3, state = 'cached', \
             fetched_at = ?4, last_used_at = ?4 WHERE file_id = ?1",
        params![file_id, rel_path, bytes_done, fetched_at],
    )?;
    if changed == 0 {
        return Err(DbError::NotFound { entity: "files" });
    }
    Ok(())
}

/// 更新下载进度（`bytes_done` 只进不退）。
pub(crate) fn set_file_progress(
    conn: &Connection,
    file_id: &str,
    bytes_done: i64,
) -> Result<(), DbError> {
    if bytes_done < 0 {
        return Err(DbError::InvalidInput {
            field: "files.bytes_done",
            reason: "不能为负",
        });
    }
    conn.execute(
        "UPDATE files SET bytes_done = MAX(bytes_done, ?2), state = 'downloading' \
         WHERE file_id = ?1",
        params![file_id, bytes_done],
    )?;
    Ok(())
}

/// 刷新 LRU 时间（显示/播放/命中缓存时调用）。
pub(crate) fn mark_file_used(conn: &Connection, file_id: &str, now_ms: i64) -> Result<(), DbError> {
    conn.execute(
        "UPDATE files SET last_used_at = MAX(last_used_at, ?2) WHERE file_id = ?1",
        params![file_id, now_ms],
    )?;
    Ok(())
}

/// 设置 pin（正在显示/播放时禁止 LRU 淘汰）。
pub(crate) fn set_file_pinned(
    conn: &Connection,
    file_id: &str,
    pinned: bool,
) -> Result<(), DbError> {
    let changed = conn.execute(
        "UPDATE files SET pinned = ?2 WHERE file_id = ?1",
        params![file_id, bool_to_int(pinned)],
    )?;
    if changed == 0 {
        return Err(DbError::NotFound { entity: "files" });
    }
    Ok(())
}

/// 按 LRU 列出可淘汰的已缓存文件（跳过 pinned）。
pub(crate) fn list_cached_lru(conn: &Connection, limit: u32) -> Result<Vec<FileRecord>, DbError> {
    if limit == 0 {
        return Err(DbError::InvalidInput {
            field: "files.limit",
            reason: "不能为 0",
        });
    }
    let mut stmt = conn.prepare(&format!(
        "SELECT {FILE_COLUMNS} FROM files \
         WHERE state = 'cached' AND pinned = 0 \
         ORDER BY last_used_at ASC, file_id ASC LIMIT ?1"
    ))?;
    let raws = stmt
        .query_map(params![i64::from(limit)], raw_from_row)?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    raws.into_iter().map(from_raw).collect()
}

/// 已缓存字节总量（LRU 预算核算）。
pub(crate) fn total_cached_bytes(conn: &Connection) -> Result<i64, DbError> {
    let total = conn.query_row(
        "SELECT COALESCE(SUM(size), 0) FROM files WHERE state = 'cached'",
        params![],
        |row| row.get::<_, i64>(0),
    )?;
    Ok(total)
}

/// 删除文件元数据行（字节由 files 层删除；`Ok(false)` = 行不存在）。
pub(crate) fn delete_file(conn: &Connection, file_id: &str) -> Result<bool, DbError> {
    let changed = conn.execute("DELETE FROM files WHERE file_id = ?1", params![file_id])?;
    Ok(changed > 0)
}

/// 覆盖消息的附件引用行（`attachments` 表；按 `position` 保序）。
pub(crate) fn replace_attachments(
    conn: &Connection,
    message_row_id: i64,
    conversation_id: &str,
    attachments: &[MessageAttachment],
) -> Result<(), DbError> {
    if attachments.len() > MAX_ATTACHMENTS_PER_MESSAGE {
        return Err(DbError::InvalidInput {
            field: "messages.attachments",
            reason: "单条消息附件上限 10（草案 §9.2 / A4）",
        });
    }
    conn.execute(
        "DELETE FROM attachments WHERE message_id = ?1",
        params![message_row_id],
    )?;
    for (position, attachment) in attachments.iter().enumerate() {
        if attachment.id.is_empty() {
            return Err(DbError::InvalidInput {
                field: "messages.attachments.id",
                reason: "附件 id 不能为空",
            });
        }
        let position = i64::try_from(position)
            .map_err(|_| DbError::Invariant("附件 position 超出 i64 范围".to_owned()))?;
        conn.execute(
            "INSERT INTO attachments \
                 (file_id, message_id, conversation_id, name, mime, size, duration_ms, position) \
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
            params![
                attachment.id,
                message_row_id,
                conversation_id,
                attachment.name,
                attachment.mime,
                attachment.size,
                attachment.duration_ms,
                position,
            ],
        )?;
    }
    Ok(())
}

fn attachment_from_row(row: &Row<'_>) -> rusqlite::Result<AttachmentRecord> {
    Ok(AttachmentRecord {
        id: row.get(0)?,
        file_id: row.get(1)?,
        message_row_id: row.get(2)?,
        conversation_id: row.get(3)?,
        name: row.get(4)?,
        mime: row.get(5)?,
        size: row.get(6)?,
        duration_ms: row.get(7)?,
        position: row.get(8)?,
    })
}

/// 列出消息的附件引用行（按 `position` 升序）。
pub(crate) fn attachments_for_message(
    conn: &Connection,
    message_row_id: i64,
) -> Result<Vec<AttachmentRecord>, DbError> {
    let mut stmt = conn.prepare(
        "SELECT id, file_id, message_id, conversation_id, name, mime, size, duration_ms, position \
         FROM attachments WHERE message_id = ?1 ORDER BY position ASC, id ASC",
    )?;
    let rows = stmt
        .query_map(params![message_row_id], attachment_from_row)?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    Ok(rows)
}
