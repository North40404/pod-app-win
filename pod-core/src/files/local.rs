//! 本地字节存储：`file_id → 缓存路径/blob` 映射、原子写入与清理（core/02 §2.1、§11）。
//!
//! # 目录布局（core/02 §2.1，冻结）
//!
//! ```text
//! <data_dir>/cache/files/<kind>/<aa>/<file_id>   # 已缓存字节；aa = file_id 前 2 字符分桶
//! <data_dir>/cache/tmp/<file_id>.<now>.part      # 下载中临时文件（失败/超时清理）
//! ```
//!
//! 下载管线（core/02 §11）：写 `cache/tmp/*.part` → 校验大小/摘要 → `rename` 到目标 →
//! 单事务更新 `files` 行（本模块只做字节与路径，SQL 归 `db`）。
//!
//! # 安全（core/02 §15）
//!
//! - 相对路径只接受 `kind/<aa>/<file_id>` 三段且各段**校验通过**；拒绝绝对路径、
//!   `..`、`.`、路径分隔符混入与符号链接跟随（只做普通文件 I/O，不解析链接目标）；
//! - 文件名永不参与磁盘路径（协议已冻结「文件名不参与磁盘路径」，草案 §9.1）。

use std::fs;
use std::path::{Component, Path, PathBuf};

use crate::config::CoreConfig;
use crate::protocol::types::AttachmentKind;

use super::FileError;
use super::cache::CacheEntry;
use super::model::{FileId, is_valid_file_id};

/// 缓存目录布局（根目录来自宿主注入的 [`CoreConfig`]，内核不猜平台路径）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CacheLayout {
    files_root: PathBuf,
    tmp_root: PathBuf,
}

impl CacheLayout {
    /// 以「字节缓存根 + 临时目录根」构造。
    #[must_use]
    pub fn new(files_root: impl Into<PathBuf>, tmp_root: impl Into<PathBuf>) -> Self {
        Self {
            files_root: files_root.into(),
            tmp_root: tmp_root.into(),
        }
    }

    /// 由内核配置派生（`<data_dir>/cache/files`、`<data_dir>/cache/tmp`）。
    #[must_use]
    pub fn from_config(config: &CoreConfig) -> Self {
        Self::new(config.files_cache_dir(), config.tmp_cache_dir())
    }

    /// 字节缓存根目录。
    #[must_use]
    pub fn files_root(&self) -> &Path {
        &self.files_root
    }

    /// 临时目录根。
    #[must_use]
    pub fn tmp_root(&self) -> &Path {
        &self.tmp_root
    }

    /// 文件相对路径（`<kind>/<aa>/<file_id>`，`aa` = file_id 前 2 字符）。
    #[must_use]
    pub fn relative_path(&self, kind: &AttachmentKind, file_id: &FileId) -> String {
        let kind = if kind.is_known() {
            kind.as_str()
        } else {
            // 容错枚举未知取值不落盘（db 层亦拒绝入库），统一按 chat 目录防御。
            AttachmentKind::Chat.as_str()
        };
        format!("{kind}/{}/{}", file_id.bucket(), file_id.as_str())
    }

    /// 文件绝对路径（仅拼接，不创建目录）。
    #[must_use]
    pub fn absolute_path(&self, kind: &AttachmentKind, file_id: &FileId) -> PathBuf {
        self.files_root
            .join(kind.as_str())
            .join(file_id.bucket())
            .join(file_id.as_str())
    }

