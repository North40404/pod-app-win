//! 新建/编辑 Agent 弹窗测试（拆分自 `ui/contacts.rs` 内联测试；断言原样保留）。

use eframe::egui;
use pod_core::runtime::{AGENT_NAME_MAX_CHARS, AgentAttachState, DEFAULT_AGENT_VISIBILITY};

use super::agent;
use crate::theme::ThemeTokens;
use crate::ui::contacts::{
    AgentCreateAction, AgentCreateDialog, AgentEditAction, AgentEditDialog, agent_create_dialog,
    agent_edit_dialog, agent_edit_payload,
};

#[test]
fn create_dialog_defaults_to_private_and_my_assistant() {
    let dialog = AgentCreateDialog::new();
    assert_eq!(dialog.name, "我的助手");
    assert_eq!(dialog.visibility, "private");
    assert!(!dialog.submitting);
    assert_eq!(dialog.error, None);
    assert_eq!(AgentCreateDialog::default(), dialog);
    assert_eq!(DEFAULT_AGENT_VISIBILITY, "private");
    assert_eq!(AGENT_NAME_MAX_CHARS, 32);
}

/// 无头绘制弹窗：默认态 / 提交中 / 错误态都绘制且不 panic（无输入 → 无动作）。
#[test]
fn agent_create_dialog_renders_headless_without_action() {
    let ctx = egui::Context::default();
    let theme = ThemeTokens::dark();
    let screen = egui::Rect::from_min_size(egui::pos2(0.0, 0.0), egui::vec2(1024.0, 768.0));
    let mut dialog = AgentCreateDialog::new();
    let output = ctx.run_ui(
        egui::RawInput {
            screen_rect: Some(screen),
            ..egui::RawInput::default()
        },
        |ui| {
            for status in [
                (false, None),
                (true, None),
                (
                    false,
                    Some("创建 agent 失败（agent_limit_reached）：数量已达上限"),
                ),
            ] {
                dialog.submitting = status.0;
                dialog.error = status.1.map(str::to_owned);
                let action = agent_create_dialog(ui.ctx(), &theme, &mut dialog);
                assert_eq!(action, None, "无输入时弹窗不应产生动作");
            }
        },
    );
    let shapes = output.shapes.len();
    output.drop_without_applying_deltas();
    assert!(shapes > 0, "弹窗必须绘制内容（标题/输入/按钮）");
}

/// 新建/编辑 Agent 弹窗 Esc = 取消（ModalFrame 关闭语义与 rc3 一致）。
///
/// 注：egui `ModalResponse::should_close()` 的 Esc 判定依赖「上一帧是最上层 modal」，
/// 所以无头测试先跑一帧建立 modal layer，再在下一帧按 Esc（与真实逐帧渲染一致）。
#[test]
fn agent_dialogs_escape_cancels() {
    use crate::ui::dialog::test_support;

    let ctx = egui::Context::default();
    let theme = ThemeTokens::dark();
    theme.apply(&ctx);
    let escape = vec![egui::Event::Key {
        key: egui::Key::Escape,
        physical_key: None,
        pressed: true,
        repeat: false,
        modifiers: egui::Modifiers::NONE,
    }];
    let mut create = AgentCreateDialog::new();
    let (_, output) = test_support::run(&ctx, Vec::new(), |ui| {
        let _ = agent_create_dialog(ui.ctx(), &theme, &mut create);
    });
    output.drop_without_applying_deltas();
    let (action, output) = test_support::run(&ctx, escape.clone(), |ui| {
        agent_create_dialog(ui.ctx(), &theme, &mut create)
    });
    output.drop_without_applying_deltas();
    assert_eq!(
        action,
        Some(AgentCreateAction::Cancel),
        "新建弹窗 Esc 必须取消"
    );

    let mut edit = AgentEditDialog::from_agent(&agent(
        "a1",
        "Pod 助手",
        "🤖",
        AgentAttachState::AttachedOnline,
    ));
    let (_, output) = test_support::run(&ctx, Vec::new(), |ui| {
        let _ = agent_edit_dialog(ui.ctx(), &theme, &mut edit);
    });
    output.drop_without_applying_deltas();
    let (action, output) = test_support::run(&ctx, escape, |ui| {
        agent_edit_dialog(ui.ctx(), &theme, &mut edit)
    });
    output.drop_without_applying_deltas();
    assert_eq!(
        action,
        Some(AgentEditAction::Cancel),
        "编辑弹窗 Esc 必须取消"
    );
}

