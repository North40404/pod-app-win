//! 会话、游标与未读派生（core/02 §3.2、§5、§7）。
//!
//! 设计要点：
//! - 会话行只承载列表字段（`idx_conv_order`），游标单独一张表，降低写放大；
//! - `unread_count` 是派生缓存：服务端 `unread` 为权威（[`set_unread`] 覆盖），
//!   本地按 core/02 §7 公式重算（[`recompute_unread`]）；
//! - 已读游标只进不退，并夹取到 `last_seq`（草案 §4.6 的服务端语义）。

use rusqlite::{Connection, OptionalExtension, Row, params};

use crate::protocol::types::ConversationMember;

use super::DbError;
use super::model::{
    Conversation, ConversationGap, ConversationUpsert, Cursor, bool_to_int,
    conversation_type_from_db, decode_json, encode_json, int_to_bool, preview_of,
};

const CONVERSATION_COLUMNS: &str = "conversation_id, type, title, avatar, last_seq, local_floor_seq, \
     unread_count, last_message_at, last_preview, draft_text, muted, pinned_at, hidden_at, \
     members_json, settings_json, updated_at";

struct RawConversation {
    conversation_id: String,
    conversation_type: String,
    title: String,
    avatar: Option<String>,
    last_seq: i64,
    local_floor_seq: i64,
    unread_count: i64,
    last_message_at: i64,
    last_preview: Option<String>,
    draft_text: String,
    muted: i64,
    pinned_at: Option<i64>,
    hidden_at: Option<i64>,
    members_json: String,
    settings_json: String,
    updated_at: i64,
}

fn raw_from_row(row: &Row<'_>) -> rusqlite::Result<RawConversation> {
    Ok(RawConversation {
        conversation_id: row.get(0)?,
        conversation_type: row.get(1)?,
        title: row.get(2)?,
        avatar: row.get(3)?,
        last_seq: row.get(4)?,
        local_floor_seq: row.get(5)?,
        unread_count: row.get(6)?,
        last_message_at: row.get(7)?,
        last_preview: row.get(8)?,
        draft_text: row.get(9)?,
        muted: row.get(10)?,
        pinned_at: row.get(11)?,
        hidden_at: row.get(12)?,
        members_json: row.get(13)?,
        settings_json: row.get(14)?,
        updated_at: row.get(15)?,
    })
}

fn from_raw(raw: RawConversation) -> Result<Conversation, DbError> {
    Ok(Conversation {
        conversation_id: raw.conversation_id,
        conversation_type: conversation_type_from_db(&raw.conversation_type)?,
        title: raw.title,
        avatar: raw.avatar,
        last_seq: raw.last_seq,
        local_floor_seq: raw.local_floor_seq,
        unread_count: raw.unread_count,
        last_message_at: raw.last_message_at,
        last_preview: raw.last_preview,
        draft_text: raw.draft_text,
        muted: int_to_bool(raw.muted),
        pinned_at: raw.pinned_at,
        hidden_at: raw.hidden_at,
        members: decode_json::<Vec<ConversationMember>>(
            &raw.members_json,
            "conversations.members_json",
        )?,
        settings: decode_json(&raw.settings_json, "conversations.settings_json")?,
        updated_at: raw.updated_at,
    })
}

/// 会话 upsert（`/sync` 文档 / 会话列表应用结果）。
///
/// 只更新结构字段：`last_seq` 取单调最大值；**不**覆盖本地
/// `read_seq`/`unread_count`/`draft_text`/`pinned_at`/`muted`/`hidden_at`
/// （core/02 §10.2 应用规则③）。
pub(crate) fn upsert(conn: &Connection, input: &ConversationUpsert) -> Result<(), DbError> {
    if input.conversation_id.is_empty() {
        return Err(DbError::InvalidInput {
            field: "conversations.conversation_id",
            reason: "不能为空",
        });
    }
    if !input.conversation_type.is_known() {
        return Err(DbError::Invariant(
            "会话 type 为未知取值（协议容错枚举不可入库）".to_owned(),
        ));
    }
    let members_json = encode_json(&input.members, "conversations.members_json")?;
    let settings_json = encode_json(&input.settings, "conversations.settings_json")?;
    conn.execute(
        "INSERT INTO conversations \
             (conversation_id, type, title, avatar, last_seq, members_json, settings_json, updated_at) \
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8) \
         ON CONFLICT(conversation_id) DO UPDATE SET \
             type = excluded.type, \
             title = excluded.title, \
             avatar = excluded.avatar, \
             last_seq = MAX(last_seq, excluded.last_seq), \
             members_json = excluded.members_json, \
             settings_json = excluded.settings_json, \
             updated_at = MAX(updated_at, excluded.updated_at)",
        params![
            input.conversation_id,
            input.conversation_type.as_str(),
            input.title,
            input.avatar,
            input.last_seq,
            members_json,
            settings_json,
            input.updated_at,
        ],
    )?;
    Ok(())
}

