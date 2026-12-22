//! egui 页面与通用组件（U1 · `desktop/01` §3/§4）。
//!
//! 分层约束（`desktop/01` §1.3）：本层不出现 HTTP、磁盘路径、SQL、密钥类型；
//! 业务动作一律经 `crate::app` 的 UI 状态与（后续）core `Command`。

/// 头像 data URL 编解码、裁剪几何与圆形绘制。
pub mod attachment_pending;
pub mod avatar;
/// 统一按钮层级 / 尺寸 / 分组 helper（D11）。
pub mod buttons;
pub mod chat;
pub mod collapsible;
pub mod contacts;
pub mod conversations;
/// 通用对话框组件（ModalFrame / NumericConfirm；1.0.0-rc4 · task-105）。
pub mod dialog;
/// 新设备入网「等待老设备批准」面板（M2）。
pub mod enrollment;
pub mod group;
pub mod list;
pub mod login;
/// 顶部栏「…」溢出菜单按钮（居中三点、常态无框）。
pub mod menu_button;

pub mod moments;
pub mod nav;
/// 网盘占位页（P2 后段「读」）。
pub mod placeholders;
/// 「Pod系统」本地只读会话 + 新设备请求弹窗（M4 §4.2）。
pub mod pod_system;
/// 用户资料页与头像裁剪弹窗。
pub mod profile;
/// 文本附件只读预览阅读器（.txt/.md/.markdown）。
pub mod reader;
/// 一次性找回码模态（账号 v2 · S4 §3.4）。
pub mod recovery;
/// U3 富内容（Markdown 块模型 / 自绘布局 / 公式接入，`desktop/03`）。
pub mod rich;
pub mod settings;

use eframe::egui;

use crate::theme::ThemeTokens;

/// U-11：内容列矩形 = 在 `available` 内取 `min(available.width, max_width)` 并水平居中；
/// 垂直范围沿用 available（窄窗不缩窄、不截断，宽窗居中）。仅供联系人/群聊信息页调用，
/// 会话列表与聊天消息区不得套用。
pub(crate) fn content_column_rect(available: egui::Rect, max_width: f32) -> egui::Rect {
    let width = available.width().min(max_width).max(0.0);
    let left = available.left() + ((available.width() - width) * 0.5).max(0.0);
    egui::Rect::from_min_size(
        egui::pos2(left, available.top()),
        egui::vec2(width, available.height()),
    )
}

/// U-11：把页面内容限制到最大宽内容列并在可用宽度内居中（联系人 840 / 群聊信息 720）。
/// 用 `scope_builder` 的显式 max_rect 居中；`set_min_size` 让父布局占满列宽/页高，
/// 子内容的 `available_width()` 即列宽（行 hover/focus、齿轮右缘随之对齐）。
pub(crate) fn centered_content_column<R>(
    ui: &mut egui::Ui,
    max_width: f32,
    add_contents: impl FnOnce(&mut egui::Ui) -> R,
) -> R {
    let column = content_column_rect(ui.available_rect_before_wrap(), max_width);
    ui.scope_builder(
        egui::UiBuilder::new()
            .max_rect(column)
            .layout(egui::Layout::top_down(egui::Align::Min)),
        |ui| {
            ui.set_min_size(column.size());
            add_contents(ui)
        },
    )
    .inner
}

/// “键盘焦点可见”统一判定（task-29）：只有键盘导航带来的焦点才显示 focus ring。
///
/// - `Response::focused_via()` 为 `Some(Next/Previous/Up/Down/Left/Right)` → 键盘导航焦点；
/// - `request_focus()` / 指针交互的 `focused_via()` 为 `Some(FocusDirection::None)` 或 `None` → 不显示；
/// - **不要再额外要求 `Response::has_focus()`**：它还会检查 `ctx.input().focused`（整个 OS 窗口
///   的焦点标志）。CUA/window-directed Tab 下 egui `Memory` 已有 focused widget、AccessKit tree
///   报 Button focused，但窗口 `focused` 标志可为 false（task-29 实测：`has_focus=false` 时无环）；
///   `focused_via()` 只读 Memory 的 focused_widget（与 AccessKit focused 同源），不受该标志影响。
pub(crate) fn keyboard_focus_visible(response: &egui::Response) -> bool {
    matches!(
        response.focused_via(),
        Some(direction) if direction != egui::FocusDirection::None
    )
}

/// 自绘可点击行 / 左侧一级导航的可见键盘焦点环（task-27 · U-12r）。
///
/// 与 `buttons.rs` ghost active 的 focus ring、`collapsible.rs` header 的 focused 态使用同一组
/// token：`sizes.line_width`（1px）+ `colors.focus_ring`，`StrokeKind::Inside` 不改命中区。
/// 仅由调用方在 [`keyboard_focus_visible`] 为 true 时调用——hover / selected 不能视为 focus。
pub(crate) fn paint_row_focus_ring(
    ui: &egui::Ui,
    rect: egui::Rect,
    radius: u8,
    theme: &ThemeTokens,
) {
    ui.painter().rect_stroke(
        rect,
        radius,
        egui::Stroke::new(theme.sizes.line_width, theme.colors.focus_ring),
        egui::StrokeKind::Inside,
    );
}

