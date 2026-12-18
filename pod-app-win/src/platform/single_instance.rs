//! 单实例锁与第二实例唤醒（`desktop/01` §2.5/§2.7）。
//!
//! 机制（纯安全 Rust，命名互斥量由 `single-instance` 提供）：
//! 1. 首实例在启动早期用命名互斥量 `<app_id>.single-instance` 持锁（`primary`）；
//! 2. 第二实例发现锁被占 → 把完整命令行（含深链参数）写成唤醒文件投递给首实例 → 退出；
//! 3. 首实例在 UI 帧里 [`Primary::poll`] 排空唤醒文件，转成
//!    [`PlatformEvent::SecondInstance`](super::PlatformEvent::SecondInstance) 交给 UI
//!    （还原/置前窗口并统一解析 argv，避免两进程各自处理）。
//!
//! 唤醒文件放 `%APPDATA%\Pod\rust\instance\<app_id 指纹>\req-<时间戳>-<pid>-<seq>.json`：
//! 文件名先按毫秒时间戳排序再按 pid/序号，rename 原子可见；损坏文件跳过并记日志。
//! 「锁被占但 3s 无响应」的残留进程提示（§2.5）属 app 装配层，本模块只保证锁与投递。

use std::io;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};

use serde::{Deserialize, Serialize};

use super::paths;
use super::{PlatformEvent, PlatformEventSink};

/// 单实例应用 ID（稳定契约：互斥量名与唤醒目录指纹都从它派生，跨启动/跨版本不变）。
pub const APP_ID: &str = "Pod.Desktop";

/// 唤醒文件载荷版本。
const WAKEUP_VERSION: u32 = 1;

/// 残留唤醒文件清理阈值：只删 10s 前的文件，避免误删刚启动的第二实例投递。
const STALE_WAKEUP_AGE: std::time::Duration = std::time::Duration::from_secs(10);

/// `.tmp` 残留的清理阈值（P2-G 竞态修复）：**只清理 10s 前的临时文件**。
///
/// 不能见到 `.tmp` 就删：第二实例「写完临时文件 → rename」之间如果 watcher 正好调用
/// `DeleteFile`，Windows 的 delete-pending 标志会跟着文件对象走到 rename 后的新名字，
/// 造成「投递成功但文件被删」的丢事件。等写入方离开窗口（秒级）后再清残留即可，
/// 崩溃残留最迟在下一轮被回收。
const STALE_TMP_AGE: std::time::Duration = STALE_WAKEUP_AGE;

/// 载荷年龄上限：超过视为崩溃残留/重放，消费时丢弃（`06-平台集成参考` §3.4）。
const MAX_WAKEUP_AGE: std::time::Duration = std::time::Duration::from_secs(30);
/// 未来时间容忍（时钟回拨/跨机）：`sent_at_ms` 超过当前时间 5s 视为非法。
const MAX_WAKEUP_FUTURE_MS: u64 = 5_000;
/// 单轮最多消费条数（其余留到下一轮，避免一次卡住 UI 线程）。
const MAX_WAKEUPS_PER_DRAIN: usize = 8;
/// 唤醒目录最多保留的待消费文件数（超出删最旧）。
const MAX_PENDING_WAKEUPS: usize = 64;
/// `argv` 防御上限（Windows 命令行总长 32767，仍需防御，§3.4/§6.3）。
const MAX_ARGV_ITEMS: usize = 64;
/// 单个 argv 项长度上限（字节）。
const MAX_ARGV_BYTES: usize = 8 * 1024;
/// watcher 轮询间隔（秒级 IPC 延迟要求不高，`06-平台集成参考` §3.3 建议 200–250ms）。
const WATCH_INTERVAL: std::time::Duration = std::time::Duration::from_millis(250);

/// 唤醒文件写盘重试次数（P2-G 竞态修复）：watcher 会清理 `.tmp` 残留，可能正好删掉
/// 第二实例「已写、尚未 rename」的临时文件（Windows 上表现为 `拒绝访问`/`NotFound`）；
/// 此时换新文件名重试。
const WRITE_ATTEMPTS: usize = 16;
/// 写盘重试间隔（很短：只用于跨过 watcher 的一轮目录扫描，不引入可感知延迟）。
const WRITE_RETRY_DELAY: std::time::Duration = std::time::Duration::from_millis(1);

static WAKEUP_SEQUENCE: AtomicU64 = AtomicU64::new(0);

/// 第二实例投递回调（可注入）：返回 `true` 表示已成功通知首实例。
pub type ForwardHook<'a> = &'a dyn Fn(&Wakeup) -> bool;

/// 单实例错误（一律返回，不 panic；锁创建失败应让启动报错而不是双实例）。
#[derive(Debug)]
pub enum SingleInstanceError {
    /// `app_id` 非法：互斥量名只允许 ASCII 字母/数字/`.`/`-`/`_`，且非空。
    InvalidAppId(String),
    /// 命名互斥量创建失败。
    Mutex(String),
    /// 唤醒目录/文件 IO 失败。
    Io(PathBuf, io::Error),
    /// 唤醒文件 JSON 无效。
    Json(serde_json::Error),
}

impl std::fmt::Display for SingleInstanceError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            SingleInstanceError::InvalidAppId(app_id) => {
                write!(f, "非法单实例 ID：{app_id:?}")
            }
            SingleInstanceError::Mutex(message) => write!(f, "单实例互斥量创建失败：{message}"),
            SingleInstanceError::Io(path, error) => write!(f, "{}：{error}", path.display()),
            SingleInstanceError::Json(error) => write!(f, "唤醒文件 JSON 无效：{error}"),
        }
    }
}

