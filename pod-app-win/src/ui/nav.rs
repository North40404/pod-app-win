//! 左侧一级导航（`desktop/01` §3.2：图标 + 文字，竖向排列，不用底部 tab）。
//!
//! 「动态」位于联系人下方（`desktop/01` §3.2/§3.3）；悬停显示 Alt+1..5 快捷键提示。

use eframe::egui;

use crate::app::PodApp;
use crate::route::NavSection;

/// 一级导航栏：点击切换页面（P2-A 只切一级页，无路由栈）。
pub fn nav_bar(ui: &mut egui::Ui, app: &mut PodApp) {
    // 主题快照（含字号缩放派生值）：避免在 `app` 的可变借用期间持有 `app.theme` 引用。
    let theme = app.theme.clone();
    let colors = theme.colors;
    let sizes = theme.sizes;
    let item_height = sizes.nav_item_height;
    let mut clicked: Option<NavSection> = None;

    ui.add_space(sizes.space_xs);
    for (index, section) in NavSection::ALL.iter().enumerate() {
        let selected = app.nav == *section;
        let (rect, response) = ui.allocate_exact_size(
            egui::vec2(ui.available_width(), item_height),
            egui::Sense::click(),
        );
        if !ui.is_rect_visible(rect) {
            continue;
        }

        let fill = if selected {
            colors.selected_bg
        } else if response.hovered() {
            colors.panel_alt
        } else {
            egui::Color32::TRANSPARENT
        };
        ui.painter()
            .rect_filled(rect.shrink(sizes.space_xs), sizes.radius_m as u8, fill);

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
        let mut info =
            egui::WidgetInfo::labeled(egui::Role::Button, ui.is_enabled(), section.label());
        info.selected = Some(selected);
        response.widget_info(|| info.clone());
        if response.clicked() {
            clicked = Some(*section);
        }
        if response.hovered() {
            ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
        }
    }

    if let Some(section) = clicked {
        app.set_nav(section);
    }
}
