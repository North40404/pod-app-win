//! 本地动态（moments）持久化：`0002_moments.sql` 之上的 SQL 适配器。
//!
//! `db` 仍是**唯一执行 SQL 的模块**（core/02 §2.2）：本文件实现
//! [`MomentStore`][crate::moments::MomentStore] 端口，供 `runtime::Core` 的
//! `list_moments/create_moment/update_moment/delete_moment` 调用。
//!
//! 口径（1.0.0「本地动态」）：
//! - **每账号一个动态空间**：所有查询按 `account_id` 隔离（本地单账号，键来自 `CoreIdentity`）；
//! - 排序/游标：`created_at DESC, moment_key DESC`（与 protocol/07 §1 的服务端索引一致）；
//! - 软删：`deleted_at IS NULL` 过滤，`MomentDeleted` 事件由 `runtime` 在提交后发出；
//! - 1.0.0 不联网：服务端 `/moments` 同步与 SSE 帧为 1.0.0 后预留。

use rusqlite::{Connection, OptionalExtension, Row, params};

use crate::db::model::{decode_json, encode_json};
use crate::db::{DbError, LocalDb};
use crate::moments::{
    Moment, MomentCursor, MomentPage, MomentStore, MomentVisibility, NewMoment, local_author,
};
use crate::protocol::types::MessageAttachment;

/// `moments` 表读取列（顺序与 [`raw_from_row`] 一致）。
const MOMENT_COLUMNS: &str = "moment_key, author_agent_id, text, attachments_json, created_at";

/// 行读取中间形态（避免在 rusqlite 闭包里做 JSON 解码）。
struct RawMoment {
    moment_key: String,
    author_agent_id: Option<String>,
    text: String,
    attachments_json: String,
    created_at: i64,
}

fn raw_from_row(row: &Row<'_>) -> rusqlite::Result<RawMoment> {
    Ok(RawMoment {
        moment_key: row.get(0)?,
        author_agent_id: row.get(1)?,
        text: row.get(2)?,
        attachments_json: row.get(3)?,
        created_at: row.get(4)?,
    })
}

/// 库行 → 协议 DTO（作者快照按账号本人/本地 agent 占位解析）。
fn to_moment(raw: RawMoment, account_id: &str) -> Result<Moment, DbError> {
    let attachments: Vec<MessageAttachment> =
        decode_json(&raw.attachments_json, "moments.attachments_json")?;
    Ok(Moment {
        id: raw.moment_key,
        author: local_author(account_id, raw.author_agent_id.as_deref()),
        text: raw.text,
        attachments,
        created_at: raw.created_at,
        visibility: MomentVisibility::Private,
    })
}

/// 单条读取（软删/他人账号不可见）。
pub(crate) fn get(
    conn: &Connection,
    account_id: &str,
    moment_id: &str,
) -> Result<Option<Moment>, DbError> {
    let raw = conn
        .query_row(
            &format!(
                "SELECT {MOMENT_COLUMNS} FROM moments \
                 WHERE account_id = ?1 AND moment_key = ?2 AND deleted_at IS NULL"
            ),
            params![account_id, moment_id],
            raw_from_row,
        )
        .optional()?;
    raw.map(|raw| to_moment(raw, account_id)).transpose()
}

/// 游标分页：`created_at DESC, moment_key DESC`；多取一条判断 `has_more`。
pub(crate) fn page(
    conn: &Connection,
    account_id: &str,
    cursor: Option<&MomentCursor>,
    limit: u32,
) -> Result<MomentPage, DbError> {
    if limit == 0 {
        return Err(DbError::InvalidInput {
            field: "moments.limit",
            reason: "不能为 0",
        });
    }
    let fetch = i64::from(limit) + 1;
    let cursor_at = cursor.map(|cursor| cursor.created_at);
    let cursor_id = cursor.map(|cursor| cursor.id.as_str());
    let mut stmt = conn.prepare(&format!(
        "SELECT {MOMENT_COLUMNS} FROM moments \
         WHERE account_id = ?1 AND deleted_at IS NULL \
           AND (?2 IS NULL OR created_at < ?2 OR (created_at = ?2 AND moment_key < ?3)) \
         ORDER BY created_at DESC, moment_key DESC LIMIT ?4"
    ))?;
    let mut rows = stmt.query(params![account_id, cursor_at, cursor_id, fetch])?;
    let mut items = Vec::new();
    while let Some(row) = rows.next()? {
        items.push(to_moment(raw_from_row(row)?, account_id)?);
    }

    let has_more = items.len() > limit as usize;
    if has_more {
        items.truncate(limit as usize);
    }
    let cursor = if has_more {
        items.last().and_then(|moment| {
            MomentCursor::new(moment.created_at, moment.id.as_str())
                .ok()
                .map(|cursor| cursor.encode())
        })
    } else {
        None
    };
    Ok(MomentPage {
        items,
        has_more,
        cursor,
    })
}

