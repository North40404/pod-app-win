//! 宿主/进程辅助：HTTP 设置、本机数据目录、墙钟、缓存统计、资源管理器打开目录。
//!
//! 不出现 UI 绘制与事件接线；供 [`super::PodApp`] 与平台/worker 装配处共用。

use std::path::PathBuf;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use super::state::{DATA_DIR_ENV, HTTP_TIMEOUT_SECONDS};

/// HTTP 设置（单请求 8s 上限；总操作 10s 上限由 worker 负责）。
pub(super) fn http_settings() -> pod_core::config::HttpSettings {
    use pod_core::config::HttpSettings;
    HttpSettings {
        connect_timeout: Duration::from_secs(4),
        request_timeout: Some(Duration::from_secs(HTTP_TIMEOUT_SECONDS)),
        ..HttpSettings::default()
    }
}

/// 本机数据目录（宿主职责）：`POD_DATA_DIR` > `%LOCALAPPDATA%\Pod\data` > `./pod-data`。
///
/// 1.0.0「本地动态」需要重启保留，故落到本地磁盘；P2-C 起按
/// `sha256(serverOrigin + "\0" + accountId)` 分子目录仍是待办（core/02 §2.1）。
pub(super) fn local_data_dir() -> PathBuf {
    if let Some(raw) = std::env::var_os(DATA_DIR_ENV).filter(|value| !value.is_empty()) {
        return PathBuf::from(raw);
    }
    if let Some(local_app_data) = std::env::var_os("LOCALAPPDATA").filter(|value| !value.is_empty())
    {
        return PathBuf::from(local_app_data).join("Pod").join("data");
    }
    PathBuf::from("pod-data")
}

/// 本机墙钟毫秒（消息 `at`/动态 `createdAt`；不依赖系统时区）。
#[must_use]
pub fn wall_now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |delta| {
            i64::try_from(delta.as_millis()).unwrap_or(i64::MAX)
        })
}

/// 本地缓存统计（设置页「文件与缓存」；只读目录扫描，不跟随符号链接）。
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct CacheStats {
    /// 字节总数。
    pub bytes: u64,
    /// 文件数。
    pub files: u64,
}

impl CacheStats {
    /// 设置页显示文案（`12.3 MB / 45 个文件`；空缓存显示「空」）。
    #[must_use]
    pub fn label(&self) -> String {
        if self.files == 0 {
            return "空".to_owned();
        }
        let bytes = self.bytes as f64;
        let size = if bytes >= 1024.0 * 1024.0 {
            format!("{:.1} MB", bytes / 1024.0 / 1024.0)
        } else if bytes >= 1024.0 {
            format!("{:.1} KB", bytes / 1024.0)
        } else {
            format!("{} B", self.bytes)
        };
        format!("{size} · {} 个文件", self.files)
    }
}

/// 扫描目录统计缓存字节/文件数（目录不存在为全 0；不 panic）。
#[must_use]
pub fn cache_stats(root: &std::path::Path) -> CacheStats {
    fn walk(dir: &std::path::Path, stats: &mut CacheStats) {
        let Ok(entries) = std::fs::read_dir(dir) else {
            return;
        };
        for entry in entries.flatten() {
            let Ok(metadata) = entry.metadata() else {
                continue;
            };
            if metadata.is_dir() {
                walk(&entry.path(), stats);
            } else if metadata.is_file() {
                stats.bytes = stats.bytes.saturating_add(metadata.len());
                stats.files = stats.files.saturating_add(1);
            }
        }
    }
    let mut stats = CacheStats::default();
    walk(root, &mut stats);
    stats
}

/// 用系统文件管理器打开目录（Windows `explorer`；失败返回可读原因，不 panic）。
pub(super) fn open_in_file_explorer(path: &std::path::Path) -> Result<(), String> {
    #[cfg(windows)]
    {
        std::process::Command::new("explorer")
            .arg(path)
            .spawn()
            .map(|_| ())
            .map_err(|error| error.to_string())
    }
    #[cfg(not(windows))]
    {
        let opener = if cfg!(target_os = "macos") {
            "open"
        } else {
            "xdg-open"
        };
        std::process::Command::new(opener)
            .arg(path)
            .spawn()
            .map(|_| ())
            .map_err(|error| error.to_string())
    }
}
