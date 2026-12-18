//! 动态页（`desktop/01` §3.2；1.0.0「本地动态」）。
//!
//! 数据全部来自本地内核（`pod_core::runtime::Core` 的 `list_moments/create_moment/
//! update_moment/delete_moment`，落本地 SQLite），**不联网、不上传**：
//! - 信息流卡片：作者头像/名字 + 相对时间 + 文本；附件宫格留位（1.0.0 无图片上传）；
//! - 新建：多行输入 + 4000 码点上限 + 打开发布；
//! - 编辑：卡片内联编辑（保存/取消）；
//! - 删除：二次确认后软删；
//! - 可见性固定 `private`（仅本机，不暴露设置项）。
//!
//! 服务端同步与桥接工具（`pod_post_moment` / `pod_list_moments`）为 1.0.0 后预留
//! （`protocol/07-moments-reserved.md` §5）。

use eframe::egui::{self, Align2, FontId, Margin, RichText, Sense, TextEdit, Vec2};

use crate::app::PodApp;
use crate::theme::ThemeTokens;
use crate::ui::buttons::{self, ButtonKind, ButtonSize};
use pod_core::moments::{MAX_MOMENT_TEXT_CHARS, Moment};

/// 空态标题。
pub const EMPTY_TITLE: &str = "还没有本地动态";
/// 空态说明。
const EMPTY_HINT: &str = "在上面写点什么，发布第一条吧。";
/// 本地口径说明（页头/页脚共用）。
pub const LOCAL_NOTE: &str = "1.0 本地动态：只存本机，不上传、不联网。";

/// 卡片操作（收集后在循环外统一应用，避免遍历时修改列表）。
#[derive(Debug, Clone, PartialEq, Eq)]
enum MomentAction {
    StartEdit(String),
    CancelEdit,
    SaveEdit,
    RequestDelete(String),
    CancelDelete,
    ConfirmDelete,
}

/// 动态页（整页型，隐藏列表面板；`desktop/01` §4.1）。
pub fn moments_page(ui: &mut egui::Ui, app: &mut PodApp) {
    let now = ui.input(|input| input.time);
    egui::ScrollArea::vertical()
        .id_salt("pod_moments_scroll")
        .auto_shrink([false, false])
        .show(ui, |ui| {
            ui.add_space(app.theme.sizes.space_s);
            header(ui, app);
            ui.add_space(app.theme.sizes.space_m);

            if let Some(error) = app.core_error.clone() {
                error_banner(ui, app, "本地内核不可用", &error);
                ui.add_space(app.theme.sizes.space_m);
            } else if let Some(error) = app.moments_error.clone() {
                error_banner(ui, app, "本地动态读取失败", &error);
                ui.add_space(app.theme.sizes.space_m);
            }

            composer(ui, app, now);
            ui.add_space(app.theme.sizes.space_l);

            if app.moments.is_empty() {
                empty_state(ui, app);
            } else {
                feed(ui, app, now);
            }
        });
}

/// 当前登录用户的展示昵称；未登录/空昵称时回退为「我」。
fn current_nickname(app: &PodApp) -> String {
    app.auth
        .as_ref()
        .map(|auth| auth.nickname.trim())
        .filter(|name| !name.is_empty())
        .unwrap_or("我")
        .to_owned()
}

/// 发布区的作者标签：昵称（账号 ID）；未登录时只显示「我」。
fn composer_author_label(app: &PodApp) -> String {
    match app.auth.as_ref() {
        Some(auth) => {
            let nickname = current_nickname(app);
            format!("作者：{nickname}（{}）", auth.account_id)
        }
        None => "作者：我".to_owned(),
    }
}

