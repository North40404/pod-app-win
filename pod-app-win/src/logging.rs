//! 运行日志落盘（P2-G 诊断包）：`%LOCALAPPDATA%\Pod\rust\app.log`，失败回退
//! `%TEMP%\Pod\rust\app.log`；单文件上限 2 MiB 轮转 `.1`；行格式
//! `时间 [级别] 模块: 消息`（UTC，ISO 8601）。
//!
//! 为什么需要它（`desktop/01` §2.8「平台失败必须可观测」）：Release 版是
//! `windows_subsystem = "windows"`（不弹控制台），普通双击从资源管理器启动时 stderr 无处可看；
//! 托盘/单实例/通知/关窗卡死这类问题只能靠落盘日志定位。约束：
//!
//! - 只依赖 `std`（不新增依赖）与 crate 级 `#![forbid(unsafe_code)]`：时间戳用
//!   「Unix 毫秒 → 公历」纯算法，不调用 Win32 本地时区 API（因此日志时间为 **UTC**，带 `Z` 后缀）；
//! - 全局单例 sink（[`init`] 幂等）；写盘失败不 panic：
//!   退化为 stderr，并置 `stderr_forced`；
//! - 安装 panic hook：panic 信息 + `std::backtrace::Backtrace` 一并写日志（无控制台时仍可诊断）；
//! - `POD_LOG_STDERR=1` 时每条日志**同时**写 stderr（开发/自动化冒烟用）；
//! - 受限环境（沙箱/只读用户目录）回退 `%TEMP%\Pod\rust`，与平台状态目录的回退根一致
//!   （[`crate::platform`] 的 `paths::temp_fallback_state_dir`，同一用户多次启动路径稳定）。
//!
//! 用法：`main` 第一行 [`init`]；后续用 `crate::info!` / `crate::warn!` / `crate::error!`
//! （`#[macro_export]` 挂在 crate root；自动带调用点模块名）或 [`record`]。
//! 平台模块经 `platform::log_warn/log_info` 转发。
//!
//! 诊断开关：`POD_LOG_STDERR=1`（同时写 stderr）、`POD_STATE_DIR=<目录>`（日志与平台状态一起
//! 重定向，便于沙箱/CI）、`POD_CONSOLE=1`（本 crate 不使用 unsafe `AttachConsole`，只保留日志 +
//! stderr 开关，见 `main.rs`）。

use std::fs::{File, OpenOptions};
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Mutex, OnceLock};
use std::time::{SystemTime, UNIX_EPOCH};

/// 日志文件名（`<状态目录>/app.log`）。
pub const LOG_FILE_NAME: &str = "app.log";
/// 轮转后缀：`app.log` → `app.log.1`（只保留一代，覆盖旧文件）。
pub const ROTATED_SUFFIX: &str = ".1";
/// 单文件上限：2 MiB（超过即轮转）。
pub const MAX_LOG_BYTES: u64 = 2 * 1024 * 1024;
/// 单条消息上限：16 KiB（panic backtrace 可能很长，避免一条日志撑爆上限）。
pub const MAX_MESSAGE_BYTES: usize = 16 * 1024;
/// `POD_LOG_STDERR=1`：日志同时写 stderr。
pub const STDERR_ENV: &str = "POD_LOG_STDERR";
/// `POD_CONSOLE=1`：请求控制台输出（本 crate 无 unsafe，只保留日志）。
pub const CONSOLE_ENV: &str = "POD_CONSOLE";
/// `POD_STATE_DIR=<目录>`：日志与平台状态根目录一起重定向（沙箱/CI）。
pub const STATE_DIR_ENV: &str = "POD_STATE_DIR";

/// 应用目录名（与 `platform::paths::APP_DIR_NAME` 一致）。
const APP_DIR_NAME: &str = "Pod";
/// Rust 桌面端子目录（与 `platform::paths::RUST_SUBDIR` 一致）。
const RUST_SUBDIR: &str = "rust";

/// 日志级别（行格式里的 `[级别]`）。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Level {
    /// 正常流程/诊断信息。
    Info,
    /// 降级/可恢复失败（平台能力不可用等）。
    Warn,
    /// 需要排查的错误（panic、关键能力失败）。
    Error,
}