/// 读取单个会话。
pub(crate) fn get(
    conn: &Connection,
    conversation_id: &str,
) -> Result<Option<Conversation>, DbError> {
    let raw = conn
        .query_row(
            &format!("SELECT {CONVERSATION_COLUMNS} FROM conversations WHERE conversation_id = ?1"),
            params![conversation_id],
            raw_from_row,
        )
        .optional()?;
    raw.map(from_raw).transpose()
}

/// 会话列表（唯一的本地排序 owner；对齐 `idx_conv_order`）：
///
/// 可见分区在前（`hidden_at` ASC/NULL first）→ 置顶组（`pinned_at` 非 NULL）在前 →
/// `pinned_at` DESC → `last_message_at` DESC → `conversation_id` ASC（BINARY）。
/// 隐藏分区同样以 `hidden_at` 为第一优先，pinned 只在同一 hidden_at 内生效。
/// 旧数据 pinned_at 全 NULL 时退化为旧顺序；服务端列表顺序不参与本排序。
pub(crate) fn list(
    conn: &Connection,
    include_hidden: bool,
    limit: u32,
) -> Result<Vec<Conversation>, DbError> {
    if limit == 0 {
        return Err(DbError::InvalidInput {
            field: "conversations.limit",
            reason: "不能为 0",
        });
    }
    let sql = format!(
        "SELECT {CONVERSATION_COLUMNS} FROM conversations \
         WHERE (?1 = 1 OR hidden_at IS NULL) \
         ORDER BY hidden_at ASC, (pinned_at IS NOT NULL) DESC, pinned_at DESC, \
                  last_message_at DESC, conversation_id ASC \
         LIMIT ?2"
    );
    let mut stmt = conn.prepare(&sql)?;
    let raws = stmt
        .query_map(
            params![bool_to_int(include_hidden), i64::from(limit)],
            raw_from_row,
        )?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    raws.into_iter().map(from_raw).collect()
}

/// 会话高水位与本地 floor（找不到返回 `None`）。
pub(crate) fn summary(
    conn: &Connection,
    conversation_id: &str,
) -> Result<Option<(i64, i64)>, DbError> {
    let row = conn
        .query_row(
            "SELECT last_seq, local_floor_seq FROM conversations WHERE conversation_id = ?1",
            params![conversation_id],
            |row| Ok((row.get::<_, i64>(0)?, row.get::<_, i64>(1)?)),
        )
        .optional()?;
    Ok(row)
}

/// 会话 `last_seq`；会话不存在 → `DbError::NotFound`。
pub(crate) fn last_seq(conn: &Connection, conversation_id: &str) -> Result<i64, DbError> {
    summary(conn, conversation_id)?
        .map(|(last_seq, _)| last_seq)
        .ok_or(DbError::NotFound {
            entity: "conversations",
        })
}

/// 本设备已读游标（无游标行视为 0）。
pub(crate) fn read_seq(conn: &Connection, conversation_id: &str) -> Result<i64, DbError> {
    let value = conn
        .query_row(
            "SELECT read_seq FROM cursors WHERE conversation_id = ?1",
            params![conversation_id],
            |row| row.get::<_, i64>(0),
        )
        .optional()?;
    Ok(value.unwrap_or(0))
}