/// 页头：标题 + 本地口径说明 + 「私密·仅本机」徽标。
fn header(ui: &mut egui::Ui, app: &PodApp) {
    let theme = app.theme.clone();
    let colors = theme.colors;
    let sizes = theme.sizes;
    ui.horizontal(|ui| {
        ui.vertical(|ui| {
            ui.spacing_mut().item_spacing.y = 0.0;
            ui.label(
                RichText::new("动态")
                    .size(theme.font_heading())
                    .strong()
                    .color(colors.text),
            );
            ui.label(
                RichText::new(LOCAL_NOTE)
                    .size(theme.font_small())
                    .color(colors.muted),
            );
        });
        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
            egui::Frame::new()
                .fill(colors.panel_alt)
                .corner_radius(sizes.radius_l as u8)
                .inner_margin(Margin::symmetric(sizes.space_s as i8, sizes.space_xs as i8))
                .show(ui, |ui| {
                    ui.label(
                        RichText::new("私密 · 仅本机")
                            .size(theme.font_small())
                            .color(colors.muted),
                    );
                });
        });
    });
}

/// 新建动态输入区。
fn composer(ui: &mut egui::Ui, app: &mut PodApp, now: f64) {
    let theme = app.theme.clone();
    let colors = theme.colors;
    let sizes = theme.sizes;
    let mut publish = false;

    egui::Frame::new()
        .fill(colors.panel)
        .corner_radius(sizes.radius_l as u8)
        .inner_margin(Margin::same(sizes.space_m as i8))
        .show(ui, |ui| {
            ui.set_min_width(ui.available_width());
            ui.horizontal(|ui| {
                ui.label(
                    RichText::new("发布本地动态")
                        .size(theme.font_body())
                        .strong()
                        .color(colors.text),
                );
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    ui.label(
                        RichText::new(composer_author_label(app))
                            .size(theme.font_small())
                            .color(colors.muted),
                    );
                });
            });
            ui.add_space(sizes.space_xs);
            let text_width = ui.available_width();
            ui.add(
                TextEdit::multiline(&mut app.moment_draft)
                    .desired_rows(3)
                    .desired_width(text_width)
                    .hint_text("写点什么…")
                    .char_limit(MAX_MOMENT_TEXT_CHARS),
            );
            ui.add_space(sizes.space_xs);
            ui.horizontal(|ui| {
                let count = app.moment_draft.chars().count();
                let count_color = if count >= MAX_MOMENT_TEXT_CHARS {
                    colors.warning
                } else {
                    colors.muted
                };
                ui.label(
                    RichText::new(format!("{count}/{MAX_MOMENT_TEXT_CHARS}"))
                        .size(theme.font_small())
                        .color(count_color),
                );
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    let enabled = app.core_ready() && !app.moment_draft.trim().is_empty();
                    if ui
                        .add_enabled(
                            enabled,
                            buttons::button(
                                &theme,
                                ButtonKind::Primary,
                                ButtonSize::Regular,
                                "发布",
                            ),
                        )
                        .on_hover_text("发布到本机，重启后仍保留")
                        .clicked()
                    {
                        publish = true;
                    }
                });
            });
        });

    if publish {
        app.publish_moment(now);
    }
}

/// 信息流列表。
fn feed(ui: &mut egui::Ui, app: &mut PodApp, now: f64) {
    // 快照遍历：卡片内的编辑/确认态会修改 app，避免同时借用列表。
    let items = app.moments.clone();
    let mut actions = Vec::new();
    for moment in &items {
        if let Some(action) = card(ui, app, moment) {
            actions.push(action);
        }
    }

    for action in actions {
        match action {
            MomentAction::StartEdit(moment_id) => app.start_edit_moment(&moment_id),
            MomentAction::CancelEdit => app.cancel_edit_moment(),
            MomentAction::SaveEdit => app.save_moment_edit(now),
            MomentAction::RequestDelete(moment_id) => app.request_delete_moment(&moment_id),
            MomentAction::CancelDelete => app.cancel_delete_moment(),
            MomentAction::ConfirmDelete => app.confirm_delete_moment(now),
        }
    }

    let theme = app.theme.clone();

    let colors = theme.colors;
    let sizes = theme.sizes;
    if app.moments_has_more {
        ui.add_space(sizes.space_m);
        ui.vertical_centered(|ui| {
            if ui
                .add(buttons::button(
                    &theme,
                    ButtonKind::TextLink,
                    ButtonSize::Regular,
                    "加载更早的动态",
                ))
                .clicked()
            {
                app.load_more_moments();
            }
        });
    } else {
        ui.add_space(sizes.space_m);
        ui.vertical_centered(|ui| {
            ui.label(
                RichText::new(format!("共 {} 条动态（已到最早）", app.moments.len()))
                    .size(theme.font_small())
                    .color(colors.muted),
            );
        });
    }
}