    /// 校验并解析库内相对路径（`files.rel_path`），拒绝任何越界写法。
    pub fn resolve(&self, rel_path: &str) -> Result<PathBuf, FileError> {
        let mut parts = rel_path.split('/');
        let kind_raw = parts.next().ok_or(FileError::Layout("相对路径为空"))?;
        let bucket = parts.next().ok_or(FileError::Layout("缺少分桶目录"))?;
        let file_raw = parts.next().ok_or(FileError::Layout("缺少文件 id"))?;
        if parts.next().is_some() {
            return Err(FileError::Layout("相对路径层级过多"));
        }
        let kind = AttachmentKind::from_wire(kind_raw);
        if !kind.is_known() {
            return Err(FileError::Layout("kind 非法"));
        }
        if !is_valid_file_id(file_raw) {
            return Err(FileError::Layout("file_id 非法"));
        }
        if bucket.len() != 2 || &file_raw[..2] != bucket {
            return Err(FileError::Layout("分桶目录与 file_id 不一致"));
        }
        let path = self.files_root.join(kind_raw).join(bucket).join(file_raw);
        // 防御：普通相对路径且必须落在缓存根内（不跟随符号链接，不 canonicalize）。
        for component in Path::new(rel_path).components() {
            match component {
                Component::Normal(_) => {}
                _ => return Err(FileError::Layout("相对路径含非普通段")),
            }
        }
        if !path.starts_with(&self.files_root) {
            return Err(FileError::Layout("路径越出缓存根"));
        }
        Ok(path)
    }

    /// 临时文件路径（`<file_id>.<now>.part`，同一文件并发下载由上层按 file_id 去重）。
    #[must_use]
    pub fn tmp_path(&self, file_id: &FileId, now_ms: i64) -> PathBuf {
        self.tmp_root
            .join(format!("{}.{now_ms}.part", file_id.as_str()))
    }
}

/// 已落盘 blob 的定位结果（路径 + 大小，供 UI 只拿「路径 + mime」）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LocalBlob {
    /// 协议文件 id。
    pub file_id: FileId,
    /// 附件种类（决定目录）。
    pub kind: AttachmentKind,
    /// 相对缓存路径（写入 `files.rel_path`）。
    pub relative_path: String,
    /// 绝对路径（宿主/UI 读取用）。
    pub absolute_path: PathBuf,
    /// 字节数。
    pub size: u64,
}

/// 清理结果（启动/定时清扫与 LRU 淘汰共用）。
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct CleanupReport {
    /// 删除的文件数。
    pub removed_files: usize,
    /// 释放的字节数。
    pub removed_bytes: u64,
}

impl CleanupReport {
    /// 合并两次清理结果。
    #[must_use]
    pub fn merge(self, other: Self) -> Self {
        Self {
            removed_files: self.removed_files.saturating_add(other.removed_files),
            removed_bytes: self.removed_bytes.saturating_add(other.removed_bytes),
        }
    }

    /// 是否未删除任何文件。
    #[must_use]
    pub const fn is_empty(self) -> bool {
        self.removed_files == 0
    }
}

/// 本地字节存储接口（生产实现 [`LocalBlobStore`]；测试可注入内存/临时目录实现）。
pub trait BlobStore {
    /// 实现错误。
    type Error: std::error::Error + Send + Sync + 'static;

    /// 定位已缓存 blob（`chat`/`drive` 命名字空间互不共享，逐个尝试）；未缓存返回 `None`。
    fn resolve(&self, file_id: &FileId) -> Result<Option<LocalBlob>, Self::Error>;
    /// 原子写入 blob（临时文件 → rename），返回定位结果。
    fn write(
        &mut self,
        kind: &AttachmentKind,
        file_id: &FileId,
        bytes: &[u8],
        now_ms: i64,
    ) -> Result<LocalBlob, Self::Error>;
    /// 读取已缓存字节（不命中返回 `None`）。
    fn read(&self, file_id: &FileId) -> Result<Option<Vec<u8>>, Self::Error>;
    /// 删除已缓存字节；返回是否删除。
    fn remove(&mut self, file_id: &FileId) -> Result<bool, Self::Error>;
    /// 清理 `cache/tmp` 中早于 `max_age_ms` 的临时文件（启动/每小时清扫，core/02 §11）。
    fn cleanup_tmp(&mut self, max_age_ms: i64, now_ms: i64) -> Result<CleanupReport, Self::Error>;
    /// 删除一批被 LRU 淘汰条目的字节（只删字节，库行由调用方置 `missing`）。
    fn cleanup_evicted(&mut self, evicted: &[CacheEntry]) -> Result<CleanupReport, Self::Error>;
}