impl Level {
    /// 行内级别标签。
    #[must_use]
    pub const fn label(self) -> &'static str {
        match self {
            Self::Info => "INFO",
            Self::Warn => "WARN",
            Self::Error => "ERROR",
        }
    }
}

/// [`init`] 结果（诊断输出/`--tray-diag` 用）。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LogInit {
    /// 实际写入的文件（`None` = 文件不可写，仅 stderr）。
    pub path: Option<PathBuf>,
    /// 是否使用了 `%TEMP%\Pod\rust` 回退路径。
    pub fallback: bool,
    /// 是否同时写 stderr（`POD_LOG_STDERR=1`，或文件不可写时强制）。
    pub stderr: bool,
}

/// 单个日志文件写入器（大小上限 + 轮转）。
struct Logger {
    path: PathBuf,
    file: File,
    /// 当前文件已写字节数（启动时从文件长度恢复，追加写）。
    written: u64,
    /// 轮转阈值（测试可注入较小值）。
    limit: u64,
}

impl Logger {
    /// 打开（或创建）日志文件并定位到末尾；`limit` 为轮转阈值。
    fn open(path: &Path, limit: u64) -> io::Result<Self> {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        let file = OpenOptions::new().create(true).append(true).open(path)?;
        let written = file.metadata().map_or(0, |metadata| metadata.len());
        Ok(Self {
            path: path.to_path_buf(),
            file,
            written,
            limit,
        })
    }

    /// 追加一行（自动换行）；超过上限先轮转。返回 IO 错误由调用方降级 stderr。
    fn write_line(&mut self, line: &str) -> io::Result<()> {
        let bytes = u64::try_from(line.len())
            .unwrap_or(u64::MAX)
            .saturating_add(1);
        if self.written.saturating_add(bytes) > self.limit {
            self.rotate()?;
        }
        self.file.write_all(line.as_bytes())?;
        self.file.write_all(b"\n")?;
        self.written = self.written.saturating_add(bytes);
        Ok(())
    }

    /// 轮转：`app.log` → `app.log.1` 后重新建空文件；rename 失败（被占用等）退化为截断，
    /// 保证日志不会无限增长。
    fn rotate(&mut self) -> io::Result<()> {
        self.file.flush()?;
        let rotated = rotated_path(&self.path);
        // 只保留一代：旧 `.1` 先删（不存在忽略）。
        let _ = std::fs::remove_file(&rotated);
        match std::fs::rename(&self.path, &rotated) {
            Ok(()) => {
                self.file = OpenOptions::new()
                    .create(true)
                    .write(true)
                    .truncate(true)
                    .open(&self.path)?;
            }
            Err(_) => {
                // 无法 rename（文件被其它进程占用）：原地截断，仍保证上限有效。
                self.file.set_len(0)?;
            }
        }
        self.written = 0;
        Ok(())
    }
}

/// 全局日志 sink（[`init`] 后固定；`None` 的 `Sink` = 文件不可写，仅 stderr）。
struct Sink {
    path: PathBuf,
    fallback: bool,
    state: Mutex<Option<Logger>>,
    /// 创建时 `POD_LOG_STDERR=1`。
    stderr: bool,
    /// 写盘失败后强制改走 stderr。
    stderr_forced: AtomicBool,
}

static SINK: OnceLock<Option<Sink>> = OnceLock::new();
static PANIC_HOOK: OnceLock<()> = OnceLock::new();

/// 初始化日志（幂等；`main` 第一行调用）。
///
/// 路径优先级：`POD_STATE_DIR` 覆盖根 → `%LOCALAPPDATA%` → `%TEMP%`；首选目录不可写时
/// 回退 `%TEMP%\Pod\rust\app.log`。同时安装 panic hook（只装一次）。
#[must_use]
pub fn init() -> LogInit {
    let sink = SINK.get_or_init(open_sink);
    install_panic_hook();
    match sink {
        Some(sink) => LogInit {
            path: Some(sink.path.clone()),
            fallback: sink.fallback,
            stderr: sink.stderr || sink.stderr_forced.load(Ordering::Relaxed),
        },
        None => LogInit {
            path: None,
            fallback: true,
            stderr: true,
        },
    }
}

