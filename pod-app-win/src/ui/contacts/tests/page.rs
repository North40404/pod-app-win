//! 联系人页绘制测试（拆分自 `ui/contacts.rs` 内联测试；断言原样保留）。
//!
//! 覆盖空态/列表/错误条的无头绘制，以及 rc3 窄窗空态不截断/换行回归。

use eframe::egui;
use pod_core::runtime::{AgentAttachState, AgentSummary};

use super::agent;
use crate::theme::ThemeTokens;
use crate::ui::contacts::{EMPTY_HINT_DETAIL, contacts_view, empty_hint, empty_state_wrap_width};

/// 无头绘制：空态 + 列表都绘制且不 panic（点击需要真实指针事件，单测只验绘制与无动作）。
#[test]
fn contacts_view_renders_empty_and_list_headless() {
    let ctx = egui::Context::default();
    let theme = ThemeTokens::dark();
    let output = ctx.run_ui(egui::RawInput::default(), |ui| {
        for agents in [
            Vec::<AgentSummary>::new(),
            vec![agent(
                "a1",
                "Pod 助手",
                "🤖",
                AgentAttachState::AttachedOnline,
            )],
        ] {
            let action = contacts_view(
                ui,
                &theme,
                &agents,
                None,
                false,
                Some("读取 agent 列表失败：网络不可达"),
                false,
                true,
                true,
                true,
                &[],
            );
            assert_eq!(action, None, "无输入时不应产生动作");
        }
    });
    let shapes = output.shapes.len();
    output.drop_without_applying_deltas();
    assert!(shapes > 0, "联系人页必须绘制内容（空态/列表）");
}

// -----------------------------------------------------------------
// rc3 空态截断回归（rc2 缺陷：306px 窄窗右侧文字被裁）
// -----------------------------------------------------------------

/// 渲染空态并返回 `(页面实际宽度, 文字 shape)`，供宽/窄窗断言复用。
fn render_empty_state(width: f32) -> (f32, Vec<(egui::Rect, String, bool, usize)>) {
    let ctx = egui::Context::default();
    let theme = ThemeTokens::dark();
    theme.apply(&ctx);
    let screen = egui::Rect::from_min_size(egui::pos2(0.0, 0.0), egui::vec2(width, 800.0));
    let mut page_width = 0.0_f32;
    let output = ctx.run_ui(
        egui::RawInput {
            screen_rect: Some(screen),
            ..egui::RawInput::default()
        },
        |ui| {
            let action = contacts_view(
                ui,
                &theme,
                &[],
                None,
                false,
                None,
                false,
                true,
                true,
                true,
                &[],
            );
            assert_eq!(action, None, "无输入时空态不应产生动作");
            page_width = ui.max_rect().width();
        },
    );
    let texts = output
        .shapes
        .iter()
        .filter_map(|clipped| match &clipped.shape {
            egui::Shape::Text(text) => {
                // `TextShape::pos` 在居中排版时是 galley 的中心点，实际绘制矩形要叠加
                // galley 自身的相对 rect（不是 `pos + size`）。
                let painted = text.galley.rect.translate(text.pos.to_vec2());
                Some((
                    painted,
                    text.galley.text().to_owned(),
                    text.galley.elided,
                    text.galley.rows.len(),
                ))
            }
            _ => None,
        })
        .collect();
    output.drop_without_applying_deltas();
    (page_width, texts)
}

/// rc3 回归：窄窗/宽窗空态都不得被右侧截断、不得出现省略号。
///
/// 根因回归：标题栏横向 `Extend` 文字会把页面 Ui 的 `max_rect` 撑宽（202 → ~298），
/// `vertical_centered` 的空态按被撑宽的宽度居中排版 → 右缘被面板裁掉。因此除了文字
/// 位置断言，还必须断言页面宽度没有被撑宽。
#[test]
fn empty_state_never_clips_at_narrow_and_wide_widths() {
    for (label, width) in [
        ("306px 窄窗内容区", 202.0_f32),
        ("306px 面板", 306.0),
        ("宽窗", 1024.0),
    ] {
        let (page_width, texts) = render_empty_state(width);
        assert!(
            page_width <= width + 0.5,
            "{label}：页面不得被横向内容撑宽（{width} → {page_width}）"
        );
        let mut hint_seen = false;
        let mut detail_seen = false;
        for (painted, text, elided, _rows) in &texts {
            // 空态文案必须完整（不省略）；标题栏长说明允许 truncate（非本次修复对象）。
            let is_empty_state_text = text == empty_hint(false, true) || text == EMPTY_HINT_DETAIL;
            if is_empty_state_text {
                assert!(!elided, "{label}：空态文字不得省略：{text:?}");
            }
            assert!(
                painted.min.x >= -0.5 && painted.max.x <= width + 0.5,
                "{label}：文字超出可视宽度（{painted:?}）：{text:?}"
            );
            hint_seen |= text == empty_hint(false, true);
            detail_seen |= text == EMPTY_HINT_DETAIL;
        }
        assert!(hint_seen, "{label}：空态主提示必须绘制");
        assert!(detail_seen, "{label}：空态补充说明必须绘制");
    }
}