/// 新消息尾插后维护会话摘要（`last_seq` 单调、`last_message_at` 单调、预览覆盖）。
pub(crate) fn bump_last_message(
    conn: &Connection,
    conversation_id: &str,
    seq: i64,
    at_ms: i64,
    text: &str,
) -> Result<(), DbError> {
    let preview = preview_of(text);
    let changed = conn.execute(
        "UPDATE conversations SET \
             last_seq = MAX(last_seq, ?2), \
             last_message_at = MAX(last_message_at, ?3), \
             last_preview = ?4, \
             updated_at = MAX(updated_at, ?3) \
         WHERE conversation_id = ?1",
        params![conversation_id, seq, at_ms, preview],
    )?;
    if changed == 0 {
        return Err(DbError::NotFound {
            entity: "conversations",
        });
    }
    Ok(())
}

/// 未读缓存 +1（仅新消息尾插且满足 core/02 §7 公式时由消息层调用）。
pub(crate) fn add_unread(
    conn: &Connection,
    conversation_id: &str,
    delta: i64,
) -> Result<(), DbError> {
    if delta <= 0 {
        return Ok(());
    }
    conn.execute(
        "UPDATE conversations SET unread_count = unread_count + ?2 WHERE conversation_id = ?1",
        params![conversation_id, delta],
    )?;
    Ok(())
}

/// 用服务端 `unread` 覆盖本地派生缓存（服务端为唯一权威，草案 §4.6）。
pub(crate) fn set_unread(
    conn: &Connection,
    conversation_id: &str,
    unread: i64,
) -> Result<(), DbError> {
    let changed = conn.execute(
        "UPDATE conversations SET unread_count = MAX(?2, 0) WHERE conversation_id = ?1",
        params![conversation_id, unread],
    )?;
    if changed == 0 {
        return Err(DbError::NotFound {
            entity: "conversations",
        });
    }
    Ok(())
}

/// 按 core/02 §7 公式重算单会话未读，返回重算后的值。
///
/// `count(seq > read_seq AND seq > 0 AND sender_kind <> 'system' AND is_mine = 0)`
/// —— 自己 agent 的消息计入，本账号本人的消息不计入。
pub(crate) fn recompute_unread(conn: &Connection, conversation_id: &str) -> Result<i64, DbError> {
    let changed = conn.execute(
        "UPDATE conversations SET unread_count = (\
             SELECT COUNT(*) FROM messages m \
             LEFT JOIN cursors cu ON cu.conversation_id = m.conversation_id \
             WHERE m.conversation_id = conversations.conversation_id \
               AND m.seq > COALESCE(cu.read_seq, 0) \
               AND m.seq > 0 \
               AND m.sender_kind <> 'system' \
               AND m.is_mine = 0) \
         WHERE conversation_id = ?1",
        params![conversation_id],
    )?;
    if changed == 0 {
        return Err(DbError::NotFound {
            entity: "conversations",
        });
    }
    let unread = conn.query_row(
        "SELECT unread_count FROM conversations WHERE conversation_id = ?1",
        params![conversation_id],
        |row| row.get::<_, i64>(0),
    )?;
    Ok(unread)
}

/// 启动自愈：重算最近 `recent` 个会话的未读（core/02 §7；不扫全表）。
pub(crate) fn recompute_recent_unread(conn: &Connection, recent: u32) -> Result<usize, DbError> {
    if recent == 0 {
        return Ok(0);
    }
    let changed = conn.execute(
        "UPDATE conversations SET unread_count = (\
             SELECT COUNT(*) FROM messages m \
             LEFT JOIN cursors cu ON cu.conversation_id = m.conversation_id \
             WHERE m.conversation_id = conversations.conversation_id \
               AND m.seq > COALESCE(cu.read_seq, 0) \
               AND m.seq > 0 \
               AND m.sender_kind <> 'system' \
               AND m.is_mine = 0) \
         WHERE conversation_id IN (\
             SELECT conversation_id FROM conversations \
             ORDER BY last_message_at DESC LIMIT ?1)",
        params![i64::from(recent)],
    )?;
    Ok(changed)
}

/// 软隐藏/恢复会话（`None` = 恢复可见；core/02 §3.2）。
pub(crate) fn set_hidden(
    conn: &Connection,
    conversation_id: &str,
    hidden_at: Option<i64>,
) -> Result<(), DbError> {
    let changed = conn.execute(
        "UPDATE conversations SET hidden_at = ?2 WHERE conversation_id = ?1",
        params![conversation_id, hidden_at],
    )?;
    if changed == 0 {
        return Err(DbError::NotFound {
            entity: "conversations",
        });
    }
    Ok(())
}

