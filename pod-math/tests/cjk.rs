//! CJK overlay 方案测试（D-76-2 / 03 §9.7 #44）。
//!
//! 覆盖：`\text{中文}`、`\text{a中文b}`、混合公式、分式/上下标/矩阵里的 CJK、
//! `\textcolor` 颜色、display 风格，以及宿主契约（坐标原点/基线/字号/颜色/
//! 平移到 origin/`paint_text` 真实 egui 帧）。

#![forbid(unsafe_code)]

use egui::{Color32, FontFamily, Pos2, Rect, Vec2};
use pod_math::{
    ColorRole, FormulaStyle, MathLayout, Palette, TextOverlay, layout, layout_with_palette, paint,
};

const RED: Color32 = Color32::from_rgb(255, 0, 0);

/// 调用方基准字号（D-77 默认档会 +1 px；测试固定用 clarity 档断言，避免受
/// `POD_MATH_STYLE` 环境变量影响）。
const BASE_SIZE: f32 = 16.0;

/// 默认档实际 em（`layout(..., BASE_SIZE, ...)` 按 1/32 档量化后）。
fn em() -> f32 {
    let styled = FormulaStyle::CLARITY.resolve_size(BASE_SIZE);
    (styled * 32.0).round() / 32.0
}

fn texts(overlays: &[TextOverlay]) -> String {
    overlays
        .iter()
        .map(|overlay| overlay.text.as_str())
        .collect()
}

#[test]
fn plain_cjk_text_is_two_one_em_cells() {
    let out = layout(r"\text{中文}", BASE_SIZE, false, ColorRole::Body).expect(r"\text{中文}");
    assert!(out.shapes.is_empty(), "纯 CJK 文本没有 STIX 矢量");
    assert_eq!(texts(&out.text_overlays), "中文");
    // 每个字符 1 em：默认档 16 → 17 px 字号 → 34 px 宽。
    let em = em();
    assert!(
        (out.width - 2.0 * em).abs() < 1e-4,
        "width={} em={em}",
        out.width
    );
    // 占位盒 88% / 12%：ascent = 14.96 px，基线就是 overlay 的 y。
    assert!(
        (out.ascent - em * 0.88).abs() < 1e-3,
        "ascent={}",
        out.ascent
    );
    assert!(
        (out.descent - em * 0.12).abs() < 1e-3,
        "descent={}",
        out.descent
    );
    for (index, overlay) in out.text_overlays.iter().enumerate() {
        assert!((overlay.x - em * index as f32).abs() < 1e-4, "{overlay:?}");
        assert!((overlay.y - out.ascent).abs() < 1e-4, "{overlay:?}");
        assert!((overlay.size_px - em).abs() < 1e-4, "{overlay:?}");
        assert_eq!(overlay.color, Palette::DARK.body, "{overlay:?}");
    }
}

#[test]
fn mixed_ascii_and_cjk_keep_ascii_shapes() {
    let out = layout(r"\text{a中文b}", BASE_SIZE, false, ColorRole::Body).expect(r"\text{a中文b}");
    assert!(!out.shapes.is_empty(), "a/b 仍应是 STIX 矢量");
    assert_eq!(texts(&out.text_overlays), "中文");
    let em = em();
    let overlays = &out.text_overlays;
    assert!(overlays[0].x > 0.0, "中 前应有 a 的宽度: {overlays:?}");
    assert!(
        (overlays[1].x - overlays[0].x - em).abs() < 1e-4,
        "两个占位盒应相邻 1 em: {overlays:?}"
    );
    assert!(
        overlays[1].x + em < out.width,
        "b 应排在 overlay 之后: {overlays:?} width={} em={em}",
        out.width
    );
    assert!(
        overlays
            .iter()
            .all(|overlay| (overlay.y - out.ascent).abs() < 1e-4)
    );
}

#[test]
fn cjk_inside_fraction_uses_script_size_and_baseline() {
    let out = layout(
        r"\frac{\text{速度}}{\text{时间}}",
        16.0,
        false,
        ColorRole::Body,
    )
    .expect("fraction");
    assert_eq!(texts(&out.text_overlays), "速度时间");
    assert_eq!(out.text_overlays.len(), 4);
    let size = out.text_overlays[0].size_px;
    assert!(size > 0.0 && size < em(), "分式内字号应小于正文: {size}");
    assert!(
        out.text_overlays
            .iter()
            .all(|overlay| (overlay.size_px - size).abs() < 1e-4),
        "同一层级的字号一致: {:#?}",
        out.text_overlays
    );
    // 分子基线在布局基线之上、分母之下；两者 x 都落在布局盒内。
    let zero_baseline = out.ascent;
    let numerator_y = out.text_overlays[0].y;
    let denominator_y = out.text_overlays[2].y;
    assert!(
        numerator_y < zero_baseline,
        "分子应在基线之上: {numerator_y} vs {zero_baseline}"
    );
    assert!(denominator_y > numerator_y, "分母应在分子之下");
    assert!(
        out.text_overlays
            .iter()
            .all(|overlay| overlay.x >= 0.0 && overlay.x + overlay.size_px <= out.width + 1.0),
        "overlay 应落在布局盒内: {:#?} width={}",
        out.text_overlays,
        out.width
    );
}

