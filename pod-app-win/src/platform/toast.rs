//! 原生通知（Windows toast，`desktop/01` §6.2；`06-平台集成参考` §5）：仅应用运行期间有效；
//! 失败降级、不崩 UI。
//!
//! 线程边界：`notify-rust` 的点击等待会阻塞，故 [`Toast::show`] 只在 UI 线程发起发送，
//! 点击等待放到后台线程（`pod-toast-wait`），点击结果以
//! [`PlatformEvent::ToastActivated`](super::PlatformEvent::ToastActivated) 投回事件队列；
//! 等待线程有并发上限（[`MAX_TOAST_WAIT_THREADS`]），超限本次不弹（返回
//! [`ToastError::Busy`]，由 app 降级为页内提示/任务栏闪烁）。
//!
//! AUMID：未打包 exe 必须显式 `app_id("Pod.Desktop")` 且在 HKCU 注册
//! `Software\Classes\AppUserModelId\Pod.Desktop`（`DisplayName`/`IconUri`），否则 Windows 把
//! 通知来源显示成 PowerShell（§5.3）。注册用 `reg.exe` + `CREATE_NO_WINDOW`（安全 API，
//! 不违反 `#![forbid(unsafe_code)]`）；失败只降级记日志，不影响发送兜底。

use std::sync::Arc;
use std::sync::atomic::{AtomicU32, Ordering};

use super::{PlatformEvent, PlatformEventSink};

/// Windows 应用用户模型 ID（AUMID；与单实例 `APP_ID` 同源，便于排查）。
pub const AUM_USER_MODEL_ID: &str = "Pod.Desktop";
/// AUMID 注册表键（HKCU，无需管理员）。
pub const AUMID_REGISTRY_KEY: &str = r"HKCU\Software\Classes\AppUserModelId\Pod.Desktop";
/// toast 点击等待线程并发上限（`06-平台集成参考` §5.2「>4 时不再 show」）。
pub const MAX_TOAST_WAIT_THREADS: u32 = 4;
/// 当前在途的点击等待线程数。
static ACTIVE_TOAST_WAITS: AtomicU32 = AtomicU32::new(0);

/// 通知后端抽象：默认实现走 `notify-rust`；单元测试注入替身（不真正弹窗）。
pub trait Notifier: Send + Sync + 'static {
    /// 弹出通知；成功返回等待点击的句柄（`None` 表示该后端不提供点击回调）。
    fn show(&self, title: &str, body: &str) -> Result<Option<ToastActivation>, ToastError>;
}

/// 点击等待句柄：在后台线程调用 [`Self::wait`]，返回是否被用户点击（false = 关闭/超时）。
pub struct ToastActivation {
    wait: Box<dyn FnOnce() -> bool + Send + 'static>,
}

impl ToastActivation {
    /// 用任意等待函数构造（测试/自定义后端）。
    pub fn new(wait: impl FnOnce() -> bool + Send + 'static) -> Self {
        Self {
            wait: Box::new(wait),
        }
    }

    /// 阻塞等待用户交互（只在后台线程调用，不得在 UI 线程调用）。
    pub fn wait(self) -> bool {
        (self.wait)()
    }
}

impl std::fmt::Debug for ToastActivation {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("ToastActivation")
    }
}

/// 通知失败原因：可观测、不 panic（`desktop/01` §6.1「平台失败必须可观测」）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ToastError {
    /// 当前平台/环境不支持原生通知。
    Unsupported,
    /// 后端返回错误（AUMID 未注册、系统通知关闭等）。
    Backend(String),
    /// 点击等待线程已达并发上限（消息洪水；本次不弹，由 app 降级页内提示）。
    Busy,
}

impl std::fmt::Display for ToastError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            ToastError::Unsupported => f.write_str("当前平台不支持原生通知"),
            ToastError::Backend(message) => write!(f, "原生通知失败：{message}"),
            ToastError::Busy => f.write_str("原生通知点击等待线程已满，本次降级"),
        }
    }
}

impl std::error::Error for ToastError {}

/// 原生通知句柄（UI 线程持有；`show` 非阻塞）。
pub struct Toast {
    notifier: Box<dyn Notifier>,
    sink: PlatformEventSink,
}