impl std::error::Error for SingleInstanceError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            SingleInstanceError::Io(_, error) => Some(error),
            SingleInstanceError::Json(error) => Some(error),
            SingleInstanceError::InvalidAppId(_) | SingleInstanceError::Mutex(_) => None,
        }
    }
}

/// 第二实例 → 首实例的投递载荷（JSON 落在唤醒目录）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Wakeup {
    /// 载荷版本。
    pub version: u32,
    /// 应用 ID（与互斥量/唤醒目录同源）。
    pub app_id: String,
    /// 第二实例 PID（诊断用）。
    pub pid: u32,
    /// 投递时刻（Unix 毫秒；文件名前缀，用于排序）。
    pub sent_at_ms: u64,
    /// 第二实例完整命令行（含深链参数）。
    pub argv: Vec<String>,
}

impl Wakeup {
    /// 由当前进程命令行构造投递载荷。
    pub fn current(app_id: &str) -> Self {
        Self {
            version: WAKEUP_VERSION,
            app_id: app_id.to_owned(),
            pid: std::process::id(),
            sent_at_ms: now_ms(),
            argv: std::env::args().collect(),
        }
    }

    /// 序列化为 JSON。
    pub fn to_json(&self) -> Result<String, SingleInstanceError> {
        serde_json::to_string(self).map_err(SingleInstanceError::Json)
    }

    /// 载荷校验（`06-平台集成参考` §3.4）：版本 / app_id / 时间窗 / argv 规模。
    ///
    /// 纯函数，不 panic；失败原因用于日志（坏文件会被删除，避免每轮重复失败）。
    pub fn validate(&self, expected_app_id: &str, now_ms: u64) -> Result<(), String> {
        if self.version != WAKEUP_VERSION {
            return Err(format!(
                "载荷版本不受支持（{} != {WAKEUP_VERSION}）",
                self.version
            ));
        }
        if self.app_id != expected_app_id {
            return Err(format!(
                "app_id 不匹配（{:?} != {expected_app_id:?}）",
                self.app_id
            ));
        }
        if self.sent_at_ms > now_ms.saturating_add(MAX_WAKEUP_FUTURE_MS) {
            return Err(format!(
                "投递时间在未来（sent_at_ms={}，now={now_ms}）",
                self.sent_at_ms
            ));
        }
        let age_ms = now_ms.saturating_sub(self.sent_at_ms);
        let max_age_ms = u64::try_from(MAX_WAKEUP_AGE.as_millis()).unwrap_or(u64::MAX);
        if age_ms > max_age_ms {
            return Err(format!(
                "投递已过期（{age_ms}ms > {max_age_ms}ms），视为崩溃残留"
            ));
        }
        if self.argv.is_empty() {
            return Err("argv 为空".to_owned());
        }
        if self.argv.len() > MAX_ARGV_ITEMS {
            return Err(format!(
                "argv 项数超限（{} > {MAX_ARGV_ITEMS}）",
                self.argv.len()
            ));
        }
        if let Some(argument) = self.argv.iter().find(|arg| arg.len() > MAX_ARGV_BYTES) {
            return Err(format!("argv 单项超限（{} 字节）", argument.len()));
        }
        Ok(())
    }

    /// 解析并校验唤醒文件载荷（消费侧统一入口）。
    pub fn parse_and_validate(
        text: &str,
        expected_app_id: &str,
        now_ms: u64,
    ) -> Result<Self, String> {
        let wakeup: Self =
            serde_json::from_str(text).map_err(|error| format!("JSON 无效：{error}"))?;
        wakeup.validate(expected_app_id, now_ms)?;
        Ok(wakeup)
    }

    /// 写入唤醒目录：`req-<sent_at_ms:013>-<pid:08>-<seq:04>.json`（临时文件 + rename，原子可见）。
    ///
    /// 竞态加固（P2-G 双层防御）：
    /// 1. **主修复**在消费侧：`.tmp` 只清理 10s 前的（[`STALE_TMP_AGE`]），不再「见 tmp 就删」，
    ///    避免 Windows delete-pending 跟着 rename 把最终文件删掉（丢事件根因）；
    /// 2. 本函数仍对写盘失败做**换新文件名重试**（最多 [`WRITE_ATTEMPTS`] 次），覆盖其它瞬时
    ///    竞态（目录项状态变化/短暂占用），重试次数有界，真实只读目录仍会快速失败并记日志。
    pub fn write_to(&self, dir: &Path) -> Result<PathBuf, SingleInstanceError> {
        std::fs::create_dir_all(dir)
            .map_err(|error| SingleInstanceError::Io(dir.to_path_buf(), error))?;
        let json = self.to_json()?;
        let mut last_error = None;
        for attempt in 0..WRITE_ATTEMPTS {
            let sequence = WAKEUP_SEQUENCE.fetch_add(1, Ordering::Relaxed);
            let name = format!(
                "req-{:013}-{:08}-{:04}.json",
                self.sent_at_ms, self.pid, sequence
            );
            let final_path = dir.join(&name);
            let temp_path = dir.join(format!("{name}.tmp"));

            let written = std::fs::write(&temp_path, &json)
                .map_err(|error| SingleInstanceError::Io(temp_path.clone(), error))
                .and_then(|()| {
                    std::fs::rename(&temp_path, &final_path)
                        .map_err(|error| SingleInstanceError::Io(final_path.clone(), error))
                });
            match written {
                Ok(()) => return Ok(final_path),
                Err(error) => {
                    // 清掉本次临时文件（可能已被对端清掉：忽略 NotFound）。
                    let _ = std::fs::remove_file(&temp_path);
                    last_error = Some(error);
                    if attempt + 1 < WRITE_ATTEMPTS {
                        // watcher 在写入与 rename 之间清掉/删除 `.tmp`：换新文件名重试。
                        std::thread::sleep(WRITE_RETRY_DELAY);
                    }
                }
            }
        }
        // 只在所有尝试都失败时到达；保留可读错误，避免 unwrap。
        Err(last_error.unwrap_or_else(|| {
            SingleInstanceError::Io(dir.to_path_buf(), io::Error::other("唤醒文件写入失败"))
        }))
    }
}

