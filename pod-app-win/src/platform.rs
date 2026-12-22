//! 桌面平台集成（P2-E/F）：单实例、托盘、窗口状态、原生通知与平台事件队列、`pod://` 深链。
//!
//! 依据 `docs/pod-app/rust-rewrite/desktop/01-外壳与页面.md` 与实现参考
//! `desktop/06-平台集成参考.md`：
//! - §2.3 窗口状态持久化（物理像素位置 + scale + 点尺寸 + 最大化/全屏，多显示器 clamp）；
//! - §2.4 托盘（handler 唤醒、左键单击切换、右键菜单、`with_guid`、32×32 图标）；
//! - §2.5 单实例与唤醒（命名互斥量 + 唤醒文件队列 + watcher 线程；锁失败降级不 panic）；
//! - §2.8 退出顺序（停 worker → 存状态 → 释放锁 → `ViewportCommand::Close` → `on_exit`）；
//! - §6.2 原生 toast（`app_id` + HKCU AUMID 注册；点击等待线程限并发；失败降级、不崩 UI）；
//! - §6.4 `pod://` 深链（[`deep_link`]：纯函数解析 + `reg.exe` 注册 HKCU 协议）；
//! - §7.6 平台回调以 [`PlatformEvent`] 投回 UI 线程，与 core `Event` 分开命名空间；
//! - core/03 §3.3 设备密钥 DPAPI 持久化（[`dpapi`]：WinRT `DataProtectionProvider`
//!   `LOCAL=user` 用户级加密 + PODK 记录 + 原子写 + `%TEMP%` 降级；worker 经
//!   `keystore.rs` 的 `RuntimeKeyStore` 注入 `KeyStore`，支持重启自动登录）。
//!
//! 边界（冻结项）：
//! - 本模块**不依赖 `pod-core`、也不依赖 egui/eframe**（唤醒能力由 [`event_channel`] 的
//!   `wake` 回调注入，符合 `desktop/01` §1.3 分层）；
//! - 平台失败一律返回 `Result` 并记日志，不 panic（是否降级由 app 决定）；
//! - crate 级 `#![forbid(unsafe_code)]` 覆盖本模块：tray-icon / notify-rust / `reg.exe`
//!   调用均只用安全 API，依赖内部的 `unsafe` 由各 crate 自行审计。
//!
//! 接入点与初始化时机见 `pod-app-win/README.md` §平台模块。

// 本模块是平台能力库：对外 API 供 app.rs 按接入进度逐步使用，未接入前 dead_code/unused_imports
// 属预期（`Secondary::exit` 只在单实例分支、`Toast::with_notifier` 只在测试注入等）。
#![allow(dead_code, unused_imports)]

pub mod clipboard_paste;
pub mod deep_link;
pub mod dpapi;
pub mod file_picker;
pub mod folder_picker;
mod icon;
pub mod image_picker;
mod paths;
mod reg;
mod single_instance;
mod toast;
#[cfg(windows)]
mod tray;
mod window_state;
pub mod wipe;

#[cfg(test)]
pub(crate) mod test_support;

pub use icon::{AppIcon, IconError, app_icon, tray_icon_32, tray_png_bytes};
pub use paths::{
    APP_DIR_NAME, INSTANCE_SUBDIR, RUST_SUBDIR, STATE_DIR_ENV, WINDOW_STATE_FILE, app_state_dir,
    data_local_state_dir, instance_dir, local_base_dir, roaming_base_dir, temp_fallback_state_dir,
    window_state_path,
};
pub use single_instance::{
    APP_ID, DegradedRole, ForwardHook, InstanceRole, Primary, Secondary, SingleInstance,
    SingleInstanceError, WakeWatch, Wakeup,
};
pub use toast::{
    AUM_USER_MODEL_ID, AUMID_REGISTRY_KEY, MAX_TOAST_WAIT_THREADS, Notifier, Toast,
    ToastActivation, ToastError, ensure_aumid_registered,
};
#[cfg(windows)]
pub use tray::{
    MENU_QUIT_ID, MENU_TOGGLE_ID, TRAY_GUID, TRAY_ID, Tray, TrayError, click_to_platform,
    menu_to_platform, tray_event_to_platform,
};
pub use window_state::{
    DEFAULT_HEIGHT, DEFAULT_WIDTH, MIN_HEIGHT, MIN_WIDTH, MonitorRect, TITLEBAR_HEIGHT_PX,
    WindowState, centered_position_on_monitor, clamp_position_to_monitors,
};