impl Toast {
    /// 用默认后端（Windows：notify-rust → tauri-winrt-notification）。
    ///
    /// Windows 上顺带尝试注册 AUMID（失败只记日志：toast 仍可弹，但来源显示 PowerShell）。
    pub fn new(sink: PlatformEventSink) -> Self {
        #[cfg(windows)]
        if let Err(error) = ensure_aumid_registered() {
            super::log_warn(&format!(
                "AUMID 注册失败（通知来源将显示 PowerShell，功能仍降级可用）：{error}"
            ));
        }
        Self {
            notifier: Box::new(default_notifier()),
            sink,
        }
    }

    /// 注入后端（单元测试/降级替身）。
    pub fn with_notifier(notifier: Box<dyn Notifier>, sink: PlatformEventSink) -> Self {
        Self { notifier, sink }
    }

    /// 弹出通知：`title` 一般会话名，`body` 为「发送者 + 纯文本摘要」。
    ///
    /// 失败返回 [`ToastError`] 并记日志；不 panic、不阻塞 UI。
    pub fn show(&self, title: &str, body: &str) -> Result<(), ToastError> {
        self.show_for(None, title, body)
    }

    /// 同 [`Self::show`]，并记录点击后路由用的会话 ID（`PlatformEvent::ToastActivated`）。
    ///
    /// 点击等待线程有并发上限 [`MAX_TOAST_WAIT_THREADS`]；达到上限返回 [`ToastError::Busy`]，
    /// 不弹本次通知（由 app 降级页内提示/任务栏闪烁，避免消息洪水堆积阻塞线程）。
    pub fn show_for(
        &self,
        conversation_id: Option<&str>,
        title: &str,
        body: &str,
    ) -> Result<(), ToastError> {
        if !can_spawn_wait_thread(ACTIVE_TOAST_WAITS.load(Ordering::Relaxed)) {
            return Err(ToastError::Busy);
        }
        let activation = self.notifier.show(title, body).inspect_err(|error| {
            super::log_warn(&format!("原生通知发送失败（已降级为页内提示）：{error}"));
        })?;

        if let Some(activation) = activation {
            let sink = Arc::clone(&self.sink);
            let conversation_id = conversation_id.map(ToOwned::to_owned);
            // 名额在 show 成功后占用；等待线程退出时归还（`WaitSlot::drop`）。
            ACTIVE_TOAST_WAITS.fetch_add(1, Ordering::Relaxed);
            let spawned = std::thread::Builder::new()
                .name("pod-toast-wait".to_owned())
                .spawn(move || {
                    let _slot = WaitSlot;
                    if activation.wait() {
                        sink(PlatformEvent::ToastActivated { conversation_id });
                    }
                });
            if let Err(error) = spawned {
                ACTIVE_TOAST_WAITS.fetch_sub(1, Ordering::Relaxed);
                super::log_warn(&format!(
                    "通知点击等待线程启动失败（本次不回调点击）：{error}"
                ));
            }
        }
        Ok(())
    }
}

/// 是否还能为本次通知启动点击等待线程（消息洪水保护）。
fn can_spawn_wait_thread(active: u32) -> bool {
    active < MAX_TOAST_WAIT_THREADS
}

/// 点击等待线程名额：线程退出时归还（含提前 return/panic 展开）。
struct WaitSlot;

impl Drop for WaitSlot {
    fn drop(&mut self) {
        ACTIVE_TOAST_WAITS.fetch_sub(1, Ordering::Relaxed);
    }
}

impl std::fmt::Debug for Toast {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Toast").finish_non_exhaustive()
    }
}

// ======================================================================
// AUMID 注册（未打包 exe 的通知身份，`06-平台集成参考` §5.3）
// ======================================================================

