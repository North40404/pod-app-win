//! 下载管线：缓存命中 → 取字节 → 校验 → 原子落盘 → LRU 准入（core/02 §11）。
//!
//! # 边界
//!
//! - **网络实现留 TODO**：真实下载由宿主/后续 Batch 注入 [`BlobFetcher`]（`GET
//!   /attachments/{id}` 或 `/drive/files/{id}`，只认 `Authorization` 头、无 Range/206，
//!   草案 §9.1）；本模块只编排「获取 → 校验 → 落盘 → 缓存」的纯逻辑与 I/O；
//! - 失败分类（core/02 §11）：网络/5xx 重试 3 次（1s/4s/16s）、404 → `expired`、
//!   413/507 → 不重试、磁盘不足 → `disk_full`；重试与 HTTP 状态映射在调用方（未来
//!   `net` 层），本模块只返回可分类的 [`FileError`]；
//! - 校验 `Content-Length == files.size`；`sha256` 协议未定义，仅当服务端给出摘要时校验
//!   （不匹配删文件置 `failed`）。

use crate::protocol::types::AttachmentKind;

use super::FileError;
use super::cache::{CacheEntry, FileCache, LruFileCache};
use super::local::{BlobStore, CleanupReport, LocalBlob, LocalBlobStore};
use super::model::FileId;

/// 取字节的端口（网络实现由宿主注入；测试用内存替身）。
pub trait BlobFetcher {
    /// 取字节错误（任意可读错误；映射为 [`FileError::Fetch`]）。
    type Error: std::fmt::Display;

    /// 拉取整个文件字节（v4.0 无 Range，一次取完；草案 §9.1）。
    fn fetch(&self, file_id: &FileId) -> Result<FetchedBlob, Self::Error>;
}

/// 取回的字节 + 可选摘要（服务端给摘要时校验）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FetchedBlob {
    /// 文件字节。
    pub bytes: Vec<u8>,
    /// 服务端给出的 sha256（hex；协议未定义，可缺省）。
    pub sha256: Option<String>,
}

impl FetchedBlob {
    /// 仅字节（无摘要）。
    #[must_use]
    pub fn new(bytes: impl Into<Vec<u8>>) -> Self {
        Self {
            bytes: bytes.into(),
            sha256: None,
        }
    }
}

/// 一次下载请求（预期大小来自 `FileMeta.size`；摘要来自服务端响应头/元数据）。
#[derive(Debug, Clone)]
pub struct DownloadRequest<'a> {
    /// 协议文件 id。
    pub file_id: &'a FileId,
    /// `chat` / `drive`（决定缓存目录分桶）。
    pub kind: AttachmentKind,
    /// 预期字节数（`None`/0 = 不校验）。
    pub expected_size: Option<u64>,
    /// 预期 sha256（hex，大小写不敏感；`None` = 不校验）。
    pub sha256: Option<&'a str>,
}

impl<'a> DownloadRequest<'a> {
    /// 最小请求（不校验大小/摘要）。
    #[must_use]
    pub fn new(file_id: &'a FileId, kind: AttachmentKind) -> Self {
        Self {
            file_id,
            kind,
            expected_size: None,
            sha256: None,
        }
    }

    /// 要求校验字节数。
    #[must_use]
    pub fn with_expected_size(mut self, expected_size: u64) -> Self {
        self.expected_size = Some(expected_size);
        self
    }

    /// 要求校验 sha256。
    #[must_use]
    pub fn with_sha256(mut self, sha256: &'a str) -> Self {
        self.sha256 = Some(sha256);
        self
    }
}

/// 下载结果：落盘定位、缓存淘汰与清理统计（事件由宿主按此发 `TransferProgress`）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DownloadOutcome {
    /// 已落盘 blob。
    pub blob: LocalBlob,
    /// 是否直接命中本地缓存（未发起取字节）。
    pub from_cache: bool,
    /// 本次 LRU 淘汰的条目（字节已删除，库行需置 `missing`）。
    pub evicted: Vec<CacheEntry>,
    /// 淘汰字节的清理统计。
    pub cleanup: CleanupReport,
}

