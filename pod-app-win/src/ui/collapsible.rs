//! 可复用折叠分区组件（联系人页本期两个一级分区；深度参数为后续嵌套预留）。
//!
//! - 稳定 id：调用方传常量 `id_salt`（不随标题/数量变化）；`depth` 参与组成 id，
//!   避免以后嵌套时同名分区互相覆盖。
//! - 整行可点：不是只有箭头可点；Space/Enter 与 AccessKit Click 也走同一 `Sense::click` 响应。
//! - 状态：`egui::collapsing_header::CollapsingState` 的 egui 持久内存状态；本组件不写
//!   settings.json，也不把展开态放进业务 reducer。
//! - 无障碍：`Role::DisclosureTriangle`，AccessKit `expanded` 同步；可访问名称含数量与
//!   「已展开/已折叠」状态（例如「我的 agent (2)，已展开」）。

use eframe::egui::{self, RichText, Role, Sense, Stroke, StrokeKind, WidgetInfo};

use crate::theme::ThemeTokens;

/// 折叠分区一次绘制的返回：header 响应 / body（折叠时 `None`）/ 本帧开合状态。
#[allow(
    dead_code,
    reason = "公开折叠组件返回值：调用方与无头测试可读取 header/body/is_open"
)]
pub struct CollapsibleResponse<R> {
    /// 整行标题的可交互响应。
    pub header: egui::Response,
    /// 展开时的 body `InnerResponse`（折叠态为 `None`）。
    pub body: Option<egui::InnerResponse<R>>,
    /// 本帧状态（处理后）。
    pub is_open: bool,
}

/// disclosure 三角的 3 个顶点（纯几何，便于单测 expanded/collapsed 朝向）。
/// `size` 为占位方形边长；中心为 `center`。展开 = 向下三角，折叠 = 向右三角。
fn disclosure_triangle_points(center: egui::Pos2, size: f32, is_open: bool) -> [egui::Pos2; 3] {
    let h = size * 0.5;
    if is_open {
        [
            center + egui::vec2(-h, -h * 0.52),
            center + egui::vec2(h, -h * 0.52),
            center + egui::vec2(0.0, h * 0.72),
        ]
    } else {
        [
            center + egui::vec2(-h * 0.52, -h),
            center + egui::vec2(h * 0.72, 0.0),
            center + egui::vec2(-h * 0.52, h),
        ]
    }
}

/// 折叠分区构建器。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct CollapsibleSection<'a> {
    id_salt: &'a str,
    title: &'a str,
    count: usize,
    /// U-07：本机隐藏的群数（仅「群聊」分区用；0 = 不显示，避免其它分区语义变化）。
    hidden_count: usize,
    default_open: bool,
    depth: u8,
}

impl<'a> CollapsibleSection<'a> {
    /// 新建分区：默认展开，depth=0（一级分区）。
    #[must_use]
    pub const fn new(id_salt: &'a str, title: &'a str, count: usize) -> Self {
        Self {
            id_salt,
            title,
            count,
            hidden_count: 0,
            default_open: true,
            depth: 0,
        }
    }

    /// U-07：群聊分区折叠标题附「N 已隐藏」（可见 label 与可访问名同步）。
    #[must_use]
    pub const fn hidden_count(mut self, hidden_count: usize) -> Self {
        self.hidden_count = hidden_count;
        self
    }

    /// 首次没有保存状态时的默认开合（本次两个分区均默认展开）。
    #[must_use]
    pub const fn default_open(mut self, open: bool) -> Self {
        self.default_open = open;
        self
    }

    /// 为后续嵌套预留的深度；深度参与 id/左缩进，不改变状态键。
    #[must_use]
    pub const fn depth(mut self, depth: u8) -> Self {
        self.depth = depth;
        self
    }

    /// 可访问名称（含数量与当前展开状态）。
    #[must_use]
    pub fn accessible_name(&self, is_open: bool) -> String {
        let count_text = if self.hidden_count > 0 {
            format!("{} · {} 已隐藏", self.count, self.hidden_count)
        } else {
            self.count.to_string()
        };
        format!(
            "{} ({count_text})，{}",
            self.title,
            if is_open { "已展开" } else { "已折叠" }
        )
    }