/// 保存草稿（仅本地，不跨设备同步）。
pub(crate) fn set_draft(
    conn: &Connection,
    conversation_id: &str,
    draft_text: &str,
    now_ms: i64,
) -> Result<(), DbError> {
    let changed = conn.execute(
        "UPDATE conversations SET draft_text = ?2, updated_at = MAX(updated_at, ?3) \
         WHERE conversation_id = ?1",
        params![conversation_id, draft_text, now_ms],
    )?;
    if changed == 0 {
        return Err(DbError::NotFound {
            entity: "conversations",
        });
    }
    Ok(())
}

/// 设置免打扰（仅本地）。
pub(crate) fn set_muted(
    conn: &Connection,
    conversation_id: &str,
    muted: bool,
) -> Result<(), DbError> {
    let changed = conn.execute(
        "UPDATE conversations SET muted = ?2 WHERE conversation_id = ?1",
        params![conversation_id, bool_to_int(muted)],
    )?;
    if changed == 0 {
        return Err(DbError::NotFound {
            entity: "conversations",
        });
    }
    Ok(())
}

/// 设置置顶 token（`None` = 取消置顶）；只改 `pinned_at`，不存在 → NotFound。
pub(crate) fn set_pinned(
    conn: &Connection,
    conversation_id: &str,
    pinned_at: Option<i64>,
) -> Result<(), DbError> {
    let changed = conn.execute(
        "UPDATE conversations SET pinned_at = ?2 WHERE conversation_id = ?1",
        params![conversation_id, pinned_at],
    )?;
    if changed == 0 {
        return Err(DbError::NotFound {
            entity: "conversations",
        });
    }
    Ok(())
}

/// 全局最大置顶 token（包含 hidden 行，保证新 pin 仍是全局最大）。
pub(crate) fn max_pinned_at(conn: &Connection) -> Result<Option<i64>, DbError> {
    Ok(conn.query_row(
        "SELECT MAX(pinned_at) FROM conversations WHERE pinned_at IS NOT NULL",
        params![],
        |row| row.get(0),
    )?)
}

/// 更新本地可提供的最早连续 `seq`（回源后推进；core/02 §5）。
pub(crate) fn set_local_floor_seq(
    conn: &Connection,
    conversation_id: &str,
    local_floor_seq: i64,
) -> Result<(), DbError> {
    if local_floor_seq < 0 {
        return Err(DbError::InvalidInput {
            field: "conversations.local_floor_seq",
            reason: "不能为负",
        });
    }
    conn.execute(
        "UPDATE conversations SET local_floor_seq = MAX(local_floor_seq, ?2) \
         WHERE conversation_id = ?1",
        params![conversation_id, local_floor_seq],
    )?;
    Ok(())
}

fn cursor_from_row(row: &Row<'_>) -> rusqlite::Result<Cursor> {
    Ok(Cursor {
        conversation_id: row.get(0)?,
        read_seq: row.get(1)?,
        reported_seq: row.get(2)?,
        peer_read_seq: row.get(3)?,
        recv_seq: row.get(4)?,
        synced_seq: row.get(5)?,
        updated_at: row.get(6)?,
    })
}

const CURSOR_COLUMNS: &str =
    "conversation_id, read_seq, reported_seq, peer_read_seq, recv_seq, synced_seq, updated_at";

/// 读取游标（无行返回 `None`）。
pub(crate) fn cursor(conn: &Connection, conversation_id: &str) -> Result<Option<Cursor>, DbError> {
    let cursor = conn
        .query_row(
            &format!("SELECT {CURSOR_COLUMNS} FROM cursors WHERE conversation_id = ?1"),
            params![conversation_id],
            cursor_from_row,
        )
        .optional()?;
    Ok(cursor)
}

fn get_cursor_required(conn: &Connection, conversation_id: &str) -> Result<Cursor, DbError> {
    cursor(conn, conversation_id)?.ok_or(DbError::NotFound { entity: "cursors" })
}

