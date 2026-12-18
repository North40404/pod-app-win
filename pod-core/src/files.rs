//! 文件与附件（Batch 3）：附件快照、下载缓存、本地字节映射与清理（core/02 §11）。
//!
//! # 定位（core/01 §3）
//!
//! `files` 是**纯逻辑 + 本地 I/O** 层：附件元数据/快照校验、下载缓存准入与 LRU 淘汰决策、
//! `file_id → 本地路径/blob` 映射、临时文件/淘汰字节清理。**不做**图片解码/渲染（归 UI）、
//! 不创建 `blob:` URL、不发网络请求（真实下载由宿主注入 [`download::BlobFetcher`]）。
//!
//! 依赖方向：`files → db`（文件元数据行 `FileRecord`）`→ messages → protocol`；
//! 网络实现（`net`）不在 P1 Rust crate 内。
//!
//! # 目录与缓存（core/02 §2.1、§11，冻结）
//!
//! ```text
//! <data_dir>/cache/files/<kind>/<aa>/<file_id>   # 已缓存字节；aa = file_id 前 2 字符
//! <data_dir>/cache/tmp/<file_id>.<now>.part      # 下载中（启动/每小时清扫）
//! ```
//!
//! - 容量 `settings.cache_limit_bytes`（默认 1 GiB 或剩余磁盘 10%，取小）；超限按
//!   `last_used_at` LRU 淘汰到 80% 低水位；`pinned`（显示/播放中）不淘汰；
//!   淘汰只删字节，`files` 行置 `missing` 保留元信息以便重下；
//! - 下载写 `.part` → 校验 `Content-Length == files.size`（`sha256` 仅在服务端给摘要时
//!   校验）→ `rename` 到目标 → 单事务更新 `files` 行；**无 Range/206/断点续传**；
//! - 临时目录上限 200 MiB（[`TMP_CACHE_MAX_BYTES`]），启动与每小时清扫。
//!
//! # 子模块
//!
//! - [`model`]：`FileId`、`AttachmentSnapshot`（已校验的 `MessageAttachment`）、`FileMeta`；
//! - [`cache`]：`FileCache` trait + `LruFileCache`（内存 LRU，返回淘汰项）；
//! - [`local`]：`CacheLayout`（相对/绝对路径、越界拒绝）、`BlobStore` trait + `LocalBlobStore`
//!   原子写/读/删/临时文件清扫；
//! - [`download`]：`BlobFetcher` 端口 + `DownloadRequest`/`download` 编排与校验。

pub mod cache;
pub mod download;
pub mod local;
pub mod model;

use crate::error::CoreError;

pub use crate::protocol::MAX_ATTACHMENTS_PER_MESSAGE;
pub use crate::protocol::types::MessageAttachment;
pub use cache::{CacheEntry, CacheError, CacheStats, FileCache, LruFileCache};
pub use download::{
    BlobFetcher, DownloadOutcome, DownloadRequest, FetchedBlob, download, sha256_hex,
};
pub use local::{BlobStore, CacheLayout, CleanupReport, LocalBlob, LocalBlobStore};
pub use model::{
    AttachmentSnapshot, FILE_ID_LEN, FileId, FileMeta, MAX_FILE_NAME_CHARS, is_valid_file_id,
};

/// 下载缓存默认字节预算（256 MiB；与 [`crate::config::DEFAULT_FILE_CACHE_BYTES`] 一致）。
pub const DEFAULT_CACHE_BYTES: u64 = crate::config::DEFAULT_FILE_CACHE_BYTES;

/// 淘汰目标低水位（百分比：超限后淘汰到容量的 80%，core/02 §11）。
pub const CACHE_LOW_WATERMARK_PERCENT: u8 = 80;

/// `cache/tmp` 目录字节上限（200 MiB，core/02 §11）。
pub const TMP_CACHE_MAX_BYTES: u64 = 200 * 1024 * 1024;

/// 判断临时目录是否需要清扫（超过上限；启动与每小时定时清扫另有时间阈值）。
#[must_use]
pub const fn tmp_cleanup_needed(current_bytes: u64) -> bool {
    current_bytes > TMP_CACHE_MAX_BYTES
}

/// 按低水位计算淘汰目标字节数（`None` = 当前占用未超容量，无需淘汰）。
#[must_use]
pub fn eviction_target(total_bytes: u64, capacity_bytes: u64) -> Option<u64> {
    if total_bytes <= capacity_bytes {
        return None;
    }
    let watermark = capacity_bytes.saturating_mul(u64::from(CACHE_LOW_WATERMARK_PERCENT)) / 100;
    Some(total_bytes.saturating_sub(watermark))
}

/// 文件/附件层错误（不依赖 UI，不包含用户路径/文件名等敏感数据）。
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum FileError {
    /// 文件 id 非法（冻结格式 `^[0-9a-f]{32}$`，草案 §9.1）。
    #[error("文件 id 非法（应为 32 位小写 hex）")]
    InvalidFileId,
    /// 附件字段非法（id/size/duration/文件名/数量）。
    #[error("附件字段非法：{0}")]
    InvalidAttachment(&'static str),
    /// 缓存路径/布局非法（越界、层级不符、kind 未知）。
    #[error("缓存路径非法：{0}")]
    Layout(&'static str),
    /// 本地文件 I/O 错误（只保留可读文本，不含完整用户路径）。
    #[error("文件 I/O 错误：{0}")]
    Io(String),
    /// 缓存准入/淘汰错误（容量或 pinned 占满）。
    #[error("缓存错误：{0}")]
    Cache(CacheError),
    /// 单文件超过缓存容量。
    #[error("文件 {file_id} 大小 {size} 超过缓存容量 {capacity}")]
    CacheEntryTooLarge {
        /// 文件 id。
        file_id: FileId,
        /// 文件字节数。
        size: u64,
        /// 容量上限。
        capacity: u64,
    },
    /// 取字节失败（网络实现错误文本；不含 token）。
    #[error("下载失败：{0}")]
    Fetch(String),
    /// 字节数与元数据不一致（`Content-Length == files.size` 校验，core/02 §11）。
    #[error("文件大小不一致：期望 {expected}，实际 {actual}")]
    SizeMismatch {
        /// 期望字节数。
        expected: u64,
        /// 实际字节数。
        actual: u64,
    },
    /// 摘要不一致（服务端给 sha256 时校验，core/02 §11）。
    #[error("文件摘要不一致")]
    ChecksumMismatch,
}

impl From<FileError> for CoreError {
    fn from(error: FileError) -> Self {
        Self::Storage(error.to_string())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn eviction_target_uses_low_watermark() {
        assert_eq!(eviction_target(100, 100), None);
        assert_eq!(eviction_target(50, 100), None);
        // 200/100 超限：淘汰到 80（80% 低水位）。
        assert_eq!(eviction_target(200, 100), Some(120));
        // 恰好超 1 字节：只按水位差算。
        assert_eq!(eviction_target(101, 100), Some(21));
    }

    #[test]
    fn tmp_cleanup_threshold_is_200_mib() {
        assert_eq!(TMP_CACHE_MAX_BYTES, 200 * 1024 * 1024);
        assert!(!tmp_cleanup_needed(TMP_CACHE_MAX_BYTES));
        assert!(tmp_cleanup_needed(TMP_CACHE_MAX_BYTES + 1));
    }

    #[test]
    fn default_budget_matches_config() {
        assert_eq!(DEFAULT_CACHE_BYTES, 256 * 1024 * 1024);
        assert_eq!(
            DEFAULT_CACHE_BYTES,
            crate::config::CacheBudgets::default().file_cache_bytes
        );
    }
}
