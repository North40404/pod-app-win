//! 一次性找回码模态（S4 §3.4；账号 v2 · task-102；对话框组件化 · task-105）。
//!
//! 注册/找回成功后**必须**由用户看到一次 `accountId` + `recoveryCode` 并点「我已保存」：
//! - recoveryCode 是账号找回的唯一凭证（泄露 = 账号被接管）；
//! - 只在本进程内存里存在到确认；不落盘、不写日志、不进事件调试输出；
//! - 关闭后设置页**不再显示**找回码（不提供查看/重新生成，S4 §12-4）。
//!
//! 交互约束：
//! - Esc/点击遮罩/关闭按钮都**不能**关闭本模态——唯一出口是「我已保存」按钮
//!   （[`crate::app::PodApp::confirm_recovery_code`]）；[`ModalFrame::not_closable`] 保证
//!   `should_close()` 不被调用，Esc 也不被本组件消费；
//! - 关闭前还必须完成**本地 6 位随机数字确认**（[`super::dialog::NumericConfirm`]，task-105）：
//!   用户必须原样输入弹窗里显示的数字，确认按钮才可用（防误触/强制确认已保存；该数字只是
//!   本地弹窗确认码，**不是找回码**，同样只在内存中展示、不落盘）。
//!
//! 分层：本模块只做绘制 + 组件内交互；机密读取/丢弃在 `app`（`copy_*`/`confirm_*`），
//! 不出现 HTTP/SQL/密钥类型。

use eframe::egui::{self, RichText};

use crate::app::{PodApp, RecoveryCodeModal, RecoveryCodeSource, format_recovery_code};
use crate::theme::ThemeTokens;
use crate::ui::buttons::{self, ButtonKind, ButtonSize};
use crate::ui::dialog::{ActionStyle, ModalFrame};

/// 找回码模态本帧动作（绘制结束后由 `app` 应用，避免闭包内可变借用）。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RecoveryModalAction {
    /// 点「我已保存，进入主界面」（本地数字确认已通过）。
    Confirm,
    /// 复制找回码（只影响按钮文案，不落盘）。
    CopyCode,
    /// 复制账号 ID（加好友用；不是凭证）。
    CopyAccountId,
}

/// 绘制一次性找回码模态（没有待确认的找回码时什么都不做）。
///
/// 必须最后绘制（覆盖在登录页/主界面之上）；`dialog_open` 已把它算作弹窗上下文，
/// 快捷键输入在模态打开时被阻塞。
pub fn recovery_code_modal(ctx: &egui::Context, app: &mut PodApp) {
    if app.recovery_modal.is_none() {
        return;
    }
    let theme = app.theme.clone();
    let action = {
        let Some(modal) = app.recovery_modal.as_mut() else {
            return;
        };
        recovery_code_modal_view(ctx, &theme, modal)
    };
    match action {
        Some(RecoveryModalAction::Confirm) => {
            app.confirm_recovery_code();
        }
        Some(RecoveryModalAction::CopyCode) => app.copy_recovery_code(),
        Some(RecoveryModalAction::CopyAccountId) => app.copy_recovery_account_id(),
        None => {}
    }
}

