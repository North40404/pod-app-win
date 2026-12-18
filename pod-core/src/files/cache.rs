//! 文件字节缓存：LRU 准入/淘汰决策与内存实现（core/02 §11、core/01 §6.6）。
//!
//! 纯决策 + 内存实现：**不做 I/O、不解码图片、不创建 blob URL**（core/01 §3）。
//! 生产由内核按本接口执行淘汰（删字节 + `files.state='missing'`），网络下载实现由
//! [`super::download`] 的 `BlobFetcher` 注入（网络实现留 TODO，core/02 §11）。
//!
//! 容量口径（core/02 §11）：`settings.cache_limit_bytes`（默认 1 GiB 或剩余磁盘 10%，
//! 取小），超限按 `last_used_at` LRU 淘汰到 80% 低水位；`pinned=1`（正在显示/播放）
//! **不淘汰**；淘汰只删字节，元信息保留以便重下。
//!
//! # LRU 语义
//!
//! - 命中即刷新 `last_used_at`（[`FileCache::touch`]）；
//! - 插入导致超容量时按 `(last_used_at, file_id)` 升序淘汰，直到不超容量（返回被淘汰项，
//!   由调用方删除磁盘字节并更新库状态）；
//! - 单文件超过总容量 / 非 pinned 空间不足 → 返回错误，**不做部分写入**。

use crate::protocol::types::AttachmentKind;

use super::FileError;
use super::model::FileId;

/// 一条缓存项（与 `db::files` 行的缓存列对应：`size`/`pinned`/`last_used_at`）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CacheEntry {
    /// 协议文件 id。
    pub file_id: FileId,
    /// `chat` / `drive`（决定缓存目录分桶）。
    pub kind: AttachmentKind,
    /// 字节数。
    pub size: u64,
    /// 正在显示/播放，禁止淘汰（core/02 §11）。
    pub pinned: bool,
    /// 最近使用时间（毫秒，LRU 依据）。
    pub last_used_at: i64,
}

impl CacheEntry {
    /// 构造缓存项（未 pin、使用时间由调用方给出）。
    #[must_use]
    pub fn new(file_id: FileId, kind: AttachmentKind, size: u64, last_used_at: i64) -> Self {
        Self {
            file_id,
            kind,
            size,
            pinned: false,
            last_used_at,
        }
    }
}

/// 缓存统计快照（诊断页/测试断言用；core/01 §9 诊断）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct CacheStats {
    /// 条目数。
    pub entries: usize,
    /// 已占用字节。
    pub bytes: u64,
    /// 容量上限。
    pub capacity_bytes: u64,
    /// 其中 pinned（不可淘汰）条目数。
    pub pinned_entries: usize,
}

/// 缓存准入/淘汰决策错误。
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum CacheError {
    /// 容量上限为 0（配置校验应已拒绝，防御）。
    #[error("文件缓存容量不能为 0")]
    ZeroCapacity,
    /// 单文件超过总容量，永远放不下。
    #[error("文件 {file_id} 大小 {size} 超过缓存容量 {capacity}")]
    EntryTooLarge {
        /// 文件 id。
        file_id: FileId,
        /// 文件字节数。
        size: u64,
        /// 容量上限。
        capacity: u64,
    },
    /// 淘汰全部可淘汰项后仍空间不足（pinned 占满）。
    #[error("缓存空间不足：需要淘汰 {needed} 字节，可淘汰仅 {available} 字节")]
    CapacityExhausted {
        /// 需要释放的字节数。
        needed: u64,
        /// 可释放的字节数。
        available: u64,
    },
}

/// 缓存准入/淘汰接口（生产实现可由内存 LRU 或库表派生；本模块提供 [`LruFileCache`]）。
pub trait FileCache {
    /// 实现错误。
    type Error: std::error::Error + Send + Sync + 'static;