/// 单实例锁入口。
///
/// 用法（app 启动早期，`desktop/01` §2.7 第 2 步）：
/// ```ignore
/// let primary = platform::SingleInstance::acquire_or_exit(platform::APP_ID)?;
/// // …… 每帧：primary.poll(&sink)
/// ```
pub struct SingleInstance;

impl SingleInstance {
    /// 获取实例角色（任务书 API `SingleInstance::acquire(app_id)`）：
    /// - [`InstanceRole::Primary`]：首实例，持有命名互斥量到进程退出；
    /// - [`InstanceRole::Secondary`]：已有首实例，命令行已投递，调用方应 [`Secondary::exit`]。
    pub fn acquire(app_id: &str) -> Result<InstanceRole, SingleInstanceError> {
        Self::acquire_with(app_id, &paths::instance_dir(app_id), None)
    }

    /// 同 [`Self::acquire`]，但可注入唤醒目录与投递回调（测试/自定义 IPC）：
    /// `forward` 为 `None` 时写唤醒文件（默认）；返回 `true` 表示投递成功。
    pub fn acquire_with(
        app_id: &str,
        wakeup_dir: &Path,
        forward: Option<ForwardHook<'_>>,
    ) -> Result<InstanceRole, SingleInstanceError> {
        let name = mutex_name(app_id)?;
        // 互斥量对象是本进程内的唯一锁；drop 时释放（§2.8 退出顺序最后一步）。
        let mutex = single_instance::SingleInstance::new(&name)
            .map_err(|error| SingleInstanceError::Mutex(error.to_string()))?;

        if mutex.is_single() {
            if let Err(error) = std::fs::create_dir_all(wakeup_dir) {
                // 唤醒目录不可用不阻塞首实例启动，只降级「第二实例无法唤醒」。
                super::log_warn(&format!(
                    "单实例唤醒目录创建失败（第二实例投递将不可用）：{}：{error}",
                    wakeup_dir.display()
                ));
            }
            super::log_info(&format!(
                "单实例：本进程为首实例（app_id={app_id}；唤醒目录 {}）",
                wakeup_dir.display()
            ));
            let primary = Primary {
                app_id: app_id.to_owned(),
                wakeup_dir: wakeup_dir.to_path_buf(),
                _mutex: Some(mutex),
            };
            primary.remove_stale_wakeups();
            return Ok(InstanceRole::Primary(primary));
        }

        let wakeup = Wakeup::current(app_id);
        let forwarded = match forward {
            Some(hook) => hook(&wakeup),
            None => match wakeup.write_to(wakeup_dir) {
                Ok(_) => true,
                Err(error) => {
                    // 投递失败仍要退出，避免双实例；失败可观测（§6.1）。
                    super::log_warn(&format!("第二实例投递失败（首实例仍在运行）：{error}"));
                    false
                }
            },
        };
        if forwarded {
            super::log_info(&format!(
                "单实例：第二实例已把完整 argv 投递给首实例（app_id={app_id}），本进程退出"
            ));
        }
        Ok(InstanceRole::Secondary(Secondary { forwarded }))
    }

    /// 首实例便捷入口：第二实例投递后直接 `std::process::exit(0)`。
    pub fn acquire_or_exit(app_id: &str) -> Result<Primary, SingleInstanceError> {
        match Self::acquire(app_id)? {
            InstanceRole::Primary(primary) => Ok(primary),
            InstanceRole::Secondary(secondary) => secondary.exit(),
        }
    }

    /// 互斥量不可用（如提权/受限会话下的 `ERROR_ACCESS_DENIED`）时的降级入口
    /// （`06-平台集成参考` §3.2：不 panic、不静默崩）：
    ///
    /// 1. 先尝试按第二实例写唤醒文件——若确有首实例，它会被 watcher 叫醒；
    /// 2. 写失败（无首实例/目录不可用）时返回 [`DegradedRole::PrimaryWithoutLock`]，
    ///    由 app 以「无锁首实例」继续启动（已记日志警示可能出现双实例）。
    pub fn acquire_degraded(app_id: &str) -> Result<DegradedRole, SingleInstanceError> {
        let _name = mutex_name(app_id)?;
        let wakeup_dir = paths::instance_dir(app_id);
        let wakeup = Wakeup::current(app_id);
        match wakeup.write_to(&wakeup_dir) {
            Ok(path) => {
                super::log_warn(&format!(
                    "单实例锁不可用：已按第二实例投递 argv（{}），当前进程退出",
                    path.display()
                ));
                Ok(DegradedRole::Forwarded)
            }
            Err(error) => {
                super::log_warn(&format!(
                    "单实例锁不可用且投递失败（{error}）：以「无锁首实例」降级启动（可能出现双实例）"
                ));
                Ok(DegradedRole::PrimaryWithoutLock(Primary {
                    app_id: app_id.to_owned(),
                    wakeup_dir,
                    _mutex: None,
                }))
            }
        }
    }
}

/// 互斥量不可用时的降级角色（[`SingleInstance::acquire_degraded`]）。
#[derive(Debug)]
pub enum DegradedRole {
    /// 已按第二实例投递唤醒文件：调用方应退出（`Secondary::exit` 语义）。
    Forwarded,
    /// 没有可用首实例：以无锁首实例继续启动（可能双实例，日志已警示）。
    PrimaryWithoutLock(Primary),
}