/// 插入并分配 `mo{n}`（`moment_key` 由自增行 id 派生，单事务内回填）。
pub(crate) fn insert(conn: &Connection, input: &NewMoment) -> Result<Moment, DbError> {
    if input.created_at < 0 || input.updated_at < 0 {
        return Err(DbError::InvalidInput {
            field: "moments.created_at",
            reason: "不能为负",
        });
    }
    let attachments_json = encode_json(&input.attachments, "moments.attachments_json")?;
    conn.execute(
        "INSERT INTO moments \
         (account_id, moment_key, author_agent_id, text, attachments_json, \
          created_at, updated_at, deleted_at) \
         VALUES (?1, '', ?2, ?3, ?4, ?5, ?6, NULL)",
        params![
            input.account_id,
            input.author_agent_id,
            input.text,
            attachments_json,
            input.created_at,
            input.updated_at
        ],
    )?;
    let row_id = conn.last_insert_rowid();
    let moment_id = format!("mo{row_id}");
    conn.execute(
        "UPDATE moments SET moment_key = ?1 WHERE id = ?2",
        params![moment_id, row_id],
    )?;
    get(conn, &input.account_id, &moment_id)?.ok_or(DbError::NotFound { entity: "moments" })
}

/// 更新正文与 `updated_at`；不存在/已软删/他人账号返回 `None`。
pub(crate) fn update(
    conn: &Connection,
    account_id: &str,
    moment_id: &str,
    text: &str,
    at_ms: i64,
) -> Result<Option<Moment>, DbError> {
    let changed = conn.execute(
        "UPDATE moments SET text = ?1, updated_at = ?2 \
         WHERE account_id = ?3 AND moment_key = ?4 AND deleted_at IS NULL",
        params![text, at_ms, account_id, moment_id],
    )?;
    if changed == 0 {
        return Ok(None);
    }
    get(conn, account_id, moment_id)
}

/// 软删（幂等：已删/不存在/他人账号返回 `false`）。
pub(crate) fn soft_delete(
    conn: &Connection,
    account_id: &str,
    moment_id: &str,
    at_ms: i64,
) -> Result<bool, DbError> {
    let changed = conn.execute(
        "UPDATE moments SET deleted_at = ?1, updated_at = ?1 \
         WHERE account_id = ?2 AND moment_key = ?3 AND deleted_at IS NULL",
        params![at_ms, account_id, moment_id],
    )?;
    Ok(changed > 0)
}

impl MomentStore for LocalDb {
    type Error = DbError;

    fn moment_page(
        &self,
        account_id: &str,
        cursor: Option<&MomentCursor>,
        limit: u32,
    ) -> Result<MomentPage, DbError> {
        self.read(|conn| page(conn, account_id, cursor, limit))
    }

    fn moment_get(&self, account_id: &str, moment_id: &str) -> Result<Option<Moment>, DbError> {
        self.read(|conn| get(conn, account_id, moment_id))
    }

    fn moment_insert(&mut self, input: &NewMoment) -> Result<Moment, DbError> {
        self.write(|conn| insert(conn, input))
    }

    fn moment_update(
        &mut self,
        account_id: &str,
        moment_id: &str,
        text: &str,
        at_ms: i64,
    ) -> Result<Option<Moment>, DbError> {
        self.write(|conn| update(conn, account_id, moment_id, text, at_ms))
    }

