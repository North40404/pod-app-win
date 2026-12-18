//! 会话列表（`desktop/01` §3.2/§4.4 行组件；`desktop/02` §3 的基础列表版，暂不做虚拟化）。
//!
//! P2-B1：列表数据来自 `Core::conversations`（本地库；由 `/sync` 文档 + `/conversations`
//! 摘要落库），`ConversationsChanged` 事件触发重查；手动「刷新」由设置→诊断开关控制（默认隐藏）。

use eframe::egui::{self, RichText};

use crate::app::PodApp;
use crate::demo::{Conversation, ConversationKind};
use crate::theme::ThemeTokens;
use crate::ui::buttons::{self, ButtonKind, ButtonSize};

/// 会话页「刷新」入口：仅诊断开关开启且非演示模式时显示（默认隐藏）。
fn manual_refresh_visible(demo_mode: bool, manual_refresh_enabled: bool) -> bool {
    !demo_mode && manual_refresh_enabled
}

/// 空会话提示跟随手动刷新入口是否可见，避免指向被隐藏的「刷新」按钮。
fn empty_conversations_hint(demo_mode: bool, manual_refresh_enabled: bool) -> &'static str {
    if demo_mode {
        "演示模式无会话（--perf-demo 可加载 10,000 条合成会话）"
    } else if manual_refresh_enabled {
        "暂无会话：在服务端创建 dm_agent 会话后点「刷新」"
    } else {
        "暂无会话：在服务端创建 dm_agent 会话后会自动同步到这里"
    }
}

/// 会话列表面板：标题 + 未读汇总 + 刷新 + 行列表。
pub fn conversation_list(ui: &mut egui::Ui, app: &mut PodApp) {
    let theme = app.theme.clone();
    let colors = theme.colors;
    let sizes = theme.sizes;

    ui.add_space(sizes.space_s);
    ui.horizontal(|ui| {
        ui.label(
            RichText::new("会话")
                .size(theme.font_title())
                .strong()
                .color(colors.text),
        );
        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
            if manual_refresh_visible(app.demo_mode, app.ui_settings.manual_refresh_enabled)
                && ui
                    .add(buttons::button(
                        &theme,
                        ButtonKind::Secondary,
                        ButtonSize::Compact,
                        "刷新",
                    ))
                    .clicked()
            {
                let now = ui.input(|input| input.time);
                app.sync_from_server(now, false);
            }
            let total: u32 = app.conversations.iter().map(|c| c.unread).sum();
            if total > 0 {
                ui.label(
                    RichText::new(format!("{total} 条未读"))
                        .size(theme.font_small())
                        .color(colors.accent),
                );
            }
        });
    });
    ui.add_space(sizes.space_s);
    ui.separator();

    if app.conversations.is_empty() {
        ui.add_space(sizes.space_l);
        let text = empty_conversations_hint(app.demo_mode, app.ui_settings.manual_refresh_enabled);
        ui.label(
            RichText::new(text)
                .size(theme.font_small())
                .color(colors.muted),
        );
        return;
    }

    // 未读汇总/选中态由 core 事件驱动（`Event::ReadUpdated`/`ConversationsChanged`）。
    let mut clicked = None;
    let mut hide_requested = None;
    // 「Pod系统」头像纹理（内嵌资源；clone 是 Arc 计数，不阻塞列表绘制）。
    let pod_avatar = app.pod_system_avatar.clone();
    egui::ScrollArea::vertical()
        .id_salt("pod_conversation_list_scroll")
        .auto_shrink([false, false])
        .show(ui, |ui| {
            for conversation in &app.conversations {
                let selected = app.selected == Some(conversation.id);
                let response =
                    conversation_row(ui, &theme, conversation, selected, pod_avatar.as_ref());
                if response.clicked() {
                    clicked = Some(conversation.id);
                }
                if conversation.kind != ConversationKind::PodSystem {
                    let conversation_id = conversation.id;
                    response.context_menu(|ui| {
                        if ui.button("隐藏会话").clicked() {
                            hide_requested = Some(conversation_id);
                            ui.close();
                        }
                    });
                }
            }
        });

    if let Some(id) = hide_requested {
        app.hide_conversation(id);
    } else if let Some(id) = clicked {
        app.select_conversation(id);
    }
}