/// AUMID 注册用的 `reg.exe` 参数列表（纯函数，可单测；每项独立传参，不拼 shell 字符串）。
///
/// 幂等覆盖（`/f`）；`icon_uri` 为 `None` 时只注册 `DisplayName`。
#[must_use]
pub fn aumid_registry_commands(icon_uri: Option<&std::path::Path>) -> Vec<Vec<String>> {
    let mut commands = vec![vec![
        "add".to_owned(),
        AUMID_REGISTRY_KEY.to_owned(),
        "/v".to_owned(),
        "DisplayName".to_owned(),
        "/d".to_owned(),
        "Pod".to_owned(),
        "/f".to_owned(),
    ]];
    if let Some(icon_uri) = icon_uri {
        commands.push(vec![
            "add".to_owned(),
            AUMID_REGISTRY_KEY.to_owned(),
            "/v".to_owned(),
            "IconUri".to_owned(),
            "/d".to_owned(),
            icon_uri.to_string_lossy().into_owned(),
            "/f".to_owned(),
        ]);
    }
    commands
}

/// 把内嵌图标写到 `%APPDATA%\Pod\rust\pod.png`（AUMID `IconUri` 必须是绝对路径文件）。
fn write_aumid_icon() -> Result<std::path::PathBuf, String> {
    let dir = super::paths::app_state_dir();
    std::fs::create_dir_all(&dir)
        .map_err(|error| format!("创建 AUMID 图标目录失败 {}：{error}", dir.display()))?;
    let path = dir.join("pod.png");
    std::fs::write(&path, super::icon::tray_png_bytes())
        .map_err(|error| format!("写入 AUMID 图标失败 {}：{error}", path.display()))?;
    Ok(path)
}

/// 注册 AUMID（HKCU，无需管理员；已注册则跳过）。
///
/// 失败不 panic：调用方降级为「toast 来源显示 PowerShell」并记日志（§5.3）。
#[cfg(windows)]
pub fn ensure_aumid_registered() -> Result<(), String> {
    if super::reg::query(&["query", AUMID_REGISTRY_KEY, "/v", "DisplayName"]).is_ok() {
        super::log_info("AUMID 已注册（toast 来源显示 Pod；沿用现有注册，不覆盖）");
        return Ok(()); // 已注册（不覆盖用户/安装器设置）。
    }
    let icon = write_aumid_icon().ok();
    for args in aumid_registry_commands(icon.as_deref()) {
        super::reg::run(&args)?;
    }
    super::log_info("AUMID 已注册（toast 来源显示 Pod）");
    Ok(())
}

/// 非 Windows：AUMID 是 Windows 通知概念，显式返回不支持（Toast 本身也已降级）。
#[cfg(not(windows))]
pub fn ensure_aumid_registered() -> Result<(), String> {
    Err("AUMID 仅 Windows 支持".to_owned())
}

#[cfg(windows)]
fn default_notifier() -> WinrtNotifier {
    WinrtNotifier
}

/// Windows toast 后端（notify-rust → tauri-winrt-notification）。
#[cfg(windows)]
struct WinrtNotifier;

#[cfg(windows)]
impl Notifier for WinrtNotifier {
    fn show(&self, title: &str, body: &str) -> Result<Option<ToastActivation>, ToastError> {
        let handle = notify_rust::Notification::new()
            // 未打包 exe 必须显式 app_id（已注册的 AUMID），否则来源显示 PowerShell（§5.3）。
            .app_id(AUM_USER_MODEL_ID)
            .summary(title)
            .body(body)
            // Windows 侧只映射 Short（≈7s）/Long（≈25s），不能精确到 6s（§5.2）。
            .timeout(notify_rust::Timeout::Milliseconds(6_000))
            .show()
            .map_err(|error| ToastError::Backend(error.to_string()))?;
        Ok(Some(ToastActivation::new(move || {
            let mut activated = false;
            handle.wait_for_action(|action| {
                activated = action != "__closed";
            });
            activated
        })))
    }
}

#[cfg(not(windows))]
fn default_notifier() -> UnsupportedNotifier {
    UnsupportedNotifier
}

/// 非 Windows 占位后端（本 crate 目标平台是 Windows；其它平台显式返回不支持）。
#[cfg(not(windows))]
struct UnsupportedNotifier;

