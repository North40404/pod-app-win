//! 本地库 schema 与迁移（core/02 §2.3、§3）。
//!
//! 迁移用 `include_str!` 内嵌 `migrations/NNNN_<desc>.sql`：
//! 打开连接后**独占**逐版本执行（单事务/版本），同时写 `schema_migrations`
//! 与 `PRAGMA user_version`；只前进不后退，版本高于本客户端已知最大值时
//! 拒绝启动（`DbError::SchemaTooNew`）。

use rusqlite::{Connection, TransactionBehavior, params};

use crate::VERSION;

use super::DbError;
use super::now_ms;

/// 本客户端支持的最大 schema 版本。
pub(crate) const LATEST_SCHEMA_VERSION: u32 = 5;

/// 一个内嵌迁移版本。
pub(crate) struct Migration {
    /// 目标 `user_version`。
    pub version: u32,
    /// 该版本 DDL（幂等性由「只执行一次」保证，SQL 内不用 `IF NOT EXISTS`）。
    pub sql: &'static str,
}

/// 迁移清单（按 version 升序；新增版本只追加）。
pub(crate) const MIGRATIONS: &[Migration] = &[
    Migration {
        version: 1,
        sql: include_str!("migrations/0001_init.sql"),
    },
    Migration {
        // 本地动态（1.0.0「本地动态」；protocol/07 §5 的客户端预留表落地）。
        version: 2,
        sql: include_str!("migrations/0002_moments.sql"),
    },
    Migration {
        // 同步窗口 / warm-start 持久状态（task-4）：cursors.synced_seq + window_state。
        version: 3,
        sql: include_str!("migrations/0003_sync_window.sql"),
    },
    Migration {
        // H4 pinned 排序（2026-12-22）：无新列/无回填，仅按 canonical key 重建 idx_conv_order。
        version: 4,
        sql: include_str!("migrations/0004_conversation_pinned_order.sql"),
    },
    Migration {
        // v5 会话增强：reply_to_seq 双列 + idx_msg_message_id_conv 回填（best-effort）。
        version: 5,
        sql: include_str!("migrations/0005_message_reply_seq.sql"),
    },
];

/// 读取当前 `PRAGMA user_version`。
pub(crate) fn current_version(conn: &Connection) -> Result<u32, DbError> {
    let version: i64 = conn.pragma_query_value(None, "user_version", |row| row.get(0))?;
    u32::try_from(version).map_err(|_| DbError::Corrupt(format!("user_version 非法：{version}")))
}

/// 依次执行未应用的迁移，返回最终 `user_version`。
///
/// 调用方须持有**独占**连接（打开后、后台任务启动前，core/02 §2.2）。
pub(crate) fn migrate(conn: &mut Connection) -> Result<u32, DbError> {
    let current = current_version(conn)?;
    if current > LATEST_SCHEMA_VERSION {
        return Err(DbError::SchemaTooNew {
            found: current,
            supported: LATEST_SCHEMA_VERSION,
        });
    }
    for migration in MIGRATIONS.iter().filter(|item| item.version > current) {
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        tx.execute_batch(migration.sql)?;
        tx.pragma_update(None, "user_version", i64::from(migration.version))?;
        tx.execute(
            "INSERT OR REPLACE INTO schema_migrations (version, applied_at, app_version) \
             VALUES (?1, ?2, ?3)",
            params![i64::from(migration.version), now_ms(), VERSION],
        )?;
        tx.commit()?;
    }
    current_version(conn)
}
