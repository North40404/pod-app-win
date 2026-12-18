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
                false,
                Some("读取 agent 列表失败：网络不可达"),
                false,
                true,
                true,
                true,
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
            let action = contacts_view(ui, &theme, &[], false, None, false, true, true, true);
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
            let _ = contacts_view(ui, &theme, &[], false, None, false, true, true, true);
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
                false,
                Some("读取 agent 列表失败：网络不可达"),
                false,
                true,
                true,
                manual_refresh_enabled,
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