/// 纯绘制入口（返回本帧动作；不访问 [`PodApp`]，便于无头单测）。
///
/// 本函数**不调用** `ModalResponse::should_close()`：Esc/点遮罩一律不关闭（唯一出口是确认
/// 按钮），与 `app::overlay_escape_closes(OverlayLayer::RecoveryCode) == false` 一致。
pub fn recovery_code_modal_view(
    ctx: &egui::Context,
    theme: &ThemeTokens,
    modal: &mut RecoveryCodeModal,
) -> Option<RecoveryModalAction> {
    let colors = theme.colors;
    let sizes = theme.sizes;
    let grouped = format_recovery_code(&modal.recovery_code);
    let copied = modal.copied;
    let source = modal.source;
    let account_id = modal.account_id.clone();
    let mut copy_code = false;
    let mut copy_account = false;
    let outcome = ModalFrame::new("pod_recovery_code_modal", "恢复种子（只显示这一次）")
        .heading()
        .not_closable()
        .no_cancel()
        .confirm_label("我已保存，进入主界面")
        .confirm_style(ActionStyle::Accent)
        .confirm_enabled(modal.can_confirm())
        .footer_note("必须点「我已保存，进入主界面」才能关闭；关闭后本机不再保存恢复种子。")
        .show(ctx, theme, |ui, controls| {
            ui.add_space(sizes.space_s);
            ui.label(
                RichText::new(match source {
                    RecoveryCodeSource::Register => {
                "账号已创建。下面是账号 ID 和恢复种子，之后不会再显示："
                    }
                    RecoveryCodeSource::Recover => {
                "找回成功，旧设备与旧登录会话已失效。下面是新的恢复种子（旧种子已立即失效）："
                    }
                })
                .size(theme.font_body())
                .color(colors.text),
            );
            ui.add_space(sizes.space_m);

            // 警告（危险色）：找回码 = 账号唯一找回凭证。
            egui::Frame::new()
                .fill(colors.panel_alt)
                .corner_radius(sizes.radius_m as u8)
                .inner_margin(theme.margin(sizes.space_m, sizes.space_s))
                .show(ui, |ui| {
                    ui.label(
                        RichText::new(
                            "重要：恢复种子只显示这一次，丢失后无法找回；不要截图、不要发给任何人。\
                             客服也无法帮你找回。",
                        )
                        .size(theme.font_small())
                        .color(colors.danger),
                    );
                });
            ui.add_space(sizes.space_m);

            // accountId（不是凭证，可复制给好友加好友）。
            ui.label(
                RichText::new("账号 ID（加好友用，可复制；之后可在「设置 → 账号与设备」查看）")
                    .size(theme.font_small())
                    .color(colors.muted),
            );
            ui.horizontal(|ui| {
                ui.label(
                    RichText::new(&account_id)
                        .size(theme.font_body())
                        .monospace()
                        .color(colors.text),
                );
                if ui
                    .add(buttons::button(
                        theme,
                        ButtonKind::Secondary,
                        ButtonSize::Compact,
                        "复制账号 ID",
                    ))
                    .clicked()
                {
                    copy_account = true;
                }
            });
            ui.label(
                RichText::new("恢复种子只显示这一次；账号 ID 之后可在「设置 → 账号与设备」查看。")
                    .size(theme.font_small())
                    .color(colors.muted),
            );
            ui.add_space(sizes.space_s);

            // 恢复种子（分组展示，等宽；只读、不可滚轮外带）。
            ui.label(
                RichText::new("恢复种子（请立即抄到密码管理器/纸质记录）")
                    .size(theme.font_small())
                    .color(colors.muted),
            );
            ui.horizontal(|ui| {
                ui.label(
                    RichText::new(&grouped)
                        .size(theme.font_title())
                        .monospace()
                        .strong()
                        .color(colors.accent_strong),
                );
                let copy_label = if copied {
                    "已复制恢复种子"
                } else {
                    "复制恢复种子"
                };
                if ui
                    .add(buttons::button(
                        theme,
                        ButtonKind::Secondary,
                        ButtonSize::Compact,
                        copy_label,
                    ))
                    .clicked()
                {
                    copy_code = true;
                }
            });
            ui.add_space(sizes.space_s);
            ui.label(
                RichText::new("找回入口：登录页「找回账号」→ 输入恢复种子和新密码。")
                    .size(theme.font_small())
                    .color(colors.muted),
            );
            ui.add_space(sizes.space_m);

            // 本地 6 位数字确认（task-105）：必须原样输入才可点「我已保存」。
            ui.label(
                RichText::new("本地确认（防止误触；这串数字不是恢复种子，关闭后即失效）：")
                    .size(theme.font_small())
                    .color(colors.muted),
            );
            let confirm = modal.confirm.show(ui, theme);
            controls.confirm_enabled = confirm.matched;
            if !modal.confirm.input.is_empty() && !confirm.matched {
                ui.add_space(sizes.space_xs);
                ui.label(
                    RichText::new("输入不一致：必须原样输入上方的 6 位数字")
                        .size(theme.font_small())
                        .color(colors.danger),
                );
            }
        });
    if copy_account {
        return Some(RecoveryModalAction::CopyAccountId);
    }
    if copy_code {
        return Some(RecoveryModalAction::CopyCode);
    }
    if outcome.buttons.confirm_clicked() {
        Some(RecoveryModalAction::Confirm)
    } else {
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ui::dialog::{NumericConfirm, test_support};

    /// 无头跑一帧（绘制找回码模态，返回本帧动作 + 确认按钮中心）。
    fn frame(
        ctx: &egui::Context,
        events: Vec<egui::Event>,
        modal: &mut RecoveryCodeModal,
    ) -> (Option<RecoveryModalAction>, Option<egui::Pos2>) {
        let theme = ThemeTokens::dark();
        let (action, output) = test_support::run(ctx, events, |ui| {
            recovery_code_modal_view(ui.ctx(), &theme, modal)
        });
        let button = test_support::text_center(&output, "我已保存，进入主界面");
        output.drop_without_applying_deltas();
        (action, button)
    }

    /// 首帧预热：egui `Area`（模态）首帧只产生占位形状，第二帧才有文字/真实布局。
    fn warm_up(ctx: &egui::Context, modal: &mut RecoveryCodeModal) {
        let theme = ThemeTokens::dark();
        let (_, output) = test_support::run(ctx, Vec::new(), |ui| {
            let _ = recovery_code_modal_view(ui.ctx(), &theme, modal);
        });
        output.drop_without_applying_deltas();
    }

    /// 在确认按钮上点击两帧，返回本帧动作。
    fn click_confirm(
        ctx: &egui::Context,
        pos: egui::Pos2,
        modal: &mut RecoveryCodeModal,
    ) -> Option<RecoveryModalAction> {
        let theme = ThemeTokens::dark();
        let (action, output) = test_support::click(ctx, pos, |ui| {
            recovery_code_modal_view(ui.ctx(), &theme, modal)
        });
        output.drop_without_applying_deltas();
        action
    }

    /// Esc 事件（无修饰键按下）。
    fn escape() -> egui::Event {
        egui::Event::Key {
            key: egui::Key::Escape,
            physical_key: None,
            pressed: true,
            repeat: false,
            modifiers: egui::Modifiers::NONE,
        }
    }

    fn modal() -> RecoveryCodeModal {
        RecoveryCodeModal {
            recovery_code: "AAAAABBBBBCCCCCDDDDD".to_owned(),
            account_id: "acc0000000000".to_owned(),
            source: RecoveryCodeSource::Register,
            copied: false,
            confirm: NumericConfirm::new("012345"),
        }
    }

    /// 不输入/输错本地数字都不能确认（按钮禁用、点击无动作）；输对后点击才产生 Confirm。
    #[test]
    fn confirm_requires_exact_local_numeric_code() {
        let ctx = egui::Context::default();
        let mut modal = modal();
        warm_up(&ctx, &mut modal);
        // 未输入：绘制成功、按钮存在、点击无效。
        let (action, button) = frame(&ctx, Vec::new(), &mut modal);
        assert_eq!(action, None);
        assert!(!modal.can_confirm());
        let button = button.expect("确认按钮必须绘制");
        assert_eq!(
            click_confirm(&ctx, button, &mut modal),
            None,
            "未输入时点击确认无效"
        );

        // 输错：仍然无效（错误提示会改变弹窗高度，按钮位置每帧重新定位）。
        modal.confirm.input = "654321".to_owned();
        let (action, button) = frame(&ctx, Vec::new(), &mut modal);
        assert_eq!(action, None);
        assert!(!modal.can_confirm());
        let button = button.expect("确认按钮必须绘制");
        assert_eq!(
            click_confirm(&ctx, button, &mut modal),
            None,
            "输错时点击确认无效"
        );

        // 输对：确认按钮可用，点击产生 Confirm。
        modal.confirm.input = "012345".to_owned();
        let (action, button) = frame(&ctx, Vec::new(), &mut modal);
        assert_eq!(action, None);
        assert!(modal.can_confirm(), "输对后应允许确认");
        let button = button.expect("确认按钮必须绘制");
        assert_eq!(
            click_confirm(&ctx, button, &mut modal),
            Some(RecoveryModalAction::Confirm),
            "输对后点击确认按钮必须产生 Confirm"
        );
    }

    /// Esc/点遮罩不关闭找回码模态（`not_closable`）：动作仍为 `None`，模态保留。
    ///
    /// 注：egui `ModalResponse::should_close()` 的 Esc 判定依赖「上一帧是最上层 modal」，
    /// 所以先跑一帧建立 modal layer，再在下一帧按 Esc。
    #[test]
    fn escape_does_not_close_or_confirm() {
        let ctx = egui::Context::default();
        let mut modal = modal();
        warm_up(&ctx, &mut modal);
        assert_eq!(frame(&ctx, Vec::new(), &mut modal).0, None);
        assert_eq!(frame(&ctx, vec![escape()], &mut modal).0, None);
        assert!(!modal.can_confirm());
        // 模态仍在（可继续绘制，没有被 Esc 关掉）。
        assert_eq!(frame(&ctx, Vec::new(), &mut modal).0, None);
    }
}