/// 下载一个文件到本地缓存（命中缓存直接返回；未命中走 [`BlobFetcher`]）。
///
/// 失败时**不保留**半成品：`store.write` 内部临时文件在错误时删除；缓存准入失败时删除
/// 刚写入的字节（避免孤儿占盘）。
pub fn download<F: BlobFetcher + ?Sized>(
    fetcher: &F,
    store: &mut LocalBlobStore,
    cache: &mut LruFileCache,
    request: &DownloadRequest<'_>,
    now_ms: i64,
) -> Result<DownloadOutcome, FileError> {
    // 1. 缓存命中：仍需确认字节在盘（可能被外部清理）。
    if let Some(entry) = cache.get(request.file_id) {
        if let Some(blob) = store.resolve(request.file_id)? {
            // 命中缓存：只刷新 LRU 时间；`entry` 仅用于确认缓存项存在。
            let pinned = entry.pinned;
            debug_assert!(blob.size == entry.size || pinned);
            cache.touch(request.file_id, now_ms);
            return Ok(DownloadOutcome {
                blob,
                from_cache: true,
                evicted: Vec::new(),
                cleanup: CleanupReport::default(),
            });
        }
        // 元信息在、字节没了：丢缓存项，走重下。
        let _ = cache.remove(request.file_id);
    }

    // 2. 取字节（网络实现留 TODO，见模块文档）。
    let fetched = fetcher
        .fetch(request.file_id)
        .map_err(|error| FileError::Fetch(error.to_string()))?;
    let size = fetched.bytes.len() as u64;

    // 3. 大小/摘要校验（core/02 §11）。
    if let Some(expected) = request.expected_size
        && expected != 0
        && expected != size
    {
        return Err(FileError::SizeMismatch {
            expected,
            actual: size,
        });
    }
    if let Some(expected) = request.sha256 {
        let actual = sha256_hex(&fetched.bytes);
        if !actual.eq_ignore_ascii_case(expected) {
            return Err(FileError::ChecksumMismatch);
        }
    }

    // 4. 原子落盘。
    let blob = store.write(&request.kind, request.file_id, &fetched.bytes, now_ms)?;

    // 5. LRU 准入；失败则删除刚写入的字节（不留孤儿）。
    let entry = CacheEntry {
        file_id: request.file_id.clone(),
        kind: request.kind.clone(),
        size: blob.size,
        pinned: false,
        last_used_at: now_ms,
    };
    let evicted = match cache.insert(entry) {
        Ok(evicted) => evicted,
        Err(error) => {
            let _ = store.remove(request.file_id);
            return Err(error.into());
        }
    };
    let cleanup = store.cleanup_evicted(&evicted)?;
    Ok(DownloadOutcome {
        blob,
        from_cache: false,
        evicted,
        cleanup,
    })
}