/// 推进本设备已读游标（只进不退、夹取到 `last_seq`），并重算未读。
pub(crate) fn advance_read_seq(
    conn: &Connection,
    conversation_id: &str,
    read_seq: i64,
    now_ms: i64,
) -> Result<Cursor, DbError> {
    if read_seq < 0 {
        return Err(DbError::InvalidInput {
            field: "cursors.read_seq",
            reason: "不能为负",
        });
    }
    let last_seq = last_seq(conn, conversation_id)?;
    let clamped = read_seq.min(last_seq);
    conn.execute(
        "INSERT INTO cursors (conversation_id, read_seq, reported_seq, peer_read_seq, recv_seq, updated_at) \
         VALUES (?1, ?2, 0, 0, 0, ?3) \
         ON CONFLICT(conversation_id) DO UPDATE SET \
             read_seq = MAX(read_seq, excluded.read_seq), \
             updated_at = excluded.updated_at",
        params![conversation_id, clamped, now_ms],
    )?;
    recompute_unread(conn, conversation_id)?;
    get_cursor_required(conn, conversation_id)
}

/// 用服务端返回的 `readSeq` 推进本设备游标（只进不退、夹取到 `last_seq`），
/// **不**用本地消息重算 `unread_count`。
///
/// 服务端 `unread` 是独立权威（/conversations）；/sync 的 cursor 更新时本地消息可能还不全，
/// 此时 `recompute_unread` 会把服务端 unread 覆盖成偏小值，故刷新路径必须走本函数。
pub(crate) fn apply_server_read_seq(
    conn: &Connection,
    conversation_id: &str,
    read_seq: i64,
    now_ms: i64,
) -> Result<Cursor, DbError> {
    if read_seq < 0 {
        return Err(DbError::InvalidInput {
            field: "cursors.read_seq",
            reason: "不能为负",
        });
    }
    let last_seq = last_seq(conn, conversation_id)?;
    let clamped = read_seq.min(last_seq);
    conn.execute(
        "INSERT INTO cursors (conversation_id, read_seq, reported_seq, peer_read_seq, recv_seq, updated_at) \
         VALUES (?1, ?2, 0, 0, 0, ?3) \
         ON CONFLICT(conversation_id) DO UPDATE SET \
             read_seq = MAX(read_seq, excluded.read_seq), \
             updated_at = excluded.updated_at",
        params![conversation_id, clamped, now_ms],
    )?;
    get_cursor_required(conn, conversation_id)
}

/// 记录已成功上报的 `read_seq`（只进不退）。
pub(crate) fn set_reported_seq(
    conn: &Connection,
    conversation_id: &str,
    reported_seq: i64,
    now_ms: i64,
) -> Result<(), DbError> {
    if reported_seq < 0 {
        return Err(DbError::InvalidInput {
            field: "cursors.reported_seq",
            reason: "不能为负",
        });
    }
    let last_seq = last_seq(conn, conversation_id)?;
    let clamped = reported_seq.min(last_seq);
    conn.execute(
        "INSERT INTO cursors (conversation_id, read_seq, reported_seq, peer_read_seq, recv_seq, updated_at) \
         VALUES (?1, 0, ?2, 0, 0, ?3) \
         ON CONFLICT(conversation_id) DO UPDATE SET \
             reported_seq = MAX(reported_seq, excluded.reported_seq), \
             updated_at = excluded.updated_at",
        params![conversation_id, clamped, now_ms],
    )?;
    Ok(())
}

/// 记录同账号其它设备的已读最大值（仅展示；不改本设备 `read_seq`）。
pub(crate) fn set_peer_read_seq(
    conn: &Connection,
    conversation_id: &str,
    peer_read_seq: i64,
    now_ms: i64,
) -> Result<(), DbError> {
    if peer_read_seq < 0 {
        return Err(DbError::InvalidInput {
            field: "cursors.peer_read_seq",
            reason: "不能为负",
        });
    }
    conn.execute(
        "INSERT INTO cursors (conversation_id, read_seq, reported_seq, peer_read_seq, recv_seq, updated_at) \
         VALUES (?1, 0, 0, ?2, 0, ?3) \
         ON CONFLICT(conversation_id) DO UPDATE SET \
             peer_read_seq = MAX(peer_read_seq, excluded.peer_read_seq), \
             updated_at = excluded.updated_at",
        params![conversation_id, peer_read_seq, now_ms],
    )?;
    Ok(())
}