/// 新建 Agent 弹窗按钮流程：点「创建」= 提交，点「取消」= 取消（同宽同高组件回归）。
///
/// 注：`theme.apply` 后的第一帧不产生文字绘制（字体/样式首帧预热），先跑一帧再取按钮位置。
#[test]
fn agent_create_dialog_click_buttons_flow() {
    use crate::ui::dialog::test_support;

    let ctx = egui::Context::default();
    let theme = ThemeTokens::dark();
    theme.apply(&ctx);
    let mut dialog = AgentCreateDialog::new();
    let (_, output) = test_support::run(&ctx, Vec::new(), |ui| {
        let _ = agent_create_dialog(ui.ctx(), &theme, &mut dialog);
    });
    output.drop_without_applying_deltas();
    let (_, output) = test_support::run(&ctx, Vec::new(), |ui| {
        agent_create_dialog(ui.ctx(), &theme, &mut dialog)
    });
    let confirm_pos = test_support::text_center(&output, "创建");
    let cancel_pos = test_support::text_center(&output, "取消");
    output.drop_without_applying_deltas();
    let confirm_pos = confirm_pos.expect("「创建」按钮必须绘制");
    let cancel_pos = cancel_pos.expect("「取消」按钮必须绘制");

    let (action, output) = test_support::click(&ctx, confirm_pos, |ui| {
        agent_create_dialog(ui.ctx(), &theme, &mut dialog)
    });
    output.drop_without_applying_deltas();
    assert_eq!(
        action,
        Some(AgentCreateAction::Submit),
        "点「创建」必须提交（名字默认合法）"
    );

    let (action, output) = test_support::click(&ctx, cancel_pos, |ui| {
        agent_create_dialog(ui.ctx(), &theme, &mut dialog)
    });
    output.drop_without_applying_deltas();
    assert_eq!(
        action,
        Some(AgentCreateAction::Cancel),
        "点「取消」必须取消弹窗"
    );
}

// -----------------------------------------------------------------
// rc3 弹窗按钮（token 尺寸、同宽同高、提交中禁用；task-105 起由 ui::dialog 统一渲染）
// -----------------------------------------------------------------

/// 弹窗「确认/取消」按钮：同宽同高（theme token）、同一字号、右对齐、间距 token。
#[test]
fn dialog_action_buttons_share_token_size_and_right_align() {
    use crate::ui::dialog::{ActionStyle, action_buttons};

    let ctx = egui::Context::default();
    let theme = ThemeTokens::dark();
    theme.apply(&ctx);
    let page_width = 480.0_f32;
    let screen = egui::Rect::from_min_size(egui::pos2(0.0, 0.0), egui::vec2(page_width, 400.0));
    let expected = theme.dialog_button_size();
    let output = ctx.run_ui(
        egui::RawInput {
            screen_rect: Some(screen),
            ..egui::RawInput::default()
        },
        |ui| {
            let buttons = action_buttons(
                ui,
                &theme,
                "创建中…",
                true,
                ActionStyle::Normal,
                Some(("取消", true)),
            );
            let cancel = buttons.cancel.as_ref().expect("默认有取消按钮");
            assert_eq!(
                buttons.confirm.rect.size(),
                expected,
                "确认按钮尺寸必须取 theme token（同宽同高）"
            );
            assert_eq!(
                cancel.rect.size(),
                expected,
                "取消按钮尺寸必须与确认完全一致（rc2 的 `.small()` 缺陷）"
            );
            assert!(
                (cancel.rect.right() + theme.sizes.dialog_action_gap - buttons.confirm.rect.left())
                    .abs()
                    <= 0.5,
                "按钮间距必须取 dialog_action_gap：{:?} vs {:?}",
                cancel.rect,
                buttons.confirm.rect
            );
            assert!(
                (buttons.confirm.rect.right() - page_width).abs() <= 0.5,
                "按钮组应右对齐：{:?}",
                buttons.confirm.rect
            );
        },
    );
    output.drop_without_applying_deltas();
}

