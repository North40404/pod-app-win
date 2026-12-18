//! Windows 托盘图标与菜单（`desktop/01` §2.4；实现要点见 `06-平台集成参考` §2）。
//!
//! - **事件用 handler 模式**：`TrayIconEvent::set_event_handler` / `MenuEvent::set_event_handler`
//!   把点击/菜单直接转成 [`PlatformEvent`]（`sink` 自带 `request_repaint` 唤醒），
//!   不再每帧 `poll()`——设置 handler 后 `receiver()` 收不到事件，靠 `poll` 会永远空转；
//! - **左键单击（Up）切换显示/隐藏**；不绑双击：Windows 一次双击会先派发 `Click`，
//!   同时绑「单击=切换 + 双击=置前」会先 toggle 再 show，窗口可能被藏掉（§2.4）；
//! - 右键菜单「显示/隐藏主窗口」+「退出 Pod」（`menu_on_left_click(false)`）；
//! - `with_guid` 固定 Windows 的「固定到任务栏/溢出区」记忆（换版本目录不丢）；
//! - 托盘图标用 32×32（通知区域实际 16/32px，64×64 交给系统缩放会发虚，§2.3）。
//!
//! 平台限制（tray-icon 0.28）：必须在**已有 winit/eframe 事件循环的线程**（UI 线程）上创建；
//! `Tray` 不是 `Send`。创建失败（无托盘能力/图标解码失败）返回 [`TrayError`]，由 app 降级为
//! 「关窗即退出」（§2.4）；`explorer` 未就绪时创建成功也可能延迟可见，不要据此永久降级。

use std::cell::Cell;
use std::time::{Duration, Instant};

use tray_icon::menu::{IsMenuItem, Menu, MenuEvent, MenuId, MenuItem, PredefinedMenuItem};
use tray_icon::{Icon, MouseButton, MouseButtonState, TrayIcon, TrayIconBuilder, TrayIconEvent};

use super::PlatformEvent;
use super::PlatformEventSink;
use super::icon::{self, IconError};

/// 托盘图标 ID（用于过滤托盘事件；多图标时只认自己）。
pub const TRAY_ID: &str = "pod-tray";
/// 菜单项 ID：「显示/隐藏主窗口」。
pub const MENU_TOGGLE_ID: &str = "pod.tray.toggle";
/// 菜单项 ID：「退出 Pod」。
pub const MENU_QUIT_ID: &str = "pod.tray.quit";
/// 固定托盘 GUID（Windows 用它记住图标是否被固定/收进溢出区；跨版本目录稳定）。
pub const TRAY_GUID: u128 = 0x506f_6454_7261_795f_9110_7a7d_1e2f_3b4c;
/// `set_tooltip` 失败日志限频（首次必记，之后每 60s 最多一条）。
///
/// Windows 上 `Shell_NotifyIcon(NIM_MODIFY)` 在 explorer 未就绪/任务栏重建期间会返回
/// `os error -2147467259`（`E_FAIL`）；未读数每次变化都会尝试更新 tooltip，不设限频会刷屏
/// 日志，而该失败不影响托盘点击/菜单（行为保持不变，只降日志噪声）。
const TOOLTIP_WARN_INTERVAL: Duration = Duration::from_secs(60);

/// 托盘初始化/运行错误（图标解码或系统调用失败；不 panic，由 app 降级）。
#[derive(Debug)]
pub enum TrayError {
    /// 图标资源解码失败。
    Icon(IconError),
    /// 托盘/菜单系统调用失败（含「不在主线程」）。
    Backend(String),
}

impl std::fmt::Display for TrayError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            TrayError::Icon(error) => write!(f, "托盘图标不可用：{error}"),
            TrayError::Backend(message) => write!(f, "托盘不可用：{message}"),
        }
    }
}

impl std::error::Error for TrayError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            TrayError::Icon(error) => Some(error),
            TrayError::Backend(_) => None,
        }
    }
}

/// 托盘图标 + 菜单（UI 线程持有）。
pub struct Tray {
    /// 保留图标句柄：drop 即移除托盘图标（`TrayIcon::Drop` 会 `NIM_DELETE`）。
    icon: TrayIcon,
    /// 「显示/隐藏主窗口」菜单项：随窗口可见性更新文案。
    toggle_item: MenuItem,
    window_visible: Cell<bool>,
    /// 上次 tooltip 失败日志时间（限频见 [`TOOLTIP_WARN_INTERVAL`]）。
    last_tooltip_warn: Cell<Option<Instant>>,
}