#[cfg(not(windows))]
impl Notifier for UnsupportedNotifier {
    fn show(&self, _title: &str, _body: &str) -> Result<Option<ToastActivation>, ToastError> {
        Err(ToastError::Unsupported)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::platform::event_channel;
    use std::sync::Mutex;
    use std::time::Duration;

    /// 失败后端的替身：验证「失败不 panic、可观测、不真正弹窗」。
    struct FailingNotifier;

    impl Notifier for FailingNotifier {
        fn show(&self, _title: &str, _body: &str) -> Result<Option<ToastActivation>, ToastError> {
            Err(ToastError::Backend("测试注入失败".to_owned()))
        }
    }

    /// 记录调用并立即视为被点击的后端替身（不创建系统通知）。
    struct RecordingNotifier {
        calls: Arc<Mutex<Vec<(String, String)>>>,
    }

    impl Notifier for RecordingNotifier {
        fn show(&self, title: &str, body: &str) -> Result<Option<ToastActivation>, ToastError> {
            self.calls
                .lock()
                .expect("记录通知调用")
                .push((title.to_owned(), body.to_owned()));
            Ok(Some(ToastActivation::new(|| true)))
        }
    }

    #[test]
    fn failure_is_returned_without_panic_or_activation() {
        let (sink, events) = event_channel(|| {});
        let toast = Toast::with_notifier(Box::new(FailingNotifier), sink);
        let error = toast.show("会话", "正文").expect_err("失败必须返回 Err");
        assert_eq!(error, ToastError::Backend("测试注入失败".to_owned()));
        assert!(events.drain().is_empty(), "失败时不得投递点击事件");
    }

    #[test]
    fn success_records_payload_and_forwards_activation() {
        let calls = Arc::new(Mutex::new(Vec::new()));
        let (sink, events) = event_channel(|| {});
        let toast = Toast::with_notifier(
            Box::new(RecordingNotifier {
                calls: Arc::clone(&calls),
            }),
            sink,
        );

        toast
            .show_for(Some("c1"), "Alice", "你好")
            .expect("发送成功");
        assert_eq!(
            calls.lock().expect("读取调用记录").as_slice(),
            &[("Alice".to_owned(), "你好".to_owned())]
        );
        assert_eq!(
            events.recv_timeout(Duration::from_secs(5)),
            Some(PlatformEvent::ToastActivated {
                conversation_id: Some("c1".to_owned()),
            })
        );
    }

    #[test]
    fn toast_is_send_and_sync() {
        fn assert_send_sync<T: Send + Sync>() {}
        assert_send_sync::<Toast>();
        assert_send_sync::<ToastError>();
    }

    #[test]
    fn aumid_commands_register_hkcu_display_name_and_icon() {
        let icon = std::path::Path::new(r"C:\Users\tester\AppData\Roaming\Pod\rust\pod.png");
        let commands = aumid_registry_commands(Some(icon));
        assert_eq!(commands.len(), 2, "DisplayName + IconUri 两条命令");
        // 每条命令独立传参（不拼 shell 字符串）：reg add <key> /v <name> /d <value> /f
        assert_eq!(commands[0][0], "add");
        assert_eq!(commands[0][1], AUMID_REGISTRY_KEY);
        assert_eq!(
            &commands[0][2..4],
            &["/v".to_owned(), "DisplayName".to_owned()]
        );
        assert_eq!(&commands[0][4..6], &["/d".to_owned(), "Pod".to_owned()]);
        assert_eq!(commands[0][6], "/f");
        assert_eq!(&commands[1][2..4], &["/v".to_owned(), "IconUri".to_owned()]);
        assert_eq!(commands[1][5], icon.to_string_lossy());
        // 键必须在 HKCU（无需管理员，也不覆盖系统级注册）。
        assert!(AUMID_REGISTRY_KEY.starts_with(r"HKCU\Software\Classes\AppUserModelId\"));
        assert_eq!(AUM_USER_MODEL_ID, "Pod.Desktop");

        let without_icon = aumid_registry_commands(None);
        assert_eq!(without_icon.len(), 1);
    }

    #[test]
    fn toast_wait_thread_budget_is_bounded() {
        for active in 0..MAX_TOAST_WAIT_THREADS {
            assert!(can_spawn_wait_thread(active), "并发 {active} 时仍可弹");
        }
        assert!(
            !can_spawn_wait_thread(MAX_TOAST_WAIT_THREADS),
            "达到上限后本次不弹（降级页内提示）"
        );
        assert!(!can_spawn_wait_thread(MAX_TOAST_WAIT_THREADS + 10));
    }
}