    /// 插入/更新缓存项，返回本次被淘汰的项（调用方负责删字节 + 更新库状态）。
    fn insert(&mut self, entry: CacheEntry) -> Result<Vec<CacheEntry>, Self::Error>;
    /// 命中查询（不刷新使用时间；显示/播放时另调 `touch`）。
    fn get(&self, file_id: &FileId) -> Option<&CacheEntry>;
    /// 刷新最近使用时间；返回是否命中。
    fn touch(&mut self, file_id: &FileId, now_ms: i64) -> bool;
    /// 设置/解除 pin；返回是否命中。
    fn set_pinned(&mut self, file_id: &FileId, pinned: bool) -> bool;
    /// 移除缓存项（用户清理/文件失效）。
    fn remove(&mut self, file_id: &FileId) -> Option<CacheEntry>;
    /// 全量快照（按 `last_used_at` 升序，LRU 在前）。
    fn entries(&self) -> Vec<CacheEntry>;
    /// 统计。
    fn stats(&self) -> CacheStats;
    /// 纯决策：为容纳 `needed_bytes` 需要淘汰的项（不修改状态）。
    fn plan_eviction(&self, needed_bytes: u64) -> Vec<CacheEntry>;
}

/// 内存 LRU 缓存（单线程持有；锁/进程模型由宿主决定，core 不引入全局状态）。
#[derive(Debug, Clone)]
pub struct LruFileCache {
    capacity_bytes: u64,
    entries: Vec<CacheEntry>,
}

impl LruFileCache {
    /// 以字节容量构造（容量 0 返回 [`CacheError::ZeroCapacity`]）。
    pub fn new(capacity_bytes: u64) -> Result<Self, CacheError> {
        if capacity_bytes == 0 {
            return Err(CacheError::ZeroCapacity);
        }
        Ok(Self {
            capacity_bytes,
            entries: Vec::new(),
        })
    }

    /// 容量上限（字节）。
    #[must_use]
    pub const fn capacity_bytes(&self) -> u64 {
        self.capacity_bytes
    }

    /// 已占用字节。
    #[must_use]
    pub fn total_bytes(&self) -> u64 {
        self.entries.iter().map(|entry| entry.size).sum()
    }

    /// 是否为空。
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    /// 条目数。
    #[must_use]
    pub fn len(&self) -> usize {
        self.entries.len()
    }

    /// 可淘汰字节（非 pinned 条目合计）。
    #[must_use]
    pub fn evictable_bytes(&self) -> u64 {
        self.entries
            .iter()
            .filter(|entry| !entry.pinned)
            .map(|entry| entry.size)
            .sum()
    }

    fn position(&self, file_id: &FileId) -> Option<usize> {
        self.entries
            .iter()
            .position(|entry| &entry.file_id == file_id)
    }

    /// 按 LRU 升序给出可淘汰项（纯决策；跳过 pinned）。
    fn eviction_candidates(&self) -> Vec<&CacheEntry> {
        let mut candidates: Vec<&CacheEntry> =
            self.entries.iter().filter(|entry| !entry.pinned).collect();
        candidates.sort_by(|left, right| {
            (left.last_used_at, left.file_id.as_str())
                .cmp(&(right.last_used_at, right.file_id.as_str()))
        });
        candidates
    }
}

impl FileCache for LruFileCache {
    type Error = CacheError;

    fn insert(&mut self, entry: CacheEntry) -> Result<Vec<CacheEntry>, CacheError> {
        if entry.size > self.capacity_bytes {
            return Err(CacheError::EntryTooLarge {
                file_id: entry.file_id.clone(),
                size: entry.size,
                capacity: self.capacity_bytes,
            });
        }
        // 同 id 覆盖：先移除旧项（容量按新大小重新核算，不重复计费；旧字节由写入方
        // 直接覆盖目标文件，不算「淘汰」）。
        let mut replaced = Vec::new();
        if let Some(index) = self.position(&entry.file_id) {
            replaced.push(self.entries.remove(index));
        }
        let projected = self.total_bytes().saturating_add(entry.size);
        let needed = projected.saturating_sub(self.capacity_bytes);
        let mut evicted = Vec::new();
        if needed > 0 {
            let mut planned = Vec::new();
            let mut freed = 0_u64;
            for candidate in self.eviction_candidates() {
                if freed >= needed {
                    break;
                }
                freed = freed.saturating_add(candidate.size);
                planned.push(candidate.file_id.clone());
            }
            if freed < needed {
                // 淘汰全部可淘汰项仍不够（pinned 占满）：恢复被覆盖的旧项，保持状态一致。
                if let Some(previous) = replaced.pop() {
                    self.entries.push(previous);
                }
                return Err(CacheError::CapacityExhausted {
                    needed,
                    available: freed,
                });
            }
            for file_id in planned {
                if let Some(index) = self.position(&file_id) {
                    evicted.push(self.entries.remove(index));
                }
            }
        }
        self.entries.push(entry);
        Ok(evicted)
    }