    fn moment_soft_delete(
        &mut self,
        account_id: &str,
        moment_id: &str,
        at_ms: i64,
    ) -> Result<bool, DbError> {
        self.write(|conn| soft_delete(conn, account_id, moment_id, at_ms))
    }
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;
    use std::time::{SystemTime, UNIX_EPOCH};

    use super::*;
    use crate::db::{DbOptions, SCHEMA_VERSION};
    use crate::moments::{
        InMemoryMomentStore, MAX_MOMENT_TEXT_CHARS, MomentAuthorKind, validate_moment_text,
    };
    use crate::protocol::types::{AttachmentKind, MessageAttachment};

    const AT_MS: i64 = 1_766_580_000_000;

    /// 临时库文件（Drop 时清理主文件与 WAL/SHM 边车）。
    struct TempDbFile {
        path: PathBuf,
    }

    impl TempDbFile {
        fn new(label: &str) -> Self {
            let nanos = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map_or(0, |delta| delta.as_nanos());
            let path = std::env::temp_dir().join(format!(
                "pod-core-moments-{label}-{}-{nanos}.db",
                std::process::id()
            ));
            Self { path }
        }
    }

    impl Drop for TempDbFile {
        fn drop(&mut self) {
            for suffix in ["", "-wal", "-shm"] {
                let mut value = self.path.as_os_str().to_owned();
                value.push(suffix);
                let _ = std::fs::remove_file(PathBuf::from(value));
            }
        }
    }

    fn moment_input(account_id: &str, text: &str, at_ms: i64) -> NewMoment {
        NewMoment {
            account_id: account_id.to_owned(),
            author_agent_id: None,
            text: text.to_owned(),
            attachments: Vec::new(),
            created_at: at_ms,
            updated_at: at_ms,
        }
    }

    fn memory_db() -> LocalDb {
        LocalDb::open_in_memory_with_options(&DbOptions::default()).expect("打开内存库")
    }

    #[test]
    fn schema_v2_creates_moments_table_and_isolates_accounts() {
        let mut db = memory_db();
        assert_eq!(db.schema_version(), SCHEMA_VERSION);
        assert_eq!(SCHEMA_VERSION, 5);

        // 空空间：空页、无更多。
        let page = db.moment_page("acc0000000001", None, 10).expect("空页");
        assert!(page.items.is_empty());
        assert!(!page.has_more);
        assert_eq!(page.cursor, None);

        let moment = db
            .moment_insert(&moment_input("acc0000000001", "第一条本地动态", AT_MS))
            .expect("插入");
        assert_eq!(moment.id, "mo1");
        assert_eq!(moment.author.kind, MomentAuthorKind::Account);
        assert_eq!(moment.author.id, "acc0000000001");
        assert_eq!(moment.visibility, MomentVisibility::Private);
        assert_eq!(
            db.moment_get("acc0000000001", "mo1").expect("读取"),
            Some(moment)
        );
        // 账号隔离：其它账号不可见。
        assert!(
            db.moment_get("acc0000000002", "mo1")
                .expect("隔离读取")
                .is_none()
        );
        assert!(
            db.moment_page("acc0000000002", None, 10)
                .expect("隔离分页")
                .items
                .is_empty()
        );
    }