/// 当前日志文件路径（未初始化/不可写为 `None`；`--tray-diag` 输出用）。
#[must_use]
pub fn log_path() -> Option<PathBuf> {
    SINK.get()?.as_ref().map(|sink| sink.path.clone())
}

/// 写一条日志（宏/平台模块的公共入口；任何 IO 错误都不 panic）。
pub fn record(level: Level, module: &str, message: &str) {
    let line = format_line(level, module, message, unix_ms());
    match SINK.get() {
        Some(Some(sink)) => {
            let mut guard = sink
                .state
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if let Some(logger) = guard.as_mut()
                && let Err(error) = logger.write_line(&line)
            {
                // 写盘失败：关掉文件 sink，改走 stderr（不重试，避免每行一次失败 IO）。
                *guard = None;
                sink.stderr_forced.store(true, Ordering::Relaxed);
                eprintln!(
                    "[logging] 日志写入失败（{}），本进程后续改走 stderr：{error}",
                    sink.path.display()
                );
            }
            let to_stderr = sink.stderr || sink.stderr_forced.load(Ordering::Relaxed);
            drop(guard);
            if to_stderr {
                eprintln!("{line}");
            }
        }
        // 未初始化（单元测试/极端早期）或文件 sink 不可用：至少保留 stderr。
        _ => eprintln!("{line}"),
    }
}

/// 按规范生成一行日志：`时间 [级别] 模块: 消息`（消息超长截断，避免撑爆轮转上限）。
#[must_use]
pub fn format_line(level: Level, module: &str, message: &str, unix_ms: u64) -> String {
    let message = truncate_message(message);
    format!(
        "{} [{}] {module}: {message}",
        format_timestamp(unix_ms),
        level.label()
    )
}

/// Unix 毫秒 → `YYYY-MM-DDTHH:MM:SS.mmmZ`（UTC；无第三方时间库）。
#[must_use]
pub fn format_timestamp(unix_ms: u64) -> String {
    let seconds = unix_ms / 1000;
    let millis = unix_ms % 1000;
    let days = i64::try_from(seconds / 86_400).unwrap_or(i64::MAX);
    let second_of_day = seconds % 86_400;
    let (year, month, day) = civil_from_days(days);
    let hour = second_of_day / 3_600;
    let minute = (second_of_day % 3_600) / 60;
    let second = second_of_day % 60;
    format!("{year:04}-{month:02}-{day:02}T{hour:02}:{minute:02}:{second:02}.{millis:03}Z")
}

/// accountId 日志脱敏（S4 §2.3：客户端本地日志脱敏）。
///
/// accountId 是 13 字符公开联系方式（不是凭证），但本地日志仍不写完整值：
/// 保留前 4 位便于排障关联，其余用 `***` 掩码（`acc0***`）；非 13 字符/空值同样掩码。
/// 只用于**日志**，不用于 UI 展示（设置页允许显示完整 accountId）。
#[must_use]
pub fn mask_account_id(account_id: &str) -> String {
    let trimmed = account_id.trim();
    if trimmed.is_empty() {
        return "***".to_owned();
    }
    let visible: String = trimmed.chars().take(4).collect();
    format!("{visible}***")
}

/// 命令行参数脱敏：`--password <值>` / `--password=<值>` → `***`（日志会记录 argv）。
#[must_use]
pub fn redact_args(args: &[String]) -> Vec<String> {
    const SECRET_FLAGS: [&str; 1] = ["--password"];
    let mut redacted = Vec::with_capacity(args.len());
    let mut hide_next = false;
    for argument in args {
        if hide_next {
            redacted.push("***".to_owned());
            hide_next = false;
            continue;
        }
        if SECRET_FLAGS.contains(&argument.as_str()) {
            hide_next = true;
            redacted.push(argument.clone());
            continue;
        }
        if let Some((flag, _)) = argument.split_once('=')
            && SECRET_FLAGS.contains(&flag)
        {
            redacted.push(format!("{flag}=***"));
            continue;
        }
        redacted.push(argument.clone());
    }
    redacted
}