/// 基于宿主注入目录的本地字节存储（纯 `std::fs`，无 unsafe、无平台 API）。
#[derive(Debug, Clone)]
pub struct LocalBlobStore {
    layout: CacheLayout,
}

impl LocalBlobStore {
    /// 以缓存布局构造（不创建目录；写入时按需创建）。
    #[must_use]
    pub fn new(layout: CacheLayout) -> Self {
        Self { layout }
    }

    /// 由内核配置派生（`config.ensure_data_dirs()` 由宿主启动时调用）。
    #[must_use]
    pub fn from_config(config: &CoreConfig) -> Self {
        Self::new(CacheLayout::from_config(config))
    }

    /// 当前布局。
    #[must_use]
    pub fn layout(&self) -> &CacheLayout {
        &self.layout
    }

    fn locate(
        &self,
        kind: &AttachmentKind,
        file_id: &FileId,
    ) -> Result<Option<LocalBlob>, FileError> {
        if !kind.is_known() {
            return Err(FileError::InvalidAttachment("kind 为未知取值"));
        }
        let absolute_path = self.layout.absolute_path(kind, file_id);
        let metadata = match fs::metadata(&absolute_path) {
            Ok(metadata) => metadata,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(error) => return Err(FileError::Io(error.to_string())),
        };
        if !metadata.is_file() {
            return Err(FileError::Layout("缓存目标是目录/特殊文件"));
        }
        Ok(Some(LocalBlob {
            file_id: file_id.clone(),
            kind: kind.clone(),
            relative_path: self.layout.relative_path(kind, file_id),
            absolute_path,
            size: metadata.len(),
        }))
    }
}

impl BlobStore for LocalBlobStore {
    type Error = FileError;

    fn resolve(&self, file_id: &FileId) -> Result<Option<LocalBlob>, FileError> {
        for kind in [AttachmentKind::Chat, AttachmentKind::Drive] {
            if let Some(blob) = self.locate(&kind, file_id)? {
                return Ok(Some(blob));
            }
        }
        Ok(None)
    }

    fn write(
        &mut self,
        kind: &AttachmentKind,
        file_id: &FileId,
        bytes: &[u8],
        now_ms: i64,
    ) -> Result<LocalBlob, FileError> {
        if !kind.is_known() {
            return Err(FileError::InvalidAttachment("kind 为未知取值"));
        }
        let target = self.layout.absolute_path(kind, file_id);
        let parent = target.parent().ok_or(FileError::Layout("缓存目录缺失"))?;
        fs::create_dir_all(parent).map_err(|error| FileError::Io(error.to_string()))?;
        fs::create_dir_all(&self.layout.tmp_root)
            .map_err(|error| FileError::Io(error.to_string()))?;
        let tmp = self.layout.tmp_path(file_id, now_ms);
        fs::write(&tmp, bytes).map_err(|error| FileError::Io(error.to_string()))?;
        // Windows 上 rename 不覆盖已存在目标：先删旧文件（同 id 重下/更新）。
        if target.exists() {
            fs::remove_file(&target).map_err(|error| FileError::Io(error.to_string()))?;
        }
        fs::rename(&tmp, &target).map_err(|error| {
            // 失败时尽量不留半成品（`.part` 由启动清扫兜底）。
            let _ = fs::remove_file(&tmp);
            FileError::Io(error.to_string())
        })?;
        Ok(LocalBlob {
            file_id: file_id.clone(),
            kind: kind.clone(),
            relative_path: self.layout.relative_path(kind, file_id),
            absolute_path: target,
            size: bytes.len() as u64,
        })
    }