/// 收到消息后推进本地最大连续已接收 `seq`（缺口检测用，core/02 §6.5）。
///
/// 仅当 `seq == recv_seq + 1` 时前进，并循环吞掉本地已存在的后续连续 `seq`；
/// 出现缺口（`seq > recv_seq + 1`）时保持不变，返回当前值。
pub(crate) fn advance_recv_seq(
    conn: &Connection,
    conversation_id: &str,
    seq: i64,
    now_ms: i64,
) -> Result<i64, DbError> {
    let old = cursor(conn, conversation_id)?;
    let old_recv = old.as_ref().map_or(0, |item| item.recv_seq);
    let old_synced = old.as_ref().map_or(0, |item| item.synced_seq);
    let mut recv_seq = old_recv;
    // 只有「恰好接上」才前进；循环吞掉本地已存在的后续连续 seq。
    let contiguous = seq > recv_seq && recv_seq.checked_add(1) == Some(seq);
    if contiguous {
        recv_seq = seq;
        while let Some(probe) = recv_seq.checked_add(1) {
            let exists: i64 = conn.query_row(
                "SELECT EXISTS(SELECT 1 FROM messages WHERE conversation_id = ?1 AND seq = ?2)",
                params![conversation_id, probe],
                |row| row.get(0),
            )?;
            if exists == 0 {
                break;
            }
            recv_seq = probe;
        }
    }
    let observed = old_synced.max(seq.max(0));
    if recv_seq > old_recv || observed > old_synced {
        conn.execute(
            "INSERT INTO cursors (conversation_id, read_seq, reported_seq, peer_read_seq, recv_seq, synced_seq, updated_at) \
             VALUES (?1, 0, 0, 0, ?2, ?3, ?4) \
             ON CONFLICT(conversation_id) DO UPDATE SET \
                 recv_seq = MAX(recv_seq, excluded.recv_seq), \
                 synced_seq = MAX(synced_seq, excluded.synced_seq), \
                 updated_at = excluded.updated_at",
            params![conversation_id, recv_seq, observed, now_ms],
        )?;
    }
    Ok(recv_seq)
}

/// 清空本会话本机消息（保留会话/游标/`last_seq`，floor 推进到高水位；I5）。
/// 本地预览清空、未读清零；服务端消息不动。
/// 同时把已清空区间从 D-BF10 缺口中排除：`recv_seq` 至少推进到 `last_seq`。
pub(crate) fn clear_messages(conn: &Connection, conversation_id: &str) -> Result<usize, DbError> {
    let last_seq = last_seq(conn, conversation_id)?;
    let deleted = conn.execute(
        "DELETE FROM messages WHERE conversation_id = ?1",
        params![conversation_id],
    )?;
    // outbox 也存了一份正文快照；清空消息时一并删除，避免旧正文残留/计数虚高。
    conn.execute(
        "DELETE FROM outbox WHERE conversation_id = ?1",
        params![conversation_id],
    )?;
    conn.execute(
        "UPDATE conversations SET local_floor_seq = MAX(local_floor_seq, ?2), \
             last_preview = NULL, unread_count = 0 \
         WHERE conversation_id = ?1",
        params![conversation_id, last_seq],
    )?;
    // 无 cursor 行时也要建行，否则 COALESCE(recv_seq,0) 仍会把已清空区间当成缺口。
    conn.execute(
        "INSERT INTO cursors (conversation_id, read_seq, reported_seq, peer_read_seq, recv_seq, synced_seq, updated_at) \
         SELECT conversation_id, 0, 0, 0, ?2, ?2, updated_at FROM conversations \
         WHERE conversation_id = ?1 \
         ON CONFLICT(conversation_id) DO UPDATE SET \
             recv_seq = MAX(recv_seq, excluded.recv_seq), \
             synced_seq = MAX(synced_seq, excluded.synced_seq), \
             updated_at = MAX(updated_at, excluded.updated_at)",
        params![conversation_id, last_seq],
    )?;
    super::window_state::mark_cleared(conn, conversation_id, super::now_ms())?;
    Ok(deleted)
}

