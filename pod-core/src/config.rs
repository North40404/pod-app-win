//! 内核配置与启动校验（core/01 §10）。
//!
//! `CoreConfig` 由宿主在启动时构造并传入：内核**不读平台环境变量、不猜数据目录**
//! （桌面用 `dirs`、Android 用 `Context.filesDir`，测试传 `tempfile` 目录）。
//! 需要重启生效的字段在文档中显式标注。

use std::path::{Path, PathBuf};
use std::time::Duration;

/// 默认工作线程数策略：`mo` = `min(4, cores)`（core/01 §5）。
pub const DEFAULT_WORKER_THREADS_CAP: usize = 4;
/// Android 建议工作线程数（core/01 §5）。
pub const ANDROID_WORKER_THREADS: usize = 2;
/// SQLite `busy_timeout` 默认值（毫秒）。
pub const DEFAULT_DB_BUSY_TIMEOUT_MS: u64 = 5_000;
/// 账号库文件名（core/02 §2.1：`accounts/<hash>/profile.db`）。
pub const DB_FILE_NAME: &str = "profile.db";
/// 默认日志过滤（内核只用 `tracing` 门面，subscriber 由宿主安装）。
pub const DEFAULT_LOG_FILTER: &str = "info";
/// 默认消息窗口条数（最近 N 条常驻内存，core/02 §4.5）。
pub const DEFAULT_MESSAGE_WINDOW: usize = 500;
/// 默认文件缓存预算（256 MiB）。
pub const DEFAULT_FILE_CACHE_BYTES: u64 = 256 * 1024 * 1024;
/// 默认下载并发（core/02 §11）。
pub const DEFAULT_DOWNLOAD_CONCURRENCY: u32 = 3;
/// 默认连接超时（core/02 §6.1：连接超时 10s、SSE 无总超时）。
pub const DEFAULT_CONNECT_TIMEOUT: Duration = Duration::from_secs(10);
/// 默认普通请求总超时（SSE 不使用该值）。
pub const DEFAULT_REQUEST_TIMEOUT: Duration = Duration::from_secs(30);
/// 默认退避起始间隔（core/02 §6.4：1s→2s→4s→…→30s）。
pub const DEFAULT_RETRY_BASE_DELAY: Duration = Duration::from_secs(1);
/// 默认退避上限（core/02 §6.4）。
pub const DEFAULT_RETRY_MAX_DELAY: Duration = Duration::from_secs(30);
/// 默认最大重试次数（普通请求；SSE 由监督器长期退避）。
pub const DEFAULT_MAX_RETRIES: u32 = 5;

/// TLS 策略（core/02 §6.1：优先平台校验，回退内置根证书）。
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum TlsPolicy {
    /// 使用平台证书校验（`rustls-platform-verifier`，推荐）。
    #[default]
    PlatformVerifier,
    /// 仅使用内置根证书（`webpki-roots`；无平台接入时的回退方案）。
    WebPkiRoots,
}

/// 服务器档案（一个 `(server, account)` 对应一个账号库，core/01 §10）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ServerProfile {
    /// 服务端 base URL，如 `https://pod.example.com`（末尾不带 `/` 也可）。
    pub base_url: String,
    /// TLS 策略。
    pub tls_policy: TlsPolicy,
}

impl ServerProfile {
    /// 构造服务器档案（`tls_policy` 取默认平台校验）。
    #[must_use]
    pub fn new(base_url: impl Into<String>) -> Self {
        Self {
            base_url: base_url.into(),
            tls_policy: TlsPolicy::default(),
        }
    }
}

/// 缓存预算（core/01 §10：消息窗口条数 / 文件缓存字节 / 下载并发）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CacheBudgets {
    /// 每会话常驻消息窗口条数。
    pub message_window: usize,
    /// 文件缓存字节上限（LRU 淘汰）。
    pub file_cache_bytes: u64,
    /// 下载并发上限。
    pub download_concurrency: u32,
}