    fn get(&self, file_id: &FileId) -> Option<&CacheEntry> {
        self.entries.iter().find(|entry| &entry.file_id == file_id)
    }

    fn touch(&mut self, file_id: &FileId, now_ms: i64) -> bool {
        if let Some(entry) = self
            .entries
            .iter_mut()
            .find(|entry| &entry.file_id == file_id)
        {
            entry.last_used_at = entry.last_used_at.max(now_ms);
            true
        } else {
            false
        }
    }

    fn set_pinned(&mut self, file_id: &FileId, pinned: bool) -> bool {
        if let Some(entry) = self
            .entries
            .iter_mut()
            .find(|entry| &entry.file_id == file_id)
        {
            entry.pinned = pinned;
            true
        } else {
            false
        }
    }

    fn remove(&mut self, file_id: &FileId) -> Option<CacheEntry> {
        let index = self.position(file_id)?;
        Some(self.entries.remove(index))
    }

    fn entries(&self) -> Vec<CacheEntry> {
        let mut entries = self.entries.clone();
        entries.sort_by(|left, right| {
            (left.last_used_at, left.file_id.as_str())
                .cmp(&(right.last_used_at, right.file_id.as_str()))
        });
        entries
    }

    fn stats(&self) -> CacheStats {
        CacheStats {
            entries: self.entries.len(),
            bytes: self.total_bytes(),
            capacity_bytes: self.capacity_bytes,
            pinned_entries: self.entries.iter().filter(|entry| entry.pinned).count(),
        }
    }

    fn plan_eviction(&self, needed_bytes: u64) -> Vec<CacheEntry> {
        let available = self.capacity_bytes.saturating_sub(self.total_bytes());
        if needed_bytes <= available {
            return Vec::new();
        }
        let to_free = needed_bytes - available;
        let mut planned = Vec::new();
        let mut freed = 0_u64;
        for candidate in self.eviction_candidates() {
            if freed >= to_free {
                break;
            }
            freed = freed.saturating_add(candidate.size);
            planned.push(candidate.clone());
        }
        planned
    }
}