impl std::fmt::Debug for Tray {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Tray")
            .field("window_visible", &self.window_visible.get())
            .finish_non_exhaustive()
    }
}

impl Tray {
    /// 创建托盘图标与菜单，并注册全局事件 handler（必须在 UI 线程调用）。
    ///
    /// handler 在进程内只设置一次（tray-icon 用 `OnceLock`）；重复创建 `Tray` 不会重复注册。
    pub fn new(sink: PlatformEventSink) -> Result<Self, TrayError> {
        // 先建图标（解码失败无需注册任何 handler）。
        let image = icon::tray_icon_32().map_err(TrayError::Icon)?;
        let icon = Icon::from_rgba(image.rgba, image.width, image.height)
            .map_err(|error| TrayError::Backend(format!("图标像素无效：{error}")))?;

        let toggle_item = MenuItem::with_id(MenuId::new(MENU_TOGGLE_ID), "隐藏主窗口", true, None);
        let quit_item = MenuItem::with_id(MenuId::new(MENU_QUIT_ID), "退出 Pod", true, None);
        let separator = PredefinedMenuItem::separator();
        let items: [&dyn IsMenuItem; 3] = [&toggle_item, &separator, &quit_item];
        let menu =
            Menu::with_items(&items).map_err(|error| TrayError::Backend(error.to_string()))?;

        let tray_icon = TrayIconBuilder::new()
            .with_id(TRAY_ID)
            .with_guid(TRAY_GUID)
            .with_icon(icon)
            .with_tooltip("Pod")
            .with_menu(Box::new(menu))
            // 左键不弹菜单：单击=切换窗口，右键=菜单（§2.4 交互）。
            .with_menu_on_left_click(false)
            .build()
            .map_err(|error| TrayError::Backend(error.to_string()))?;

        // 点击 → PlatformEvent（sink 内部 send + request_repaint 唤醒 UI）。
        let click_sink = std::sync::Arc::clone(&sink);
        TrayIconEvent::set_event_handler(Some(move |event: TrayIconEvent| {
            if let Some(platform_event) = tray_event_to_platform(&event) {
                click_sink(platform_event);
            }
        }));
        // 菜单 → PlatformEvent（MenuEvent handler 可替换，避免重复 handler 丢事件）。
        MenuEvent::set_event_handler(Some(std::sync::Arc::new(move |event: MenuEvent| {
            if let Some(platform_event) = menu_to_platform(&event.id) {
                sink(platform_event);
            }
        })));

        Ok(Self {
            icon: tray_icon,
            toggle_item,
            window_visible: Cell::new(true),
            last_tooltip_warn: Cell::new(None),
        })
    }

    /// 更新「显示/隐藏主窗口」菜单文案与内部可见性状态（窗口显示/隐藏、最小化时调用）。
    pub fn set_window_visible(&self, visible: bool) {
        if self.window_visible.get() == visible {
            return;
        }
        self.window_visible.set(visible);
        self.toggle_item.set_text(if visible {
            "隐藏主窗口"
        } else {
            "显示主窗口"
        });
    }

    /// 当前记录的窗口可见性（由 [`Self::set_window_visible`] 同步，供 app 判定通知触发）。
    pub fn window_visible(&self) -> bool {
        self.window_visible.get()
    }

    /// 更新托盘悬浮提示（未读数/通知降级提示用；失败只记日志，且限频）。
    ///
    /// 失败不改变行为（点击/菜单照常），仅降低日志噪声：首次失败必记，之后每
    /// [`TOOLTIP_WARN_INTERVAL`] 最多一条（见 [`Self::warn_tooltip_failure`]）。
    pub fn set_tooltip(&self, tooltip: &str) {
        if let Err(error) = self.icon.set_tooltip(Some(tooltip)) {
            self.warn_tooltip_failure(&error);
        }
    }

    /// tooltip 失败日志限频（首次必记，之后每 [`TOOLTIP_WARN_INTERVAL`] 一条）。
    fn warn_tooltip_failure(&self, error: &tray_icon::Error) {
        let now = Instant::now();
        if !tooltip_warn_due(self.last_tooltip_warn.get(), now) {
            return;
        }
        self.last_tooltip_warn.set(Some(now));
        super::log_warn(&format!(
            "托盘工具提示更新失败（仅日志、限频 {}s，托盘点击/菜单不受影响）：{error}",
            TOOLTIP_WARN_INTERVAL.as_secs()
        ));
    }