use std::sync::mpsc::{self, Receiver};
use std::sync::{Arc, Mutex};
use std::time::Duration;

/// 平台事件：平台层 → UI 线程（`desktop/01` §7.6；**不进 core Command/Event**）。
///
/// 说明：`ShowWindow`/`HideWindow`/`ToggleWindow`/`Quit` 是 UI 内部动作事件（托盘/菜单产生），
/// 不属于 §7.6 冻结的「平台 → UI」集合；`DeepLink`/`WindowVisibility`/`DpiChanged` 是冻结集合
/// 的补齐项（预留：当前由 app 直接从启动 argv/ViewportInfo 读取，事件通道留作安装器/后续扩展）。
#[derive(Debug, Clone, PartialEq)]
pub enum PlatformEvent {
    /// 显示主窗口并置前（第二实例唤醒、通知点击）。
    ShowWindow,
    /// 隐藏主窗口到托盘（关窗默认行为，`desktop/01` §2.8）。
    HideWindow,
    /// 切换显示/隐藏（托盘左键单击、托盘菜单「显示/隐藏主窗口」）。
    ToggleWindow,
    /// 真正退出（托盘菜单；调用方按 §2.8 顺序：停 worker → 存窗口状态 → 释放锁 → Close）。
    Quit,
    /// 原生通知被点击（转 pending route `Chat{id}`，`desktop/01` §6.5）。
    ToastActivated {
        /// 点击的通知对应会话；未指定会话的通知为 `None`（只置前窗口）。
        conversation_id: Option<String>,
    },
    /// 第二实例命令行参数（含深链；交首实例统一解析，`desktop/01` §2.5）。
    SecondInstance {
        /// 第二实例完整 argv（含可执行文件路径）。
        argv: Vec<String>,
    },
    /// 外部深链 URI（§6.4/§7.6 冻结事件；供安装器/协议激活等平台侧入口透传。
    /// `pod://` 解析统一走 [`deep_link::parse`]，平台层不做业务解释）。
    DeepLink {
        /// 原始 URI（解析失败由 app 记日志忽略）。
        uri: String,
    },
    /// 窗口可见性变化（§7.6 冻结事件；通知/降载决策用）。
    ///
    /// 注意：顶层窗口可见性由 app 通过 `ViewportInfo` 自跟踪；本事件为平台侧补报预留
    /// （如托盘侧感知到隐藏），app 收到后同步 `window_visible` 状态。
    WindowVisibility(bool),
    /// DPI/缩放变化（§7.6 冻结事件；去抖后投递一次，供 S5 档位重算/布局失效）。
    ///
    /// 当前 app 从 `ViewportInfo.native_pixels_per_point` 自行检测；本变体为事件化预留。
    DpiChanged {
        /// 新 `pixels_per_point`（egui 点）。
        pixels_per_point: f32,
    },
}

/// 平台事件投递器：可克隆、跨线程（后台 toast 点击等待线程、单实例 watcher 也会用）。
///
/// 每次投递后都会调用创建 [`event_channel`] 时注入的 `wake`（`egui::Context::request_repaint`），
/// 保证隐藏到托盘/最小化（无帧）时平台事件也能立即被 UI 消费。
pub type PlatformEventSink = Arc<dyn Fn(PlatformEvent) + Send + Sync + 'static>;

/// 平台事件接收端：UI 线程单一消费者，每帧 [`PlatformEvents::drain`] 一次。
pub struct PlatformEvents {
    rx: Receiver<PlatformEvent>,
}

impl PlatformEvents {
    /// 非阻塞排空全部待处理事件（保持投递顺序）。
    pub fn drain(&self) -> Vec<PlatformEvent> {
        self.rx.try_iter().collect()
    }

    /// 带超时阻塞等待一条事件：仅供测试/联调（UI 帧内不得阻塞）。
    pub fn recv_timeout(&self, timeout: Duration) -> Option<PlatformEvent> {
        self.rx.recv_timeout(timeout).ok()
    }
}