    /// 绘制整行标题；展开时在同层（或 depth 预留缩进内）绘制 body。
    pub fn show<R>(
        self,
        ui: &mut egui::Ui,
        theme: &ThemeTokens,
        add_body: impl FnOnce(&mut egui::Ui) -> R,
    ) -> CollapsibleResponse<R> {
        let accessible_section = self;
        let Self {
            id_salt,
            title,
            count,
            hidden_count,
            default_open,
            depth,
        } = self;
        let id = ui.make_persistent_id(("pod_collapsible_section", depth, id_salt));
        let mut state = egui::collapsing_header::CollapsingState::load_with_default_open(
            ui.ctx(),
            id,
            default_open,
        );
        // 与联系人行一致：标题文字不抢整行点击。
        ui.style_mut().interaction.selectable_labels = false;
        let width = ui.available_width().max(1.0);
        let height = theme
            .sizes
            .row_height_compact
            .max(theme.sizes.control_button_height_compact + theme.sizes.space_s);
        let (rect, response) = ui.allocate_exact_size(egui::vec2(width, height), Sense::click());
        // 说明：egui 0.38 的通用 AccessKit 请求只自动接 Action::Click（context.rs 的
        // `has_accesskit_action_request(id, Click)`）；`Role::DisclosureTriangle` + expanded
        // 会让 Windows UIA 暴露 ExpandCollapse pattern 并发送 Action::Expand / Action::Collapse，
        // 但 egui 本身不消费这两个 action（`create_widget` 里 Scroll* 之外一律 return false）。
        // 这里显式读取并消费 Expand/Collapse，把它映射到 `set_open`；Click/Space/坐标点击仍走
        // `response.clicked()`。这样 CUA listActions 的 ExpandCollapse 才真正切换，而不是假可操作。
        let accesskit_want = ui.ctx().input(|input| {
            use egui::accesskit::Action;
            if input.has_accesskit_action_request(response.id, Action::Expand) {
                Some(true)
            } else if input.has_accesskit_action_request(response.id, Action::Collapse) {
                Some(false)
            } else {
                None
            }
        });
        if let Some(want) = accesskit_want {
            if state.is_open() != want {
                state.toggle(ui);
            }
            ui.ctx().input_mut(|input| {
                use egui::accesskit::Action;
                input.consume_accesskit_action_requests(response.id, |request| {
                    matches!(request.action, Action::Expand | Action::Collapse)
                });
            });
        } else if response.clicked() {
            state.toggle(ui);
        }
        state.store(ui.ctx());
        let is_open = state.is_open();
        let count_text = if hidden_count > 0 {
            format!("{count} · {hidden_count} 已隐藏")
        } else {
            count.to_string()
        };
        let visible_label = format!("{title} ({count_text})");
        let accessible = accessible_section.accessible_name(is_open);
        let visibility = ui.is_rect_visible(rect);
        if visibility {
            let hovered = response.hovered();
            let focused = crate::ui::keyboard_focus_visible(&response);
            if focused {
                // 键盘 focus 保留 focus ring；hover 不再画 accent 蓝边（task-25 最新口径）。
                ui.painter().rect(
                    rect,
                    theme.sizes.radius_m as u8,
                    theme.colors.selected_bg,
                    Stroke::new(theme.sizes.line_width, theme.colors.focus_ring),
                    StrokeKind::Inside,
                );
            } else if hovered {
                ui.painter().rect_filled(
                    rect,
                    theme.sizes.radius_m as u8,
                    theme.colors.selected_bg,
                );
            }
            if response.hovered() {
                ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
            }
            let indent = theme.sizes.space_l * f32::from(depth);
            let inner = rect.shrink2(egui::vec2(theme.sizes.space_s + indent, 0.0));
            let mut row_ui = ui.new_child(
                egui::UiBuilder::new()
                    .max_rect(inner)
                    .layout(egui::Layout::left_to_right(egui::Align::Center)),
            );
            row_ui.spacing_mut().item_spacing.x = theme.sizes.space_s;
            // 箭头用 Painter 画小三角：字体无 ▾/▸ 字形，文本会渲染成豆腐块（task-25 22:34 反馈）。
            // 与标题同一布局槽位（font_small 边长），仅占位不单独响应：整行仍是同一 toggle 响应。
            let arrow_side = theme.font_small();
            let (arrow_rect, _) =
                row_ui.allocate_exact_size(egui::vec2(arrow_side, arrow_side), Sense::hover());
            let arrow_points = disclosure_triangle_points(arrow_rect.center(), arrow_side, is_open);
            row_ui.painter().add(egui::Shape::convex_polygon(
                arrow_points.to_vec(),
                theme.colors.muted,
                Stroke::NONE,
            ));
            row_ui.label(
                RichText::new(visible_label)
                    .size(theme.font_title())
                    .strong()
                    .color(theme.colors.text),
            );
        }
        response.widget_info(|| {
            WidgetInfo::labeled(
                Role::DisclosureTriangle,
                ui.is_enabled(),
                accessible.clone(),
            )
        });
        ui.ctx()
            .accesskit_node_builder(response.id, |node| node.set_expanded(is_open));
        let body = if is_open {
            if depth == 0 {
                Some(ui.scope(add_body))
            } else {
                Some(ui.indent(id.with("body"), add_body))
            }
        } else {
            None
        };
        CollapsibleResponse {
            header: response,
            body,
            is_open,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ui::dialog::test_support;

    fn texts(output: &egui::FullOutput) -> Vec<String> {
        output
            .shapes
            .iter()
            .filter_map(|clipped| match &clipped.shape {
                egui::Shape::Text(text) => Some(text.galley.text().to_owned()),
                _ => None,
            })
            .collect()
    }

    #[test]
    fn accessible_name_contains_count_and_expanded_state() {
        let section = CollapsibleSection::new("contacts_my_agents", "我的 agent", 2);
        assert_eq!(section.accessible_name(true), "我的 agent (2)，已展开");
        assert_eq!(section.accessible_name(false), "我的 agent (2)，已折叠");
        let groups = CollapsibleSection::new("contacts_groups", "群聊", 0);
        assert_eq!(groups.accessible_name(true), "群聊 (0)，已展开");
        // U-07：群聊分区带隐藏数时，可见 label 与可访问名同步（括号内「n · m 已隐藏」）。
        let hidden = CollapsibleSection::new("contacts_groups", "群聊", 2).hidden_count(1);
        assert_eq!(hidden.accessible_name(true), "群聊 (2 · 1 已隐藏)，已展开");
        assert_eq!(hidden.accessible_name(false), "群聊 (2 · 1 已隐藏)，已折叠");
    }

    fn run_section(
        ctx: &egui::Context,
        theme: &ThemeTokens,
        events: Vec<egui::Event>,
    ) -> (egui::FullOutput, bool, egui::Rect) {
        let mut is_open = false;
        let mut header_rect = egui::Rect::NOTHING;
        let (_, output) = test_support::run(ctx, events, |ui| {
            let response = CollapsibleSection::new("contacts_my_agents", "我的 agent", 2).show(
                ui,
                theme,
                |ui| {
                    ui.label("BODY_MARKER");
                },
            );
            is_open = response.is_open;
            header_rect = response.header.rect;
        });
        (output, is_open, header_rect)
    }

    #[test]
    fn whole_row_toggles_and_state_persists_across_frames() {
        let ctx = egui::Context::default();
        let theme = ThemeTokens::dark();
        theme.apply(&ctx);
        let (output, is_open, header_rect) = run_section(&ctx, &theme, Vec::new());
        let labels = texts(&output);
        assert!(is_open, "默认展开");
        assert!(labels.iter().any(|text| text == "我的 agent (2)"));
        assert!(labels.iter().any(|text| text == "BODY_MARKER"));
        output.drop_without_applying_deltas();
        // 点击整行最右侧（不是文字/箭头）：整行都是 toggle。
        let far_right = egui::pos2(header_rect.right() - 2.0, header_rect.center().y);
        let press = vec![
            egui::Event::PointerMoved(far_right),
            egui::Event::PointerButton {
                pos: far_right,
                button: egui::PointerButton::Primary,
                pressed: true,
                modifiers: egui::Modifiers::NONE,
            },
        ];
        let (output, _, _) = run_section(&ctx, &theme, press);
        output.drop_without_applying_deltas();
        let (output, is_open, _) = run_section(
            &ctx,
            &theme,
            vec![egui::Event::PointerButton {
                pos: far_right,
                button: egui::PointerButton::Primary,
                pressed: false,
                modifiers: egui::Modifiers::NONE,
            }],
        );
        let labels = texts(&output);
        assert!(!is_open, "点击整行任意位置应收起");
        assert!(!labels.iter().any(|text| text == "BODY_MARKER"));
        output.drop_without_applying_deltas();
        let (output, is_open, _) = run_section(&ctx, &theme, Vec::new());
        let labels = texts(&output);
        assert!(!is_open, "收起状态跨帧保持（稳定 id）");
        assert!(!labels.iter().any(|text| text == "BODY_MARKER"));
        output.drop_without_applying_deltas();
    }
    fn accesskit_labels(output: &egui::FullOutput) -> Vec<(String, bool)> {
        output
            .platform_output
            .accesskit_update
            .as_ref()
            .map(|update| {
                update
                    .nodes
                    .iter()
                    .filter_map(|(_, node)| {
                        node.label()
                            .map(|label| (label.to_owned(), node.is_expanded().unwrap_or(false)))
                    })
                    .collect()
            })
            .unwrap_or_default()
    }

    #[test]
    fn collapsible_accesskit_label_carries_expanded_state() {
        let ctx = egui::Context::default();
        let theme = ThemeTokens::dark();
        ctx.enable_accesskit();
        theme.apply(&ctx);
        let (_, output) = test_support::run(&ctx, Vec::new(), |ui| {
            let _ = CollapsibleSection::new("contacts_my_agents", "我的 agent", 2).show(
                ui,
                &theme,
                |ui| {
                    ui.label("BODY_MARKER");
                },
            );
        });
        let labels = accesskit_labels(&output);
        let header_pos = test_support::text_center(&output, "我的 agent (2)").expect("header text");
        output.drop_without_applying_deltas();
        assert!(
            labels
                .iter()
                .any(|(label, expanded)| label == "我的 agent (2)，已展开" && *expanded),
            "AccessKit 名称与 expanded 应为展开：{labels:?}"
        );
        let (_, collapsed) = test_support::click(&ctx, header_pos, |ui| {
            let _ = CollapsibleSection::new("contacts_my_agents", "我的 agent", 2).show(
                ui,
                &theme,
                |ui| {
                    ui.label("BODY_MARKER");
                },
            );
        });
        let collapsed_labels = accesskit_labels(&collapsed);
        collapsed.drop_without_applying_deltas();
        assert!(
            collapsed_labels
                .iter()
                .any(|(label, expanded)| label == "我的 agent (2)，已折叠" && !*expanded),
            "AccessKit 名称与 expanded 应为折叠：{collapsed_labels:?}"
        );
    }
    fn accesskit_node_id(output: &egui::FullOutput, label: &str) -> egui::accesskit::NodeId {
        output
            .platform_output
            .accesskit_update
            .as_ref()
            .and_then(|update| {
                update
                    .nodes
                    .iter()
                    .find(|(_, node)| node.label() == Some(label))
                    .map(|(id, _)| *id)
            })
            .unwrap_or_else(|| panic!("AccessKit node {label:?} not found"))
    }

    fn accesskit_action_event(
        node_id: egui::accesskit::NodeId,
        action: egui::accesskit::Action,
    ) -> egui::Event {
        egui::Event::AccessKitActionRequest(egui::accesskit::ActionRequest {
            action,
            target_tree: egui::accesskit::TreeId::ROOT,
            target_node: node_id,
            data: None,
        })
    }

    #[test]
    fn collapsible_accesskit_expand_and_collapse_actions_really_toggle() {
        let ctx = egui::Context::default();
        let theme = ThemeTokens::dark();
        ctx.enable_accesskit();
        theme.apply(&ctx);
        let (output, is_open, _) = run_section(&ctx, &theme, Vec::new());
        assert!(is_open, "初始展开");
        let node = accesskit_node_id(&output, "我的 agent (2)，已展开");
        output.drop_without_applying_deltas();

        // Windows UIA 的 ExpandCollapse.Collapse → AccessKit Action::Collapse。
        let event = accesskit_action_event(node, egui::accesskit::Action::Collapse);
        let (output, is_open, _) = run_section(&ctx, &theme, vec![event]);
        let labels = texts(&output);
        let collapsed_label = accesskit_labels(&output);
        output.drop_without_applying_deltas();
        assert!(
            !is_open,
            "AccessKit Collapse 必须真正收起（不再只改 expanded 属性）"
        );
        assert!(!labels.iter().any(|text| text == "BODY_MARKER"));
        assert!(
            collapsed_label
                .iter()
                .any(|(label, expanded)| label == "我的 agent (2)，已折叠" && !*expanded)
        );

        // 再发 Expand → 重新展开。
        let event = accesskit_action_event(node, egui::accesskit::Action::Expand);
        let (output, is_open, _) = run_section(&ctx, &theme, vec![event]);
        let labels = texts(&output);
        let expanded_label = accesskit_labels(&output);
        output.drop_without_applying_deltas();
        assert!(is_open, "AccessKit Expand 必须真正展开");
        assert!(labels.iter().any(|text| text == "BODY_MARKER"));
        assert!(
            expanded_label
                .iter()
                .any(|(label, expanded)| label == "我的 agent (2)，已展开" && *expanded)
        );
    }
    fn filled_triangles(output: &egui::FullOutput, fill: egui::Color32) -> Vec<Vec<egui::Pos2>> {
        output
            .shapes
            .iter()
            .filter_map(|clipped| match &clipped.shape {
                egui::Shape::Path(path)
                    if path.closed && path.points.len() == 3 && path.fill == fill =>
                {
                    Some(path.points.clone())
                }
                _ => None,
            })
            .collect()
    }

    /// task-25 22:34：字体无 ▾/▸ 字形，旧实现显示为豆腐块；改为 Painter 三角，两种状态都要对。
    #[test]
    fn collapsible_arrow_is_painted_triangle_in_both_states_not_glyph_text() {
        let ctx = egui::Context::default();
        let theme = ThemeTokens::dark();
        theme.apply(&ctx);

        let (expanded, is_open, header_rect) = run_section(&ctx, &theme, Vec::new());
        assert!(is_open, "初始展开");
        let expanded_texts = texts(&expanded);
        for glyph in ["▾", "▸"] {
            assert!(
                !expanded_texts.iter().any(|text| text.contains(glyph)),
                "不得再把 {glyph:?} 当文本字形输出（会豆腐块）：{expanded_texts:?}"
            );
        }
        let expanded_arrows = filled_triangles(&expanded, theme.colors.muted);
        assert_eq!(expanded_arrows.len(), 1, "展开应绘制 1 个 muted 实心三角");
        let points = &expanded_arrows[0];
        let bounds = egui::Rect::from_points(points);
        let apex_bottom = points.iter().max_by(|a, b| a.y.total_cmp(&b.y)).unwrap();
        assert!(
            bounds.width() > bounds.height(),
            "展开箭头应向下三角（宽>高）：{points:?}"
        );
        assert!(
            (apex_bottom.x - bounds.center().x).abs() < 1.0,
            "展开箭头尖端应在底边中点：{points:?}"
        );
        assert!(points.iter().all(|point| header_rect.contains(*point)));
        let header_pos = test_support::text_center(&expanded, "我的 agent (2)").expect("标题");
        expanded.drop_without_applying_deltas();

        let (is_open, collapsed) = test_support::click(&ctx, header_pos, |ui| {
            CollapsibleSection::new("contacts_my_agents", "我的 agent", 2)
                .show(ui, &theme, |ui| {
                    ui.label("BODY_MARKER");
                })
                .is_open
        });
        assert!(!is_open, "点击标题后收起");
        let collapsed_texts = texts(&collapsed);
        assert!(
            !collapsed_texts.iter().any(|text| text.contains('▸')),
            "收起后仍不得输出豆腐块 glyph：{collapsed_texts:?}"
        );
        let collapsed_arrows = filled_triangles(&collapsed, theme.colors.muted);
        assert_eq!(collapsed_arrows.len(), 1, "收起应绘制 1 个 muted 实心三角");
        let points = &collapsed_arrows[0];
        let bounds = egui::Rect::from_points(points);
        let apex_right = points.iter().max_by(|a, b| a.x.total_cmp(&b.x)).unwrap();
        assert!(
            bounds.height() > bounds.width(),
            "收起箭头应向右三角（高>宽）：{points:?}"
        );
        assert!(
            (apex_right.y - bounds.center().y).abs() < 1.0,
            "收起箭头尖端应在右边中点：{points:?}"
        );
        assert!(points.iter().all(|point| header_rect.contains(*point)));
        collapsed.drop_without_applying_deltas();
    }
    /// task-29：折叠 header 的 focus ring 也只来自键盘焦点（Tab 有；request_focus/点击无）。
    #[test]
    fn collapsible_focus_ring_only_for_keyboard_focus() {
        use crate::ui::{focus_ring_rects, keyboard_focus_visible, tab_key_event};

        let theme = ThemeTokens::dark();
        // 真实 Tab：从无焦点开始 → header 获得 Next 来源焦点并画 ring。
        let ctx = egui::Context::default();
        theme.apply(&ctx);
        let (initial, _, _) = run_section(&ctx, &theme, Vec::new());
        assert!(focus_ring_rects(&initial, &theme).is_empty());
        initial.drop_without_applying_deltas();
        let (tabbed, is_open, header_rect) = run_section(&ctx, &theme, vec![tab_key_event()]);
        assert!(is_open);
        let rings = focus_ring_rects(&tabbed, &theme);
        assert_eq!(rings.len(), 1, "Tab 后折叠 header focus ring：{rings:?}");
        assert!(rings[0].intersects(header_rect));
        assert!(
            tabbed.shapes.iter().any(|clipped| matches!(
                &clipped.shape,
                egui::Shape::Rect(shape)
                    if shape.fill == theme.colors.selected_bg && shape.rect.intersects(header_rect)
            )),
            "键盘 focus 时 header 填色应为 selected_bg"
        );
        tabbed.drop_without_applying_deltas();

        // request_focus 反例：via=None，不画 ring。
        let ctx = egui::Context::default();
        theme.apply(&ctx);
        let mut id = None;
        let (_, warm) = test_support::run(&ctx, Vec::new(), |ui| {
            let response = CollapsibleSection::new("contacts_my_agents", "我的 agent", 2).show(
                ui,
                &theme,
                |ui| {
                    ui.label("BODY_MARKER");
                },
            );
            id = Some(response.header.id);
        });
        warm.drop_without_applying_deltas();
        ctx.memory_mut(|memory| memory.request_focus(id.expect("header id")));
        let mut via = None;
        let mut visible = true;
        let (_, requested) = test_support::run(&ctx, Vec::new(), |ui| {
            let response = CollapsibleSection::new("contacts_my_agents", "我的 agent", 2).show(
                ui,
                &theme,
                |ui| {
                    ui.label("BODY_MARKER");
                },
            );
            via = response.header.focused_via();
            visible = keyboard_focus_visible(&response.header);
        });
        assert_eq!(via, Some(egui::FocusDirection::None));
        assert!(!visible);
        assert!(focus_ring_rects(&requested, &theme).is_empty());
        requested.drop_without_applying_deltas();

        // 鼠标点击反例：新 ctx，无键盘焦点前置 → 点击不产生 keyboard ring。
        let ctx = egui::Context::default();
        theme.apply(&ctx);
        let (warm, _, _) = run_section(&ctx, &theme, Vec::new());
        let header_pos = test_support::text_center(&warm, "我的 agent (2)").expect("header text");
        warm.drop_without_applying_deltas();
        let (click_state, clicked) = test_support::click(&ctx, header_pos, |ui| {
            let response = CollapsibleSection::new("contacts_my_agents", "我的 agent", 2).show(
                ui,
                &theme,
                |ui| {
                    ui.label("BODY_MARKER");
                },
            );
            (
                keyboard_focus_visible(&response.header),
                response.header.focused_via(),
            )
        });
        assert!(
            !click_state.0 && click_state.1 != Some(egui::FocusDirection::Next),
            "点击不得产生 keyboard focus ring：{click_state:?}"
        );
        assert!(focus_ring_rects(&clicked, &theme).is_empty());
        clicked.drop_without_applying_deltas();
    }
}