    /// 显式移除托盘图标（退出时在消息泵仍存活时调用，避免残影）。
    pub fn remove(&mut self) {
        if let Err(error) = self.icon.set_visible(false) {
            super::log_warn(&format!("托盘图标移除失败（进程退出会兜底）：{error}"));
        }
    }
}

/// 托盘点击事件 → [`PlatformEvent`]（纯函数，可单测；未知 id/双击/其它按钮一律忽略）。
#[must_use]
pub fn tray_event_to_platform(event: &TrayIconEvent) -> Option<PlatformEvent> {
    if event.id() != TRAY_ID {
        return None;
    }
    match event {
        TrayIconEvent::Click {
            button,
            button_state,
            ..
        } => click_to_platform(*button, *button_state),
        // 双击不绑动作：Windows 双击会先派发 Click（§2.4）。
        _ => None,
    }
}

/// 左键抬起（Click Up）→ 切换显示/隐藏；其余按钮/状态忽略。
#[must_use]
pub fn click_to_platform(
    button: MouseButton,
    button_state: MouseButtonState,
) -> Option<PlatformEvent> {
    (button == MouseButton::Left && button_state == MouseButtonState::Up)
        .then_some(PlatformEvent::ToggleWindow)
}

/// 菜单项 id → [`PlatformEvent`]（纯函数，可单测；未知 id 忽略）。
#[must_use]
pub fn menu_to_platform(id: &MenuId) -> Option<PlatformEvent> {
    if id == MENU_TOGGLE_ID {
        Some(PlatformEvent::ToggleWindow)
    } else if id == MENU_QUIT_ID {
        Some(PlatformEvent::Quit)
    } else {
        None
    }
}

/// tooltip 失败是否该记日志（纯函数，便于单测）：从未记过必记，之后每
/// [`TOOLTIP_WARN_INTERVAL`] 一条（`os error -2147467259` 等瞬时失败不刷屏）。
#[must_use]
fn tooltip_warn_due(last: Option<Instant>, now: Instant) -> bool {
    last.is_none_or(|last| now.duration_since(last) >= TOOLTIP_WARN_INTERVAL)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn left_click_up_toggles_and_other_buttons_are_ignored() {
        assert_eq!(
            click_to_platform(MouseButton::Left, MouseButtonState::Up),
            Some(PlatformEvent::ToggleWindow)
        );
        assert_eq!(
            click_to_platform(MouseButton::Left, MouseButtonState::Down),
            None,
            "按下不动作，避免一次点击触发两次切换"
        );
        assert_eq!(
            click_to_platform(MouseButton::Right, MouseButtonState::Up),
            None,
            "右键交给菜单，不切换窗口"
        );
        assert_eq!(
            click_to_platform(MouseButton::Middle, MouseButtonState::Up),
            None
        );
    }

    #[test]
    fn menu_ids_map_to_toggle_and_quit() {
        assert_eq!(
            menu_to_platform(&MenuId::new(MENU_TOGGLE_ID)),
            Some(PlatformEvent::ToggleWindow)
        );
        assert_eq!(
            menu_to_platform(&MenuId::new(MENU_QUIT_ID)),
            Some(PlatformEvent::Quit)
        );
        assert_eq!(menu_to_platform(&MenuId::new("pod.tray.unknown")), None);
    }

    #[test]
    fn tray_identity_and_guid_are_stable_contracts() {
        // 图标 id / 菜单 id / GUID 都是跨版本稳定契约（固定到任务栏记忆、外部诊断）。
        assert_eq!(TRAY_ID, "pod-tray");
        assert_eq!(MENU_TOGGLE_ID, "pod.tray.toggle");
        assert_eq!(MENU_QUIT_ID, "pod.tray.quit");
        assert_eq!(TRAY_GUID, 0x506f_6454_7261_795f_9110_7a7d_1e2f_3b4c);
    }

    /// tooltip 失败日志限频：首次必记，同一窗口内不再记，超过间隔恢复。
    #[test]
    fn tooltip_failure_logging_is_throttled() {
        let now = Instant::now();
        assert!(tooltip_warn_due(None, now), "首次失败必须记日志");
        assert!(!tooltip_warn_due(Some(now), now), "同一时刻重复失败不记");
        assert!(!tooltip_warn_due(
            Some(now),
            now + TOOLTIP_WARN_INTERVAL - Duration::from_millis(1)
        ));
        assert!(
            tooltip_warn_due(Some(now), now + TOOLTIP_WARN_INTERVAL),
            "超过限频间隔恢复记录"
        );
    }
}