/// 单条动态卡片。
fn card(ui: &mut egui::Ui, app: &mut PodApp, moment: &Moment) -> Option<MomentAction> {
    let theme = app.theme.clone();
    let colors = theme.colors;
    let sizes = theme.sizes;
    let mut action: Option<MomentAction> = None;
    let editing = app
        .moment_edit
        .as_ref()
        .is_some_and(|edit| edit.moment_id == moment.id);
    let delete_pending = app.moment_delete_pending.as_deref() == Some(moment.id.as_str());

    egui::Frame::new()
        .fill(colors.panel)
        .corner_radius(sizes.radius_l as u8)
        .inner_margin(Margin::same(sizes.space_l as i8))
        .outer_margin(Margin::symmetric(0, sizes.space_s as i8))
        .show(ui, |ui| {
            ui.set_min_width(ui.available_width());
            // 头部：作者 + 时间 + 操作。
            ui.horizontal(|ui| {
                let author_name = if moment.author.is_agent() {
                    if moment.author.name.is_empty() {
                        moment.author.id.clone()
                    } else {
                        moment.author.name.clone()
                    }
                } else {
                    current_nickname(app)
                };
                let avatar_text = if moment.author.is_agent() {
                    moment.author.avatar.as_str()
                } else {
                    author_name.as_str()
                };
                avatar(ui, &app.theme, avatar_text, &author_name);
                ui.add_space(sizes.space_s);
                ui.vertical(|ui| {
                    ui.spacing_mut().item_spacing.y = 0.0;
                    ui.horizontal(|ui| {
                        ui.label(
                            RichText::new(&author_name)
                                .size(theme.font_body())
                                .strong()
                                .color(colors.text),
                        );
                        if moment.author.is_agent() {
                            ui.label(
                                RichText::new("自己的 agent")
                                    .size(theme.font_small())
                                    .color(colors.muted),
                            );
                        }
                    });
                    ui.label(
                        RichText::new(relative_time(crate::app::wall_now_ms(), moment.created_at))
                            .size(theme.font_small())
                            .color(colors.muted),
                    );
                });
                let action_group =
                    buttons::group_size(&theme, ButtonSize::Compact, &["删除", "编辑"]);
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    if !editing && !delete_pending {
                        if ui
                            .add(
                                buttons::button(
                                    &theme,
                                    ButtonKind::Danger,
                                    ButtonSize::Compact,
                                    "删除",
                                )
                                .min_size(action_group),
                            )
                            .clicked()
                        {
                            action = Some(MomentAction::RequestDelete(moment.id.clone()));
                        }
                        if ui
                            .add(
                                buttons::button(
                                    &theme,
                                    ButtonKind::Secondary,
                                    ButtonSize::Compact,
                                    "编辑",
                                )
                                .min_size(action_group),
                            )
                            .clicked()
                        {
                            action = Some(MomentAction::StartEdit(moment.id.clone()));
                        }
                    }
                });
            });
            ui.add_space(sizes.space_s);

            if editing {
                edit_block(ui, app, &moment.id, &mut action);
            } else {
                if !moment.text.is_empty() {
                    ui.label(
                        RichText::new(&moment.text)
                            .size(theme.font_body())
                            .color(colors.text),
                    );
                }
                if !moment.attachments.is_empty() {
                    ui.add_space(sizes.space_s);
                    image_grid(ui, &app.theme, moment.attachments.len());
                }
            }

            if delete_pending {
                ui.add_space(sizes.space_s);
                ui.horizontal(|ui| {
                    ui.label(
                        RichText::new("确认删除这条动态？")
                            .size(theme.font_small())
                            .color(colors.danger),
                    );
                    let confirm_group =
                        buttons::group_size(&theme, ButtonSize::Regular, &["取消", "确认删除"]);
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        if ui
                            .add(
                                buttons::button(
                                    &theme,
                                    ButtonKind::DangerConfirm,
                                    ButtonSize::Regular,
                                    "确认删除",
                                )
                                .min_size(confirm_group),
                            )
                            .clicked()
                        {
                            action = Some(MomentAction::ConfirmDelete);
                        }
                        if ui
                            .add(
                                buttons::button(
                                    &theme,
                                    ButtonKind::Secondary,
                                    ButtonSize::Regular,
                                    "取消",
                                )
                                .min_size(confirm_group),
                            )
                            .clicked()
                        {
                            action = Some(MomentAction::CancelDelete);
                        }
                    });
                });
            } else {
                ui.add_space(sizes.space_xs);
                ui.label(
                    RichText::new("仅自己可见 · 只存本机")
                        .size(theme.font_small())
                        .color(colors.line),
                );
            }
        });

    action
}