    #[test]
    fn moments_paginate_newest_first_and_update_keeps_id() {
        let mut db = memory_db();
        for index in 0..5 {
            db.moment_insert(&moment_input(
                "acc0000000001",
                &format!("动态 {index}"),
                AT_MS + index * 1_000,
            ))
            .expect("插入");
        }

        let page = db.moment_page("acc0000000001", None, 2).expect("第一页");
        assert_eq!(
            page.items.iter().map(|m| m.id.as_str()).collect::<Vec<_>>(),
            vec!["mo5", "mo4"]
        );
        assert!(page.has_more);
        let cursor = MomentCursor::decode(page.cursor.as_deref().expect("游标")).expect("解析游标");
        let page = db
            .moment_page("acc0000000001", Some(&cursor), 2)
            .expect("第二页");
        assert_eq!(
            page.items.iter().map(|m| m.id.as_str()).collect::<Vec<_>>(),
            vec!["mo3", "mo2"]
        );
        assert!(page.has_more);
        let cursor = MomentCursor::decode(page.cursor.as_deref().expect("游标")).expect("解析游标");
        let page = db
            .moment_page("acc0000000001", Some(&cursor), 2)
            .expect("第三页");
        assert_eq!(
            page.items.iter().map(|m| m.id.as_str()).collect::<Vec<_>>(),
            vec!["mo1"]
        );
        assert!(!page.has_more);

        // 编辑：id 不变、正文更新、他人账号不可改。
        let updated = db
            .moment_update("acc0000000001", "mo3", "动态 2（已编辑）", AT_MS + 60_000)
            .expect("编辑")
            .expect("存在");
        assert_eq!(updated.id, "mo3");
        assert_eq!(updated.text, "动态 2（已编辑）");
        assert!(
            db.moment_update("acc0000000001", "mo404", "x", AT_MS)
                .expect("不存在")
                .is_none()
        );
        assert!(
            db.moment_update("acc0000000002", "mo3", "x", AT_MS)
                .expect("他人账号")
                .is_none()
        );
        // 编辑后按 createdAt 排序位置不变（只改 updated_at）。
        let page = db
            .moment_page("acc0000000001", None, 10)
            .expect("编辑后列表");
        assert_eq!(
            page.items.iter().map(|m| m.id.as_str()).collect::<Vec<_>>(),
            vec!["mo5", "mo4", "mo3", "mo2", "mo1"]
        );
        assert_eq!(page.items[2].text, "动态 2（已编辑）");
    }

    #[test]
    fn moments_soft_delete_filters_and_is_idempotent() {
        let mut db = memory_db();
        db.moment_insert(&moment_input("acc0000000001", "一", AT_MS))
            .expect("一");
        db.moment_insert(&moment_input("acc0000000001", "二", AT_MS + 1))
            .expect("二");

        assert!(
            db.moment_soft_delete("acc0000000001", "mo2", AT_MS + 10)
                .expect("删除")
        );
        assert!(
            !db.moment_soft_delete("acc0000000001", "mo2", AT_MS + 10)
                .expect("重复删除")
        );
        assert!(
            !db.moment_soft_delete("acc0000000001", "mo404", AT_MS + 10)
                .expect("不存在")
        );
        assert!(
            db.moment_get("acc0000000001", "mo2")
                .expect("读取")
                .is_none()
        );
        assert!(
            db.moment_update("acc0000000001", "mo2", "已删不能改", AT_MS + 20)
                .expect("已删编辑")
                .is_none()
        );
        let page = db
            .moment_page("acc0000000001", None, 10)
            .expect("删除后列表");
        assert_eq!(
            page.items.iter().map(|m| m.id.as_str()).collect::<Vec<_>>(),
            vec!["mo1"]
        );
    }

    #[test]
    fn moments_persist_across_reopen_and_keep_attachments_json() {
        let dir = TempDbFile::new("reopen");
        let image = MessageAttachment {
            kind: AttachmentKind::Chat,
            id: "0123456789abcdef0123456789abcdef".to_owned(),
            name: "cover.png".to_owned(),
            size: 1024,
            mime: "image/png".to_owned(),
            duration_ms: None,
        };
        let mut input = moment_input("acc0000000001", "带附件的预留动态", AT_MS);
        input.attachments = vec![image.clone()];
        {
            let mut db = LocalDb::open(&dir.path).expect("打开磁盘库");
            db.moment_insert(&input).expect("插入");
            db.moment_insert(&moment_input("acc0000000001", "第二条", AT_MS + 1))
                .expect("插入");
            db.moment_soft_delete("acc0000000001", "mo2", AT_MS + 2)
                .expect("删除");
        }
        let db = LocalDb::open(&dir.path).expect("重启后打开");
        assert_eq!(db.schema_version(), SCHEMA_VERSION, "迁移只前进一步");
        let page = db
            .moment_page("acc0000000001", None, 10)
            .expect("重启后列表");
        assert_eq!(page.items.len(), 1, "重启保留且软删不复活");
        assert_eq!(page.items[0].id, "mo1");
        assert_eq!(page.items[0].attachments, vec![image]);
    }

