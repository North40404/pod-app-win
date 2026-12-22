//! 左侧一级导航（`desktop/01` §3.2：图标 + 文字，竖向排列，不用底部 tab）。
//!
//! 「动态」位于联系人下方（`desktop/01` §3.2/§3.3）；悬停显示 Alt+1..5 快捷键提示。

use eframe::egui;

use crate::app::PodApp;
use crate::route::NavSection;
use crate::theme::ThemeTokens;

/// 一级导航栏：点击切换页面（P2-A 只切一级页，无路由栈）。
pub fn nav_bar(ui: &mut egui::Ui, app: &mut PodApp) {
    // 主题快照（含字号缩放派生值）：避免在 `app` 的可变借用期间持有 `app.theme` 引用。
    let theme = app.theme.clone();
    let mut clicked: Option<NavSection> = None;

    ui.add_space(theme.sizes.space_xs);
    for (index, section) in NavSection::ALL.iter().enumerate() {
        let selected = app.nav == *section;
        let response = nav_item(ui, &theme, *section, index, selected);
        if response.clicked() {
            clicked = Some(*section);
        }
    }

    if let Some(section) = clicked {
        app.set_nav(section);
    }
}

/// 单个一级导航项（自绘 button：selected 强调、hover 浅底、键盘 focus 环）。
///
/// `allocation` 用 `Sense::click()`，本身已在 egui Tab 序列中；这里只补可见 `focus_ring`，
/// 不注册 focusable/request_focus。focus 填色用 `selected_bg`，与 buttons/collapsible 同一套。
fn nav_item(
    ui: &mut egui::Ui,
    theme: &ThemeTokens,
    section: NavSection,
    index: usize,
    selected: bool,
) -> egui::Response {
    let colors = theme.colors;
    let sizes = theme.sizes;
    let item_height = sizes.nav_item_height;
    let (rect, response) = ui.allocate_exact_size(
        egui::vec2(ui.available_width(), item_height),
        egui::Sense::click(),
    );
    if !ui.is_rect_visible(rect) {
        return response;
    }

    let focused = crate::ui::keyboard_focus_visible(&response);
    let surface = rect.shrink(sizes.space_xs);
    let fill = if selected || focused {
        colors.selected_bg
    } else if response.hovered() {
        colors.panel_alt
    } else {
        egui::Color32::TRANSPARENT
    };
    ui.painter()
        .rect_filled(surface, sizes.radius_m as u8, fill);
    if focused {
        crate::ui::paint_row_focus_ring(ui, surface, sizes.radius_m as u8, theme);
    }

    // 状态不单靠颜色：选中项图标+文字同时变色（`desktop/01` §9 最低要求 ④）。
    let foreground = if selected {
        colors.accent
    } else {
        colors.muted
    };
    let icon_font = egui::FontId::proportional(theme.font_title());
    let label_font = egui::FontId::proportional(theme.font_small());
    let (icon_height, label_height) = ui
        .ctx()
        .fonts_mut(|fonts| (fonts.row_height(&icon_font), fonts.row_height(&label_font)));
    let gap = sizes.space_xs;
    let block_height = icon_height + gap + label_height;
    let block_top = rect.center().y - block_height / 2.0;
    let icon_center = egui::pos2(rect.center().x, block_top + icon_height / 2.0);
    let label_center = egui::pos2(
        rect.center().x,
        block_top + icon_height + gap + label_height / 2.0,
    );
    ui.painter().text(
        icon_center,
        egui::Align2::CENTER_CENTER,
        section.icon(),
        icon_font,
        foreground,
    );
    ui.painter().text(
        label_center,
        egui::Align2::CENTER_CENTER,
        section.label(),
        label_font,
        foreground,
    );

    // 快捷键提示（`desktop/01` §8：Alt+1..5 对应 [NavSection::ALL] 顺序）。
    let response = response.on_hover_text(format!("Alt+{} · {}", index + 1, section.label()));
    // CUA/AccessKit：一级导航是真实按钮，名称用可见文字，并暴露当前选中态。
    let mut info = egui::WidgetInfo::labeled(egui::Role::Button, ui.is_enabled(), section.label());
    info.selected = Some(selected);
    response.widget_info(|| info.clone());
    if response.hovered() {
        ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
    }
    response
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ui::dialog::test_support;
    use crate::ui::{focus_ring_rects, keyboard_focus_visible, tab_key_event};

    /// U-12r + task-29：导航项只有键盘导航 focus 才显示 ring；request_focus/点击无 ring。
    #[test]
    fn nav_item_shows_focus_ring_only_for_keyboard_focus() {
        let theme = ThemeTokens::dark();

        // 真实 Tab 正例（单 nav item，从无焦点开始）。
        let ctx = egui::Context::default();
        theme.apply(&ctx);
        let mut row_rect = egui::Rect::NOTHING;
        let (_, first) = test_support::run(&ctx, Vec::new(), |ui| {
            row_rect = nav_item(ui, &theme, NavSection::Contacts, 1, false).rect;
        });
        assert!(
            focus_ring_rects(&first, &theme).is_empty(),
            "未聚焦时不应画 focus ring"
        );
        first.drop_without_applying_deltas();
        let mut via = None;
        let mut visible = false;
        let (_, tabbed) = test_support::run(&ctx, vec![tab_key_event()], |ui| {
            let response = nav_item(ui, &theme, NavSection::Contacts, 1, false);
            via = response.focused_via();
            visible = keyboard_focus_visible(&response);
        });
        let rings = focus_ring_rects(&tabbed, &theme);
        assert_eq!(via, Some(egui::FocusDirection::Next), "Tab 焦点来源为 Next");
        assert!(visible);
        assert_eq!(rings.len(), 1, "nav focus 应画 1 个 focus_ring：{rings:?}");
        assert!(
            rings[0].intersects(row_rect),
            "focus ring 必须落在 nav item 的实际 rect 内：{:?} vs {:?}",
            rings[0],
            row_rect
        );
        assert!(
            tabbed.shapes.iter().any(|clipped| matches!(
                &clipped.shape,
                egui::Shape::Rect(shape)
                    if shape.fill == theme.colors.selected_bg && shape.rect.intersects(row_rect)
            )),
            "键盘 focus 时 nav 填色应为 selected_bg"
        );
        tabbed.drop_without_applying_deltas();

        // request_focus 反例：has_focus 为 true（默认窗口 focus=true）但 via=None → no ring。
        let ctx = egui::Context::default();
        theme.apply(&ctx);
        let mut id = None;
        let (_, warm) = test_support::run(&ctx, Vec::new(), |ui| {
            id = Some(nav_item(ui, &theme, NavSection::Contacts, 1, false).id);
        });
        warm.drop_without_applying_deltas();
        ctx.memory_mut(|memory| memory.request_focus(id.expect("nav id")));
        let mut request_via = None;
        let mut request_visible = true;
        let (_, requested) = test_support::run(&ctx, Vec::new(), |ui| {
            let response = nav_item(ui, &theme, NavSection::Contacts, 1, false);
            request_via = response.focused_via();
            request_visible = keyboard_focus_visible(&response);
        });
        assert_eq!(request_via, Some(egui::FocusDirection::None));
        assert!(!request_visible);
        assert!(focus_ring_rects(&requested, &theme).is_empty());
        requested.drop_without_applying_deltas();

        // 鼠标点击反例（新 ctx、无键盘焦点前置）→ 不产生 keyboard ring。
        let ctx = egui::Context::default();
        theme.apply(&ctx);
        let (rect, warm) = test_support::run(&ctx, Vec::new(), |ui| {
            nav_item(ui, &theme, NavSection::Contacts, 1, false).rect
        });
        warm.drop_without_applying_deltas();
        let (click_state, clicked) = test_support::click(&ctx, rect.center(), |ui| {
            let response = nav_item(ui, &theme, NavSection::Contacts, 1, false);
            (response.focused_via(), keyboard_focus_visible(&response))
        });
        assert!(
            !click_state.1 && click_state.0 != Some(egui::FocusDirection::Next),
            "点击不得产生 keyboard focus ring：{click_state:?}"
        );
        assert!(focus_ring_rects(&clicked, &theme).is_empty());
        clicked.drop_without_applying_deltas();
    }
}