    fn read(&self, file_id: &FileId) -> Result<Option<Vec<u8>>, FileError> {
        let Some(blob) = self.resolve(file_id)? else {
            return Ok(None);
        };
        let bytes =
            fs::read(&blob.absolute_path).map_err(|error| FileError::Io(error.to_string()))?;
        Ok(Some(bytes))
    }

    fn remove(&mut self, file_id: &FileId) -> Result<bool, FileError> {
        let Some(blob) = self.resolve(file_id)? else {
            return Ok(false);
        };
        fs::remove_file(&blob.absolute_path).map_err(|error| FileError::Io(error.to_string()))?;
        Ok(true)
    }

    fn cleanup_tmp(&mut self, max_age_ms: i64, now_ms: i64) -> Result<CleanupReport, FileError> {
        let mut report = CleanupReport::default();
        let entries = match fs::read_dir(&self.layout.tmp_root) {
            Ok(entries) => entries,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(report),
            Err(error) => return Err(FileError::Io(error.to_string())),
        };
        for entry in entries {
            let entry = entry.map_err(|error| FileError::Io(error.to_string()))?;
            let path = entry.path();
            let metadata = match entry.metadata() {
                Ok(metadata) => metadata,
                Err(_) => continue, // 已被其它清理者删除。
            };
            if !metadata.is_file() {
                continue;
            }
            let modified_ms = metadata.modified().ok().and_then(system_time_ms);
            let too_old = modified_ms
                .is_none_or(|modified| now_ms.saturating_sub(modified) >= max_age_ms.max(0));
            if too_old {
                let size = metadata.len();
                if fs::remove_file(&path).is_ok() {
                    report.removed_files = report.removed_files.saturating_add(1);
                    report.removed_bytes = report.removed_bytes.saturating_add(size);
                }
            }
        }
        Ok(report)
    }

    fn cleanup_evicted(&mut self, evicted: &[CacheEntry]) -> Result<CleanupReport, FileError> {
        let mut report = CleanupReport::default();
        for entry in evicted {
            if self.remove(&entry.file_id)? {
                report.removed_files = report.removed_files.saturating_add(1);
                report.removed_bytes = report.removed_bytes.saturating_add(entry.size);
            }
        }
        Ok(report)
    }
}