impl Default for CacheBudgets {
    fn default() -> Self {
        Self {
            message_window: DEFAULT_MESSAGE_WINDOW,
            file_cache_bytes: DEFAULT_FILE_CACHE_BYTES,
            download_concurrency: DEFAULT_DOWNLOAD_CONCURRENCY,
        }
    }
}

/// HTTP 客户端设置（core/02 §6.1；实现由 Batch 2 的 `net` 使用）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct HttpSettings {
    /// 连接超时。
    pub connect_timeout: Duration,
    /// 普通请求总超时（`None` = 不设总超时；SSE 恒不设）。
    pub request_timeout: Option<Duration>,
    /// 最大重试次数（幂等请求）。
    pub max_retries: u32,
    /// 指数退避起始间隔。
    pub retry_base_delay: Duration,
    /// 指数退避上限。
    pub retry_max_delay: Duration,
}

impl Default for HttpSettings {
    fn default() -> Self {
        Self {
            connect_timeout: DEFAULT_CONNECT_TIMEOUT,
            request_timeout: Some(DEFAULT_REQUEST_TIMEOUT),
            max_retries: DEFAULT_MAX_RETRIES,
            retry_base_delay: DEFAULT_RETRY_BASE_DELAY,
            retry_max_delay: DEFAULT_RETRY_MAX_DELAY,
        }
    }
}

/// 内核启动配置（宿主注入，core/01 §10）。
///
/// 需重启生效：`server`、`data_dir`、`worker_threads`、`db_busy_timeout_ms`、`http`；
/// 可热更：缓存预算（`Command::UpdateSettings`，Batch 2）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CoreConfig {
    /// 服务器档案。
    pub server: ServerProfile,
    /// 数据目录（宿主注入；安装级 `app.db` 与账号级库都落在这里）。
    pub data_dir: PathBuf,
    /// 工作线程数；`None` = 默认 `min(4, cores)`（Android 建议 2）。
    pub worker_threads: Option<usize>,
    /// SQLite `busy_timeout`（毫秒）。
    pub db_busy_timeout_ms: u64,
    /// 日志过滤表达式（交给宿主的 `tracing` subscriber）。
    pub log_filter: String,
    /// 缓存预算。
    pub cache: CacheBudgets,
    /// HTTP 设置。
    pub http: HttpSettings,
}

impl CoreConfig {
    /// 构造配置（其余字段取默认值）。
    #[must_use]
    pub fn new(server: ServerProfile, data_dir: impl Into<PathBuf>) -> Self {
        Self {
            server,
            data_dir: data_dir.into(),
            worker_threads: None,
            db_busy_timeout_ms: DEFAULT_DB_BUSY_TIMEOUT_MS,
            log_filter: DEFAULT_LOG_FILTER.to_owned(),
            cache: CacheBudgets::default(),
            http: HttpSettings::default(),
        }
    }

    /// 启动前校验（返回可读的 `ConfigError`，由宿主决定提示方式）。
    pub fn validate(&self) -> Result<(), ConfigError> {
        let base_url = self.server.base_url.trim();
        if base_url.is_empty() {
            return Err(ConfigError::EmptyBaseUrl);
        }
        if !(base_url.starts_with("http://") || base_url.starts_with("https://")) {
            return Err(ConfigError::BaseUrlScheme(base_url.to_owned()));
        }
        if self.data_dir.as_os_str().is_empty() {
            return Err(ConfigError::EmptyDataDir);
        }
        if self.worker_threads == Some(0) {
            return Err(ConfigError::InvalidWorkerThreads);
        }
        if self.db_busy_timeout_ms == 0 {
            return Err(ConfigError::InvalidDbBusyTimeout);
        }
        if self.cache.message_window == 0 {
            return Err(ConfigError::InvalidCacheBudget("message_window"));
        }
        if self.cache.file_cache_bytes == 0 {
            return Err(ConfigError::InvalidCacheBudget("file_cache_bytes"));
        }
        if self.cache.download_concurrency == 0 {
            return Err(ConfigError::InvalidCacheBudget("download_concurrency"));
        }
        if self.http.connect_timeout.is_zero() {
            return Err(ConfigError::InvalidHttpSettings("connect_timeout"));
        }
        if self.http.max_retries == 0 {
            return Err(ConfigError::InvalidHttpSettings("max_retries"));
        }
        if self.http.retry_base_delay.is_zero()
            || self.http.retry_max_delay < self.http.retry_base_delay
        {
            return Err(ConfigError::InvalidHttpSettings("retry_delay"));
        }
        Ok(())
    }