/// 中英数混排（系统有中文字体时）：窄窗主提示完整换行，每行都不超过列宽。
///
/// 无中文字体的环境跳过（不把系统字体变成单测硬依赖；换行/不截断由上一个测试兜底）。
#[test]
fn empty_state_hint_wraps_cjk_latin_mix_when_font_available() {
    let ctx = egui::Context::default();
    let theme = ThemeTokens::dark();
    theme.apply(&ctx);
    if crate::theme::install_cjk_font(&ctx).contains("未找到") {
        return;
    }
    let width = 202.0_f32;
    let wrap_width = empty_state_wrap_width(&theme, width);
    let screen = egui::Rect::from_min_size(egui::pos2(0.0, 0.0), egui::vec2(width, 800.0));
    let output = ctx.run_ui(
        egui::RawInput {
            screen_rect: Some(screen),
            ..egui::RawInput::default()
        },
        |ui| {
            let _ = contacts_view(
                ui,
                &theme,
                &[],
                None,
                false,
                None,
                false,
                true,
                true,
                true,
                &[],
            );
        },
    );
    let hint = output
        .shapes
        .iter()
        .find_map(|clipped| match &clipped.shape {
            egui::Shape::Text(text) if text.galley.text() == empty_hint(false, true) => {
                Some((text.pos, text.galley.clone()))
            }
            _ => None,
        })
        .expect("空态主提示必须绘制");
    output.drop_without_applying_deltas();
    assert!(
        hint.1.size().x <= wrap_width + 0.5,
        "主提示换行后每行宽不得超过列宽：{} > {wrap_width}",
        hint.1.size().x
    );
    assert!(
        hint.1.rows.len() >= 2,
        "窄窗（{width}px）主提示必须完整换行（中文+英文混排），实际行数 {}",
        hint.1.rows.len()
    );
}

/// 设置→诊断「启用手动刷新功能」：关闭时联系人页标题栏「刷新」与错误条「重试」都隐藏；
/// 开启后两处入口重新出现，自动加载/编辑逻辑不受影响。
#[test]
fn manual_refresh_setting_controls_refresh_and_retry_buttons() {
    let ctx = egui::Context::default();
    let theme = ThemeTokens::dark();
    theme.apply(&ctx);
    let render = |manual_refresh_enabled: bool| {
        let (_, output) = crate::ui::dialog::test_support::run(&ctx, Vec::new(), |ui| {
            contacts_view(
                ui,
                &theme,
                &[],
                None,
                false,
                Some("读取 agent 列表失败：网络不可达"),
                false,
                true,
                true,
                manual_refresh_enabled,
                &[],
            )
        });
        let texts: Vec<String> = output
            .shapes
            .iter()
            .filter_map(|clipped| match &clipped.shape {
                egui::Shape::Text(text) => Some(text.galley.text().to_owned()),
                _ => None,
            })
            .collect();
        output.drop_without_applying_deltas();
        texts
    };
    // 首帧预热字体图集。
    let _ = render(false);
    let _ = render(true);

    let hidden = render(false);
    assert!(
        !hidden.iter().any(|text| text == "刷新"),
        "关闭时必须隐藏「刷新」：{hidden:?}"
    );
    assert!(
        !hidden.iter().any(|text| text == "重试"),
        "关闭时同一刷新入口「重试」也应隐藏：{hidden:?}"
    );

    let shown = render(true);
    assert_eq!(
        shown.iter().filter(|text| *text == "刷新").count(),
        1,
        "开启后标题栏显示一个「刷新」：{shown:?}"
    );
    assert_eq!(
        shown.iter().filter(|text| *text == "重试").count(),
        1,
        "开启后错误条显示一个「重试」：{shown:?}"
    );
}

/// 置顶「昵称（我）」：与联系人同款行但无齿轮/无在线状态；整行点击进入同一资料页。
#[test]
fn self_row_is_pinned_without_gear_and_click_opens_profile() {
    use crate::ui::contacts::{ContactsAction, self_contact_row};
    use crate::ui::dialog::test_support;

    let ctx = egui::Context::default();
    let theme = ThemeTokens::dark();
    theme.apply(&ctx);
    let avatar = crate::ui::avatar::avatar_data_url_from_rgba(&vec![210_u8; 128 * 128 * 4])
        .expect("生成小头像 data URL");
    let self_row = self_contact_row("我的昵称", &avatar);
    assert!(
        self_row.avatar_image.is_some(),
        "data URL 头像进入图片显示路径"
    );
    let (_, output) = test_support::run(&ctx, Vec::new(), |ui| {
        contacts_view(
            ui,
            &theme,
            &[],
            Some(&self_row),
            false,
            None,
            false,
            true,
            true,
            false,
            &[],
        )
    });
    let texts: Vec<String> = output
        .shapes
        .iter()
        .filter_map(|clipped| match &clipped.shape {
            egui::Shape::Text(text) => Some(text.galley.text().to_owned()),
            _ => None,
        })
        .collect();
    assert!(texts.iter().any(|text| text == "我的昵称（我）"));
    assert!(!texts.iter().any(|text| text == "⚙"), "本人资料行无齿轮");
    let pos = test_support::text_center(&output, "我的昵称（我）").expect("资料行文字");
    output.drop_without_applying_deltas();
    let (action, _) = test_support::click(&ctx, pos, |ui| {
        contacts_view(
            ui,
            &theme,
            &[],
            Some(&self_row),
            false,
            None,
            false,
            true,
            true,
            false,
            &[],
        )
    });
    assert_eq!(action, Some(ContactsAction::OpenProfile));
}

fn sample_group_row(
    view_id: u64,
    protocol_id: &str,
    name: &str,
    subtitle: &str,
    hidden: bool,
) -> crate::ui::contacts::GroupContactRow {
    crate::ui::contacts::GroupContactRow {
        view_id,
        protocol_id: protocol_id.to_owned(),
        name: name.to_owned(),
        avatar: name.chars().next().unwrap_or('群').to_string(),
        subtitle: subtitle.to_owned(),
        hidden,
    }
}

fn render_contacts(
    ctx: &egui::Context,
    theme: &ThemeTokens,
    agents: &[AgentSummary],
    groups: &[crate::ui::contacts::GroupContactRow],
    events: Vec<egui::Event>,
) -> (
    Option<crate::ui::contacts::ContactsAction>,
    egui::FullOutput,
) {
    crate::ui::dialog::test_support::run(ctx, events, |ui| {
        contacts_view(
            ui, theme, agents, None, false, None, false, true, true, false, groups,
        )
    })
}

