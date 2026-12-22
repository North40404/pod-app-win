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

/// 会话列表标题行的本帧交互结果（由 [`conversation_list`] 应用到 `PodApp`）。
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct ConversationListHeaderActions {
    refresh: bool,
    open_group_create: bool,
}

/// 会话列表标题行（含上下留白与底部分隔线）。
///
/// 对齐口径（task-25 追加）：chat 顶栏位于 CentralPanel `inner_margin(space_l=16)` 内，
/// 再用 `Panel::top.exact_size(bar_top_height=48)`；egui 的 Panel separator 中心在
/// `outline_edge - 0.5*stroke_width`，即离 topbar 下缘 `space_l + bar_top_height - 0.5*line_width`
/// =63.5。会话列表头没有 CentralPanel 的内边距，用原 `space_s` 上留白 + 标题行 + `space_m`
/// 下留白，再补 0.5×line_width 的 separator 中心差，使两条 hline center 完全相同
/// （无头探针实测 left=right=111.5）。改 token/row 后请同步
/// `conversation_list_header_line_aligns_with_chat_header` 的实际渲染断言。
fn conversation_list_header(
    ui: &mut egui::Ui,
    theme: &ThemeTokens,
    demo_mode: bool,
    manual_refresh_enabled: bool,
    authenticated: bool,
    unread: u32,
) -> ConversationListHeaderActions {
    let colors = theme.colors;
    let sizes = theme.sizes;
    ui.add_space(sizes.space_s);
    let actions = ui
        .horizontal(|ui| {
            ui.label(
                RichText::new("会话")
                    .size(theme.font_title())
                    .strong()
                    .color(colors.text),
            );
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                let mut actions = ConversationListHeaderActions::default();
                if manual_refresh_visible(demo_mode, manual_refresh_enabled)
                    && ui
                        .add(buttons::button(
                            theme,
                            ButtonKind::Secondary,
                            ButtonSize::Compact,
                            "刷新",
                        ))
                        .clicked()
                {
                    actions.refresh = true;
                }
                // 群聊一期：会话列表入口 →「发起群聊」弹窗（群名 + 自己 agents 多选）。
                if authenticated
                    && !demo_mode
                    && ui
                        .add(buttons::button(
                            theme,
                            ButtonKind::Secondary,
                            ButtonSize::Compact,
                            "发起群聊",
                        ))
                        .clicked()
                {
                    actions.open_group_create = true;
                }
                if unread > 0 {
                    ui.label(
                        RichText::new(format!("{unread} 条未读"))
                            .size(theme.font_small())
                            .color(colors.accent),
                    );
                }
                actions
            })
            .inner
        })
        .inner;
    // 原为 space_s（8）；+4px 到 space_m（12）后再补 0.5×线宽：
    // egui `Panel::top` 的 separator 中心落在 outline_edge-0.5*line（半像素），
    // 而 `ui.separator()` 的 hline 在 rect.center().y（整像素）；补齐半像素后两者 center 相等。
    ui.add_space(sizes.space_m + sizes.line_width * 0.5);
    ui.separator();
    actions
}

