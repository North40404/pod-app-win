//! P2-F 平台接线纯函数件（通知节流/关窗分支/键盘发送/通知正文）。

use super::super::state::{
    CloseAction, TOAST_BODY_MAX_CHARS, ToastGate, can_send_draft, close_action, notification_body,
};
use crate::ui_prefs::CloseBehavior;

// ------------------------------------------------------------------
// P2-F 平台接线纯函数单测（不启动 GUI）
// ------------------------------------------------------------------
// 注：多显示器 clamp / 物理像素↔点 / 窗口状态 JSON 迁移的单测在
// `platform::window_state::tests`；托盘事件映射在 `platform::tray::tests`；
// 单实例载荷校验/watcher 在 `platform::single_instance::tests`；深链与注册命令在
// `platform::deep_link::tests`；AUMID 命令与通知线程上限在 `platform::toast::tests`。

#[test]
fn toast_gate_merges_same_conversation_and_caps_global_rate() {
    let mut gate = ToastGate::default();
    // 同一会话 1s 内只弹一次（`desktop/01` §6.2「同会话短时间合并」）。
    assert!(gate.allow("c1", 10.0));
    assert!(!gate.allow("c1", 10.5));
    assert!(gate.allow("c1", 11.0), "满 1s 后允许再次通知");
    // 全局每秒最多 3 条：同一秒内第 2/3 个会话可弹，第 4 个被限流。
    let mut gate = ToastGate::default();
    assert!(gate.allow("c1", 20.0));
    assert!(gate.allow("c2", 20.0));
    assert!(gate.allow("c3", 20.0));
    assert!(!gate.allow("c4", 20.0), "全局每秒最多 3 条");
    assert!(gate.allow("c4", 21.0), "下一秒恢复");
}

/// 关窗分支（`desktop/01` §2.8）：托盘不可用恒退出；否则按设置项。
#[test]
fn close_action_honors_setting_and_tray_availability() {
    use CloseBehavior::{HideToTray, Quit};
    assert_eq!(
        close_action(true, HideToTray),
        CloseAction::HideToTray,
        "默认隐藏到托盘"
    );
    assert_eq!(close_action(true, Quit), CloseAction::Quit, "设置=退出");
    assert_eq!(
        close_action(false, HideToTray),
        CloseAction::Quit,
        "无托盘能力时隐藏后无法恢复 → 降级退出"
    );
    assert_eq!(close_action(false, Quit), CloseAction::Quit);
}

/// 键盘发送前置条件（动作层 `UiAction::SendMessage` → `can_send_draft`）：
/// 与 1.0.0-rc3 一致（草稿 trim 后非空 + 无在途发送）；键盘与点击「发送」共用 `send_draft`。
#[test]
fn keyboard_send_requires_non_empty_draft_and_no_in_flight() {
    assert!(can_send_draft("你好", 0));
    assert!(can_send_draft("  多行\n草稿  ", 0), "首尾空白不影响判定");
    assert!(!can_send_draft("", 0), "空草稿不发送");
    assert!(!can_send_draft("   \n\t ", 0), "纯空白草稿不发送");
    assert!(!can_send_draft("你好", 1), "有在途发送时不再发第二条");
    assert!(!can_send_draft("你好", 3));
}

#[test]
fn notification_body_uses_sender_and_truncates_first_line() {
    assert_eq!(notification_body("Alice", "你好\n第二行"), "Alice：你好");
    let long = "字".repeat(TOAST_BODY_MAX_CHARS + 10);
    let body = notification_body("群", &long);
    assert_eq!(
        body.chars().count(),
        "群：".chars().count() + TOAST_BODY_MAX_CHARS + 1
    );
    assert!(body.ends_with('…'));
    assert_eq!(notification_body("", "只有正文"), "只有正文");
}