#[test]
fn cjk_in_scripts_and_matrices() {
    let sup = layout(r"x^{\text{中}}", 16.0, false, ColorRole::Body).expect("superscript");
    assert_eq!(texts(&sup.text_overlays), "中");
    assert!(sup.text_overlays[0].size_px < em(), "上标字号应更小");

    let matrix = layout(
        r"\begin{pmatrix}\text{甲} & \text{乙}\end{pmatrix}",
        16.0,
        false,
        ColorRole::Body,
    )
    .expect("matrix");
    assert_eq!(texts(&matrix.text_overlays), "甲乙");
    let [jia, yi] = [&matrix.text_overlays[0], &matrix.text_overlays[1]];
    assert!(jia.x < yi.x, "矩阵两个单元格的 x 应递增");
    assert!((jia.y - yi.y).abs() < 1e-4, "同一行共享基线");
}

#[test]
fn source_line_breaks_and_nested_text_styles() {
    // 源码换行/缩进：normalize 折叠为空格，CJK 的占位/overlay 不受影响。
    let broken = layout("  \\text{中\n\t文}  ", 16.0, false, ColorRole::Body).expect("line break");
    assert_eq!(texts(&broken.text_overlays), "中文");
    assert!(
        broken.width > 2.0 * em(),
        "源码换行折叠出的空格应保留为文本间距: width={}",
        broken.width
    );
    assert!(
        broken.text_overlays[1].x - broken.text_overlays[0].x > em(),
        "空格 kern 应体现在 overlay 间距: {:#?}",
        broken.text_overlays
    );

    // 嵌套文本命令（\textbf 内再嵌 CJK）与嵌套公式结构。
    let nested = layout(r"\text{a\textbf{中}b}", 16.0, false, ColorRole::Body).expect("nested");
    assert_eq!(texts(&nested.text_overlays), "中");
    assert!(!nested.shapes.is_empty(), "a/b 仍是 STIX 矢量");

    let nested_math = layout(
        "x + \\frac{\\text{中}}{\\sqrt{\\text{文}}}",
        16.0,
        false,
        ColorRole::Body,
    )
    .expect("nested math");
    assert_eq!(nested_math.text_overlays.len(), 2);
    assert!(nested_math.text_overlays[0].y < nested_math.text_overlays[1].y);
}

#[test]
fn bubble_cjk_in_math_mode_is_supported() {
    // 裸中文（数学模式 atom）也走同一占位/overlay 路径。
    let out = layout("中国", BASE_SIZE, false, ColorRole::Body).expect("裸中文");
    assert_eq!(texts(&out.text_overlays), "中国");
    assert!(out.width > em() * 1.9, "width={}", out.width);
    let op = layout(r"\operatorname{求和}", 16.0, false, ColorRole::Body).expect("operatorname");
    assert_eq!(texts(&op.text_overlays), "求和");
}

#[test]
fn cjk_color_follows_role_and_explicit_textcolor() {
    let bodied = layout(r"\text{中文}", 16.0, false, ColorRole::Link).expect("layout");
    assert!(
        bodied
            .text_overlays
            .iter()
            .all(|overlay| overlay.color == Palette::DARK.link),
        "overlay 应使用角色色"
    );

    let mut palette = Palette::DARK;
    palette.body = Color32::from_rgb(10, 20, 30);
    let themed = layout_with_palette(r"\text{中文}", 16.0, false, ColorRole::Body, &palette)
        .expect("layout");
    assert!(
        themed
            .text_overlays
            .iter()
            .all(|overlay| overlay.color == palette.body),
        "自定义调色板应作用到 overlay"
    );

    let red = layout(r"\textcolor{red}{\text{中}}", 16.0, false, ColorRole::Body).expect("layout");
    assert_eq!(red.text_overlays.len(), 1);
    assert_eq!(red.text_overlays[0].color, RED, "显式 \\textcolor 应保留");
}