/// 单行会话（`desktop/01` §4.4：头像 + 主标题 + 副标题 + 右侧时间/角标 + 未读修饰）。
fn conversation_row(
    ui: &mut egui::Ui,
    theme: &ThemeTokens,
    conversation: &Conversation,
    selected: bool,
    pod_avatar: Option<&egui::TextureHandle>,
) -> egui::Response {
    let colors = theme.colors;
    let sizes = theme.sizes;
    // 整行是点击区：标题/摘要/时间等文字不能作为可选文本抢走点击。
    ui.style_mut().interaction.selectable_labels = false;

    let (rect, response) = ui.allocate_exact_size(
        egui::vec2(ui.available_width(), sizes.row_height_list),
        egui::Sense::click(),
    );
    if !ui.is_rect_visible(rect) {
        return response;
    }
    // CUA/AccessKit：整行是会话按钮，用会话标题作为可访问名称，并暴露当前选中态。
    let mut info = egui::WidgetInfo::labeled(
        egui::Role::Button,
        ui.is_enabled(),
        conversation.title.as_str(),
    );
    info.selected = Some(selected);
    response.widget_info(|| info.clone());
    if response.hovered() {
        ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
    }

    let fill = if selected {
        colors.selected_bg
    } else if response.hovered() {
        colors.panel_alt
    } else {
        egui::Color32::TRANSPARENT
    };
    ui.painter().rect_filled(
        rect.shrink(sizes.space_xs / 2.0),
        sizes.radius_m as u8,
        fill,
    );

    // 右侧元信息（时间 + 未读角标）预留宽度：由主题 token 组合派生，非魔法数值。
    let meta_width = theme.conversation_meta_width();
    let inner = rect.shrink2(egui::vec2(sizes.space_s, sizes.space_xs / 2.0));
    let mut row = ui.new_child(
        egui::UiBuilder::new()
            .max_rect(inner)
            .layout(egui::Layout::left_to_right(egui::Align::Center)),
    );

    // 头像（`avatar.size` token）
    let (avatar_rect, _) =
        row.allocate_exact_size(egui::Vec2::splat(sizes.avatar_size), egui::Sense::hover());
    if conversation.kind == ConversationKind::PodSystem
        && let Some(texture) = pod_avatar
    {
        // M4：「Pod系统」头像用 `assets/pod_system_avatar.png`（已带圆角方/透明四角；不着色）。
        row.painter().image(
            texture.id(),
            avatar_rect,
            egui::Rect::from_min_max(egui::pos2(0.0, 0.0), egui::pos2(1.0, 1.0)),
            egui::Color32::WHITE,
        );
    } else {
        row.painter().circle_filled(
            avatar_rect.center(),
            sizes.avatar_size / 2.0,
            colors.avatar_bg,
        );
        row.painter().text(
            avatar_rect.center(),
            egui::Align2::CENTER_CENTER,
            conversation.avatar.as_str(),
            egui::FontId::proportional(theme.font_body()),
            colors.avatar_text,
        );
    }
    row.add_space(sizes.space_s);

    // 标题 + 最后消息（超长省略 + 悬停全文）；宽度派生自 token（含最小宽下限）。
    let text_width = theme.conversation_text_width(inner.width(), meta_width);
    // 两行文本块按实际字体行高占位，交外层 Align::Center 做真正的垂直居中。
    let text_height = ui.ctx().fonts_mut(|fonts| {
        fonts.row_height(&egui::FontId::proportional(theme.font_body()))
            + fonts.row_height(&egui::FontId::proportional(theme.font_small()))
    });
    row.allocate_ui_with_layout(
        egui::vec2(text_width, text_height),
        egui::Layout::top_down(egui::Align::Min),
        |ui| {
            ui.spacing_mut().item_spacing.y = 0.0;
            // M4：「Pod系统」标题显式蓝色（link/accent 同色 #60A5FA；不是紫色）。
            let title_color = if conversation.kind == ConversationKind::PodSystem {
                colors.link
            } else {
                colors.text
            };
            let mut title = RichText::new(conversation.title.as_str())
                .size(theme.font_body())
                .color(title_color);
            if conversation.unread > 0 {
                // 未读不单靠颜色：加粗 + 角标（`desktop/01` §9 ④）。
                title = title.strong();
            }
            ui.add(egui::Label::new(title).truncate());
            ui.add(
                egui::Label::new(
                    RichText::new(conversation.last_message.as_str())
                        .size(theme.font_small())
                        .color(colors.muted),
                )
                .truncate(),
            );
        },
    );

    // 时间 + 未读角标
    row.allocate_ui_with_layout(
        egui::vec2(meta_width, inner.height()),
        egui::Layout::top_down(egui::Align::Max),
        |ui| {
            ui.add_space(sizes.space_xs);
            ui.label(
                RichText::new(conversation.updated_at.as_str())
                    .size(theme.font_small())
                    .color(colors.muted),
            );
            if conversation.unread > 0 {
                ui.add_space(sizes.space_xs);
                egui::Frame::new()
                    .fill(colors.accent_strong)
                    .corner_radius(sizes.radius_l as u8)
                    .inner_margin(theme.margin(sizes.space_xs, 0.0))
                    .show(ui, |ui| {
                        ui.label(
                            RichText::new(conversation.unread.to_string())
                                .size(theme.font_small())
                                .color(colors.on_accent),
                        );
                    });
            }
        },
    );

    response
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn manual_refresh_button_only_visible_when_diagnostic_enabled_and_not_demo() {
        assert!(!manual_refresh_visible(false, false));
        assert!(manual_refresh_visible(false, true));
        assert!(!manual_refresh_visible(true, true));
    }

    #[test]
    fn empty_conversations_hint_does_not_point_to_hidden_refresh() {
        let hidden = empty_conversations_hint(false, false);
        assert!(
            !hidden.contains("刷新"),
            "默认关闭时不得提示点刷新：{hidden}"
        );
        let shown = empty_conversations_hint(false, true);
        assert!(shown.contains("刷新"), "开启后提示沿用旧文案：{shown}");
        assert!(
            empty_conversations_hint(true, true).contains("--perf-demo"),
            "演示模式空态文案不变"
        );
    }
}