/// 互斥量名：`<app_id>.single-instance`。
///
/// Windows 命名互斥量不带 `Global\`/`Local\` 前缀时按当前会话隔离；
/// 名称不允许反斜杠等字符，非法 `app_id` 直接报错（不静默改写）。
pub fn mutex_name(app_id: &str) -> Result<String, SingleInstanceError> {
    let valid = !app_id.is_empty()
        && app_id.chars().all(|character| {
            character.is_ascii_alphanumeric() || matches!(character, '.' | '-' | '_')
        });
    if !valid {
        return Err(SingleInstanceError::InvalidAppId(app_id.to_owned()));
    }
    Ok(format!("{app_id}.single-instance"))
}

/// 实例角色。
#[derive(Debug)]
pub enum InstanceRole {
    /// 首实例（持锁）。
    Primary(Primary),
    /// 第二实例（投递已完成或失败，调用方应退出）。
    Secondary(Secondary),
}

impl InstanceRole {
    /// 是否首实例。
    pub fn is_primary(&self) -> bool {
        matches!(self, InstanceRole::Primary(_))
    }

    /// 取首实例守卫；第二实例返回 `None`。
    pub fn into_primary(self) -> Option<Primary> {
        match self {
            InstanceRole::Primary(primary) => Some(primary),
            InstanceRole::Secondary(_) => None,
        }
    }
}

/// 首实例守卫：持有命名互斥量（drop 时释放；降级模式下可能无锁）。
pub struct Primary {
    app_id: String,
    wakeup_dir: PathBuf,
    /// `None` = 降级「无锁首实例」（互斥量不可用，§3.2；已记日志）。
    _mutex: Option<single_instance::SingleInstance>,
}

impl std::fmt::Debug for Primary {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Primary")
            .field("app_id", &self.app_id)
            .field("wakeup_dir", &self.wakeup_dir)
            .field("has_lock", &self.has_lock())
            .finish_non_exhaustive()
    }
}

impl Primary {
    /// 应用 ID。
    pub fn app_id(&self) -> &str {
        &self.app_id
    }

    /// 唤醒目录。
    pub fn wakeup_dir(&self) -> &Path {
        &self.wakeup_dir
    }

    /// 是否真的持有命名互斥量（`false` = 降级无锁首实例）。
    pub fn has_lock(&self) -> bool {
        self._mutex.is_some()
    }

    /// 排空第二实例投递的命令行（单轮上限 [`MAX_WAKEUPS_PER_DRAIN`] 条）。
    pub fn drain_forwarded(&self) -> Vec<Vec<String>> {
        self.drain_forwarded_limited(MAX_WAKEUPS_PER_DRAIN)
    }

    /// 同 [`Self::drain_forwarded`]，可限制单轮条数（watcher 每 250ms 调一次）。
    ///
    /// 消费时校验载荷（版本/app_id/时间窗/argv 规模，`06-平台集成参考` §3.4）；坏文件、
    /// 过期文件与写盘中断的 `.tmp` 残留都会删除并记日志；目录超过上限时删最旧的。
    pub fn drain_forwarded_limited(&self, max: usize) -> Vec<Vec<String>> {
        let entries = match std::fs::read_dir(&self.wakeup_dir) {
            Ok(entries) => entries,
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Vec::new(),
            Err(error) => {
                super::log_warn(&format!(
                    "单实例唤醒目录读取失败（跳过本次唤醒）：{}：{error}",
                    self.wakeup_dir.display()
                ));
                return Vec::new();
            }
        };

        let mut wakeup_paths: Vec<PathBuf> = Vec::new();
        for entry in entries.flatten() {
            let path = entry.path();
            if is_tmp_file(&path) {
                // 写入方崩溃留下的残留：**只清 10s 前的**（刚创建的 `.tmp` 可能正在投递，
                // 立即 DeleteFile 会把 rename 后的最终文件一起删掉，P2-G 丢事件根因）。
                if is_stale(&path, STALE_TMP_AGE) {
                    let _ = std::fs::remove_file(&path);
                }
                continue;
            }
            if is_wakeup_file(&path) {
                wakeup_paths.push(path);
            }
        }
        wakeup_paths.sort();

        // 目录累积上限：保留最新 MAX_PENDING_WAKEUPS 个，其余按最旧删除。
        if wakeup_paths.len() > MAX_PENDING_WAKEUPS {
            let drop_count = wakeup_paths.len() - MAX_PENDING_WAKEUPS;
            for path in wakeup_paths.drain(..drop_count) {
                super::log_warn(&format!(
                    "唤醒队列超过 {MAX_PENDING_WAKEUPS} 条，丢弃最旧：{}",
                    path.display()
                ));
                let _ = std::fs::remove_file(&path);
            }
        }

        let now = now_ms();
        let mut forwarded = Vec::new();
        for path in wakeup_paths {
            if forwarded.len() >= max {
                break;
            }
            let parsed = std::fs::read_to_string(&path)
                .map_err(|error| format!("读取失败：{error}"))
                .and_then(|text| Wakeup::parse_and_validate(&text, &self.app_id, now));
            match parsed {
                Ok(wakeup) => {
                    super::log_info(&format!(
                        "单实例：消费第二实例唤醒（argv {} 项）",
                        wakeup.argv.len()
                    ));
                    forwarded.push(wakeup.argv);
                    if let Err(error) = std::fs::remove_file(&path) {
                        super::log_warn(&format!(
                            "唤醒文件消费后删除失败（下次启动会按残留清理）：{}：{error}",
                            path.display()
                        ));
                    }
                }
                Err(message) => {
                    super::log_warn(&format!("唤醒文件已丢弃 {}：{message}", path.display()));
                    let _ = std::fs::remove_file(&path);
                }
            }
        }
        forwarded
    }