/// `SystemTime → Unix 毫秒`（时钟回退/不可用返回 `None`）。
fn system_time_ms(time: std::time::SystemTime) -> Option<i64> {
    let millis = time.duration_since(std::time::UNIX_EPOCH).ok()?.as_millis();
    i64::try_from(millis).ok()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::files::model::FILE_ID_LEN;

    fn id(seed: u8) -> FileId {
        let raw = format!("{seed:02x}").repeat(16);
        FileId::parse(raw).expect("file id")
    }

    fn unique_dir(tag: &str) -> PathBuf {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |delta| delta.as_nanos());
        std::env::temp_dir().join(format!(
            "pod-core-files-{tag}-{}-{nanos}",
            std::process::id()
        ))
    }

    fn store(tag: &str) -> (LocalBlobStore, PathBuf) {
        let root = unique_dir(tag);
        let layout = CacheLayout::new(root.join("files"), root.join("tmp"));
        (LocalBlobStore::new(layout), root)
    }

    #[test]
    fn relative_path_and_resolve_are_strict() {
        let layout = CacheLayout::new("C:/data/cache/files", "C:/data/cache/tmp");
        let file_id = id(0xab);
        let rel = layout.relative_path(&AttachmentKind::Chat, &file_id);
        assert_eq!(rel, format!("chat/ab/{file_id}"));
        let resolved = layout.resolve(&rel).expect("解析");
        assert!(resolved.ends_with(format!("chat/ab/{file_id}")));
        assert!(
            layout
                .absolute_path(&AttachmentKind::Drive, &file_id)
                .ends_with(format!("drive/ab/{file_id}"))
        );

        for bad in [
            "/abs/ab/x".to_owned(),
            "chat/../x".to_owned(),
            "chat/ab".to_owned(),
            "chat/ab/x/extra".to_owned(),
            format!("chat/ab/{}", "Z".repeat(FILE_ID_LEN)),
            format!("chat/99/{}", id(0xab)),
            format!("other/ab/{}", id(0xab)),
        ] {
            assert!(layout.resolve(&bad).is_err(), "应拒绝 {bad:?}");
        }
    }

    #[test]
    fn write_resolve_read_remove_roundtrip() {
        let (mut store, root) = store("roundtrip");
        let file_id = id(0x01);
        let blob = store
            .write(&AttachmentKind::Chat, &file_id, b"hello", 1_766_580_000_000)
            .expect("写入");
        assert_eq!(blob.size, 5);
        assert_eq!(blob.relative_path, format!("chat/01/{file_id}"));
        assert!(blob.absolute_path.exists());
        assert_eq!(store.resolve(&file_id).expect("定位").as_ref(), Some(&blob));
        assert_eq!(
            store.read(&file_id).expect("读取").as_deref(),
            Some(&b"hello"[..])
        );
        assert!(store.remove(&file_id).expect("删除"));
        assert!(!store.remove(&file_id).expect("再删"));
        assert!(store.resolve(&file_id).expect("定位").is_none());
        assert!(store.read(&file_id).expect("读取").is_none());
        // 不同 kind 命名空间独立。
        assert!(
            store
                .locate(&AttachmentKind::Drive, &file_id)
                .expect("定位")
                .is_none()
        );

        // 清理测试目录（不污染系统临时目录）。
        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn cleanup_tmp_removes_stale_parts_only() {
        let (mut store, root) = store("cleanup");
        let tmp_root = root.join("tmp");
        fs::create_dir_all(&tmp_root).expect("临时目录");
        let stale = tmp_root.join("stale.part");
        let fresh = tmp_root.join("fresh.part");
        fs::write(&stale, b"0123456789").expect("写");
        fs::write(&fresh, b"x").expect("写");
        let now_ms = system_time_ms(std::time::SystemTime::now()).expect("当前时间");
        let report = store.cleanup_tmp(60_000, now_ms).expect("清理");
        // 刚写入的文件还在保留期内，不会被删。
        assert_eq!(report.removed_files, 0);
        assert!(stale.exists() && fresh.exists());

        // 用「年龄上限 0」模拟过期（任何文件都算旧）。
        let report = store.cleanup_tmp(0, now_ms).expect("清理");
        assert_eq!(report.removed_files, 2);
        assert_eq!(report.removed_bytes, 11);
        assert!(!stale.exists() && !fresh.exists());
        assert!(store.cleanup_tmp(0, 1).expect("空目录").is_empty());

        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn cleanup_evicted_deletes_bytes() {
        let (mut store, root) = store("evicted");
        let first = id(0x0a);
        let second = id(0x0b);
        store
            .write(&AttachmentKind::Chat, &first, b"aaaa", 1)
            .expect("写");
        store
            .write(&AttachmentKind::Drive, &second, b"bb", 2)
            .expect("写");
        let evicted = vec![
            CacheEntry::new(first.clone(), AttachmentKind::Chat, 4, 0),
            CacheEntry::new(second.clone(), AttachmentKind::Drive, 2, 0),
        ];
        let report = store.cleanup_evicted(&evicted).expect("清理");
        assert_eq!(report.removed_files, 2);
        assert_eq!(report.removed_bytes, 6);
        assert!(store.resolve(&first).expect("定位").is_none());
        assert!(store.resolve(&second).expect("定位").is_none());
        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn config_derived_layout_uses_standard_subdirs() {
        let config = CoreConfig::new(
            crate::config::ServerProfile::new("https://pod.example.com"),
            "D:/data/pod",
        );
        let layout = CacheLayout::from_config(&config);
        assert!(
            layout
                .files_root()
                .ends_with(Path::new("cache").join("files"))
        );
        assert!(layout.tmp_root().ends_with(Path::new("cache").join("tmp")));
    }
}