/// 首选日志状态目录（`POD_STATE_DIR` → `%LOCALAPPDATA%` → `%TEMP%`）。
fn preferred_state_dir() -> PathBuf {
    if let Some(override_dir) = non_empty_env(STATE_DIR_ENV) {
        return PathBuf::from(override_dir)
            .join(APP_DIR_NAME)
            .join(RUST_SUBDIR);
    }
    if let Some(local_app_data) = non_empty_env("LOCALAPPDATA") {
        return PathBuf::from(local_app_data)
            .join(APP_DIR_NAME)
            .join(RUST_SUBDIR);
    }
    fallback_state_dir()
}

/// 稳定回退目录：`%TEMP%\Pod\rust`（同一用户/同一 temp 根多次启动一致，与平台状态回退同根）。
pub fn fallback_state_dir() -> PathBuf {
    std::env::temp_dir().join(APP_DIR_NAME).join(RUST_SUBDIR)
}

/// 首选日志文件路径。
fn preferred_log_path() -> PathBuf {
    preferred_state_dir().join(LOG_FILE_NAME)
}

/// 回退日志文件路径。
fn fallback_log_path() -> PathBuf {
    fallback_state_dir().join(LOG_FILE_NAME)
}

/// 打开全局 sink：首选 → 回退 `%TEMP%` → 仅 stderr（均不 panic）。
fn open_sink() -> Option<Sink> {
    let stderr = env_truthy(STDERR_ENV);
    let preferred = preferred_log_path();
    match Logger::open(&preferred, MAX_LOG_BYTES) {
        Ok(logger) => Some(Sink {
            path: logger.path.clone(),
            fallback: false,
            state: Mutex::new(Some(logger)),
            stderr,
            stderr_forced: AtomicBool::new(false),
        }),
        Err(error) => {
            let fallback = fallback_log_path();
            eprintln!(
                "[logging] 日志文件不可用（{}）：{error}；回退 {}",
                preferred.display(),
                fallback.display()
            );
            match Logger::open(&fallback, MAX_LOG_BYTES) {
                Ok(logger) => Some(Sink {
                    path: logger.path.clone(),
                    fallback: true,
                    state: Mutex::new(Some(logger)),
                    stderr,
                    stderr_forced: AtomicBool::new(false),
                }),
                Err(second) => {
                    eprintln!(
                        "[logging] 回退日志也不可用（{}）：{second}；本次运行仅写 stderr",
                        fallback.display()
                    );
                    None
                }
            }
        }
    }
}

/// 安装 panic hook（只装一次）：默认 hook（stderr）之后追加「panic 信息 + backtrace」落盘。
fn install_panic_hook() {
    if PANIC_HOOK.set(()).is_err() {
        return;
    }
    let default_hook = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        // 保留默认输出（命令行/dev 场景仍能立刻看到）。
        default_hook(info);
        let thread = std::thread::current();
        let thread = thread.name().unwrap_or("<未命名线程>");
        let backtrace = std::backtrace::Backtrace::force_capture();
        record_from_panic(&format!(
            "panic（线程 {thread}）：{info}\nbacktrace:\n{backtrace}"
        ));
    }));
}

/// panic 现场写日志：用 `try_lock` 避免「panic 时另一个线程正持有日志锁」造成二次卡死；
/// 抢不到锁就退回 stderr（诊断信息不能丢，也不能把退出流程挂住）。
fn record_from_panic(message: &str) {
    let line = format_line(Level::Error, "panic", message, unix_ms());
    if let Some(Some(sink)) = SINK.get()
        && let Ok(mut guard) = sink.state.try_lock()
        && let Some(logger) = guard.as_mut()
        && logger.write_line(&line).is_ok()
    {
        return;
    }
    eprintln!("{line}");
}

/// 取 `POD_*` 非空环境变量。
fn non_empty_env(name: &str) -> Option<std::ffi::OsString> {
    std::env::var_os(name).filter(|value| !value.is_empty())
}

/// 布尔环境变量：`1/true/yes/on`（大小写不敏感）。
fn env_truthy(name: &str) -> bool {
    std::env::var_os(name).is_some_and(|value| {
        matches!(
            value.to_string_lossy().trim().to_ascii_lowercase().as_str(),
            "1" | "true" | "yes" | "on"
        )
    })
}