/// 建平台事件通道：`sink` 交给各平台组件，[`PlatformEvents`] 留在 UI 线程。
///
/// `wake` 由 app 注入（典型 `egui::Context::request_repaint`），使平台模块本身不依赖 egui；
/// 托盘 handler / 单实例 watcher / toast 点击线程投递事件后会立即唤醒 UI（§2.2/§3.3/§7.1）。
pub fn event_channel(
    wake: impl Fn() + Send + Sync + 'static,
) -> (PlatformEventSink, PlatformEvents) {
    let (tx, rx) = mpsc::channel();
    let tx = Arc::new(Mutex::new(tx));
    let wake: Arc<dyn Fn() + Send + Sync> = Arc::new(wake);
    let sink: PlatformEventSink = Arc::new(move |event| {
        if let Ok(tx) = tx.lock() {
            // 接收端只在 UI 线程，且应用退出时一起 drop；发送失败（通道关闭）不是错误。
            let _ = tx.send(event);
        }
        // 无帧（隐藏到托盘/最小化）时也必须唤醒 UI，否则事件要等下一次心跳。
        wake();
    });
    (sink, PlatformEvents { rx })
}

/// 平台层统一告警日志（P2-G：写 [`crate::logging`] 落盘日志；`POD_LOG_STDERR=1` 时同时 stderr）。
pub(crate) fn log_warn(message: &str) {
    crate::warn!("platform", "{message}");
}

/// 平台层信息日志（单实例/托盘/深链/通知的成功路径；P2-G 诊断）。
pub(crate) fn log_info(message: &str) {
    crate::info!("platform", "{message}");
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::thread;

    #[test]
    fn event_channel_roundtrip_preserves_order() {
        let (sink, events) = event_channel(|| {});
        sink(PlatformEvent::ShowWindow);
        sink(PlatformEvent::SecondInstance {
            argv: vec!["pod-app-win.exe".to_owned(), "pod://chat/c1".to_owned()],
        });

        assert_eq!(
            events.drain(),
            vec![
                PlatformEvent::ShowWindow,
                PlatformEvent::SecondInstance {
                    argv: vec!["pod-app-win.exe".to_owned(), "pod://chat/c1".to_owned()],
                },
            ]
        );
        assert!(events.drain().is_empty());
    }

    #[test]
    fn sink_is_send_sync_across_threads() {
        let (sink, events) = event_channel(|| {});
        let worker_sink = Arc::clone(&sink);
        thread::spawn(move || worker_sink(PlatformEvent::HideWindow))
            .join()
            .expect("后台线程投递");

        assert_eq!(
            events.recv_timeout(Duration::from_secs(5)),
            Some(PlatformEvent::HideWindow)
        );
    }

    #[test]
    fn sink_calls_wake_on_every_event() {
        // 平台模块不依赖 egui：唤醒由注入回调完成（托盘 handler/单实例 watcher 无帧也能唤醒）。
        let wakes = Arc::new(AtomicUsize::new(0));
        let counter = Arc::clone(&wakes);
        let (sink, events) = event_channel(move || {
            counter.fetch_add(1, Ordering::Relaxed);
        });
        sink(PlatformEvent::ToggleWindow);
        sink(PlatformEvent::Quit);
        assert_eq!(wakes.load(Ordering::Relaxed), 2, "每次投递都必须唤醒 UI");
        assert_eq!(events.drain().len(), 2);
    }

    #[test]
    fn frozen_events_are_exposed_with_reserved_variants() {
        // §7.6 冻结集合：ToastActivated/SecondInstance/DeepLink/WindowVisibility/DpiChanged。
        let events = [
            PlatformEvent::ToastActivated {
                conversation_id: Some("c1".to_owned()),
            },
            PlatformEvent::DeepLink {
                uri: "pod://chat/c1".to_owned(),
            },
            PlatformEvent::WindowVisibility(false),
            PlatformEvent::DpiChanged {
                pixels_per_point: 1.5,
            },
        ];
        assert!(matches!(
            events.first(),
            Some(PlatformEvent::ToastActivated { .. })
        ));
        assert!(matches!(
            events.get(1),
            Some(PlatformEvent::DeepLink { uri }) if uri == "pod://chat/c1"
        ));
        assert_eq!(events.get(2), Some(&PlatformEvent::WindowVisibility(false)));
        assert!(matches!(
            events.get(3),
            Some(PlatformEvent::DpiChanged { .. })
        ));
    }
}