/// 内联编辑块。
fn edit_block(
    ui: &mut egui::Ui,
    app: &mut PodApp,
    moment_id: &str,
    action: &mut Option<MomentAction>,
) {
    let theme = app.theme.clone();
    let colors = theme.colors;
    let sizes = theme.sizes;
    let Some(edit) = app
        .moment_edit
        .as_mut()
        .filter(|edit| edit.moment_id == moment_id)
    else {
        return;
    };
    let width = ui.available_width();
    ui.add(
        TextEdit::multiline(&mut edit.text)
            .desired_rows(3)
            .desired_width(width)
            .char_limit(MAX_MOMENT_TEXT_CHARS),
    );
    ui.add_space(sizes.space_xs);
    ui.horizontal(|ui| {
        let count = edit.text.chars().count();
        ui.label(
            RichText::new(format!("{count}/{MAX_MOMENT_TEXT_CHARS}"))
                .size(theme.font_small())
                .color(colors.muted),
        );
        let action_group = buttons::group_size(&theme, ButtonSize::Regular, &["取消", "保存"]);
        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
            if ui
                .add(
                    buttons::button(&theme, ButtonKind::Primary, ButtonSize::Regular, "保存")
                        .min_size(action_group),
                )
                .clicked()
            {
                *action = Some(MomentAction::SaveEdit);
            }
            if ui
                .add(
                    buttons::button(&theme, ButtonKind::Secondary, ButtonSize::Regular, "取消")
                        .min_size(action_group),
                )
                .clicked()
            {
                *action = Some(MomentAction::CancelEdit);
            }
        });
    });
}

/// 空态（首次使用/全部删除后）。
fn empty_state(ui: &mut egui::Ui, app: &PodApp) {
    let theme = app.theme.clone();
    let colors = theme.colors;
    let sizes = theme.sizes;
    ui.vertical_centered(|ui| {
        ui.add_space(sizes.space_xl);
        ui.label(
            RichText::new("📰")
                .size(theme.icon_size_large())
                .color(colors.muted),
        );
        ui.add_space(sizes.space_m);
        ui.label(
            RichText::new(EMPTY_TITLE)
                .size(theme.font_title())
                .strong()
                .color(colors.text),
        );
        ui.label(
            RichText::new(EMPTY_HINT)
                .size(theme.font_small())
                .color(colors.muted),
        );
        ui.add_space(sizes.space_xl);
    });
}

/// 页内错误条（内核启动失败 / 查询失败），带重试入口。
fn error_banner(ui: &mut egui::Ui, app: &mut PodApp, title: &str, detail: &str) {
    let theme = app.theme.clone();
    let colors = theme.colors;
    let sizes = theme.sizes;
    let mut retry = false;
    egui::Frame::new()
        .fill(colors.panel)
        .corner_radius(sizes.radius_m as u8)
        .inner_margin(Margin::same(sizes.space_m as i8))
        .show(ui, |ui| {
            ui.set_min_width(ui.available_width());
            ui.horizontal(|ui| {
                ui.label(
                    RichText::new(title)
                        .size(theme.font_body())
                        .strong()
                        .color(colors.danger),
                );
                ui.label(
                    RichText::new(detail)
                        .size(theme.font_small())
                        .color(colors.muted),
                );
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    if ui
                        .add(buttons::button(
                            &theme,
                            ButtonKind::Secondary,
                            ButtonSize::Compact,
                            "重试打开本地内核",
                        ))
                        .clicked()
                    {
                        retry = true;
                    }
                });
            });
        });
    if retry {
        app.init_core();
    }
}