    /// 排空并把每个第二实例转成 [`PlatformEvent::SecondInstance`] 投给 UI 事件队列。
    ///
    /// watcher（[`Self::start_watch`]）是主路径；本方法保留给测试/无 watcher 场景。
    pub fn poll(&self, sink: &PlatformEventSink) {
        for argv in self.drain_forwarded_limited(MAX_WAKEUPS_PER_DRAIN) {
            sink(PlatformEvent::SecondInstance { argv });
        }
    }

    /// 启动唤醒目录 watcher 线程（`06-平台集成参考` §3.3）：
    /// 每 [`WATCH_INTERVAL`] 检查一次投递文件，发现即投 `PlatformEvent::SecondInstance`；
    /// `sink` 自带 `request_repaint` 唤醒，因此隐藏/最小化（无帧）时第二实例也能立刻唤醒 UI。
    ///
    /// 返回的 [`WakeWatch`] 必须在 drop `Primary` 之前 drop/stop（退出顺序：停 watcher →
    /// 停 worker → 存状态 → 释放实例锁，§2.8/§3.2）。
    pub fn start_watch(self: &Arc<Self>, sink: PlatformEventSink) -> WakeWatch {
        let primary = Arc::clone(self);
        let stop = Arc::new(AtomicBool::new(false));
        let thread_stop = Arc::clone(&stop);
        let spawned = std::thread::Builder::new()
            .name("pod-instance-watch".to_owned())
            .spawn(move || {
                while !thread_stop.load(Ordering::Relaxed) {
                    for argv in primary.drain_forwarded_limited(MAX_WAKEUPS_PER_DRAIN) {
                        sink(PlatformEvent::SecondInstance { argv });
                    }
                    std::thread::sleep(WATCH_INTERVAL);
                }
            });
        match spawned {
            Ok(handle) => {
                super::log_info(&format!(
                    "单实例 watcher 已启动（{}ms 轮询唤醒目录 {}）",
                    WATCH_INTERVAL.as_millis(),
                    self.wakeup_dir().display()
                ));
                WakeWatch {
                    stop,
                    handle: Some(handle),
                }
            }
            Err(error) => {
                super::log_warn(&format!(
                    "单实例 watcher 线程启动失败（退回每帧 poll 兜底）：{error}"
                ));
                WakeWatch { stop, handle: None }
            }
        }
    }

    /// 启动时清理上次崩溃残留的唤醒文件（只删 10s 前的，避免与刚启动的第二实例竞态）。
    fn remove_stale_wakeups(&self) {
        let Ok(entries) = std::fs::read_dir(&self.wakeup_dir) else {
            return;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            if !is_wakeup_file(&path) {
                continue;
            }
            if is_stale(&path, STALE_WAKEUP_AGE) {
                let _ = std::fs::remove_file(&path);
            }
        }
    }
}

/// 单实例唤醒 watcher：Drop 时置停止标志并 join（最多等一个轮询间隔）。
pub struct WakeWatch {
    stop: Arc<AtomicBool>,
    handle: Option<std::thread::JoinHandle<()>>,
}

impl WakeWatch {
    /// 主动停止并 join watcher 线程（幂等；Drop 时也会调用）。
    pub fn stop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(handle) = self.handle.take() {
            let _ = handle.join();
        }
    }

    /// watcher 线程是否仍在（`false` = 启动失败或已停止）。
    pub fn is_running(&self) -> bool {
        self.handle.is_some()
    }
}

impl std::fmt::Debug for WakeWatch {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("WakeWatch")
            .field("running", &self.is_running())
            .finish()
    }
}

impl Drop for WakeWatch {
    fn drop(&mut self) {
        self.stop();
    }
}

/// 第二实例：投递已完成（或失败），调用方应结束进程。
#[derive(Debug, Clone, Copy)]
pub struct Secondary {
    forwarded: bool,
}

impl Secondary {
    /// 是否已成功通知首实例（失败也仍应退出，避免双实例；失败已记日志）。
    pub fn forwarded(&self) -> bool {
        self.forwarded
    }

    /// 第二实例退出：首实例已接手，直接 `std::process::exit(0)`（`desktop/01` §2.5）。
    pub fn exit(self) -> ! {
        std::process::exit(0)
    }
}

fn is_wakeup_file(path: &Path) -> bool {
    path.file_name()
        .and_then(|name| name.to_str())
        .is_some_and(|name| name.starts_with("req-") && name.ends_with(".json"))
}

fn is_tmp_file(path: &Path) -> bool {
    path.file_name()
        .and_then(|name| name.to_str())
        .is_some_and(|name| name.starts_with("req-") && name.ends_with(".tmp"))
}

/// 文件是否早于 `age`（读取不到元数据时视为「不旧」，宁可不删）。
fn is_stale(path: &Path, age: std::time::Duration) -> bool {
    std::fs::metadata(path)
        .and_then(|metadata| metadata.modified())
        .ok()
        .and_then(|modified| std::time::SystemTime::now().duration_since(modified).ok())
        .is_some_and(|elapsed| elapsed > age)
}