/// 提交中两个按钮都禁用（防重复提交 + 防在途关窗丢失回填）。
#[test]
fn dialog_action_buttons_disable_both_while_submitting() {
    use crate::ui::dialog::{ActionStyle, action_buttons};

    let ctx = egui::Context::default();
    let theme = ThemeTokens::dark();
    theme.apply(&ctx);
    let output = ctx.run_ui(egui::RawInput::default(), |ui| {
        let idle = action_buttons(
            ui,
            &theme,
            "创建",
            true,
            ActionStyle::Normal,
            Some(("取消", true)),
        );
        assert!(idle.confirm.enabled());
        assert!(idle.cancel.as_ref().is_some_and(egui::Response::enabled));
        let submitting = action_buttons(
            ui,
            &theme,
            "创建中…",
            false,
            ActionStyle::Normal,
            Some(("取消", false)),
        );
        assert!(!submitting.confirm.enabled(), "提交中「创建/保存」必须禁用");
        assert!(
            !submitting
                .cancel
                .as_ref()
                .is_some_and(egui::Response::enabled),
            "提交中「取消」必须一并禁用"
        );
    });
    output.drop_without_applying_deltas();
}

// -----------------------------------------------------------------
// 编辑 Agent 弹窗（1.0.0-rc3）
// -----------------------------------------------------------------

#[test]
fn edit_dialog_defaults_from_agent_row() {
    let private = agent("a1", "Pod 助手", "🤖", AgentAttachState::AttachedOnline);
    let dialog = AgentEditDialog::from_agent(&private);
    assert_eq!(dialog.agent_id, "a1");
    assert_eq!(dialog.name, "Pod 助手");
    assert_eq!(dialog.visibility, DEFAULT_AGENT_VISIBILITY);
    assert_eq!(dialog.original_visibility, DEFAULT_AGENT_VISIBILITY);
    assert!(!dialog.submitting);
    assert_eq!(dialog.error, None);
    // 只改名（可见性未改动）→ PATCH 不带 visibility。
    assert_eq!(
        agent_edit_payload(&dialog).expect("合法"),
        ("Pod 助手".to_owned(), None)
    );

    // 旧数据（friends）：展示当前值；改成 private 时才把 visibility 带上。
    let mut legacy = agent("a2", "旧助手", "", AgentAttachState::Detached);
    legacy.visibility = "friends".to_owned();
    let mut dialog = AgentEditDialog::from_agent(&legacy);
    assert_eq!(dialog.visibility, "friends");
    assert_eq!(
        agent_edit_payload(&dialog).expect("未改动"),
        ("旧助手".to_owned(), None)
    );
    dialog.visibility = DEFAULT_AGENT_VISIBILITY.to_owned();
    assert_eq!(
        agent_edit_payload(&dialog).expect("改为私有"),
        ("旧助手".to_owned(), Some("private".to_owned()))
    );
}

#[test]
fn edit_payload_validates_name_and_visibility() {
    let mut dialog =
        AgentEditDialog::from_agent(&agent("a1", "Pod 助手", "🤖", AgentAttachState::Detached));
    dialog.name = "   ".to_owned();
    assert_eq!(
        agent_edit_payload(&dialog).expect_err("空名"),
        "名字不能为空"
    );
    dialog.name = " 新名字 ".to_owned();
    assert_eq!(agent_edit_payload(&dialog).expect("合法").0, "新名字");
    assert!(agent_edit_payload(&dialog).expect("合法").1.is_none());
    dialog.name = "名".repeat(AGENT_NAME_MAX_CHARS + 1);
    assert!(
        agent_edit_payload(&dialog)
            .expect_err("超长")
            .contains("最多 32")
    );
    // R1 之外可见性本地拒绝（friends/group 属 R2）。
    dialog.name = "新名字".to_owned();
    dialog.visibility = "group".to_owned();
    dialog.original_visibility = DEFAULT_AGENT_VISIBILITY.to_owned();
    assert!(
        agent_edit_payload(&dialog)
            .expect_err("群可见")
            .contains("私有")
    );
}