/// 清空全部本机会话消息（保留会话/游标/水位；预览清空、未读清零；服务端不动）。
pub(crate) fn clear_all_messages(conn: &Connection) -> Result<usize, DbError> {
    let deleted = conn.execute("DELETE FROM messages", [])?;
    conn.execute("DELETE FROM outbox", [])?;
    conn.execute(
        "UPDATE conversations SET local_floor_seq = MAX(local_floor_seq, last_seq), \
             last_preview = NULL, unread_count = 0",
        [],
    )?;
    // 每个会话的 recv_seq 都推进到其 last_seq，避免 clear_all 后被 D-BF10 整段补回。
    conn.execute(
        "INSERT INTO cursors (conversation_id, read_seq, reported_seq, peer_read_seq, recv_seq, synced_seq, updated_at) \
         SELECT conversation_id, 0, 0, 0, last_seq, last_seq, updated_at FROM conversations WHERE 1 = 1 \
         ON CONFLICT(conversation_id) DO UPDATE SET \
             recv_seq = MAX(recv_seq, excluded.recv_seq), \
             synced_seq = MAX(synced_seq, excluded.synced_seq), \
             updated_at = MAX(updated_at, excluded.updated_at)",
        [],
    )?;
    super::window_state::mark_cleared_all(conn, super::now_ms())?;
    Ok(deleted)
}

/// 本地缺口对账 SQL（D-BF10）：每个本地会话一行，只返回 `until_seq > after_seq` 的缺口。
///
/// - `after_seq` = `max(cursors.recv_seq, conversations.local_floor_seq)`（无游标行按 `0`；
///   `LEFT JOIN` 不丢无游标的会话）；清空/裁剪过的区间（<= floor）永不再当缺口；
/// - `until_seq` = `max(conversations.last_seq, 该会话 MAX(messages.seq))`；
/// - 每会话 `MAX(messages.seq)` 用相关子查询走 `ux_msg_seq`/`idx_msg_page`
///   （`(conversation_id, seq)` 索引的覆盖 seek），**不扫消息全表**；
/// - 会话数 R1 有界，整体一次查询完成（不按会话发多条 SQL）。
const BACKFILL_GAPS_SQL: &str = "\
SELECT conversation_id, recv_seq, until_seq FROM (\
    SELECT c.conversation_id AS conversation_id, \
           MAX(COALESCE(cu.recv_seq, 0), c.local_floor_seq) AS recv_seq, \
           MAX( \
               c.last_seq, \
               COALESCE( \
                   (SELECT MAX(m.seq) FROM messages m \
                     WHERE m.conversation_id = c.conversation_id AND m.seq > 0), \
                   0 \
               ) \
           ) AS until_seq \
      FROM conversations c \
      LEFT JOIN cursors cu ON cu.conversation_id = c.conversation_id \
) WHERE until_seq > recv_seq \
ORDER BY conversation_id";

/// 本地缺口对账（D-BF10）：返回 `until_seq > after_seq` 的会话缺口（只读、无网络）。
///
/// 排序按 `conversation_id` 升序（稳定，便于测试/诊断）；隐藏会话同样参与对账
/// （软隐藏只是本地列表展示，不影响已订阅会话的同步完整性）。
pub(crate) fn backfill_gaps(conn: &Connection) -> Result<Vec<ConversationGap>, DbError> {
    let mut statement = conn.prepare(BACKFILL_GAPS_SQL)?;
    let rows = statement.query_map([], |row| {
        Ok(ConversationGap {
            conversation_id: row.get(0)?,
            after_seq: row.get(1)?,
            until_seq: row.get(2)?,
        })
    })?;
    let mut gaps = Vec::new();
    for row in rows {
        gaps.push(row?);
    }
    Ok(gaps)
}

/// 测试用：`EXPLAIN QUERY PLAN` 输出（逐行 `detail`），用于断言缺口查询不扫消息全表。
#[cfg(test)]
pub(crate) fn explain_backfill_gaps(conn: &Connection) -> Result<Vec<String>, DbError> {
    let mut statement = conn.prepare(&format!("EXPLAIN QUERY PLAN {BACKFILL_GAPS_SQL}"))?;
    let rows = statement.query_map([], |row| row.get::<_, String>(3))?;
    let mut details = Vec::new();
    for row in rows {
        details.push(row?);
    }
    Ok(details)
}