fn now_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |elapsed| {
            u64::try_from(elapsed.as_millis()).unwrap_or(u64::MAX)
        })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::platform::test_support::TempDir;
    use std::cell::RefCell;

    fn unique_app_id(label: &str) -> String {
        let sequence = WAKEUP_SEQUENCE.fetch_add(1, Ordering::Relaxed);
        format!("{APP_ID}.test.{}-{sequence}-{label}", std::process::id())
    }

    /// 把文件修改时间改到 `seconds` 秒前（测试 `.tmp`/唤醒文件的「残留老化」清理）。
    fn set_modified_secs_ago(path: &std::path::Path, seconds: u64) {
        let file = std::fs::OpenOptions::new()
            .write(true)
            .open(path)
            .expect("打开测试文件");
        let modified = std::time::SystemTime::now()
            .checked_sub(std::time::Duration::from_secs(seconds))
            .expect("时间回拨");
        file.set_times(std::fs::FileTimes::new().set_modified(modified))
            .expect("设置修改时间");
    }

    #[test]
    fn app_id_and_mutex_name_are_stable() {
        assert_eq!(APP_ID, "Pod.Desktop", "单实例 ID 是跨版本契约");
        let first = mutex_name(APP_ID).expect("合法 app_id");
        assert_eq!(first, "Pod.Desktop.single-instance");
        assert_eq!(
            mutex_name(APP_ID).expect("稳定"),
            first,
            "同一 app_id 名称稳定"
        );
        assert_eq!(
            paths::stable_key(APP_ID),
            paths::stable_key(APP_ID),
            "唤醒目录指纹稳定"
        );
        assert!(
            paths::instance_dir(APP_ID).ends_with(paths::stable_key(APP_ID)),
            "默认唤醒目录 = instance/<稳定指纹>"
        );
    }

    #[test]
    fn invalid_app_id_is_rejected() {
        assert!(matches!(
            mutex_name(""),
            Err(SingleInstanceError::InvalidAppId(_))
        ));
        assert!(
            mutex_name("Pod\\Desktop").is_err(),
            "反斜杠是 Windows 命名空间分隔"
        );
        assert!(mutex_name("Pod Desktop").is_err());
        assert!(mutex_name("Pod/Desktop").is_err());
    }

    #[test]
    fn primary_secondary_and_lock_release_roundtrip() {
        let app_id = unique_app_id("roundtrip");
        let dir = TempDir::new("instance-roundtrip");

        let first = SingleInstance::acquire_with(&app_id, dir.path(), None).expect("首实例");
        assert!(first.is_primary(), "首次获取应为 Primary");
        let Some(primary) = first.into_primary() else {
            panic!("Primary 分支");
        };
        assert_eq!(primary.app_id(), app_id);
        assert!(primary.drain_forwarded().is_empty(), "初始无第二实例投递");

        let second = SingleInstance::acquire_with(&app_id, dir.path(), None).expect("第二实例");
        assert!(!second.is_primary(), "再次获取应为 Secondary");
        let InstanceRole::Secondary(secondary) = second else {
            panic!("Secondary 分支");
        };
        assert!(secondary.forwarded(), "默认写唤醒文件应成功");

        let expected_argv: Vec<String> = std::env::args().collect();
        assert_eq!(primary.drain_forwarded(), vec![expected_argv]);
        assert!(primary.drain_forwarded().is_empty(), "读取后文件必须被消费");

        drop(primary);
        let third =
            SingleInstance::acquire_with(&app_id, dir.path(), None).expect("释放后可再取锁");
        assert!(third.is_primary(), "首实例退出释放锁后应可重新成为 Primary");
    }

    #[test]
    fn forward_hook_is_injectable_and_skips_file_write() {
        let app_id = unique_app_id("hook");
        let dir = TempDir::new("instance-hook");
        let calls: RefCell<Vec<String>> = RefCell::new(Vec::new());

        let first = SingleInstance::acquire_with(&app_id, dir.path(), None).expect("首实例");
        let Some(primary) = first.into_primary() else {
            panic!("Primary 分支");
        };

        let hook = |wakeup: &Wakeup| {
            calls.borrow_mut().push(wakeup.app_id.clone());
            true
        };
        let second =
            SingleInstance::acquire_with(&app_id, dir.path(), Some(&hook)).expect("第二实例");
        let InstanceRole::Secondary(secondary) = second else {
            panic!("Secondary 分支");
        };
        assert!(secondary.forwarded());
        assert_eq!(calls.borrow().as_slice(), std::slice::from_ref(&app_id));
        assert!(
            primary.drain_forwarded().is_empty(),
            "注入回调时不写唤醒文件"
        );

        let failing = |_: &Wakeup| false;
        let third =
            SingleInstance::acquire_with(&app_id, dir.path(), Some(&failing)).expect("第三实例");
        let InstanceRole::Secondary(third) = third else {
            panic!("Secondary 分支");
        };
        assert!(
            !third.forwarded(),
            "投递回调返回 false 时应记录为失败，不 panic"
        );
    }

    #[test]
    fn forwarded_wakeups_are_ordered_by_delivery_time() {
        let app_id = unique_app_id("order");
        let dir = TempDir::new("instance-order");
        let first = SingleInstance::acquire_with(&app_id, dir.path(), None).expect("首实例");
        let Some(primary) = first.into_primary() else {
            panic!("Primary 分支");
        };

        let now = now_ms();
        let early = Wakeup {
            version: WAKEUP_VERSION,
            app_id: app_id.clone(),
            pid: 1,
            sent_at_ms: now.saturating_sub(2_000),
            argv: vec!["pod-app-win.exe".to_owned(), "pod://chat/c1".to_owned()],
        };
        let late = Wakeup {
            version: WAKEUP_VERSION,
            app_id,
            pid: 2,
            sent_at_ms: now.saturating_sub(1_000),
            argv: vec!["pod-app-win.exe".to_owned(), "pod://chat/c2".to_owned()],
        };
        // 逆序写盘，读取仍按投递时间升序。
        late.write_to(dir.path()).expect("写迟到唤醒");
        early.write_to(dir.path()).expect("写早到唤醒");

        assert_eq!(
            primary.drain_forwarded(),
            vec![early.argv.clone(), late.argv.clone()]
        );
    }

    #[test]
    fn wakeup_validation_rejects_bad_payloads() {
        let now = now_ms();
        let base = Wakeup {
            version: WAKEUP_VERSION,
            app_id: APP_ID.to_owned(),
            pid: 1,
            sent_at_ms: now,
            argv: vec!["pod-app-win.exe".to_owned()],
        };
        assert!(base.validate(APP_ID, now).is_ok(), "合法载荷应通过");

        let mut bad_version = base.clone();
        bad_version.version = 99;
        assert!(bad_version.validate(APP_ID, now).is_err(), "版本不匹配");

        let mut bad_app = base.clone();
        bad_app.app_id = "Other.App".to_owned();
        assert!(bad_app.validate(APP_ID, now).is_err(), "app_id 不匹配");

        let mut future = base.clone();
        future.sent_at_ms = now + 60_000;
        assert!(future.validate(APP_ID, now).is_err(), "未来时间不可信");

        let mut stale = base.clone();
        stale.sent_at_ms = now.saturating_sub(60_000);
        assert!(stale.validate(APP_ID, now).is_err(), "过期载荷丢弃");

        let mut empty = base.clone();
        empty.argv.clear();
        assert!(empty.validate(APP_ID, now).is_err(), "空 argv 丢弃");

        let mut long_argv = base.clone();
        long_argv.argv = vec!["x".to_owned(); MAX_ARGV_ITEMS + 1];
        assert!(long_argv.validate(APP_ID, now).is_err(), "argv 项数上限");

        let mut long_arg = base;
        long_arg.argv = vec!["x".repeat(MAX_ARGV_BYTES + 1)];
        assert!(long_arg.validate(APP_ID, now).is_err(), "单项长度上限");
    }

    #[test]
    fn stale_and_malformed_wakeup_files_are_removed() {
        let app_id = unique_app_id("stale");
        let dir = TempDir::new("instance-stale");
        let first = SingleInstance::acquire_with(&app_id, dir.path(), None).expect("首实例");
        let Some(primary) = first.into_primary() else {
            panic!("Primary 分支");
        };

        let now = now_ms();
        let stale = Wakeup {
            version: WAKEUP_VERSION,
            app_id: app_id.clone(),
            pid: 1,
            sent_at_ms: now.saturating_sub(60_000),
            argv: vec!["pod-app-win.exe".to_owned()],
        };
        let stale_path = stale.write_to(dir.path()).expect("写过期唤醒");
        std::fs::write(
            dir.path().join("req-0000000000001-00000001-0001.json"),
            b"{bad",
        )
        .expect("写坏唤醒");
        let tmp_path = dir.path().join("req-0000000000002-00000001-0001.json.tmp");
        std::fs::write(&tmp_path, b"partial").expect("写中断残留");
        // P2-G：`.tmp` 只清「10s 前」的残留（新鲜 tmp 可能是正在投递的写入方）。
        set_modified_secs_ago(&tmp_path, 60);

        assert!(primary.drain_forwarded().is_empty(), "过期/坏文件不投递");
        assert!(!stale_path.exists(), "过期文件必须删除");
        assert!(
            !dir.path()
                .join("req-0000000000001-00000001-0001.json")
                .exists(),
            "坏文件必须删除"
        );
        assert!(!tmp_path.exists(), "写盘中断的旧 .tmp 残留必须清理");
    }

    #[test]
    fn fresh_tmp_residue_is_kept_until_stale() {
        // P2-G 丢事件根因回归：消费侧**不得**删除正在投递的新鲜 `.tmp`——Windows 的
        // delete-pending 标志会跟着 rename 走到最终文件，导致「投递成功但被删」。
        let app_id = unique_app_id("fresh-tmp");
        let dir = TempDir::new("instance-fresh-tmp");
        let first = SingleInstance::acquire_with(&app_id, dir.path(), None).expect("首实例");
        let Some(primary) = first.into_primary() else {
            panic!("Primary 分支");
        };
        let tmp_path = dir.path().join("req-0000000000003-00000001-0001.json.tmp");
        std::fs::write(&tmp_path, b"partial").expect("写中断残留");

        assert!(primary.drain_forwarded().is_empty(), "tmp 本身不投递");
        assert!(
            tmp_path.exists(),
            "新鲜 .tmp 必须保留（可能是写入方的在途文件）"
        );

        // 变旧之后（崩溃残留）才回收。
        set_modified_secs_ago(&tmp_path, 60);
        assert!(primary.drain_forwarded().is_empty());
        assert!(!tmp_path.exists(), "过期 .tmp 残留应被清理");
    }

    #[test]
    fn drain_consumes_in_bounded_batches() {
        let app_id = unique_app_id("batch");
        let dir = TempDir::new("instance-batch");
        let first = SingleInstance::acquire_with(&app_id, dir.path(), None).expect("首实例");
        let Some(primary) = first.into_primary() else {
            panic!("Primary 分支");
        };

        let now = now_ms();
        for index in 0..5 {
            let wakeup = Wakeup {
                version: WAKEUP_VERSION,
                app_id: app_id.clone(),
                pid: index,
                sent_at_ms: now,
                argv: vec![format!("pod://chat/c{index}")],
            };
            wakeup.write_to(dir.path()).expect("写唤醒");
        }
        assert_eq!(primary.drain_forwarded_limited(2).len(), 2, "单轮上限生效");
        assert_eq!(
            primary.drain_forwarded_limited(9).len(),
            3,
            "剩余下一轮消费"
        );
        assert!(primary.drain_forwarded().is_empty());
    }

    #[test]
    fn watcher_forwards_new_wakeup_without_frame_polling() {
        let app_id = unique_app_id("watch");
        let dir = TempDir::new("instance-watch");
        let first = SingleInstance::acquire_with(&app_id, dir.path(), None).expect("首实例");
        let Some(primary) = first.into_primary() else {
            panic!("Primary 分支");
        };
        let primary = Arc::new(primary);
        let (sink, events) = crate::platform::event_channel(|| {});
        let watch = primary.start_watch(Arc::clone(&sink));
        assert!(watch.is_running());

        let wakeup = Wakeup {
            version: WAKEUP_VERSION,
            app_id: app_id.clone(),
            pid: 7,
            sent_at_ms: now_ms(),
            argv: vec!["pod-app-win.exe".to_owned(), "pod://chat/c9".to_owned()],
        };
        wakeup.write_to(dir.path()).expect("写唤醒");

        let received = events.recv_timeout(std::time::Duration::from_secs(3));
        assert_eq!(
            received,
            Some(PlatformEvent::SecondInstance {
                argv: wakeup.argv.clone(),
            }),
            "watcher 应在 3s 内投递 SecondInstance"
        );
        drop(watch);
    }

    #[test]
    fn watcher_drop_stops_thread_and_leaves_later_files() {
        let app_id = unique_app_id("watch-stop");
        let dir = TempDir::new("instance-watch-stop");
        let first = SingleInstance::acquire_with(&app_id, dir.path(), None).expect("首实例");
        let Some(primary) = first.into_primary() else {
            panic!("Primary 分支");
        };
        let primary = Arc::new(primary);
        let (sink, _events) = crate::platform::event_channel(|| {});
        let watch = primary.start_watch(sink);
        drop(watch);

        let wakeup = Wakeup {
            version: WAKEUP_VERSION,
            app_id,
            pid: 8,
            sent_at_ms: now_ms(),
            argv: vec!["pod-app-win.exe".to_owned()],
        };
        let path = wakeup.write_to(dir.path()).expect("写唤醒");
        std::thread::sleep(std::time::Duration::from_millis(400));
        assert!(path.exists(), "watcher 停止后不得再消费文件");
    }

    #[test]
    fn drainer_and_writer_are_race_free_across_30_rounds() {
        // P2-G：watcher（`drain_forwarded_limited`）与 write_to 的 `.tmp` 竞态。
        // 主修复 = 消费侧只清「10s 前的 `.tmp`」；若「见 tmp 就删」，Windows delete-pending
        // 标志会跟 rename 走到最终文件，导致投递文件被删（丢事件）。本测试连跑 30 轮：
        // 1 个高频 drainer 线程（模拟 watcher 250ms 轮询，这里 1ms 更激进）
        // + 2 个并发写者 × 5 条投递；要求所有投递成功且恰好消费一次（单消费者）。
        const ROUNDS: usize = 30;
        const WRITERS: usize = 2;
        const PER_WRITER: usize = 5;
        let total = WRITERS * PER_WRITER;
        for round in 0..ROUNDS {
            let app_id = unique_app_id(&format!("race-{round}"));
            let dir = TempDir::new(&format!("instance-race-{round}"));
            let first = SingleInstance::acquire_with(&app_id, dir.path(), None).expect("首实例");
            let Some(primary) = first.into_primary() else {
                panic!("Primary 分支");
            };
            let primary = Arc::new(primary);

            let collected = Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
            let consumer = {
                let primary = Arc::clone(&primary);
                let collected = Arc::clone(&collected);
                std::thread::spawn(move || {
                    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
                    while std::time::Instant::now() < deadline {
                        for argv in primary.drain_forwarded() {
                            if let Ok(mut list) = collected.lock() {
                                list.extend(argv);
                            }
                        }
                        let done = collected.lock().is_ok_and(|list| list.len() >= total);
                        if done {
                            break;
                        }
                        std::thread::sleep(std::time::Duration::from_millis(1));
                    }
                })
            };

            let handles: Vec<_> = (0..WRITERS)
                .map(|writer| {
                    let app_id = app_id.clone();
                    let dir = dir.path().to_path_buf();
                    std::thread::spawn(move || {
                        for index in 0..PER_WRITER {
                            let wakeup = Wakeup {
                                version: WAKEUP_VERSION,
                                app_id: app_id.clone(),
                                pid: u32::try_from(writer + 1).unwrap_or(1),
                                sent_at_ms: now_ms(),
                                argv: vec![format!("pod://chat/c{writer}{index}")],
                            };
                            wakeup.write_to(&dir).unwrap_or_else(|error| {
                                panic!(
                                    "第 {round} 轮 writer {writer} 投递失败（竞态未修复）：{error}"
                                )
                            });
                        }
                    })
                })
                .collect();
            for handle in handles {
                handle.join().expect("writer 线程");
            }
            consumer.join().expect("consumer 线程");

            let mut collected = collected.lock().expect("读取收集结果").clone();
            collected.sort();
            let mut expected: Vec<String> = (0..WRITERS)
                .flat_map(|writer| {
                    (0..PER_WRITER).map(move |index| format!("pod://chat/c{writer}{index}"))
                })
                .collect();
            expected.sort();
            assert_eq!(
                collected, expected,
                "第 {round} 轮：每条投递必须恰好消费一次（不丢、不重）"
            );
        }
    }

    #[test]
    fn degraded_primary_without_lock_is_marked() {
        let app_id = unique_app_id("degraded");
        let dir = TempDir::new("instance-degraded");
        let degraded = Primary {
            app_id: app_id.clone(),
            wakeup_dir: dir.path().to_path_buf(),
            _mutex: None,
        };
        assert!(!degraded.has_lock(), "降级首实例必须标记为无锁");
        assert_eq!(degraded.app_id(), app_id);
        assert!(degraded.drain_forwarded().is_empty());
    }
}