    #[test]
    fn moments_reject_zero_limit_and_corrupt_attachments_json() {
        let mut db = memory_db();
        assert!(matches!(
            db.moment_page("acc0000000001", None, 0),
            Err(DbError::InvalidInput { .. })
        ));

        // 库内 JSON 损坏 → Corrupt（快照是本进程写进去的，解析失败视为库损坏）。
        db.write(|conn| {
            conn.execute(
                "INSERT INTO moments \
                 (account_id, moment_key, author_agent_id, text, attachments_json, \
                  created_at, updated_at, deleted_at) \
                 VALUES ('acc0000000001', 'mo9', NULL, 'x', 'not-json', 1, 1, NULL)",
                params![],
            )?;
            Ok(())
        })
        .expect("写入损坏行");
        assert!(matches!(
            db.moment_page("acc0000000001", None, 10),
            Err(DbError::Corrupt(_))
        ));
    }

    #[test]
    fn moment_store_port_is_shared_with_in_memory_impl() {
        // 端口语义一致：内存实现与 SQLite 适配器都可作为 `MomentStore` 使用。
        fn newest_id<S, E>(store: &mut S, account_id: &str) -> String
        where
            E: std::error::Error + Send + Sync + 'static,
            S: MomentStore<Error = E>,
        {
            let input = NewMoment {
                account_id: account_id.to_owned(),
                author_agent_id: None,
                text: "端口测试".to_owned(),
                attachments: Vec::new(),
                created_at: AT_MS,
                updated_at: AT_MS,
            };
            store.moment_insert(&input).expect("端口插入").id
        }

        let mut memory = InMemoryMomentStore::new();
        assert_eq!(newest_id(&mut memory, "acc0000000001"), "mo1");
        let mut db = memory_db();
        assert_eq!(newest_id(&mut db, "acc0000000001"), "mo1");
    }

    #[test]
    fn moments_migration_upgrades_v1_database_to_v2() {
        let dir = TempDbFile::new("upgrade");
        {
            let db = LocalDb::open(&dir.path).expect("建库");
            assert_eq!(db.schema_version(), SCHEMA_VERSION);
        }
        // 模拟 v1 库：删掉 moments 与 0002 迁移记录，把 user_version 降回 1。
        {
            let conn = rusqlite::Connection::open(&dir.path).expect("直连");
            conn.execute_batch(
                "DROP TABLE moments; \
                 DELETE FROM schema_migrations WHERE version = 2; \
                 DROP TABLE window_state; \
                 ALTER TABLE cursors DROP COLUMN synced_seq; \
                 DELETE FROM schema_migrations WHERE version = 3; \
                 DROP INDEX idx_msg_message_id_conv; \
                 ALTER TABLE messages DROP COLUMN reply_to_seq; \
                 ALTER TABLE outbox DROP COLUMN reply_to_seq; \
                 DELETE FROM schema_migrations WHERE version = 4; \
                 DELETE FROM schema_migrations WHERE version = 5; \
                 PRAGMA user_version = 1;",
            )
            .expect("降级到 v1");
        }
        let mut db = LocalDb::open(&dir.path).expect("v1 → v2 升级打开");
        assert_eq!(db.schema_version(), SCHEMA_VERSION);
        assert_eq!(db.schema_version(), 5);
        let moment = db
            .moment_insert(&moment_input("acc0000000001", "升级后可写", AT_MS))
            .expect("升级后插入");
        assert_eq!(moment.id, "mo1");
        assert_eq!(
            db.moment_page("acc0000000001", None, 10)
                .expect("升级后分页")
                .items
                .len(),
            1
        );
    }

    #[test]
    fn validate_moment_text_shared_helper_limits_chars() {
        validate_moment_text(&"字".repeat(MAX_MOMENT_TEXT_CHARS)).expect("上限内");
        assert!(validate_moment_text(&"字".repeat(MAX_MOMENT_TEXT_CHARS + 1)).is_err());
    }
}
