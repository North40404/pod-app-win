//! 网盘入口壳：1.0 只保留账号网盘入口与明确空态，文件浏览/上传/分享 1.1 提供。
//! 与 Android M3 的 DriveScreen 入口壳对齐；不伪造列表、不发服务端文件请求。

use eframe::egui::{self, RichText};

use crate::app::PodApp;

/// 网盘页入口壳（1.0 仅入口；文件浏览/上传/分享 1.1 提供）。
pub fn drive(ui: &mut egui::Ui, app: &PodApp) {
    drive_shell(
        ui,
        app,
        "📁",
        "网盘文件将在 1.1 提供",
        &[
            "1.0 仅保留账号网盘入口；文件浏览、上传、分享与保存到网盘将在后续版本提供。",
            "后续版本：文件浏览 · 上传 · 分享（1.1）",
        ],
    );
}

fn drive_shell(ui: &mut egui::Ui, app: &PodApp, icon: &str, heading: &str, hints: &[&str]) {
    let theme = app.theme.clone();
    let colors = theme.colors;
    let sizes = theme.sizes;

    ui.vertical_centered(|ui| {
        ui.add_space(theme.page_top_gap());
        ui.label(
            RichText::new(icon)
                .size(theme.icon_size())
                .color(colors.muted),
        );
        ui.add_space(sizes.space_m);
        ui.label(
            RichText::new(heading)
                .size(theme.font_heading())
                .strong()
                .color(colors.text),
        );
        ui.add_space(sizes.space_l);

        egui::Frame::new()
            .fill(colors.panel)
            .corner_radius(sizes.radius_l as u8)
            .inner_margin(theme.margin(sizes.space_xl, sizes.space_xl))
            .show(ui, |ui| {
                ui.set_width(theme.placeholder_card_width());
                ui.vertical(|ui| {
                    for hint in hints {
                        ui.label(
                            RichText::new(*hint)
                                .size(theme.font_small())
                                .color(colors.muted),
                        );
                        ui.add_space(sizes.space_s);
                    }
                });
            });
    });
}