/// 轮转目标路径：`app.log` → `app.log.1`。
fn rotated_path(path: &Path) -> PathBuf {
    let mut name = path.as_os_str().to_owned();
    name.push(ROTATED_SUFFIX);
    PathBuf::from(name)
}

/// 截断超长消息（按 UTF-8 字符边界；保留截断提示）。
fn truncate_message(message: &str) -> String {
    if message.len() <= MAX_MESSAGE_BYTES {
        return message.to_owned();
    }
    let mut end = MAX_MESSAGE_BYTES;
    while !message.is_char_boundary(end) {
        end -= 1;
    }
    format!(
        "{}…（日志已截断：{} → {} 字节）",
        &message[..end],
        message.len(),
        end
    )
}

/// Unix 毫秒（系统时钟早于 epoch 时为 0）。
fn unix_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |elapsed| {
            u64::try_from(elapsed.as_millis()).unwrap_or(u64::MAX)
        })
}

/// Howard Hinnant 的 `civil_from_days`（Unix epoch 天数 → 公历年月日，纯整数）。
fn civil_from_days(days_since_epoch: i64) -> (i64, u32, u32) {
    let z = days_since_epoch + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let day_of_era = z - era * 146_097; // [0, 146096]
    let year_of_era =
        (day_of_era - day_of_era / 1_460 + day_of_era / 36_524 - day_of_era / 146_096) / 365; // [0, 399]
    let year = year_of_era + era * 400;
    let day_of_year = day_of_era - (365 * year_of_era + year_of_era / 4 - year_of_era / 100); // [0, 365]
    let month_prime = (5 * day_of_year + 2) / 153; // [0, 11]
    let day = day_of_year - (153 * month_prime + 2) / 5 + 1; // [1, 31]
    let month = if month_prime < 10 {
        month_prime + 3
    } else {
        month_prime - 9
    }; // [1, 12]
    let year = if month <= 2 { year + 1 } else { year };
    (
        year,
        u32::try_from(month).unwrap_or(1),
        u32::try_from(day).unwrap_or(1),
    )
}

/// `info!`：`info!("模块", "…{x}…")` → `时间 [INFO] 模块: 消息`。
#[macro_export]
macro_rules! info {
    ($module:expr, $($arg:tt)*) => {
        $crate::logging::record($crate::logging::Level::Info, $module, &format!($($arg)*))
    };
}

/// `warn!`：降级/可恢复失败的统一出口。
#[macro_export]
macro_rules! warn {
    ($module:expr, $($arg:tt)*) => {
        $crate::logging::record($crate::logging::Level::Warn, $module, &format!($($arg)*))
    };
}