/// 作者头像（圆形底色 + 1–2 字占位；`avatar.size` token）。
fn avatar(ui: &mut egui::Ui, theme: &ThemeTokens, text: &str, fallback: &str) {
    let colors = theme.colors;
    let sizes = theme.sizes;
    let (rect, _) = ui.allocate_exact_size(Vec2::splat(sizes.avatar_size), Sense::hover());
    ui.painter()
        .circle_filled(rect.center(), sizes.avatar_size / 2.0, colors.avatar_bg);
    let label = if text.is_empty() { fallback } else { text };
    ui.painter().text(
        rect.center(),
        Align2::CENTER_CENTER,
        label.chars().take(2).collect::<String>(),
        FontId::proportional(theme.font_body()),
        colors.avatar_text,
    );
}

/// 图片宫格（1.0.0 无上传；后续版本支持图片附件后展示）。
fn image_grid(ui: &mut egui::Ui, theme: &ThemeTokens, count: usize) {
    let colors = theme.colors;
    let sizes = theme.sizes;
    let gap = sizes.space_xs;
    let cell = ((ui.available_width() - 2.0 * gap) / 3.0).max(sizes.space_xl);
    let mut remaining = count.min(9);
    while remaining > 0 {
        let row = remaining.min(3);
        ui.horizontal(|ui| {
            for _ in 0..row {
                let (rect, _) = ui.allocate_exact_size(Vec2::splat(cell), Sense::hover());
                ui.painter()
                    .rect_filled(rect, sizes.radius_m as u8, colors.panel_alt);
                ui.painter().text(
                    rect.center(),
                    Align2::CENTER_CENTER,
                    "🖼",
                    FontId::proportional(theme.font_heading()),
                    colors.muted,
                );
            }
        });
        remaining -= row;
    }
    ui.label(
        RichText::new("图片附件将在后续版本支持")
            .size(theme.font_small())
            .color(colors.muted),
    );
}

/// 页内相对时间（不依赖时区；新动态显示「刚刚」）。
#[must_use]
pub fn relative_time(now_ms: i64, at_ms: i64) -> String {
    let delta = now_ms.saturating_sub(at_ms);
    if delta < 60_000 {
        return "刚刚".to_owned();
    }
    let minutes = delta / 60_000;
    if minutes < 60 {
        return format!("{minutes} 分钟前");
    }
    let hours = minutes / 60;
    if hours < 24 {
        return format!("{hours} 小时前");
    }
    let days = hours / 24;
    if days < 30 {
        return format!("{days} 天前");
    }
    "较早".to_owned()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn relative_time_covers_minutes_hours_days() {
        let now = 1_766_580_000_000_i64;
        assert_eq!(relative_time(now, now), "刚刚");
        assert_eq!(relative_time(now, now + 5_000), "刚刚", "未来时间按刚刚");
        assert_eq!(relative_time(now, now - 59_000), "刚刚");
        assert_eq!(relative_time(now, now - 60_000), "1 分钟前");
        assert_eq!(relative_time(now, now - 59 * 60_000), "59 分钟前");
        assert_eq!(relative_time(now, now - 60 * 60_000), "1 小时前");
        assert_eq!(relative_time(now, now - 23 * 3_600_000), "23 小时前");
        assert_eq!(relative_time(now, now - 24 * 3_600_000), "1 天前");
        assert_eq!(relative_time(now, now - 29 * 86_400_000), "29 天前");
        assert_eq!(relative_time(now, now - 30 * 86_400_000), "较早");
    }

    #[test]
    fn empty_state_copy_is_stable() {
        assert_eq!(EMPTY_TITLE, "还没有本地动态");
        assert!(LOCAL_NOTE.contains("本地动态"));
        assert!(LOCAL_NOTE.contains("不上传"));
    }
}