/// 会话列表面板：标题 + 未读汇总 + 刷新 + 行列表。
pub fn conversation_list(ui: &mut egui::Ui, app: &mut PodApp) {
    let theme = app.theme.clone();
    let colors = theme.colors;
    let sizes = theme.sizes;

    let total: u32 = app.conversations.iter().map(|c| c.unread).sum();
    let header = conversation_list_header(
        ui,
        &theme,
        app.demo_mode,
        app.ui_settings.manual_refresh_enabled,
        app.authenticated(),
        total,
    );
    if header.refresh {
        let now = ui.input(|input| input.time);
        app.sync_from_server(now, false);
    }
    if header.open_group_create {
        app.open_group_create();
    }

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
                        if ui
                            .add(buttons::button(
                                &theme,
                                ButtonKind::Secondary,
                                ButtonSize::Compact,
                                "隐藏会话",
                            ))
                            .clicked()
                        {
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
    let is_pod_system = conversation.kind == ConversationKind::PodSystem;
    let show_pin = !is_pod_system && conversation.pinned_at.is_some();
    let show_mute = !is_pod_system && conversation.muted;
    let mut accessible = conversation.title.clone();
    if show_pin {
        accessible.push_str("，已置顶");
    }
    if show_mute {
        accessible.push_str("，免打扰");
    }
    let mut info =
        egui::WidgetInfo::labeled(egui::Role::Button, ui.is_enabled(), accessible.as_str());
    info.selected = Some(selected);
    response.widget_info(|| info.clone());
    if response.hovered() {
        ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
    }

    let focused = crate::ui::keyboard_focus_visible(&response);
    let surface = rect.shrink(sizes.space_xs / 2.0);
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
            let title_font = egui::FontId::proportional(theme.font_body());
            let title_line_height = ui.ctx().fonts_mut(|fonts| fonts.row_height(&title_font));
            let icon_gap = sizes.space_xs;
            let icon_font = egui::FontId::proportional(theme.font_small());
            // H5 图标不抢标题空间：用同一字体实测 glyph 宽 + 间距，从 text_width 预留；
            // 余下宽度交给标题区。标题子 ui 是 left_to_right(Align::Center) +
            // Label.truncate()，因此标题文本从 text column 左缘起（不再被 add_sized 居中）。
            let mut icons_width = 0.0;
            if show_pin {
                icons_width += ui
                    .painter()
                    .layout_no_wrap("📌".to_owned(), icon_font.clone(), colors.muted)
                    .size()
                    .x
                    + icon_gap;
            }
            if show_mute {
                icons_width += ui
                    .painter()
                    .layout_no_wrap("🔕".to_owned(), icon_font.clone(), colors.muted)
                    .size()
                    .x
                    + icon_gap;
            }
            let title_width = (text_width - icons_width).max(0.0);
            // 不能用 `ui.horizontal`：它按 interact_size.y(=32 控件高) 预留行高，会把
            // 标题行撑高并把预览推到行外/垂直偏下。这里显式按 title_line_height 建一行
            // left_to_right(Align::Center)，标题从 text column 左缘开始且高度与预览合计
            // 回到原 text_height。
            ui.allocate_ui_with_layout(
                egui::vec2(text_width, title_line_height),
                egui::Layout::left_to_right(egui::Align::Center),
                |ui| {
                    ui.spacing_mut().item_spacing.x = icon_gap;
                    ui.allocate_ui_with_layout(
                        egui::vec2(title_width, title_line_height),
                        egui::Layout::left_to_right(egui::Align::Center),
                        |ui| {
                            ui.add(egui::Label::new(title).truncate());
                        },
                    );
                    if show_pin {
                        ui.label(
                            RichText::new("📌")
                                .size(theme.font_small())
                                .color(colors.muted),
                        );
                    }
                    if show_mute {
                        ui.label(
                            RichText::new("🔕")
                                .size(theme.font_small())
                                .color(colors.muted),
                        );
                    }
                },
            );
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
                if show_mute {
                    // Q-ENH-03：muted 行未读保留但只显示灰点（无数字/无红底）；totalUnread 不变。
                    let dot = (sizes.space_xs * 2.5).max(6.0);
                    let (dot_rect, _) =
                        ui.allocate_exact_size(egui::vec2(dot, dot), egui::Sense::hover());
                    ui.painter()
                        .circle_filled(dot_rect.center(), dot / 2.0, colors.muted);
                } else {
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
    /// task-25 追加：会话列表头分隔线必须与 chat 顶栏底部分隔线同一 y。
    /// 用与 app/shell 相同的 topbar / left frame / CentralPanel margin / chat header frame
    /// 做无头真实渲染，从 hline shape 取两条线 y（不是仅比常量）：任何一边改行高/间距都会红。
    #[test]
    fn conversation_list_header_line_aligns_with_chat_header() {
        let ctx = egui::Context::default();
        let theme = ThemeTokens::dark();
        theme.apply(&ctx);
        let sizes = theme.sizes;
        let output = ctx.run_ui(
            egui::RawInput {
                screen_rect: Some(egui::Rect::from_min_size(
                    egui::pos2(0.0, 0.0),
                    egui::vec2(1024.0, 768.0),
                )),
                ..egui::RawInput::default()
            },
            |ui| {
                egui::Panel::top("task25_probe_topbar")
                    .exact_size(sizes.bar_top_height)
                    .frame(
                        egui::Frame::new()
                            .fill(theme.colors.panel)
                            .inner_margin(egui::Margin::symmetric(sizes.space_m as i8, 0)),
                    )
                    .show(ui, |ui| {
                        ui.label("top bar probe");
                    });
                egui::Panel::left("task25_probe_conversation_list")
                    .min_size(crate::layout::CONVERSATION_LIST_WIDTH_MIN)
                    .max_size(crate::layout::CONVERSATION_LIST_WIDTH_MAX)
                    .default_size(crate::layout::CONVERSATION_LIST_WIDTH_DEFAULT)
                    .frame(
                        egui::Frame::new()
                            .fill(theme.colors.bg)
                            .inner_margin(egui::Margin::symmetric(sizes.space_s as i8, 0)),
                    )
                    .show(ui, |ui| {
                        // authenticated + non-demo：与真实已登录状态的「发起群聊」行一致。
                        let _ = conversation_list_header(ui, &theme, false, false, true, 0);
                    });
                egui::CentralPanel::default()
                    .frame(
                        egui::Frame::new()
                            .fill(theme.colors.bg)
                            .inner_margin(egui::Margin::same(sizes.space_l as i8)),
                    )
                    .show(ui, |ui| {
                        let _ = egui::Panel::top("task25_probe_chat_header")
                            .exact_size(sizes.bar_top_height)
                            .frame(crate::ui::chat::chat_header_frame(&theme))
                            .show(ui, |ui| {
                                ui.label("chat header probe");
                            });
                    });
            },
        );
        let mut hlines: Vec<(f32, f32, f32)> = Vec::new();
        for clipped in &output.shapes {
            if let egui::Shape::LineSegment { points, .. } = &clipped.shape {
                let (a, b) = (points[0], points[1]);
                if (a.y - b.y).abs() < 0.01 {
                    hlines.push((a.y, a.x.min(b.x), a.x.max(b.x)));
                }
            }
        }
        let top_y = hlines
            .iter()
            .filter(|line| line.2 - line.1 > 700.0)
            .map(|line| line.0)
            .min_by(f32::total_cmp)
            .expect("topbar 分隔线 hline");
        let left_y = hlines
            .iter()
            .filter(|line| line.0 > top_y + 1.0 && line.2 < 400.0)
            .map(|line| line.0)
            .min_by(f32::total_cmp)
            .expect("conversation list 分隔线 hline");
        let right_y = hlines
            .iter()
            .filter(|line| line.0 > top_y + 1.0 && line.1 > 200.0)
            .map(|line| line.0)
            .min_by(f32::total_cmp)
            .expect("chat header 分隔线 hline");
        output.drop_without_applying_deltas();
        assert!(
            (left_y - right_y).abs() < 0.01,
            "两条 header 底部分隔线 y 必须一致：left={left_y} right={right_y} all={hlines:?}"
        );
    }
    /// U-12r + task-29：会话行只有键盘导航 focus 才画 focus_ring；selected-only / request_focus / 点击不画。
    #[test]
    fn conversation_row_shows_focus_ring_only_for_keyboard_focus() {
        use crate::ui::{focus_ring_rects, keyboard_focus_visible, tab_key_event};

        let conversations = crate::demo::conversations();
        let conversation = &conversations[0];
        let theme = ThemeTokens::dark();

        // 真实 Tab 正例。
        let ctx = egui::Context::default();
        theme.apply(&ctx);
        let mut row_rect = egui::Rect::NOTHING;
        let (_, first) = crate::ui::dialog::test_support::run(&ctx, Vec::new(), |ui| {
            row_rect = conversation_row(ui, &theme, conversation, false, None).rect;
        });
        assert!(
            focus_ring_rects(&first, &theme).is_empty(),
            "未聚焦的会话行不得有空 focus ring"
        );
        first.drop_without_applying_deltas();
        let mut via = None;
        let mut visible = false;
        let mut id = None;
        let (_, tabbed) = crate::ui::dialog::test_support::run(&ctx, vec![tab_key_event()], |ui| {
            let response = conversation_row(ui, &theme, conversation, false, None);
            via = response.focused_via();
            visible = keyboard_focus_visible(&response);
            id = Some(response.id);
        });
        let rings = focus_ring_rects(&tabbed, &theme);
        assert_eq!(via, Some(egui::FocusDirection::Next));
        assert!(visible);
        assert_eq!(rings.len(), 1, "conversation row focus ring：{rings:?}");
        assert!(rings[0].intersects(row_rect));
        assert!(
            tabbed.shapes.iter().any(|clipped| matches!(&clipped.shape,
                egui::Shape::Rect(shape) if shape.fill == theme.colors.selected_bg && shape.rect.intersects(row_rect)
            )),
            "键盘 focus 时会话行填色应为 selected_bg",
        );
        tabbed.drop_without_applying_deltas();

        // 仅 selected（没有 focus）时保留 selected_bg 但不假装有 focus ring。
        ctx.memory_mut(|memory| memory.surrender_focus(id.expect("conversation row id")));
        let (_, selected_only) = crate::ui::dialog::test_support::run(&ctx, Vec::new(), |ui| {
            conversation_row(ui, &theme, conversation, true, None)
        });
        assert!(focus_ring_rects(&selected_only, &theme).is_empty());
        selected_only.drop_without_applying_deltas();

        // request_focus 反例：has_focus=true 但 focused_via=None，不得画 ring。
        let ctx = egui::Context::default();
        theme.apply(&ctx);
        let mut id2 = None;
        let (_, warm) = crate::ui::dialog::test_support::run(&ctx, Vec::new(), |ui| {
            id2 = Some(conversation_row(ui, &theme, conversation, false, None).id);
        });
        warm.drop_without_applying_deltas();
        ctx.memory_mut(|memory| memory.request_focus(id2.expect("conversation row id")));
        let mut request_via = None;
        let mut request_visible = true;
        let (_, requested) = crate::ui::dialog::test_support::run(&ctx, Vec::new(), |ui| {
            let response = conversation_row(ui, &theme, conversation, false, None);
            request_via = response.focused_via();
            request_visible = keyboard_focus_visible(&response);
        });
        assert_eq!(request_via, Some(egui::FocusDirection::None));
        assert!(!request_visible);
        assert!(focus_ring_rects(&requested, &theme).is_empty());
        requested.drop_without_applying_deltas();

        // 鼠标点击反例（新 ctx、无键盘焦点前置）：点击不会产生 keyboard focus ring。
        let ctx = egui::Context::default();
        theme.apply(&ctx);
        let (click_rect, warm) = crate::ui::dialog::test_support::run(&ctx, Vec::new(), |ui| {
            conversation_row(ui, &theme, conversation, false, None).rect
        });
        warm.drop_without_applying_deltas();
        let (click_state, clicked) =
            crate::ui::dialog::test_support::click(&ctx, click_rect.center(), |ui| {
                let response = conversation_row(ui, &theme, conversation, false, None);
                (response.focused_via(), keyboard_focus_visible(&response))
            });
        assert!(
            !click_state.1,
            "点击不得到 keyboard focus ring：{click_state:?}"
        );
        assert!(focus_ring_rects(&clicked, &theme).is_empty());
        clicked.drop_without_applying_deltas();
    }
    /// H5：列表只显示 pin/mute 状态（无新按钮）；muted 未读是灰点、无红数字；可访问名称追加状态；
    /// PodSystem 永不显示置顶/免打扰（即使数据异常带值）。
    #[test]
    fn pinned_muted_indicators_and_gray_dot_are_display_only_and_pod_system_hidden() {
        let theme = ThemeTokens::dark();
        let ctx = egui::Context::default();
        theme.apply(&ctx);
        ctx.enable_accesskit();
        let mut conversation = crate::demo::conversations()[0].clone();
        conversation.title = "测试会话".to_owned();
        conversation.last_message = "最后一条".to_owned();
        conversation.updated_at = "10:00".to_owned();
        conversation.unread = 3;
        conversation.pinned_at = Some(99);
        conversation.muted = true;
        let screen = egui::RawInput {
            screen_rect: Some(egui::Rect::from_min_size(
                egui::pos2(0.0, 0.0),
                egui::vec2(420.0, 200.0),
            )),
            ..Default::default()
        };
        let mut labels = Vec::new();
        let mut muted_shapes = None;
        for _ in 0..2 {
            let output = ctx.run_ui(screen.clone(), |ui| {
                let _ = conversation_row(ui, &theme, &conversation, false, None);
            });
            if let Some(update) = output.platform_output.accesskit_update.as_ref() {
                labels.extend(
                    update
                        .nodes
                        .iter()
                        .filter_map(|(_, node)| node.label().map(str::to_owned)),
                );
            }
            if muted_shapes.is_none() {
                muted_shapes = Some(
                    output
                        .shapes
                        .iter()
                        .map(|clipped| clipped.shape.clone())
                        .collect::<Vec<_>>(),
                );
            }
            output.drop_without_applying_deltas();
        }
        assert!(
            labels
                .iter()
                .any(|label| label.contains("已置顶") && label.contains("免打扰")),
            "可访问名称应包含「已置顶」与「免打扰」：{labels:?}"
        );
        let shapes = muted_shapes.expect("muted shapes");
        let texts: Vec<String> = shapes
            .iter()
            .filter_map(|shape| match shape {
                egui::Shape::Text(text) => Some(text.galley.text().to_owned()),
                _ => None,
            })
            .collect();
        assert!(texts.iter().any(|text| text == "📌"), "pin 图标：{texts:?}");
        assert!(
            texts.iter().any(|text| text == "🔕"),
            "mute 图标：{texts:?}"
        );
        assert!(
            !texts.iter().any(|text| text == "3"),
            "muted 未读不得显示红数字：{texts:?}"
        );
        assert!(
            !shapes.iter().any(|shape| matches!(shape,
                egui::Shape::Rect(rect) if rect.fill == theme.colors.accent_strong)),
            "muted 未读不得有 accent_strong 红底 badge"
        );
        assert!(
            shapes.iter().any(|shape| matches!(shape,
                egui::Shape::Circle(circle)
                    if circle.fill == theme.colors.muted && circle.radius >= 2.0)),
            "muted 未读应有灰色小圆点"
        );
        assert!(
            !texts
                .iter()
                .any(|text| text.contains("置顶") || text.contains("免打扰")),
            "列表行不得新增文本按钮：{texts:?}"
        );

        // 非 muted：保留数字 badge + accent_strong 红底。
        conversation.muted = false;
        let output = ctx.run_ui(screen.clone(), |ui| {
            let _ = conversation_row(ui, &theme, &conversation, false, None);
        });
        let texts: Vec<String> = output
            .shapes
            .iter()
            .filter_map(|clipped| match &clipped.shape {
                egui::Shape::Text(text) => Some(text.galley.text().to_owned()),
                _ => None,
            })
            .collect();
        assert!(
            texts.iter().any(|text| text == "3"),
            "非 muted 保留数字 badge"
        );
        assert!(output.shapes.iter().any(|clipped| matches!(&clipped.shape,
            egui::Shape::Rect(rect) if rect.fill == theme.colors.accent_strong)));
        output.drop_without_applying_deltas();

        // PodSystem：即使异常带 pinned/muted 值也不显示图标/状态标签。
        conversation.kind = ConversationKind::PodSystem;
        conversation.pinned_at = Some(1);
        conversation.muted = true;
        let mut pod_labels = Vec::new();
        let mut pod_texts = Vec::new();
        for _ in 0..2 {
            let output = ctx.run_ui(screen.clone(), |ui| {
                let _ = conversation_row(ui, &theme, &conversation, false, None);
            });
            if let Some(update) = output.platform_output.accesskit_update.as_ref() {
                pod_labels.extend(
                    update
                        .nodes
                        .iter()
                        .filter_map(|(_, node)| node.label().map(str::to_owned)),
                );
            }
            pod_texts.extend(
                output
                    .shapes
                    .iter()
                    .filter_map(|clipped| match &clipped.shape {
                        egui::Shape::Text(text) => Some(text.galley.text().to_owned()),
                        _ => None,
                    }),
            );
            output.drop_without_applying_deltas();
        }
        assert!(!pod_texts.iter().any(|text| text == "📌" || text == "🔕"));
        assert!(
            !pod_labels
                .iter()
                .any(|label| label.contains("已置顶") || label.contains("免打扰"))
        );
    }
    /// task-119：会话行标题/预览必须同 text column 左缘起（H5 add_sized 曾把标题居中）；
    /// pin/mute 图标用实测宽预留、在 text_width 内不压标题；覆盖普通/置顶/免打扰/未读/
    /// 长标题/PodSystem、宽窄列宽与字号缩放；同时检查不越 right / title 在 preview 上方。
    #[test]
    fn conversation_title_and_preview_share_left_edge_with_icons_contained_across_widths_and_scales()
     {
        use crate::demo::ConversationKind;

        struct Variant {
            name: &'static str,
            title: &'static str,
            preview: &'static str,
            pinned: bool,
            muted: bool,
            unread: u32,
            kind: ConversationKind,
            expect_icons: bool,
        }
        let variants = [
            Variant {
                name: "normal",
                title: "普通会话",
                preview: "普通预览",
                pinned: false,
                muted: false,
                unread: 0,
                kind: ConversationKind::Normal,
                expect_icons: false,
            },
            Variant {
                name: "pinned",
                title: "置顶会话",
                preview: "置顶预览",
                pinned: true,
                muted: false,
                unread: 2,
                kind: ConversationKind::Normal,
                expect_icons: true,
            },
            Variant {
                name: "muted",
                title: "免打扰会话",
                preview: "免打扰预览",
                pinned: false,
                muted: true,
                unread: 3,
                kind: ConversationKind::Normal,
                expect_icons: true,
            },
            Variant {
                name: "unread",
                title: "未读会话",
                preview: "未读预览",
                pinned: false,
                muted: false,
                unread: 12,
                kind: ConversationKind::Normal,
                expect_icons: false,
            },
            Variant {
                name: "long",
                title: "这是一个非常非常长的会话标题需要在文字列内截断且保持左对齐",
                preview: "长标题的预览文字也应该左对齐不会居中",
                pinned: true,
                muted: true,
                unread: 5,
                kind: ConversationKind::Normal,
                expect_icons: true,
            },
            Variant {
                name: "pod_system",
                title: "Pod系统",
                preview: "设备请求",
                pinned: true,
                muted: true,
                unread: 2,
                kind: ConversationKind::PodSystem,
                expect_icons: false,
            },
        ];

        // 先收集纯 text shapes：galley 的 pos 是文本左上角。
        fn text_rects(output: &egui::FullOutput) -> Vec<(String, egui::Rect)> {
            output
                .shapes
                .iter()
                .filter_map(|clipped| match &clipped.shape {
                    egui::Shape::Text(text) => Some((
                        text.galley.text().to_owned(),
                        egui::Rect::from_min_size(text.pos, text.galley.size()),
                    )),
                    _ => None,
                })
                .collect()
        }
        let approx = |actual: f32, expected: f32, what: &str| {
            assert!(
                (actual - expected).abs() <= 1.0,
                "{what}: actual={actual} expected={expected}"
            );
        };

        for scale in [1.0_f32, 1.25] {
            let theme = ThemeTokens::with_font_scale(scale);
            for width in [240.0_f32, 380.0] {
                for variant in &variants {
                    let ctx = egui::Context::default();
                    theme.apply(&ctx);
                    let mut conversation = crate::demo::conversations()[0].clone();
                    conversation.title = variant.title.to_owned();
                    conversation.last_message = variant.preview.to_owned();
                    conversation.updated_at = "10:00".to_owned();
                    conversation.unread = variant.unread;
                    conversation.pinned_at = variant.pinned.then_some(99);
                    conversation.muted = variant.muted;
                    conversation.kind = variant.kind;
                    let mut row_rect = egui::Rect::NOTHING;
                    let (_, output) =
                        crate::ui::dialog::test_support::run(&ctx, Vec::new(), |ui| {
                            ui.allocate_ui_with_layout(
                                egui::vec2(width, theme.sizes.row_height_list),
                                egui::Layout::top_down(egui::Align::Min),
                                |ui| {
                                    row_rect =
                                        conversation_row(ui, &theme, &conversation, false, None)
                                            .rect;
                                },
                            );
                        });
                    let texts = text_rects(&output);
                    // 找到标题/预览：长标题会 truncate（带 …），用前缀定位；垂直位置区分标题行。
                    let title_prefix = &variant.title[..variant
                        .title
                        .chars()
                        .take(4)
                        .map(char::len_utf8)
                        .sum::<usize>()];
                    let preview_prefix = &variant.preview[..variant
                        .preview
                        .chars()
                        .take(4)
                        .map(char::len_utf8)
                        .sum::<usize>()];
                    let title = texts
                        .iter()
                        .find(|(text, rect)| {
                            text.starts_with(title_prefix)
                                && rect.top() >= row_rect.top()
                                && rect.top() < row_rect.center().y
                        })
                        .unwrap_or_else(|| panic!("{}: 找不到标题 shape: {texts:?}", variant.name));
                    let preview = texts
                        .iter()
                        .find(|(text, rect)| {
                            text.starts_with(preview_prefix)
                                && rect.top() > title.1.top() + 1.0
                                && rect.top() < row_rect.bottom()
                        })
                        .unwrap_or_else(|| panic!("{}: 找不到预览 shape: {texts:?}", variant.name));
                    let sizes = theme.sizes;
                    let meta_width = theme.conversation_meta_width();
                    let inner_width = row_rect.width() - sizes.space_s * 2.0;
                    let text_width = theme.conversation_text_width(inner_width, meta_width);
                    // 行 inner.left=row.left+space_s；avatar 后 egui 默认 item_spacing.x(=space_s)
                    // + 显式 add_space(space_s) 才是 text block 左缘（与既有预览左缘一致）。
                    let column_left =
                        row_rect.left() + sizes.space_s + sizes.avatar_size + sizes.space_s * 2.0;
                    let column_right = column_left + text_width;

                    approx(
                        title.1.left(),
                        column_left,
                        &format!("{} scale={scale} w={width} 标题左缘", variant.name),
                    );
                    approx(
                        preview.1.left(),
                        column_left,
                        &format!("{} scale={scale} w={width} 预览左缘", variant.name),
                    );
                    approx(
                        title.1.left(),
                        preview.1.left(),
                        &format!("{} 标题/预览同左缘", variant.name),
                    );
                    assert!(
                        title.1.right() <= column_right + 1.0,
                        "{}: 标题越过 text column right（应以 text_width 截断）：title={:?} right={column_right}",
                        variant.name,
                        title.1
                    );
                    assert!(
                        preview.1.right() <= column_right + 1.0,
                        "{}: 预览越过 text column right：preview={:?} right={column_right}",
                        variant.name,
                        preview.1
                    );
                    assert!(
                        preview.1.top() >= title.1.bottom() - 1.0,
                        "{}: 预览应在标题下方（不能叠字）：title={:?} preview={:?}",
                        variant.name,
                        title.1,
                        preview.1
                    );
                    assert!(
                        preview.1.bottom() <= row_rect.bottom() + 1.0,
                        "{}: 预览必须落在行内（text block 高度回归）：title={:?} preview={:?} row={row_rect:?}",
                        variant.name,
                        title.1,
                        preview.1
                    );

                    let icon_rects: Vec<(&str, egui::Rect)> = texts
                        .iter()
                        .filter_map(|(text, rect)| {
                            (text == "📌" || text == "🔕").then_some((text.as_str(), *rect))
                        })
                        .collect();
                    if variant.expect_icons {
                        if variant.pinned {
                            assert!(
                                icon_rects.iter().any(|(text, _)| *text == "📌"),
                                "{}: 缺 pin 图标",
                                variant.name
                            );
                        }
                        if variant.muted {
                            assert!(
                                icon_rects.iter().any(|(text, _)| *text == "🔕"),
                                "{}: 缺 mute 图标",
                                variant.name
                            );
                        }
                        for (text, rect) in &icon_rects {
                            assert!(
                                rect.left() >= title.1.right() - 1.0,
                                "{}: {text} 与标题重叠（title={:?} icon={rect:?}）",
                                variant.name,
                                title.1
                            );
                            assert!(
                                rect.left() >= column_left && rect.right() <= column_right + 1.0,
                                "{}: {text} 超出 text_width（column=[{column_left},{column_right}] icon={rect:?}）",
                                variant.name
                            );
                            assert!(
                                rect.top() >= row_rect.top() && rect.bottom() <= row_rect.bottom()
                            );
                        }
                        if icon_rects.len() == 2 {
                            assert!(
                                icon_rects[0].1.right() <= icon_rects[1].1.left() + 1.0,
                                "{}: pin/mute 图标不得重叠：{:?}",
                                variant.name,
                                icon_rects
                            );
                        }
                    } else {
                        assert!(
                            icon_rects.is_empty(),
                            "{}: 不应有 pin/mute 图标：{icon_rects:?}",
                            variant.name
                        );
                    }
                    output.drop_without_applying_deltas();
                }
            }
        }
    }
}