/// `error!`：需要排查的错误（panic/关键能力失败）。
#[macro_export]
macro_rules! error {
    ($module:expr, $($arg:tt)*) => {
        $crate::logging::record($crate::logging::Level::Error, $module, &format!($($arg)*))
    };
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::platform::test_support::TempDir;

    #[test]
    fn timestamp_formats_utc_iso8601() {
        assert_eq!(format_timestamp(0), "1970-01-01T00:00:00.000Z");
        assert_eq!(
            format_timestamp(1_800_000_000_000),
            "2027-01-15T08:00:00.000Z"
        );
        // 闰年 2 月 29 日（2024-02-29T12:34:56.789Z）。
        assert_eq!(
            format_timestamp(1_709_210_096_789),
            "2024-02-29T12:34:56.789Z"
        );
    }

    #[test]
    fn line_layout_is_time_level_module_message() {
        let line = format_line(Level::Warn, "platform", "托盘不可用", 0);
        assert_eq!(line, "1970-01-01T00:00:00.000Z [WARN] platform: 托盘不可用");
        assert_eq!(
            format_line(Level::Info, "app", "ok", 0),
            "1970-01-01T00:00:00.000Z [INFO] app: ok"
        );
        assert_eq!(
            format_line(Level::Error, "panic", "boom", 0),
            "1970-01-01T00:00:00.000Z [ERROR] panic: boom"
        );
        assert_eq!(Level::Info.label(), "INFO");
        assert_eq!(Level::Warn.label(), "WARN");
        assert_eq!(Level::Error.label(), "ERROR");
    }

    #[test]
    fn overlong_message_is_truncated_on_char_boundary() {
        let line = format_line(Level::Error, "panic", &"字".repeat(MAX_MESSAGE_BYTES), 0);
        assert!(
            line.len() < MAX_MESSAGE_BYTES + 200,
            "单条日志必须有上限（实际 {} 字节）",
            line.len()
        );
        assert!(line.contains("日志已截断"));
    }

    #[test]
    fn password_arguments_are_redacted() {
        let argv: Vec<String> = [
            "pod-app-win.exe",
            "--core-smoke",
            "--password",
            "hunter2",
            "--server=http://127.0.0.1:8800",
            "--password=topsecret",
            "--password",
        ]
        .into_iter()
        .map(str::to_owned)
        .collect();
        let redacted = redact_args(&argv);
        assert_eq!(redacted[2], "--password", "参数名保留，取值脱敏");
        assert_eq!(redacted[3], "***");
        assert_eq!(redacted[4], "--server=http://127.0.0.1:8800");
        assert_eq!(redacted[5], "--password=***");
        assert_eq!(redacted[6], "--password");
        assert!(!redacted.iter().any(|argument| argument == "hunter2"));
        assert!(!redacted.iter().any(|argument| argument == "topsecret"));
    }

    /// accountId 日志脱敏：只保留前 4 位，其余 `***`（13 字符 ID 不写完整值）。
    #[test]
    fn account_id_is_masked_in_logs() {
        assert_eq!(mask_account_id("acc0000000001"), "acc0***");
        assert_eq!(mask_account_id("0bx7km2n9qrtv"), "0bx7***");
        assert_eq!(mask_account_id(""), "***");
        assert_eq!(mask_account_id("   "), "***");
        // 脱敏结果不得包含完整 accountId。
        assert!(!mask_account_id("acc0000000001").contains("acc0000000001"));
    }

    #[test]
    fn logger_rotates_at_limit_and_keeps_only_one_generation() {
        let dir = TempDir::new("log-rotate");
        let path = dir.path().join("nested").join(LOG_FILE_NAME);
        let mut logger = Logger::open(&path, 200).expect("创建日志文件");
        assert!(path.starts_with(dir.path()), "测试日志必须落在临时目录");
        for index in 0..40 {
            logger
                .write_line(&format!("line-{index:02}-xxxxxxxxxxxxxxxxxxxx"))
                .expect("写日志");
        }
        let rotated = rotated_path(&path);
        assert!(rotated.exists(), "超过上限必须轮转出 app.log.1");
        assert_eq!(
            rotated.file_name().and_then(|name| name.to_str()),
            Some("app.log.1")
        );
        let current_len = std::fs::metadata(&path).expect("当前日志").len();
        assert!(current_len <= 200, "当前日志不得超过上限（{current_len}）");
        // 再写一轮，`.1` 被覆盖而不是无限累积 `.2`/`.3`。
        for _ in 0..40 {
            logger
                .write_line("another-line-xxxxxxxxxxxxxxxxxx")
                .expect("写日志");
        }
        assert!(rotated.exists());
        assert!(!rotated_path(&rotated).exists(), "只保留一代轮转文件");
        assert!(
            dir.path()
                .join("nested")
                .read_dir()
                .expect("列目录")
                .count()
                <= 2,
            "日志目录只应有 app.log 与 app.log.1"
        );
    }

    #[test]
    fn fallback_log_dir_is_stable_and_matches_documented_shape() {
        let first = fallback_log_path();
        assert_eq!(first, fallback_log_path(), "回退路径必须跨启动稳定");
        assert!(first.ends_with(Path::new("Pod").join("rust").join("app.log")));
        assert!(fallback_state_dir().starts_with(std::env::temp_dir()));
    }

    #[test]
    fn record_before_init_does_not_panic() {
        // 不依赖 init 顺序：未初始化时只写 stderr，不影响进程。
        record(Level::Info, "test", "before-init");
        let line = format_line(Level::Error, "panic", "boom", 1_800_000_000_000);
        assert!(line.starts_with("2027-01-15T08:00:00.000Z [ERROR] panic: "));
    }
}
