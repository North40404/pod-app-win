//! 顶部栏「…」溢出菜单按钮：三点严格按按钮中心绘制、常态无边框/底色，悬停或菜单展开时才显示浅底。

use eframe::egui;

use crate::theme::ThemeTokens;

/// 绘制三点菜单按钮并弹出菜单；返回菜单内容闭包的返回值（菜单未打开时为 `None`）。
pub fn more_button<R>(
    ui: &mut egui::Ui,
    theme: &ThemeTokens,
    add_contents: impl FnOnce(&mut egui::Ui) -> R,
) -> Option<R> {
    let colors = theme.colors;
    let sizes = theme.sizes;
    let side = sizes.control_button_height;
    let (rect, response) = ui.allocate_exact_size(egui::vec2(side, side), egui::Sense::click());
    if !ui.is_rect_visible(rect) {
        return None;
    }
    let response = response.on_hover_text("更多操作");
    let popup = egui::Popup::menu(&response);
    let open = popup.is_open();
    if response.hovered() || open {
        // 常态不画框；只有悬停或菜单打开时才给一个轻量反馈底。
        ui.painter()
            .rect_filled(rect, sizes.radius_m as u8, colors.panel_alt);
    }
    if response.hovered() {
        ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
    }
    let center = rect.center();
    let dot_radius = theme.font_small() * 0.18;
    let dot_gap = theme.font_small() * 0.52;
    for offset in [-dot_gap, 0.0, dot_gap] {
        ui.painter().circle_filled(
            egui::pos2(center.x + offset, center.y),
            dot_radius,
            colors.text,
        );
    }
    popup.show(add_contents).map(|response| response.inner)
}