    /// 数据目录是否存在（启动期检查；不存在由宿主创建或报错）。
    #[must_use]
    pub fn data_dir_exists(&self) -> bool {
        self.data_dir.is_dir()
    }

    /// 账号库根目录：`<data_dir>/accounts`（core/02 §2.1：按账号哈希分子目录）。
    #[must_use]
    pub fn accounts_dir(&self) -> PathBuf {
        self.data_dir.join("accounts")
    }

    /// 指定账号库目录下的库文件：`<data_dir>/accounts/<account_dir>/profile.db`。
    ///
    /// `account_dir` 是账号的**不透明子目录名**（由宿主按
    /// `sha256(serverOrigin + "\0" + accountId)` 生成，禁止直接拼账号明文；
    /// core/02 §2.1）。本方法不创建目录，打开库时由 `db` 层创建。
    #[must_use]
    pub fn account_db_path(&self, account_dir: impl AsRef<Path>) -> PathBuf {
        self.accounts_dir().join(account_dir).join(DB_FILE_NAME)
    }

    /// 单账号（R1 只启用一个）默认库路径：`<data_dir>/profile.db`。
    #[must_use]
    pub fn profile_db_path(&self) -> PathBuf {
        self.data_dir.join(DB_FILE_NAME)
    }

    /// 文件字节缓存目录：`<data_dir>/cache/files`（core/02 §2.1、§11）。
    #[must_use]
    pub fn files_cache_dir(&self) -> PathBuf {
        self.data_dir.join("cache").join("files")
    }

    /// 下载/上传临时目录：`<data_dir>/cache/tmp`（core/02 §2.1、§11）。
    #[must_use]
    pub fn tmp_cache_dir(&self) -> PathBuf {
        self.data_dir.join("cache").join("tmp")
    }

    /// 创建数据目录骨架（幂等）：`data_dir`、`accounts/`、`cache/files/`、`cache/tmp/`。
    ///
    /// 宿主启动时调用；内核不猜平台路径（`data_dir` 由宿主注入）。
    pub fn ensure_data_dirs(&self) -> std::io::Result<()> {
        std::fs::create_dir_all(&self.data_dir)?;
        std::fs::create_dir_all(self.accounts_dir())?;
        std::fs::create_dir_all(self.files_cache_dir())?;
        std::fs::create_dir_all(self.tmp_cache_dir())?;
        Ok(())
    }
}

/// 配置校验错误（启动期，非致命流程错误）。
#[derive(Debug, thiserror::Error)]
pub enum ConfigError {
    /// `base_url` 为空。
    #[error("server.base_url 不能为空")]
    EmptyBaseUrl,
    /// `base_url` 协议不支持（只允许 http/https）。
    #[error("server.base_url 必须以 http:// 或 https:// 开头：{0}")]
    BaseUrlScheme(String),
    /// 数据目录为空。
    #[error("data_dir 不能为空（由宿主注入，内核不猜平台路径）")]
    EmptyDataDir,
    /// 工作线程数为 0。
    #[error("worker_threads 不能为 0（None = 默认 min(4, cores)）")]
    InvalidWorkerThreads,
    /// `busy_timeout` 为 0。
    #[error("db_busy_timeout_ms 不能为 0")]
    InvalidDbBusyTimeout,
    /// 缓存预算字段非法。
    #[error("缓存预算字段 {0} 不能为 0")]
    InvalidCacheBudget(&'static str),
    /// HTTP 设置字段非法。
    #[error("HTTP 设置字段 {0} 非法")]
    InvalidHttpSettings(&'static str),
}