/// SHA-256 → 小写 hex（摘要校验用；不用于协议签名）。
#[must_use]
pub fn sha256_hex(bytes: &[u8]) -> String {
    let digest = crate::crypto::sha256(bytes);
    let mut text = String::with_capacity(64);
    for byte in digest {
        use std::fmt::Write as _;
        // `write!` 到 String 不会失败（容量已预留）。
        let _ = write!(text, "{byte:02x}");
    }
    text
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::files::cache::FileCache;
    use crate::files::local::CacheLayout;
    use std::path::PathBuf;
    use std::sync::atomic::{AtomicUsize, Ordering};

    struct MockFetcher {
        bytes: Vec<u8>,
        calls: AtomicUsize,
    }

    impl MockFetcher {
        fn new(bytes: impl Into<Vec<u8>>) -> Self {
            Self {
                bytes: bytes.into(),
                calls: AtomicUsize::new(0),
            }
        }

        fn calls(&self) -> usize {
            self.calls.load(Ordering::SeqCst)
        }
    }

    impl BlobFetcher for MockFetcher {
        type Error = String;

        fn fetch(&self, _file_id: &FileId) -> Result<FetchedBlob, String> {
            self.calls.fetch_add(1, Ordering::SeqCst);
            Ok(FetchedBlob::new(self.bytes.clone()))
        }
    }

    struct ErrorFetcher;

    impl BlobFetcher for ErrorFetcher {
        type Error = String;

        fn fetch(&self, _file_id: &FileId) -> Result<FetchedBlob, String> {
            Err("network down".to_owned())
        }
    }

    fn id(seed: u8) -> FileId {
        FileId::parse(format!("{seed:02x}").repeat(16)).expect("id")
    }

    fn unique_root(tag: &str) -> PathBuf {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |delta| delta.as_nanos());
        std::env::temp_dir().join(format!(
            "pod-core-download-{tag}-{}-{nanos}",
            std::process::id()
        ))
    }

    fn fixture(tag: &str, capacity: u64) -> (LocalBlobStore, LruFileCache, PathBuf) {
        let root = unique_root(tag);
        let layout = CacheLayout::new(root.join("files"), root.join("tmp"));
        (
            LocalBlobStore::new(layout),
            LruFileCache::new(capacity).expect("容量"),
            root,
        )
    }

    #[test]
    fn download_writes_cache_and_second_call_hits_cache() {
        let (mut store, mut cache, root) = fixture("hit", 1024);
        let file_id = id(0x11);
        let fetcher = MockFetcher::new(b"payload");
        let request = DownloadRequest::new(&file_id, AttachmentKind::Chat).with_expected_size(7);

        let outcome = download(
            &fetcher,
            &mut store,
            &mut cache,
            &request,
            1_766_580_000_000,
        )
        .expect("下载");
        assert!(!outcome.from_cache);
        assert_eq!(outcome.blob.size, 7);
        assert_eq!(outcome.evicted, Vec::new());
        assert_eq!(fetcher.calls(), 1);
        assert_eq!(cache.len(), 1);
        assert_eq!(
            store.read(&file_id).expect("读取").as_deref(),
            Some(&b"payload"[..])
        );

        let outcome = download(
            &fetcher,
            &mut store,
            &mut cache,
            &request,
            1_766_580_000_001,
        )
        .expect("命中");
        assert!(outcome.from_cache);
        assert_eq!(fetcher.calls(), 1, "命中缓存不应再取字节");

        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn download_rejects_size_and_checksum_mismatch() {
        let (mut store, mut cache, root) = fixture("validate", 1024);
        let file_id = id(0x22);
        let fetcher = MockFetcher::new(b"payload");

        let request = DownloadRequest::new(&file_id, AttachmentKind::Chat).with_expected_size(8);
        assert!(matches!(
            download(&fetcher, &mut store, &mut cache, &request, 1),
            Err(FileError::SizeMismatch {
                expected: 8,
                actual: 7
            })
        ));
        assert!(store.read(&file_id).expect("读取").is_none());

        let request = DownloadRequest::new(&file_id, AttachmentKind::Chat)
            .with_sha256("0000000000000000000000000000000000000000000000000000000000000000");
        assert!(matches!(
            download(&fetcher, &mut store, &mut cache, &request, 1),
            Err(FileError::ChecksumMismatch)
        ));

        // 正确摘要通过。
        let correct = sha256_hex(b"payload");
        let request = DownloadRequest::new(&file_id, AttachmentKind::Chat).with_sha256(&correct);
        let outcome = download(&fetcher, &mut store, &mut cache, &request, 1).expect("下载");
        assert!(!outcome.from_cache);

        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn download_maps_fetch_errors() {
        let (mut store, mut cache, root) = fixture("fetch-error", 1024);
        let file_id = id(0x33);
        let request = DownloadRequest::new(&file_id, AttachmentKind::Drive);
        let error = download(&ErrorFetcher, &mut store, &mut cache, &request, 1).expect_err("失败");
        assert!(matches!(error, FileError::Fetch(_)));
        assert!(cache.is_empty());
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn cache_hit_with_missing_bytes_refetches() {
        let (mut store, mut cache, root) = fixture("missing-bytes", 1024);
        let file_id = id(0x44);
        let fetcher = MockFetcher::new(b"abc");
        cache
            .insert(CacheEntry::new(file_id.clone(), AttachmentKind::Chat, 3, 1))
            .expect("预置缓存元信息");
        // 盘上没有字节 → 应重下而不是报错。
        let request = DownloadRequest::new(&file_id, AttachmentKind::Chat);
        let outcome = download(&fetcher, &mut store, &mut cache, &request, 2).expect("下载");
        assert!(!outcome.from_cache);
        assert_eq!(fetcher.calls(), 1);
        assert_eq!(cache.len(), 1);
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn eviction_removes_old_bytes_after_download() {
        let (mut store, mut cache, root) = fixture("evict", 10);
        let first = id(0x55);
        let second = id(0x66);
        let fetcher = MockFetcher::new(b"123456");
        let request = DownloadRequest::new(&first, AttachmentKind::Chat);
        let outcome = download(&fetcher, &mut store, &mut cache, &request, 1).expect("下载1");
        assert!(outcome.evicted.is_empty());
        let request = DownloadRequest::new(&second, AttachmentKind::Chat);
        let outcome = download(&fetcher, &mut store, &mut cache, &request, 2).expect("下载2");
        assert_eq!(outcome.evicted.len(), 1);
        assert_eq!(outcome.evicted[0].file_id, first);
        assert_eq!(outcome.cleanup.removed_files, 1);
        assert_eq!(outcome.cleanup.removed_bytes, 6);
        assert!(store.resolve(&first).expect("定位").is_none());
        assert!(store.resolve(&second).expect("定位").is_some());
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn sha256_hex_matches_known_vector() {
        assert_eq!(
            sha256_hex(b""),
            "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855"
        );
        assert_eq!(
            sha256_hex(b"abc"),
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
    }
}
