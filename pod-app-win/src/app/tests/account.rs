//! 账号 v2（task-102/task-105）：找回码展示/确认与清空本机数据二次确认。

use super::super::state::{
    ClearLocalDataDialog, OVERLAY_STACK, OverlayLayer, RecoveryCodeModal, RecoveryCodeSource,
    format_recovery_code, overlay_escape_closes,
};
use crate::ui::dialog;

// ------------------------------------------------------------------
// 账号 v2（task-102）：找回码展示/确认、清空本机数据二次确认
// ------------------------------------------------------------------

/// 一次性找回码分组展示（S4 §3.5：每 5 位一组；大小写/分隔符归一）。
#[test]
fn recovery_code_formatting_groups_every_five_chars() {
    assert_eq!(
        format_recovery_code("AAAAABBBBBCCCCCDDDDD"),
        "AAAAA-BBBBB-CCCCC-DDDDD"
    );
    // 已分组/小写/带空格输入归一为同一展示形（找回页输入同样忽略分隔符）。
    assert_eq!(
        format_recovery_code("aaaaa-bbbbb ccccc\tddddd"),
        "AAAAA-BBBBB-CCCCC-DDDDD"
    );
    // 不足一组/多余字符按实际分组（服务端权威判长度）。
    assert_eq!(format_recovery_code("ABCDE"), "ABCDE");
    assert_eq!(format_recovery_code("ABCDEF"), "ABCDE-F");
    assert_eq!(format_recovery_code(""), "");
}

/// S4 §3.4：一次性找回码**必须确认**——Esc/遮罩不能关闭；其它浮层可以。
#[test]
fn recovery_code_modal_requires_explicit_confirmation() {
    assert!(
        !overlay_escape_closes(OverlayLayer::RecoveryCode),
        "找回码模态必须点「我已保存」，Esc 不得关闭"
    );
    for layer in [
        OverlayLayer::DeviceRequestPopup,
        OverlayLayer::Viewer,
        OverlayLayer::Reader,
        OverlayLayer::AgentCreate,
        OverlayLayer::AgentEdit,
        OverlayLayer::ClearLocalData,
        OverlayLayer::ClearChat,
        OverlayLayer::DeviceRename,
    ] {
        assert!(overlay_escape_closes(layer), "{layer:?} 应允许 Esc 关闭");
    }
    // 层级顺序冻结：找回码在最上层（阻塞其它输入）。
    assert_eq!(OVERLAY_STACK.last(), Some(&OverlayLayer::RecoveryCode));
    assert_eq!(OVERLAY_STACK.len(), 9);
    assert_eq!(
        OVERLAY_STACK.first(),
        Some(&OverlayLayer::DeviceRequestPopup),
        "全局新设备请求弹窗优先响应 Esc（先于其它浮层）"
    );
}

/// 一次性找回码模态的**本地 6 位数字确认**（task-105）：不输入/输错不能确认，输对才可确认。
///
/// 确认码格式/严格匹配的纯函数单测在 `ui::dialog`（`NumericConfirm`）；这里验证模态状态接线。
#[test]
fn recovery_code_modal_requires_local_numeric_confirm() {
    let mut modal = RecoveryCodeModal {
        recovery_code: "AAAAABBBBBCCCCCDDDDD".to_owned(),
        account_id: "acc0000000000".to_owned(),
        source: RecoveryCodeSource::Register,
        copied: false,
        confirm: dialog::NumericConfirm::new("012345"),
    };
    assert!(!modal.can_confirm(), "未输入本地数字确认时不得确认");
    modal.confirm.input = "654321".to_owned();
    assert!(!modal.can_confirm(), "输错本地数字确认时不得确认");
    modal.confirm.input = "012345".to_owned();
    assert!(modal.can_confirm(), "原样输入 6 位数字后才可确认");
}

/// 清空本机数据弹窗状态（task-105 迁移到 `ui::dialog`）：初始未匹配，严格匹配后才可执行。
#[test]
fn clear_local_data_dialog_tracks_numeric_confirm_state() {
    let mut dialog = ClearLocalDataDialog {
        confirm: dialog::NumericConfirm::new("000123"),
        error: None,
    };
    assert_eq!(dialog.confirm.code.len(), 6);
    assert_eq!(dialog.error, None);
    assert!(!dialog.confirm.matches(), "初始输入为空不得通过");
    dialog.confirm.input = "123".to_owned();
    assert!(!dialog.confirm.matches(), "长度不足不得通过");
    dialog.confirm.input = " 000123 ".to_owned();
    assert!(dialog.confirm.matches(), "忽略首尾空白后严格匹配");
}
