//! 本地库错误（core/02 §2；公共错误模型见 `error.rs`）。
//!
//! `db` 只抛本枚举，由 [`crate::error::CoreError`] 的 `From` 实现收敛为
//! `CoreError::Storage`（`error.rs` 未改动，扩展在模块内完成）。

use crate::error::CoreError;

/// 本地 SQLite 存储错误。
///
/// 错误信息不含消息正文、附件名、token 等敏感数据（core/02 §15）。
#[derive(Debug, thiserror::Error)]
pub enum DbError {
    /// SQLite 驱动错误（含约束冲突、BUSY、损坏等）。
    #[error("SQLite 错误：{0}")]
    Sqlite(#[from] rusqlite::Error),
    /// 数据库文件所在目录/文件的 I/O 错误。
    #[error("数据库文件 I/O 错误：{0}")]
    Io(#[from] std::io::Error),
    /// `PRAGMA user_version` 高于本客户端已知最大值：拒绝启动（core/02 §2.3）。
    #[error("本地库 schema 版本 {found} 高于本客户端支持的 {supported}，请升级客户端")]
    SchemaTooNew {
        /// 库内 `user_version`。
        found: u32,
        /// 本客户端支持的最大版本。
        supported: u32,
    },
    /// 库文件损坏（`quick_check` 失败或内容不可解析）。
    #[error("本地库数据损坏：{0}")]
    Corrupt(String),
    /// 数据违反不变量（本地写入路径的防御性检查）。
    #[error("本地库数据违反不变量：{0}")]
    Invariant(String),
    /// 调用方传入非法参数。
    #[error("本地库输入非法（{field}）：{reason}")]
    InvalidInput {
        /// 字段名。
        field: &'static str,
        /// 原因。
        reason: &'static str,
    },
    /// 查询目标不存在。
    #[error("本地库中不存在：{entity}")]
    NotFound {
        /// 实体名（表/字段，不含用户数据）。
        entity: &'static str,
    },
}

impl DbError {
    /// 是否属于「库文件损坏」类错误（用于 [`super::LocalDb`] 的隔离重建）。
    #[must_use]
    pub fn is_corruption(&self) -> bool {
        match self {
            Self::Corrupt(_) => true,
            Self::Sqlite(err) => matches!(
                err,
                rusqlite::Error::SqliteFailure(inner, _)
                    if matches!(
                        inner.code,
                        rusqlite::ffi::ErrorCode::DatabaseCorrupt
                            | rusqlite::ffi::ErrorCode::NotADatabase
                    )
            ),
            _ => false,
        }
    }
}

impl From<DbError> for CoreError {
    fn from(error: DbError) -> Self {
        Self::Storage(error.to_string())
    }
}