#[test]
fn display_style_keeps_overlays() {
    let text = layout(r"\text{中文}", 16.0, false, ColorRole::Body).expect("text");
    let display = layout(r"\text{中文}", 16.0, true, ColorRole::Body).expect("display");
    assert_eq!(texts(&text.text_overlays), texts(&display.text_overlays));
    assert_eq!(text.text_overlays.len(), display.text_overlays.len());
}

#[test]
fn overlays_translate_with_origin() {
    let out = layout(r"\text{中文}", 16.0, false, ColorRole::Body).expect("layout");
    let origin = Pos2::new(10.0, 20.0);
    let moved = out.overlays_at(origin);
    assert_eq!(moved.len(), out.text_overlays.len());
    for (base, moved) in out.text_overlays.iter().zip(&moved) {
        assert!((moved.x - (base.x + origin.x)).abs() < 1e-6);
        assert!((moved.y - (base.y + origin.y)).abs() < 1e-6);
        assert_eq!(moved.text, base.text);
    }
}

#[test]
fn math_layout_construction_stays_backward_compatible() {
    let empty = MathLayout::default();
    assert_eq!(empty.width, 0.0);
    assert!(empty.shapes.is_empty());
    assert!(empty.text_overlays.is_empty());

    let built = MathLayout::new(Vec::new(), 1.0, 2.0, 3.0);
    assert_eq!(built.height(), 5.0);
    assert!(built.text_overlays.is_empty());
    assert!(built.estimated_bytes() >= core::mem::size_of::<MathLayout>());
}

#[test]
fn estimated_bytes_accounts_for_overlays() {
    let ascii = layout(r"\text{hello}", 16.0, false, ColorRole::Body).expect("ascii");
    let cjk = layout(r"\text{中文}", 16.0, false, ColorRole::Body).expect("cjk");
    assert!(cjk.estimated_bytes() > ascii.estimated_bytes() || ascii.estimated_bytes() > 0);
    // 缓存预算口径：overlay 结构 + 文本容量必须计入。
    let baseline = core::mem::size_of::<MathLayout>() + core::mem::size_of::<TextOverlay>() * 2;
    assert!(cjk.estimated_bytes() >= baseline);
}

#[test]
fn paint_text_draws_in_a_real_egui_frame() {
    let out = layout(r"\frac{a}{b}+\text{中文}", 16.0, false, ColorRole::Body).expect("layout");
    assert!(!out.text_overlays.is_empty());

    let paint_pass = |with_text: bool| {
        let ctx = egui::Context::default();
        let input = egui::RawInput {
            screen_rect: Some(Rect::from_min_size(Pos2::ZERO, Vec2::new(400.0, 300.0))),
            ..Default::default()
        };
        let mut output = ctx.run_pass(input, |ctx| {
            let painter = ctx.layer_painter(egui::LayerId::background());
            let origin = Pos2::new(10.0, 20.0);
            paint(&painter, &out, origin);
            if with_text {
                out.paint_text(&painter, origin, &FontFamily::Proportional);
            }
        });
        // 无渲染后端时纹理增量必须显式丢弃（epaint 的 `TexturesDelta` Drop 会 debug_assert）。
        output.textures_delta.clear();
        output
    };

    let shapes_only = paint_pass(false);
    let with_text = paint_pass(true);
    assert!(!shapes_only.shapes.is_empty(), "公式 shapes 应在帧里");
    assert!(
        with_text.shapes.len() > shapes_only.shapes.len(),
        "paint_text 应把 CJK 文本加入绘制列表（{} vs {}）",
        with_text.shapes.len(),
        shapes_only.shapes.len()
    );

    // 单个 overlay 的 paint 也要工作，且位置由 (origin + x, origin + y - 基线) 决定。
    let overlay = TextOverlay {
        text: "中".into(),
        x: 4.0,
        y: 12.0,
        size_px: 16.0,
        color: Palette::DARK.body,
    };
    let ctx = egui::Context::default();
    let input = egui::RawInput {
        screen_rect: Some(Rect::from_min_size(Pos2::ZERO, Vec2::new(400.0, 300.0))),
        ..Default::default()
    };
    let mut output = ctx.run_pass(input, |ctx| {
        let painter = ctx.layer_painter(egui::LayerId::background());
        overlay.paint(
            &painter,
            Pos2::new(10.0, 20.0),
            egui::FontId::proportional(16.0),
        );
    });
    output.textures_delta.clear();
    assert!(!output.shapes.is_empty(), "单条 overlay 也应可绘制");
}