/// 测试辅助：从绘制结果里找出所有 focus_ring 色的描边 rect（U-12r 无头断言共用）。
#[cfg(test)]
pub(crate) fn focus_ring_rects(output: &egui::FullOutput, theme: &ThemeTokens) -> Vec<egui::Rect> {
    output
        .shapes
        .iter()
        .filter_map(|clipped| match &clipped.shape {
            egui::Shape::Rect(shape)
                if shape.stroke.width > 0.0 && shape.stroke.color == theme.colors.focus_ring =>
            {
                Some(shape.rect)
            }
            _ => None,
        })
        .collect()
}

/// 测试辅助：一次 Tab 按键事件（真实键盘导航，而非 request_focus）。
#[cfg(test)]
pub(crate) fn tab_key_event() -> egui::Event {
    egui::Event::Key {
        key: egui::Key::Tab,
        physical_key: None,
        pressed: true,
        repeat: false,
        modifiers: egui::Modifiers::NONE,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn keyboard_focus_visible_is_true_for_tab_even_when_window_focus_flag_is_false() {
        let ctx = egui::Context::default();
        let mut via = None;
        let mut has_focus = false;
        let mut visible = false;
        let output = ctx.run_ui(
            egui::RawInput {
                focused: false,
                events: vec![tab_key_event()],
                screen_rect: Some(egui::Rect::from_min_size(
                    egui::pos2(0.0, 0.0),
                    egui::vec2(800.0, 600.0),
                )),
                ..egui::RawInput::default()
            },
            |ui| {
                let response = ui.add(egui::Button::new("focus probe"));
                via = response.focused_via();
                has_focus = response.has_focus();
                visible = keyboard_focus_visible(&response);
            },
        );
        output.drop_without_applying_deltas();
        assert_eq!(via, Some(egui::FocusDirection::Next), "Tab 来源 = Next");
        assert!(
            !has_focus,
            "Runtime 复现：window input focused=false 时 Response::has_focus 为 false"
        );
        assert!(
            visible,
            "focused_via 已记录键盘来源：不能用 has_focus 当额外门，否则 CUA Tab 无环"
        );
    }

    #[test]
    fn keyboard_focus_visible_is_false_for_request_focus_and_focus_direction_none() {
        let ctx = egui::Context::default();
        let mut id = None;
        let first = ctx.run_ui(egui::RawInput::default(), |ui| {
            id = Some(ui.add(egui::Button::new("focus probe")).id);
        });
        first.drop_without_applying_deltas();
        ctx.memory_mut(|memory| memory.request_focus(id.expect("probe id")));
        let mut via = None;
        let mut has_focus = false;
        let mut visible = true;
        let output = ctx.run_ui(egui::RawInput::default(), |ui| {
            let response = ui.add(egui::Button::new("focus probe"));
            via = response.focused_via();
            has_focus = response.has_focus();
            visible = keyboard_focus_visible(&response);
        });
        output.drop_without_applying_deltas();
        assert_eq!(
            via,
            Some(egui::FocusDirection::None),
            "request_focus = 无方向"
        );
        assert!(has_focus, "request_focus 后 Response::has_focus 可为 true");
        assert!(
            !visible,
            "request_focus 不是键盘导航来源，不得画 focus ring"
        );
    }

    /// U-11：确认宽度 840（联系人）/720（群聊信息）在 900/1102/1536/1920 可用宽下均
    /// 不超过上限且水平居中；窄于上限时用 available、不缩窄不偏移。
    #[test]
    fn content_column_rect_caps_at_confirmed_widths_and_centers() {
        for max_width in [840.0_f32, 720.0_f32] {
            for available in [900.0_f32, 1102.0_f32, 1536.0_f32, 1920.0_f32] {
                let area =
                    egui::Rect::from_min_size(egui::pos2(0.0, 0.0), egui::vec2(available, 800.0));
                let rect = content_column_rect(area, max_width);
                assert!(
                    (rect.width() - max_width).abs() < 0.01 && rect.width() <= max_width,
                    "available={available}: width={} <= max={max_width}",
                    rect.width()
                );
                assert!(
                    (rect.center().x - available * 0.5).abs() < 0.01,
                    "available={available}: 列需居中 rect={rect:?}"
                );
                assert!((rect.left() - (available - max_width) * 0.5).abs() < 0.01);
                assert_eq!(rect.height(), area.height());
                assert_eq!(rect.top(), area.top());
            }
            for available in [320.0_f32, 600.0_f32, max_width - 1.0] {
                let area =
                    egui::Rect::from_min_size(egui::pos2(0.0, 0.0), egui::vec2(available, 800.0));
                let rect = content_column_rect(area, max_width);
                assert_eq!(rect.width(), available, "窄窗不得缩窄 available");
                assert_eq!(rect.left(), 0.0, "窄窗从可用区左缘开始，不偏移");
            }
        }
    }
}