fn output_texts(output: &egui::FullOutput) -> Vec<String> {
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
fn contacts_sections_show_counts_groups_hidden_mark_and_empty_group_state() {
    let ctx = egui::Context::default();
    let theme = ThemeTokens::dark();
    theme.apply(&ctx);
    let agents = vec![agent(
        "a1",
        "Pod 助手",
        "🤖",
        AgentAttachState::AttachedOnline,
    )];
    let groups = vec![
        sample_group_row(
            crate::view::view_id("g1"),
            "g1",
            "三人小组",
            "成员 3/50",
            false,
        ),
        sample_group_row(
            crate::view::view_id("g2"),
            "g2",
            "暗号组",
            "成员 2/50 · 已隐藏，点击恢复并打开",
            true,
        ),
    ];
    let (_, first) = render_contacts(&ctx, &theme, &agents, &groups, Vec::new());
    first.drop_without_applying_deltas();
    let (action, output) = render_contacts(&ctx, &theme, &agents, &groups, Vec::new());
    let texts = output_texts(&output);
    output.drop_without_applying_deltas();
    assert_eq!(action, None);
    assert!(
        texts.iter().any(|text| text == "我的 agent (1)"),
        "{texts:?}"
    );
    assert!(
        texts.iter().any(|text| text == "群聊 (2 · 1 已隐藏)"),
        "U-07：折叠标题应带隐藏数：{texts:?}"
    );
    assert!(texts.iter().any(|text| text == "三人小组"));
    assert!(texts.iter().any(|text| text == "暗号组"));
    assert!(texts.iter().any(|text| text == "成员 3/50"));
    assert!(
        texts
            .iter()
            .any(|text| text == "成员 2/50 · 已隐藏，点击恢复并打开"),
        "U-07：隐藏行副标题给恢复/打开提示：{texts:?}"
    );
    assert!(
        texts.iter().any(|text| text.contains("新建 Agent")),
        "标题栏新建入口仍在"
    );
    assert!(
        texts.iter().any(|text| text == "管理自己的 agent 与群聊"),
        "联系人页副标题须同时覆盖 agent 与群聊：{texts:?}"
    );
    assert!(
        !texts.iter().any(|text| text == "管理自己的 agent"),
        "旧副标题不应残留：{texts:?}"
    );

    // 无群聊空态：群聊 (0) + 空态文案仍出现（即使没有 agent 也不能提前 return 吞掉群聊分区）。
    let (_, empty_output) = render_contacts(&ctx, &theme, &[], &[], Vec::new());
    let empty_texts = output_texts(&empty_output);
    empty_output.drop_without_applying_deltas();
    assert!(empty_texts.iter().any(|text| text == "我的 agent (0)"));
    assert!(empty_texts.iter().any(|text| text == "群聊 (0)"));
    assert!(
        empty_texts
            .iter()
            .any(|text| text == crate::ui::contacts::EMPTY_GROUPS_HINT)
    );
    assert!(
        empty_texts
            .iter()
            .any(|text| text == crate::ui::contacts::empty_hint(false, true))
    );
}

#[test]
fn group_row_click_opens_group_and_gear_opens_info() {
    let ctx = egui::Context::default();
    let theme = ThemeTokens::dark();
    theme.apply(&ctx);
    let groups = vec![sample_group_row(
        crate::view::view_id("g1"),
        "g1",
        "三人小组",
        "成员 3/50",
        false,
    )];
    let (_, warmup) = render_contacts(&ctx, &theme, &[], &groups, Vec::new());
    warmup.drop_without_applying_deltas();
    let (_, output) = render_contacts(&ctx, &theme, &[], &groups, Vec::new());
    let gear_pos =
        crate::ui::dialog::test_support::text_center(&output, "⚙").expect("群聊行常驻齿轮");
    let name_pos =
        crate::ui::dialog::test_support::text_center(&output, "三人小组").expect("群聊行群名");
    output.drop_without_applying_deltas();
    let (action, output) = crate::ui::dialog::test_support::click(&ctx, gear_pos, |ui| {
        contacts_view(
            ui,
            &theme,
            &[],
            None,
            false,
            None,
            false,
            true,
            true,
            false,
            &groups,
        )
    });
    output.drop_without_applying_deltas();
    assert_eq!(
        action,
        Some(crate::ui::contacts::ContactsAction::GroupInfo(
            crate::view::view_id("g1")
        )),
        "齿轮优先直达群聊信息"
    );
    let (action, output) = crate::ui::dialog::test_support::click(&ctx, name_pos, |ui| {
        contacts_view(
            ui,
            &theme,
            &[],
            None,
            false,
            None,
            false,
            true,
            true,
            false,
            &groups,
        )
    });
    output.drop_without_applying_deltas();
    assert_eq!(
        action,
        Some(crate::ui::contacts::ContactsAction::OpenGroup(
            "g1".to_owned()
        )),
        "点群聊行进入（隐藏群由 app 恢复显示）"
    );
}

/// task-103：两处齿轮 tooltip 去冒号后说明 + 群聊齿轮加「编辑」前缀；AccessKit 可访问名同步。
#[test]
fn gear_hints_are_short_edit_copy_and_accessibility_names_match() {
    assert_eq!(
        crate::ui::contacts::agent_gear_hint("我的助手"),
        "编辑「我的助手」",
        "agent 齿轮 tooltip/accessibility 仅保留编辑入口文案"
    );
    assert_eq!(
        crate::ui::contacts::group_gear_hint("111"),
        "编辑群聊信息「111」",
        "群聊齿轮加 编辑 前缀，并去掉冒号后说明"
    );

    let ctx = egui::Context::default();
    ctx.enable_accesskit();
    let theme = ThemeTokens::dark();
    theme.apply(&ctx);
    let agents = vec![agent(
        "a1",
        "我的助手",
        "🤖",
        AgentAttachState::AttachedOnline,
    )];
    let groups = vec![sample_group_row(
        crate::view::view_id("g1"),
        "g1",
        "111",
        "成员 2/50",
        false,
    )];
    let (_, warmup) = render_contacts(&ctx, &theme, &agents, &groups, Vec::new());
    warmup.drop_without_applying_deltas();
    let (_, output) = render_contacts(&ctx, &theme, &agents, &groups, Vec::new());
    let labels: Vec<String> = output
        .platform_output
        .accesskit_update
        .as_ref()
        .expect("accesskit update")
        .nodes
        .iter()
        .filter_map(|(_, node)| node.label().map(str::to_owned))
        .collect();
    output.drop_without_applying_deltas();
    assert!(
        labels.iter().any(|label| label == "编辑「我的助手」"),
        "agent 齿轮 AccessKit 名应同步短文案：{labels:?}"
    );
    assert!(
        labels.iter().any(|label| label == "编辑群聊信息「111」"),
        "群聊齿轮 AccessKit 名应为 编辑群聊信息「名字」：{labels:?}"
    );
    assert!(
        !labels.iter().any(|label| label.contains("改名字")
            || label.contains("改名、邀请")
            || label.contains("群聊信息「111」：")),
        "旧长说明/旧群聊齿轮名不得残留：{labels:?}"
    );
}

#[test]
fn hidden_group_row_click_returns_open_group_and_collapse_hides_body() {
    let ctx = egui::Context::default();
    let theme = ThemeTokens::dark();
    theme.apply(&ctx);
    let groups = vec![sample_group_row(
        crate::view::view_id("g2"),
        "g2",
        "暗号组",
        "成员 2/50 · 已隐藏，点击恢复并打开",
        true,
    )];
    let (_, warmup) = render_contacts(&ctx, &theme, &[], &groups, Vec::new());
    warmup.drop_without_applying_deltas();
    let (_, output) = render_contacts(&ctx, &theme, &[], &groups, Vec::new());
    // U-07：隐藏行名/副标题用 muted；副标题含恢复/打开提示。
    let text_color = |label: &str| -> Option<egui::Color32> {
        output
            .shapes
            .iter()
            .find_map(|clipped| match &clipped.shape {
                egui::Shape::Text(text) if text.galley.text() == label => text
                    .galley
                    .job
                    .sections
                    .first()
                    .map(|section| section.format.color),
                _ => None,
            })
    };
    assert_eq!(text_color("暗号组"), Some(theme.colors.muted));
    assert_eq!(
        text_color("成员 2/50 · 已隐藏，点击恢复并打开"),
        Some(theme.colors.muted)
    );
    let name_pos =
        crate::ui::dialog::test_support::text_center(&output, "暗号组").expect("隐藏群行");
    let header_pos = crate::ui::dialog::test_support::text_center(&output, "群聊 (1 · 1 已隐藏)")
        .expect("群聊折叠标题（带隐藏数）");
    output.drop_without_applying_deltas();
    let (action, output) = crate::ui::dialog::test_support::click(&ctx, name_pos, |ui| {
        contacts_view(
            ui,
            &theme,
            &[],
            None,
            false,
            None,
            false,
            true,
            true,
            false,
            &groups,
        )
    });
    output.drop_without_applying_deltas();
    assert_eq!(
        action,
        Some(crate::ui::contacts::ContactsAction::OpenGroup(
            "g2".to_owned()
        )),
        "隐藏群行点击 → app 恢复显示并进入",
    );
    let (_, collapsed) = crate::ui::dialog::test_support::click(&ctx, header_pos, |ui| {
        contacts_view(
            ui,
            &theme,
            &[],
            None,
            false,
            None,
            false,
            true,
            true,
            false,
            &groups,
        )
    });
    let collapsed_texts = output_texts(&collapsed);
    assert!(
        !collapsed_texts.iter().any(|text| text == "暗号组"),
        "折叠后 body 不绘制"
    );
    assert!(
        collapsed_texts
            .iter()
            .any(|text| text == "群聊 (1 · 1 已隐藏)")
    );
    collapsed.drop_without_applying_deltas();
    let (_, expanded) = crate::ui::dialog::test_support::click(&ctx, header_pos, |ui| {
        contacts_view(
            ui,
            &theme,
            &[],
            None,
            false,
            None,
            false,
            true,
            true,
            false,
            &groups,
        )
    });
    let expanded_texts = output_texts(&expanded);
    assert!(
        expanded_texts.iter().any(|text| text == "暗号组"),
        "再次点击恢复展开"
    );
    expanded.drop_without_applying_deltas();
}

/// U-12r + task-29：键盘焦点可见环（真实 Tab 正例；request_focus / 鼠标点击反例）。
#[test]
fn contact_and_group_contact_rows_show_focus_ring_only_for_keyboard_focus() {
    use super::super::{contact_row, group_contact_row};
    use crate::ui::{focus_ring_rects, keyboard_focus_visible, tab_key_event};

    let theme = ThemeTokens::dark();
    let agents = vec![agent(
        "a1",
        "Pod 助手",
        "🤖",
        AgentAttachState::AttachedOnline,
    )];
    let rows = crate::ui::contacts::contact_rows(&agents);

    // ---- 联系人行：真实 Tab → keyboard focus ring；request_focus → 不显示。
    let ctx = egui::Context::default();
    theme.apply(&ctx);
    let mut contact_rect = egui::Rect::NOTHING;
    let (_, first) = crate::ui::dialog::test_support::run(&ctx, Vec::new(), |ui| {
        let (response, _) = contact_row(ui, &theme, &rows[0]);
        contact_rect = response.rect;
    });
    assert!(
        focus_ring_rects(&first, &theme).is_empty(),
        "未聚焦时联系人行不得画 focus ring（hover/selected 不算 focus）"
    );
    first.drop_without_applying_deltas();
    let mut tabbed_visible = false;
    let mut tabbed_via = None;
    let (_, tabbed) = crate::ui::dialog::test_support::run(&ctx, vec![tab_key_event()], |ui| {
        let (response, _) = contact_row(ui, &theme, &rows[0]);
        tabbed_via = response.focused_via();
        tabbed_visible = keyboard_focus_visible(&response);
    });
    let rings = focus_ring_rects(&tabbed, &theme);
    assert_eq!(
        tabbed_via,
        Some(egui::FocusDirection::Next),
        "真实 Tab 焦点应为 Next"
    );
    assert!(tabbed_visible, "Tab 来源必须视为 keyboard focus");
    assert_eq!(rings.len(), 1, "联系人行 focus ring：{rings:?}");
    assert!(rings[0].intersects(contact_rect));
    assert!(
        tabbed.shapes.iter().any(|clipped| matches!(&clipped.shape,
            egui::Shape::Rect(shape) if shape.fill == theme.colors.selected_bg && shape.rect.intersects(contact_rect)
        )),
        "键盘 focus 时联系人行应使用 selected_bg 填色",
    );
    tabbed.drop_without_applying_deltas();

    let ctx = egui::Context::default();
    theme.apply(&ctx);
    let mut contact_id = None;
    let (_, warm) = crate::ui::dialog::test_support::run(&ctx, Vec::new(), |ui| {
        contact_id = Some(contact_row(ui, &theme, &rows[0]).0.id);
    });
    warm.drop_without_applying_deltas();
    ctx.memory_mut(|memory| memory.request_focus(contact_id.expect("contact row id")));
    let mut request_via = None;
    let mut request_visible = true;
    let (_, requested) = crate::ui::dialog::test_support::run(&ctx, Vec::new(), |ui| {
        let (response, _) = contact_row(ui, &theme, &rows[0]);
        request_via = response.focused_via();
        request_visible = keyboard_focus_visible(&response);
    });
    assert_eq!(request_via, Some(egui::FocusDirection::None));
    assert!(
        !request_visible,
        "request_focus（无方向）不得显示 focus ring"
    );
    assert!(focus_ring_rects(&requested, &theme).is_empty());
    requested.drop_without_applying_deltas();

    // ---- 群聊行：真实 Tab 正例；鼠标点击反例（新 ctx、无键盘焦点前置）。
    let group = sample_group_row(
        crate::view::view_id("g1"),
        "g1",
        "三人小组",
        "成员 3/50",
        false,
    );
    let ctx = egui::Context::default();
    theme.apply(&ctx);
    let mut group_rect = egui::Rect::NOTHING;
    let (_, first) = crate::ui::dialog::test_support::run(&ctx, Vec::new(), |ui| {
        let (response, _) = group_contact_row(ui, &theme, &group);
        group_rect = response.rect;
    });
    assert!(focus_ring_rects(&first, &theme).is_empty());
    first.drop_without_applying_deltas();
    let mut group_visible = false;
    let (_, tabbed) = crate::ui::dialog::test_support::run(&ctx, vec![tab_key_event()], |ui| {
        let (response, _) = group_contact_row(ui, &theme, &group);
        group_visible = keyboard_focus_visible(&response);
    });
    let rings = focus_ring_rects(&tabbed, &theme);
    assert!(group_visible, "Tab 到群聊行时必须判为 keyboard focus");
    assert_eq!(rings.len(), 1, "群聊行 Tab focus ring：{rings:?}");
    assert!(rings[0].intersects(group_rect), "ring 必须覆盖群聊行 rect");
    tabbed.drop_without_applying_deltas();

    let ctx = egui::Context::default();
    theme.apply(&ctx);
    let (group_rect, warm) = crate::ui::dialog::test_support::run(&ctx, Vec::new(), |ui| {
        group_contact_row(ui, &theme, &group).0.rect
    });
    warm.drop_without_applying_deltas();
    let (click_visible, clicked) =
        crate::ui::dialog::test_support::click(&ctx, group_rect.center(), |ui| {
            let (response, _) = group_contact_row(ui, &theme, &group);
            (keyboard_focus_visible(&response), response.focused_via())
        });
    assert!(
        !click_visible.0,
        "鼠标点击不能凭点击产生 keyboard focus ring：{click_visible:?}"
    );
    assert!(focus_ring_rects(&clicked, &theme).is_empty());
    clicked.drop_without_applying_deltas();
}

/// task-29 根因复核：CUA/window-directed Tab 下 `Response::has_focus()` 会受窗口 `focused` 标志
/// 为 false 影响（AccessKit tree 仍 Button focused）；`focused_via` 不依赖该标志。
/// 用同款 `RawInput.focused=false + Tab` 验证群聊行不是漏画，而是旧 `has_focus` 门把环吃掉了。
#[test]
fn group_contact_row_ring_survives_window_focus_flag_false() {
    use super::super::group_contact_row;
    use crate::ui::{focus_ring_rects, keyboard_focus_visible, tab_key_event};

    let theme = ThemeTokens::dark();
    let ctx = egui::Context::default();
    theme.apply(&ctx);
    let group = sample_group_row(
        crate::view::view_id("phase-a-check"),
        "phase-a-check",
        "phase-a-check",
        "成员 1/50",
        false,
    );
    let screen = egui::Rect::from_min_size(egui::pos2(0.0, 0.0), egui::vec2(1024.0, 768.0));
    let mut group_rect = egui::Rect::NOTHING;
    let warm = ctx.run_ui(
        egui::RawInput {
            focused: false,
            screen_rect: Some(screen),
            ..egui::RawInput::default()
        },
        |ui| {
            group_rect = group_contact_row(ui, &theme, &group).0.rect;
        },
    );
    warm.drop_without_applying_deltas();
    let mut via = None;
    let mut has_focus = true;
    let mut visible = false;
    let tabbed = ctx.run_ui(
        egui::RawInput {
            focused: false,
            events: vec![tab_key_event()],
            screen_rect: Some(screen),
            ..egui::RawInput::default()
        },
        |ui| {
            let (response, _) = group_contact_row(ui, &theme, &group);
            via = response.focused_via();
            has_focus = response.has_focus();
            visible = keyboard_focus_visible(&response);
        },
    );
    let rings = focus_ring_rects(&tabbed, &theme);
    assert_eq!(via, Some(egui::FocusDirection::Next));
    assert!(
        !has_focus,
        "复核 setup：窗口 focused=false 时 Response::has_focus 为 false（旧门会漏环）"
    );
    assert!(visible, "focused_via 是键盘 Next：新 helper 应为 true");
    assert_eq!(
        rings.len(),
        1,
        "群聊行在 focused=false 下仍必须画 ring：{rings:?}"
    );
    assert!(rings[0].intersects(group_rect));
    tabbed.drop_without_applying_deltas();
}

/// U-06：状态只在右侧出现一次（完整 label），副标题只留可见性；宽度按实际文案、不得省略。
#[test]
fn agent_row_status_appears_once_full_label_actual_width_and_not_elided() {
    use super::super::{ContactStatus, contact_row, contact_rows};

    let theme = ThemeTokens::dark();
    let agents = vec![
        agent("a1", "在线助手", "O", AgentAttachState::AttachedOnline),
        agent("a2", "离线助手", "L", AgentAttachState::AttachedOffline),
        agent("a3", "未接入助手", "U", AgentAttachState::Detached),
    ];
    let rows = contact_rows(&agents);
    let expected = [
        (ContactStatus::AttachedOnline, "在线"),
        (ContactStatus::AttachedOffline, "已接入 · 桥接离线"),
        (ContactStatus::Detached, "未接入桥接"),
    ];
    for (index, (status, label)) in expected.iter().enumerate() {
        let row = &rows[index];
        assert_eq!(row.status, Some(*status));
        assert_eq!(row.subtitle, "私有", "副标题只留可见性，不重复状态");
        let ctx = egui::Context::default();
        theme.apply(&ctx);
        let screen = egui::Rect::from_min_size(egui::pos2(0.0, 0.0), egui::vec2(420.0, 120.0));
        let mut row_rect = egui::Rect::NOTHING;
        for _ in 0..2 {
            let warm = ctx.run_ui(
                egui::RawInput {
                    screen_rect: Some(screen),
                    ..egui::RawInput::default()
                },
                |ui| {
                    row_rect = contact_row(ui, &theme, row).0.rect;
                },
            );
            warm.drop_without_applying_deltas();
        }
        let output = ctx.run_ui(
            egui::RawInput {
                screen_rect: Some(screen),
                ..egui::RawInput::default()
            },
            |ui| {
                row_rect = contact_row(ui, &theme, row).0.rect;
            },
        );
        let texts: Vec<(String, egui::Rect, bool, usize)> = output
            .shapes
            .iter()
            .filter_map(|clipped| match &clipped.shape {
                egui::Shape::Text(text) => Some((
                    text.galley.text().to_owned(),
                    text.galley.rect.translate(text.pos.to_vec2()),
                    text.galley.elided,
                    text.galley.rows.len(),
                )),
                _ => None,
            })
            .collect();
        output.drop_without_applying_deltas();
        let status_texts: Vec<&(String, egui::Rect, bool, usize)> =
            texts.iter().filter(|(text, ..)| text == label).collect();
        assert_eq!(
            status_texts.len(),
            1,
            "{status:?} 状态文案只在右侧出现一次：{texts:?}"
        );
        let (_, status_rect, elided, rows_count) = status_texts[0];
        assert!(
            !*elided,
            "{status:?} 状态宽度必须按实际文案，不得省略：{label:?}"
        );
        assert_eq!(*rows_count, 1, "{label:?} 不得换行");
        assert!(
            status_rect.max.x <= row_rect.max.x + 0.5 && status_rect.min.x >= row_rect.min.x - 0.5,
            "状态必须在行内不被裁剪：status={status_rect:?} row={row_rect:?}"
        );
        assert_eq!(
            texts.iter().filter(|(text, ..)| text == "私有").count(),
            1,
            "可见性只出现一次（副标题）"
        );
        // 旧的双重状态副标题不得残留。
        assert!(
            texts
                .iter()
                .all(|(text, ..)| !text.contains("私有 ·") && !text.contains("桥接未接入")),
            "不得残留旧的 私有 · 状态 组合：{texts:?}"
        );
    }
}

/// U-11：联系人页 840 内容列在 900/1102/1536/1920 宽下居中（不越界），行 hover 背景和
/// 齿轮 hit 区域都贴内容列边界（不是旧的全窗宽）；点击齿轮仍返回 Edit，列外点击无动作。
#[test]
fn u11_contacts_content_column_centers_hover_and_gear_follow_column() {
    use super::super::{ContactsAction, self_contact_row};
    use crate::ui::content_column_rect;

    let theme = ThemeTokens::dark();
    let sizes = theme.sizes;
    let agents = vec![agent(
        "a1",
        "Pod 助手",
        "🤖",
        AgentAttachState::AttachedOnline,
    )];
    let self_row = self_contact_row("我的昵称", "");
    let screen_height = 800.0_f32;
    for width in [900.0_f32, 1102.0, 1536.0, 1920.0] {
        let ctx = egui::Context::default();
        theme.apply(&ctx);
        let screen =
            egui::Rect::from_min_size(egui::pos2(0.0, 0.0), egui::vec2(width, screen_height));
        let column = content_column_rect(screen, sizes.contacts_content_max_width);
        assert!(
            (column.width() - sizes.contacts_content_max_width).abs() < 0.01
                && column.width() <= sizes.contacts_content_max_width,
            "width={width}: 联系人列宽应 <=840：{column:?}"
        );
        assert!(
            (column.center().x - width * 0.5).abs() < 0.01,
            "width={width}: 840 列必须水平居中：{column:?}"
        );
        assert!((column.left() - (width - column.width()) * 0.5).abs() < 0.01);

        let render = |events: Vec<egui::Event>| -> (Option<ContactsAction>, egui::FullOutput) {
            let mut action = None;
            let output = ctx.run_ui(
                egui::RawInput {
                    screen_rect: Some(screen),
                    events,
                    ..egui::RawInput::default()
                },
                |ui| {
                    action = contacts_view(
                        ui,
                        &theme,
                        &agents,
                        Some(&self_row),
                        false,
                        None,
                        false,
                        true,
                        true,
                        false,
                        &[],
                    );
                },
            );
            (action, output)
        };

        // 预热一帧，再收集内容文本：所有文本须在 840 列边界内，无横向溢出。
        let (_, warm) = render(Vec::new());
        warm.drop_without_applying_deltas();
        let (_, first) = render(Vec::new());
        let text_rects: Vec<(String, egui::Rect)> = first
            .shapes
            .iter()
            .filter_map(|clipped| match &clipped.shape {
                egui::Shape::Text(text) => Some((
                    text.galley.text().to_owned(),
                    text.galley.rect.translate(text.pos.to_vec2()),
                )),
                _ => None,
            })
            .collect();
        for (text, rect) in &text_rects {
            assert!(
                rect.left() >= column.left() - 0.5 && rect.right() <= column.right() + 0.5,
                "width={width}: 文本 {text:?} 超出 840 内容列：{rect:?} col={column:?}"
            );
        }
        // U-11：页头分隔线也必须收进同一 840 内容列（不是旧的全窗宽线）。
        let header_line = first
            .shapes
            .iter()
            .find_map(|clipped| match &clipped.shape {
                egui::Shape::LineSegment { points, .. }
                    if (points[0].y - points[1].y).abs() < 0.01
                        && (points[0].x - points[1].x).abs() - column.width() <= 1.0
                        && (points[0].x - points[1].x).abs() >= column.width() - 1.0 =>
                {
                    Some((points[0].x.min(points[1].x), points[0].x.max(points[1].x)))
                }
                _ => None,
            });
        let (line_left, line_right) = header_line.expect("页头 840 宽分隔线");
        assert!(
            (line_left - column.left()).abs() < 0.5 && (line_right - column.right()).abs() < 0.5,
            "width={width}: 页头线必须贴 840 列边界：line=({line_left},{line_right}) col={column:?}"
        );
        let name_center = crate::ui::dialog::test_support::text_center(&first, "Pod 助手")
            .expect("agent name center");
        first.drop_without_applying_deltas();

        // hover 行：背景按 column - space_xs/2 居中收缩（左右各 2px），而非全窗宽。
        let hover_point = egui::pos2(column.center().x, name_center.y);
        let (_, moved) = render(vec![egui::Event::PointerMoved(hover_point)]);
        moved.drop_without_applying_deltas();
        let (_, hover) = render(Vec::new());
        let inset = sizes.space_xs / 2.0;
        let surface = hover
            .shapes
            .iter()
            .filter_map(|clipped| match &clipped.shape {
                egui::Shape::Rect(shape)
                    if shape.fill == theme.colors.panel_alt
                        && shape.rect.width() > column.width() * 0.5
                        && shape.rect.height() <= sizes.row_height_list =>
                {
                    Some(shape.rect)
                }
                _ => None,
            })
            .next()
            .expect("联系人行 hover surface");
        assert!(
            (surface.left() - (column.left() + inset)).abs() < 0.5
                && (surface.right() - (column.right() - inset)).abs() < 0.5
                && (surface.center().x - column.center().x).abs() < 0.5,
            "width={width}: hover rect 必须贴 840 内容列：{surface:?} col={column:?}"
        );

        // 齿轮：文字中心应靠 840 列右缘（旧全宽会远在列外）；点击其中心仍触发 Edit。
        let gear_center =
            crate::ui::dialog::test_support::text_center(&hover, "⚙").expect("agent gear center");
        let expected_gear_x =
            column.right() - sizes.space_s - sizes.control_button_height_compact * 0.5;
        assert!(
            (gear_center.x - expected_gear_x).abs() < 4.0
                && gear_center.x < column.right()
                && gear_center.x > column.right() - 36.0,
            "width={width}: 齿轮 hit 中心应贴列右缘：{gear_center:?} expected_x≈{expected_gear_x} col={column:?}"
        );
        hover.drop_without_applying_deltas();

        let (_, pressed) = render(vec![
            egui::Event::PointerMoved(gear_center),
            egui::Event::PointerButton {
                pos: gear_center,
                button: egui::PointerButton::Primary,
                pressed: true,
                modifiers: egui::Modifiers::NONE,
            },
        ]);
        pressed.drop_without_applying_deltas();
        let (action, released) = render(vec![egui::Event::PointerButton {
            pos: gear_center,
            button: egui::PointerButton::Primary,
            pressed: false,
            modifiers: egui::Modifiers::NONE,
        }]);
        released.drop_without_applying_deltas();
        assert_eq!(
            action,
            Some(ContactsAction::Edit("a1".to_owned())),
            "width={width}: 点击内容列右缘齿轮应仍命中 Edit"
        );

        // 列右缘之外 15px（超出 egui interact_radius=5 的命中容差，仍在窗口内）不应命中行/齿轮；
        // 旧全宽布局的齿轮/行会在此命中。
        let outside = egui::pos2(column.right() + 15.0, gear_center.y);
        let (_, moved) = render(vec![egui::Event::PointerMoved(outside)]);
        moved.drop_without_applying_deltas();
        let (_, settled) = render(Vec::new());
        settled.drop_without_applying_deltas();
        let (_, pressed) = render(vec![egui::Event::PointerButton {
            pos: outside,
            button: egui::PointerButton::Primary,
            pressed: true,
            modifiers: egui::Modifiers::NONE,
        }]);
        pressed.drop_without_applying_deltas();
        let (action, released) = render(vec![egui::Event::PointerButton {
            pos: outside,
            button: egui::PointerButton::Primary,
            pressed: false,
            modifiers: egui::Modifiers::NONE,
        }]);
        released.drop_without_applying_deltas();
        assert_eq!(action, None, "width={width}: 840 列外点击不得命中行");
    }
}

/// U-11：联系人 840 列在字号缩放 1.0/1.25/1.5 下仍居中，所有文字不出列（不破版）。
#[test]
fn u11_contacts_column_holds_at_font_scales() {
    use super::super::self_contact_row;
    use crate::ui::content_column_rect;

    let agents = vec![agent(
        "a1",
        "一个很长的助手名字用来测试缩放后的截断与列宽",
        "A",
        AgentAttachState::AttachedOnline,
    )];
    let self_row = self_contact_row("我的昵称", "");
    for scale in [1.0_f32, 1.25, 1.5] {
        let theme = ThemeTokens::with_font_scale(scale);
        let ctx = egui::Context::default();
        theme.apply(&ctx);
        let screen = egui::Rect::from_min_size(egui::pos2(0.0, 0.0), egui::vec2(1024.0, 800.0));
        let column = content_column_rect(screen, theme.sizes.contacts_content_max_width);
        assert!(
            (column.width() - 840.0).abs() < 0.01
                && (column.center().x - screen.center().x).abs() < 0.01,
            "font_scale={scale}: 840 列应保持居中：{column:?}"
        );
        let output = ctx.run_ui(
            egui::RawInput {
                screen_rect: Some(screen),
                ..egui::RawInput::default()
            },
            |ui| {
                let _ = contacts_view(
                    ui,
                    &theme,
                    &agents,
                    Some(&self_row),
                    false,
                    None,
                    false,
                    true,
                    true,
                    false,
                    &[],
                );
            },
        );
        let mut texts = Vec::new();
        for clipped in &output.shapes {
            if let egui::Shape::Text(text) = &clipped.shape {
                let rect = text.galley.rect.translate(text.pos.to_vec2());
                texts.push(text.galley.text().to_owned());
                assert!(
                    rect.left() >= column.left() - 0.5 && rect.right() <= column.right() + 0.5,
                    "font_scale={scale}: 文本 {:?} 超出 840 列：{rect:?} col={column:?}",
                    text.galley.text()
                );
            }
        }
        assert!(texts.iter().any(|text| text == "联系人"));
        assert!(texts.iter().any(|text| text == "我的昵称（我）"));
        output.drop_without_applying_deltas();
    }
}

/// U-09：置顶「我」行下 1px colors.line 细线必须在 840 内容列内，落在行与首分区之间的
/// 原间距内；仅 painter、不推进 cursor（不新增高度/不抖动）。
#[test]
fn u09_self_row_separator_is_1px_in_column_and_does_not_add_layout_height() {
    use super::super::{paint_self_row_separator, self_contact_row};
    use crate::ui::content_column_rect;

    let theme = ThemeTokens::dark();
    let ctx = egui::Context::default();
    theme.apply(&ctx);
    let agents = vec![agent(
        "a1",
        "Pod 助手",
        "🤖",
        AgentAttachState::AttachedOnline,
    )];
    let self_row = self_contact_row("我的昵称", "");
    let screen = egui::Rect::from_min_size(egui::pos2(0.0, 0.0), egui::vec2(1024.0, 768.0));
    let column = content_column_rect(screen, theme.sizes.contacts_content_max_width);
    let render = || -> egui::FullOutput {
        ctx.run_ui(
            egui::RawInput {
                screen_rect: Some(screen),
                ..egui::RawInput::default()
            },
            |ui| {
                let _ = contacts_view(
                    ui,
                    &theme,
                    &agents,
                    Some(&self_row),
                    false,
                    None,
                    false,
                    true,
                    true,
                    false,
                    &[],
                );
            },
        )
    };
    let warm = render();
    warm.drop_without_applying_deltas();
    let output = render();

    let mut text_rects: Vec<(String, egui::Rect)> = Vec::new();
    let mut lines: Vec<(f32, f32, f32, egui::Stroke)> = Vec::new();
    for clipped in &output.shapes {
        match &clipped.shape {
            egui::Shape::Text(text) => text_rects.push((
                text.galley.text().to_owned(),
                text.galley.rect.translate(text.pos.to_vec2()),
            )),
            egui::Shape::LineSegment { points, stroke }
                if (points[0].y - points[1].y).abs() < 0.01 =>
            {
                lines.push((
                    points[0].x.min(points[1].x),
                    points[0].x.max(points[1].x),
                    points[0].y,
                    *stroke,
                ));
            }
            _ => {}
        }
    }
    output.drop_without_applying_deltas();
    let rect_of = |label: &str| -> egui::Rect {
        text_rects
            .iter()
            .find(|(text, ..)| text == label)
            .map(|(_, rect)| *rect)
            .unwrap_or_else(|| panic!("缺少文本 {label:?}"))
    };
    let self_rect = rect_of("我的昵称（我）");
    let header_rect = rect_of("我的 agent (1)");
    let separator = lines
        .iter()
        .find(|(left, right, y, stroke)| {
            stroke.color == theme.colors.line
                && stroke.width == theme.sizes.line_width
                && (right - left - column.width()).abs() < 0.5
                && *y > self_rect.bottom()
                && *y < header_rect.top()
        })
        .unwrap_or_else(|| panic!("缺少「我」行下 1px 分隔线：lines={lines:?}"));
    assert!(
        (separator.0 - column.left()).abs() < 0.5 && (separator.1 - column.right()).abs() < 0.5,
        "U-09 线必须在 840 内容列内：{separator:?} col={column:?}"
    );
    assert_eq!(separator.3.color, theme.colors.line);
    assert_eq!(separator.3.width, theme.sizes.line_width);
    assert!(
        separator.2 > self_rect.bottom() && separator.2 < header_rect.top(),
        "U-09 线应位于我行与首分区之间的既有间距：line_y={} self={:?} header={:?}",
        separator.2,
        self_rect,
        header_rect
    );

    // 关键：只 painter，不改变 cursor 的 top（不新增布局高度/间距）。
    let ctx2 = egui::Context::default();
    theme.apply(&ctx2);
    let mut before = 0.0_f32;
    let mut after = 0.0_f32;
    let probe = ctx2.run_ui(egui::RawInput::default(), |ui| {
        ui.allocate_space(egui::vec2(column.width(), theme.sizes.row_height_list));
        before = ui.cursor().top();
        paint_self_row_separator(ui, &theme);
        after = ui.cursor().top();
    });
    probe.drop_without_applying_deltas();
    assert!(
        (after - before).abs() < 0.01,
        "U-09 细线只画不改布局：cursor top {before} -> {after}"
    );
}