/// 按 `FileError` 收敛缓存错误。
impl From<CacheError> for FileError {
    fn from(error: CacheError) -> Self {
        match error {
            CacheError::EntryTooLarge {
                file_id,
                size,
                capacity,
            } => Self::CacheEntryTooLarge {
                file_id,
                size,
                capacity,
            },
            other => Self::Cache(other),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn id(raw: &str) -> FileId {
        FileId::parse(format!("{raw:0>32}")).expect("id")
    }

    fn entry(raw: &str, size: u64, used_at: i64) -> CacheEntry {
        CacheEntry::new(id(raw), AttachmentKind::Chat, size, used_at)
    }

    #[test]
    fn insert_and_touch_keep_lru_order() {
        let mut cache = LruFileCache::new(100).expect("容量");
        assert!(cache.is_empty());
        assert!(cache.insert(entry("a", 10, 100)).expect("插入").is_empty());
        assert!(cache.insert(entry("b", 20, 200)).expect("插入").is_empty());
        assert!(cache.insert(entry("c", 30, 300)).expect("插入").is_empty());
        assert_eq!(cache.len(), 3);
        assert_eq!(cache.total_bytes(), 60);
        assert_eq!(cache.stats().entries, 3);

        // 命中不刷新顺序，touch 刷新。
        assert!(cache.get(&id("a")).is_some());
        assert!(cache.touch(&id("a"), 400));
        let order: Vec<String> = cache
            .entries()
            .iter()
            .map(|item| item.file_id.as_str().to_owned())
            .collect();
        assert_eq!(
            order,
            [id("b"), id("c"), id("a")]
                .iter()
                .map(|item| item.as_str().to_owned())
                .collect::<Vec<_>>()
        );
        assert!(!cache.touch(&id("dd"), 1));
        assert!(cache.remove(&id("b")).is_some());
        assert!(cache.remove(&id("b")).is_none());
        assert_eq!(cache.total_bytes(), 40);
    }

    #[test]
    fn insert_evicts_lru_until_fits() {
        let mut cache = LruFileCache::new(100).expect("容量");
        cache.insert(entry("a", 40, 100)).expect("插入");
        cache.insert(entry("b", 40, 200)).expect("插入");
        // 再插 30 → 需要腾 10 字节：淘汰最旧的 a。
        let evicted = cache.insert(entry("c", 30, 300)).expect("插入");
        assert_eq!(evicted.len(), 1);
        assert_eq!(evicted[0].file_id, id("a"));
        assert_eq!(cache.total_bytes(), 70);
        assert!(cache.get(&id("a")).is_none());
        assert!(cache.get(&id("c")).is_some());

        // 覆盖已有 id 不重复计费。
        let evicted = cache.insert(entry("c", 50, 400)).expect("覆盖");
        assert!(evicted.is_empty());
        assert_eq!(cache.total_bytes(), 90);
    }

    #[test]
    fn pinned_entries_are_never_evicted() {
        let mut cache = LruFileCache::new(100).expect("容量");
        cache.insert(entry("a", 60, 100)).expect("插入");
        cache.insert(entry("b", 30, 200)).expect("插入");
        assert!(cache.set_pinned(&id("a"), true));
        assert!(cache.set_pinned(&id("b"), true));
        // 需要 20 字节但没有可淘汰项（a/b 均 pinned）→ 拒绝且状态不变。
        let error = cache.insert(entry("c", 30, 300)).expect_err("应拒绝");
        assert!(matches!(
            error,
            CacheError::CapacityExhausted {
                needed: 20,
                available: 0
            }
        ));
        assert_eq!(cache.len(), 2);
        assert_eq!(cache.total_bytes(), 90);
        assert_eq!(cache.stats().pinned_entries, 2);
        assert_eq!(cache.evictable_bytes(), 0);
        // 解除 pin 后可正常淘汰。
        assert!(cache.set_pinned(&id("b"), false));
        let evicted = cache.insert(entry("c", 30, 300)).expect("插入");
        assert_eq!(evicted.len(), 1);
        assert_eq!(evicted[0].file_id, id("b"));
    }

    #[test]
    fn oversized_entry_and_zero_capacity_are_rejected() {
        assert!(matches!(
            LruFileCache::new(0),
            Err(CacheError::ZeroCapacity)
        ));
        let mut cache = LruFileCache::new(100).expect("容量");
        assert!(matches!(
            cache.insert(entry("a", 101, 0)),
            Err(CacheError::EntryTooLarge { .. })
        ));
        assert!(cache.is_empty());
    }

    #[test]
    fn plan_eviction_is_pure_decision() {
        let mut cache = LruFileCache::new(100).expect("容量");
        cache.insert(entry("a", 40, 100)).expect("插入");
        cache.insert(entry("b", 40, 200)).expect("插入");
        // 还有 20 字节空闲：需要 30 → 计划淘汰 1 个最旧项。
        let plan = cache.plan_eviction(30);
        assert_eq!(plan.len(), 1);
        assert_eq!(plan[0].file_id, id("a"));
        // 计划不改变状态。
        assert_eq!(cache.len(), 2);
        // 空闲足够时计划为空。
        assert!(cache.plan_eviction(10).is_empty());
    }
}
