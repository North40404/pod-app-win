//! 颜色角色测试（D-76-4 / 08 §5.3 方案 A）：
//! shapes 生成后按角色色统一替换；显式 `\color`/`\textcolor` 保留；调色板可覆盖。

#![forbid(unsafe_code)]

use egui::Color32;
use pod_math::{ColorRole, Palette, layout, layout_with_palette, layout_with_style};

const RED: Color32 = Color32::from_rgb(255, 0, 0);

fn collect_colors(shapes: &[egui::Shape]) -> Vec<Color32> {
    let mut colors = Vec::new();
    fn walk(shape: &egui::Shape, colors: &mut Vec<Color32>) {
        match shape {
            egui::Shape::Mesh(mesh) => {
                for vertex in &mesh.vertices {
                    push_opaque(colors, vertex.color);
                }
            }
            egui::Shape::Rect(rect) => {
                push_opaque(colors, rect.fill);
                push_opaque(colors, rect.stroke.color);
            }
            egui::Shape::LineSegment { stroke, .. } => push_opaque(colors, stroke.color),
            egui::Shape::Vec(children) => {
                for child in children {
                    walk(child, colors);
                }
            }
            _ => {}
        }
    }
    for shape in shapes {
        walk(shape, &mut colors);
    }
    colors
}

/// 透明描边（`Stroke::NONE`）不是墨色，不参与颜色断言。
fn push_opaque(colors: &mut Vec<Color32>, color: Color32) {
    if color.a() > 0 {
        colors.push(color);
    }
}

#[test]
fn default_role_color_is_applied_uniformly() {
    let formula = r"\frac{a}{b}+x^2";
    for role in ColorRole::ALL {
        let out = layout(formula, 16.0, false, role).expect("layout");
        let expected = Palette::DARK.color(role);
        let colors = collect_colors(&out.shapes);
        assert!(!colors.is_empty(), "{role:?}: 没有可着色的 shape");
        assert!(
            colors.iter().all(|color| *color == expected),
            "{role:?}: 存在非角色色 {:?}",
            colors.iter().find(|color| **color != expected)
        );
    }
}

#[test]
fn roles_produce_different_shapes_colors() {
    let body = layout(r"\frac{a}{b}", 16.0, false, ColorRole::Body).expect("layout");
    let link = layout(r"\frac{a}{b}", 16.0, false, ColorRole::Link).expect("layout");
    let body_colors = collect_colors(&body.shapes);
    let link_colors = collect_colors(&link.shapes);
    assert!(body_colors.iter().all(|color| *color == Palette::DARK.body));
    assert!(link_colors.iter().all(|color| *color == Palette::DARK.link));
    assert_ne!(Palette::DARK.body, Palette::DARK.link);
}

#[test]
fn explicit_textcolor_is_preserved() {
    // 哨兵替换只改「默认墨色」，显式 \textcolor 的红必须保留。
    let out = layout(r"x + \textcolor{red}{y}", 16.0, false, ColorRole::Body).expect("layout");
    let colors = collect_colors(&out.shapes);
    assert!(colors.contains(&Palette::DARK.body), "正文 x 应有角色色");
    assert!(
        colors.contains(&RED),
        "\\textcolor{{red}} 的红应保留: {colors:?}"
    );
}

#[test]
fn custom_palette_overrides_theme() {
    let mut palette = Palette::DARK;
    palette.body = Color32::from_rgb(10, 20, 30);
    let out = layout_with_palette(r"\frac{a}{b}", 16.0, false, ColorRole::Body, &palette)
        .expect("layout");
    let colors = collect_colors(&out.shapes);
    assert!(
        colors.iter().all(|color| *color == palette.body),
        "自定义调色板应生效"
    );
}

#[test]
fn palette_from_visuals_matches_theme_fields() {
    let visuals = egui::Visuals::light();
    let palette = Palette::from_visuals(&visuals);
    let out = layout_with_palette(r"x", 16.0, false, ColorRole::Body, &palette).expect("layout");
    let colors = collect_colors(&out.shapes);
    assert!(colors.iter().all(|color| *color == visuals.text_color()));
}

#[test]
fn size_and_color_role_are_independent() {
    // 同一公式不同字号：width 应随实际 em 近似线性变化（布局盒度量是像素语义）。
    // 默认档是「基准字号 + 1 px」，所以直接用两档的 styled em 算期望比例。
    for style in [
        pod_math::FormulaStyle::LEGACY,
        pod_math::FormulaStyle::CLARITY,
    ] {
        let small = layout_with_style(r"\frac{a}{b}", 16.0, false, ColorRole::Body, &style)
            .expect("layout");
        let large = layout_with_style(r"\frac{a}{b}", 32.0, false, ColorRole::Body, &style)
            .expect("layout");
        let expected = style.resolve_size(32.0) / style.resolve_size(16.0);
        let ratio = large.width / small.width;
        assert!(
            (ratio - expected).abs() < 0.01,
            "{style:?}: width 比={ratio}，期望 {expected}"
        );
        let ascent_ratio = large.ascent / small.ascent;
        assert!(
            (ascent_ratio - expected).abs() < 0.01,
            "{style:?}: ascent 比={ascent_ratio}，期望 {expected}"
        );
    }
}