/// 无头绘制编辑弹窗：默认 / 提交中 / 错误态都绘制且不 panic（无输入 → 无动作）。
#[test]
fn agent_edit_dialog_renders_headless_without_action() {
    let ctx = egui::Context::default();
    let theme = ThemeTokens::dark();
    let screen = egui::Rect::from_min_size(egui::pos2(0.0, 0.0), egui::vec2(1024.0, 768.0));
    let mut dialog = AgentEditDialog::from_agent(&agent(
        "a1",
        "Pod 助手",
        "🤖",
        AgentAttachState::AttachedOnline,
    ));
    let output = ctx.run_ui(
        egui::RawInput {
            screen_rect: Some(screen),
            ..egui::RawInput::default()
        },
        |ui| {
            for (submitting, error) in [
                (false, None),
                (true, None),
                (
                    false,
                    Some("保存 agent 失败（forbidden_owner）：只有 owner 能修改该 agent"),
                ),
            ] {
                dialog.submitting = submitting;
                dialog.error = error.map(str::to_owned);
                let action = agent_edit_dialog(ui.ctx(), &theme, &mut dialog);
                assert_eq!(action, None, "无输入时弹窗不应产生动作");
            }
        },
    );
    let shapes = output.shapes.len();
    output.drop_without_applying_deltas();
    assert!(shapes > 0, "编辑弹窗必须绘制内容（标题/输入/按钮）");
}

// -----------------------------------------------------------------
// M4 §3.2：删除联系人（编辑弹窗内普通二次确认；不出现「解绑」；不删历史）
// -----------------------------------------------------------------

/// 收集无头一帧里的全部文字（用于文案断言）。
fn all_text(output: &egui::FullOutput) -> Vec<String> {
    output
        .shapes
        .iter()
        .filter_map(|clipped| match &clipped.shape {
            egui::Shape::Text(text) => Some(text.galley.text().to_owned()),
            _ => None,
        })
        .collect()
}

/// 编辑弹窗「删除联系人…」→ 普通二次确认（危险色确认；非数字确认）→ 确认/取消动作。
#[test]
fn agent_delete_flow_is_ordinary_confirm_with_safe_copy() {
    use crate::ui::dialog::test_support;

    let ctx = egui::Context::default();
    let theme = ThemeTokens::dark();
    theme.apply(&ctx);
    let mut dialog = AgentEditDialog::from_agent(&agent(
        "a1",
        "Pod 助手",
        "🤖",
        AgentAttachState::AttachedOnline,
    ));

    // 建立编辑弹窗 modal layer（egui 首帧预热）。
    for _ in 0..2 {
        let (_, output) = test_support::run(&ctx, Vec::new(), |ui| {
            agent_edit_dialog(ui.ctx(), &theme, &mut dialog)
        });
        output.drop_without_applying_deltas();
    }
    let (_, output) = test_support::run(&ctx, Vec::new(), |ui| {
        agent_edit_dialog(ui.ctx(), &theme, &mut dialog)
    });
    let delete_pos = test_support::text_center(&output, "删除联系人…").expect("删除入口必须绘制");
    output.drop_without_applying_deltas();

    let (action, output) = test_support::click(&ctx, delete_pos, |ui| {
        agent_edit_dialog(ui.ctx(), &theme, &mut dialog)
    });
    output.drop_without_applying_deltas();
    assert_eq!(
        action,
        Some(AgentEditAction::RequestDelete),
        "点「删除联系人…」只进入确认步骤（不直接发命令）"
    );

    // 确认步骤：没有数字确认输入框；确认按钮为危险色；文案明确「仅删除此联系人」。
    dialog.confirm_delete = true;
    dialog.error = None;
    for _ in 0..2 {
        let (_, output) = test_support::run(&ctx, Vec::new(), |ui| {
            agent_edit_dialog(ui.ctx(), &theme, &mut dialog)
        });
        output.drop_without_applying_deltas();
    }
    let (_, output) = test_support::run(&ctx, Vec::new(), |ui| {
        agent_edit_dialog(ui.ctx(), &theme, &mut dialog)
    });
    let texts = all_text(&output);
    let joined = texts.join("\n");
    assert!(joined.contains("删除联系人？"), "确认步骤标题：{joined}");
    assert!(
        joined.contains("仅删除此联系人：历史消息保留；不影响桥接"),
        "必须明确删除范围/保留历史/不影响桥接：{joined}"
    );
    assert!(
        joined.contains("也不改动设备与凭证"),
        "必须说明不改动设备/凭证：{joined}"
    );
    assert!(
        !joined.contains("解绑"),
        "删除联系人文案不得出现「解绑」：{joined}"
    );
    let confirm_pos = test_support::text_center(&output, "删除联系人").expect("确认按钮必须绘制");
    output.drop_without_applying_deltas();

    let (action, output) = test_support::click(&ctx, confirm_pos, |ui| {
        agent_edit_dialog(ui.ctx(), &theme, &mut dialog)
    });
    output.drop_without_applying_deltas();
    assert_eq!(
        action,
        Some(AgentEditAction::ConfirmDelete),
        "点「删除联系人」→ ConfirmDelete（由 app 入队 UiCommand::DeleteAgent）"
    );
}

/// 确认步骤的取消 / Esc = 返回编辑步骤（不删除）；删除在途两个按钮都禁用。
#[test]
fn agent_delete_confirm_cancel_and_busy_states() {
    use crate::ui::dialog::test_support;

    let ctx = egui::Context::default();
    let theme = ThemeTokens::dark();
    theme.apply(&ctx);
    let mut dialog =
        AgentEditDialog::from_agent(&agent("a1", "Pod 助手", "🤖", AgentAttachState::Detached));
    dialog.confirm_delete = true;
    for _ in 0..2 {
        let (_, output) = test_support::run(&ctx, Vec::new(), |ui| {
            agent_edit_dialog(ui.ctx(), &theme, &mut dialog)
        });
        output.drop_without_applying_deltas();
    }
    let (_, output) = test_support::run(&ctx, Vec::new(), |ui| {
        agent_edit_dialog(ui.ctx(), &theme, &mut dialog)
    });
    let cancel_pos = test_support::text_center(&output, "取消").expect("取消按钮");
    output.drop_without_applying_deltas();
    let (action, output) = test_support::click(&ctx, cancel_pos, |ui| {
        agent_edit_dialog(ui.ctx(), &theme, &mut dialog)
    });
    output.drop_without_applying_deltas();
    assert_eq!(
        action,
        Some(AgentEditAction::CancelDelete),
        "确认步骤点取消 → 回编辑步骤（不删除）"
    );

    // Esc = 取消删除（同样不删除）。
    let mut dialog =
        AgentEditDialog::from_agent(&agent("a1", "Pod 助手", "🤖", AgentAttachState::Detached));
    dialog.confirm_delete = true;
    for _ in 0..2 {
        let (_, output) = test_support::run(&ctx, Vec::new(), |ui| {
            agent_edit_dialog(ui.ctx(), &theme, &mut dialog)
        });
        output.drop_without_applying_deltas();
    }
    let escape = vec![egui::Event::Key {
        key: egui::Key::Escape,
        physical_key: None,
        pressed: true,
        repeat: false,
        modifiers: egui::Modifiers::NONE,
    }];
    let (action, output) = test_support::run(&ctx, escape, |ui| {
        agent_edit_dialog(ui.ctx(), &theme, &mut dialog)
    });
    output.drop_without_applying_deltas();
    assert_eq!(
        action,
        Some(AgentEditAction::CancelDelete),
        "确认步骤 Esc → 取消删除（不删除）"
    );

    // 在途：文案「删除中…」，确认/取消均禁用（点击无动作）。
    let mut dialog =
        AgentEditDialog::from_agent(&agent("a1", "Pod 助手", "🤖", AgentAttachState::Detached));
    dialog.confirm_delete = true;
    dialog.deleting = true;
    for _ in 0..2 {
        let (_, output) = test_support::run(&ctx, Vec::new(), |ui| {
            agent_edit_dialog(ui.ctx(), &theme, &mut dialog)
        });
        output.drop_without_applying_deltas();
    }
    let (_, output) = test_support::run(&ctx, Vec::new(), |ui| {
        agent_edit_dialog(ui.ctx(), &theme, &mut dialog)
    });
    assert!(
        all_text(&output).iter().any(|text| text == "删除中…"),
        "在途时按钮显示「删除中…」"
    );
    let confirm_pos = test_support::text_center(&output, "删除中…").expect("在途按钮");
    let cancel_pos = test_support::text_center(&output, "取消").expect("取消按钮");
    output.drop_without_applying_deltas();
    let (action, output) = test_support::click(&ctx, confirm_pos, |ui| {
        agent_edit_dialog(ui.ctx(), &theme, &mut dialog)
    });
    output.drop_without_applying_deltas();
    assert_eq!(action, None, "在途时确认按钮禁用");
    let (action, output) = test_support::click(&ctx, cancel_pos, |ui| {
        agent_edit_dialog(ui.ctx(), &theme, &mut dialog)
    });
    output.drop_without_applying_deltas();
    assert_eq!(action, None, "在途时取消按钮禁用");
}
