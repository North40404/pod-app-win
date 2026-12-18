//! 公式清晰度档（D-77）测试：字号档、角标比例、线宽、字形羽化 AA、缓存键与可回退性。
//!
//! 断言口径：
//! - `clarity` 相对 `legacy` 只做**预期内**的变化（字号 +1 px、角标 75/60%、线宽 ×0.75、
//!   字形 mesh 加羽化边），布局盒宽高按字号等比放大；
//! - 羽化边不改变 shape 数、不产生 NaN、不越出布局盒太多，且顶点 alpha 只有 0/255；
//! - 两档进缓存键，同一进程内 A/B 不互相命中；显式关闭 AA 后顶点数回到旧口径。

#![forbid(unsafe_code)]

use egui::Shape;
use pod_math::{
    ColorRole, FormulaStyle, MathLayout, clear_cache, layout_with_style,
    measure_metrics_with_style, measure_with_palette_and_style, measure_with_style,
};

const BASE: f32 = 16.0;

fn clarity() -> FormulaStyle {
    FormulaStyle::CLARITY
}

fn legacy() -> FormulaStyle {
    FormulaStyle::LEGACY
}

/// 默认档在 `BASE` 下的 em（+1 px 后按 1/32 档量化）。
fn clarity_em() -> f32 {
    (clarity().resolve_size(BASE) * 32.0).round() / 32.0
}

fn vertex_count(layout: &MathLayout) -> usize {
    fn count(shape: &Shape) -> usize {
        match shape {
            Shape::Mesh(mesh) => mesh.vertices.len(),
            Shape::Vec(children) => children.iter().map(count).sum(),
            _ => 0,
        }
    }
    layout.shapes.iter().map(count).sum()
}

fn mesh_count(layout: &MathLayout) -> usize {
    layout
        .shapes
        .iter()
        .filter(|shape| matches!(shape, Shape::Mesh(_)))
        .count()
}

fn rect_heights(layout: &MathLayout) -> Vec<f32> {
    layout
        .shapes
        .iter()
        .filter_map(|shape| match shape {
            Shape::Rect(rect) => Some(rect.rect.height()),
            _ => None,
        })
        .collect()
}

fn alpha_counts(layout: &MathLayout) -> (usize, usize) {
    let mut opaque = 0;
    let mut transparent = 0;
    for shape in &layout.shapes {
        if let Shape::Mesh(mesh) = shape {
            for vertex in &mesh.vertices {
                if vertex.color != egui::Color32::TRANSPARENT {
                    opaque += 1;
                } else {
                    transparent += 1;
                }
            }
        }
    }
    (opaque, transparent)
}

#[test]
fn clarity_is_one_px_larger_and_proportionally_bigger() {
    let latex = r"x^2 + \frac{a}{b}";
    let legacy_layout = layout_with_style(latex, BASE, false, ColorRole::Body, &legacy()).unwrap();
    let clarity_layout =
        layout_with_style(latex, BASE, false, ColorRole::Body, &clarity()).unwrap();
    let ratio = clarity_em() / BASE;
    assert!(
        ratio > 1.0 && ratio < 1.2,
        "字号档应在 1.0–1.2 之间: {ratio}"
    );
    // 布局盒随 em 变大；上下标比例提高会再略微加宽/加高，因此是「不小于 em 比、
    // 不超过 em 比 +10%」。
    let width_ratio = clarity_layout.width / legacy_layout.width;
    let ascent_ratio = clarity_layout.ascent / legacy_layout.ascent;
    assert!(
        width_ratio > 1.0 && width_ratio < ratio * 1.10,
        "width 比 {width_ratio}（em 比 {ratio}）"
    );
    assert!(
        ascent_ratio > 1.0 && ascent_ratio < ratio * 1.10,
        "ascent 比 {ascent_ratio}（em 比 {ratio}）"
    );
}

#[test]
fn measure_metrics_matches_layout_for_both_styles() {
    let latex = r"\frac{\partial f}{\partial x}+\sum_{i=1}^{n}\sqrt{x_i}";
    for style in [legacy(), clarity()] {
        let out = layout_with_style(latex, BASE, true, ColorRole::Body, &style).unwrap();
        let (width, ascent, descent) =
            measure_metrics_with_style(latex, BASE, true, &style).unwrap();
        assert_eq!(out.width, width, "{style:?}: width");
        assert_eq!(out.ascent, ascent, "{style:?}: ascent");
        assert_eq!(out.descent, descent, "{style:?}: descent");
    }
}

#[test]
fn antialias_adds_fringe_vertices_without_changing_shape_count() {
    let latex = r"E=mc^2";
    let legacy_layout = layout_with_style(latex, BASE, false, ColorRole::Body, &legacy()).unwrap();
    let clarity_layout =
        layout_with_style(latex, BASE, false, ColorRole::Body, &clarity()).unwrap();
    assert_eq!(mesh_count(&clarity_layout), mesh_count(&legacy_layout));
    assert!(
        vertex_count(&clarity_layout) > vertex_count(&legacy_layout),
        "羽化边应增加顶点: {} vs {}",
        vertex_count(&clarity_layout),
        vertex_count(&legacy_layout)
    );
    let (opaque, transparent) = alpha_counts(&clarity_layout);
    assert!(transparent > 0, "应有 alpha=0 的外圈顶点");
    assert!(opaque > 0, "内圈顶点必须保持不透明");
    let (legacy_opaque, legacy_transparent) = alpha_counts(&legacy_layout);
    assert_eq!(legacy_transparent, 0, "legacy 不应有透明顶点");
    assert_eq!(legacy_opaque, vertex_count(&legacy_layout));
}

#[test]
fn antialias_geometry_stays_finite_and_near_layout_box() {
    for latex in [
        r"\frac{a}{b}+x^2",
        r"\sqrt[3]{x+1}",
        r"\begin{pmatrix}1&2\\3&4\end{pmatrix}",
        r"\int_0^1 x^2\,dx=\frac{1}{3}",
        r"ab08eB\pi\sigma",
        "x + \\frac{\\text{中}}{\\sqrt{\\text{文}}}",
    ] {
        let out = layout_with_style(latex, BASE, true, ColorRole::Body, &clarity()).unwrap();
        // 羽化外扩上限：半羽化宽 × miter 上限 = 0.5 × 2.5 = 1.25 px；再留 0.5 px 余量。
        let margin = clarity().aa_width_px * 2.5 * 0.5 + 0.5;
        for shape in &out.shapes {
            if let Shape::Mesh(mesh) = shape {
                for vertex in &mesh.vertices {
                    assert!(
                        vertex.pos.x.is_finite() && vertex.pos.y.is_finite(),
                        "{latex}: 非有限坐标 {:?}",
                        vertex.pos
                    );
                    assert!(
                        vertex.pos.x >= -margin && vertex.pos.y >= -margin,
                        "{latex}: 顶点越界 {:?}（margin {margin}）",
                        vertex.pos
                    );
                    assert!(
                        vertex.pos.x <= out.width + margin
                            && vertex.pos.y <= out.ascent + out.descent + margin,
                        "{latex}: 顶点越界 {:?}（box {}×{}）",
                        vertex.pos,
                        out.width,
                        out.height()
                    );
                }
            }
        }
    }
}

#[test]
fn antialias_is_deterministic() {
    // 多轮对比：HashMap 的随机种子会让「未排序的边遍历」在两次布局间产生不同羽化点，
    // 这里必须保证几何逐位一致（缓存/回放与跨帧稳定性的前提）。
    let latex = r"\sum_{i=1}^{n} \frac{\sqrt{x_i}}{1+x_i^2}";
    for round in 0..8 {
        let first = layout_with_style(latex, BASE, true, ColorRole::Body, &clarity()).unwrap();
        let second = layout_with_style(latex, BASE, true, ColorRole::Body, &clarity()).unwrap();
        assert_eq!(vertex_count(&first), vertex_count(&second), "round {round}");
        for (a, b) in first.shapes.iter().zip(&second.shapes) {
            if let (Shape::Mesh(a), Shape::Mesh(b)) = (a, b) {
                assert_eq!(a.vertices.len(), b.vertices.len(), "round {round}");
                for (va, vb) in a.vertices.iter().zip(&b.vertices) {
                    assert_eq!(va.pos, vb.pos, "round {round}: 顶点坐标应逐位相等");
                    assert_eq!(va.color, vb.color, "round {round}");
                }
            }
        }
    }
}

#[test]
fn disabling_antialias_restores_old_vertex_budget() {
    let latex = r"\frac{\partial f}{\partial x}";
    let no_aa = FormulaStyle {
        antialias: false,
        ..clarity()
    };
    let with_aa = layout_with_style(latex, BASE, false, ColorRole::Body, &clarity()).unwrap();
    let without_aa = layout_with_style(latex, BASE, false, ColorRole::Body, &no_aa).unwrap();
    assert!(vertex_count(&with_aa) > vertex_count(&without_aa));
    // 关掉 AA 后网格顶点数应等于同字号 legacy 口径（没有羽化顶点）。
    assert_eq!(alpha_counts(&without_aa).1, 0);
    assert!(
        with_aa.estimated_bytes() > without_aa.estimated_bytes(),
        "AA 顶点应计入缓存占用估算"
    );
}

#[test]
fn script_ratio_and_rule_thickness_follow_the_style() {
    // 上标：clarity 75% × 17 px > legacy 70% × 16 px（约 +13.9%）。
    let legacy_sup =
        layout_with_style(r"x^{\text{中}}", BASE, false, ColorRole::Body, &legacy()).unwrap();
    let clarity_sup =
        layout_with_style(r"x^{\text{中}}", BASE, false, ColorRole::Body, &clarity()).unwrap();
    let legacy_size = legacy_sup.text_overlays[0].size_px;
    let clarity_size = clarity_sup.text_overlays[0].size_px;
    let expected = clarity_em() * 0.75 / (BASE * 0.70);
    assert!(
        (clarity_size / legacy_size - expected).abs() < 0.02,
        "上标字号比: {clarity_size} vs {legacy_size}，期望 ×{expected}"
    );

    // 分数线：clarity 0.068 em × 0.75 × 17 px，legacy 0.068 em × 16 px。
    let legacy_rects = rect_heights(
        &layout_with_style(r"\frac{a}{b}", BASE, false, ColorRole::Body, &legacy()).unwrap(),
    );
    let clarity_rects = rect_heights(
        &layout_with_style(r"\frac{a}{b}", BASE, false, ColorRole::Body, &clarity()).unwrap(),
    );
    let legacy_rule = legacy_rects.iter().copied().fold(0.0_f32, f32::max);
    let clarity_rule = clarity_rects.iter().copied().fold(0.0_f32, f32::max);
    let expected_ratio = clarity_em() * 0.75 / BASE;
    assert!(
        (clarity_rule / legacy_rule - expected_ratio).abs() < 0.05,
        "分数线线宽比: {clarity_rule} vs {legacy_rule}，期望 ×{expected_ratio}"
    );
}

#[test]
fn explicit_colors_are_preserved_on_fringes() {
    let out = layout_with_style(
        r"x + \textcolor{red}{y}",
        BASE,
        false,
        ColorRole::Body,
        &clarity(),
    )
    .unwrap();
    let mut red_opaque = 0;
    let mut transparent = 0;
    for shape in &out.shapes {
        if let Shape::Mesh(mesh) = shape {
            for vertex in &mesh.vertices {
                if vertex.color == egui::Color32::TRANSPARENT {
                    transparent += 1;
                } else if vertex.color == egui::Color32::RED {
                    red_opaque += 1;
                }
            }
        }
    }
    assert!(red_opaque > 0, "显式红色字形的内圈应保留颜色");
    assert!(transparent > 0, "显式颜色字形也应加透明外圈");
}

#[test]
fn cache_key_includes_style_fingerprint() {
    clear_cache();
    let latex = r"x^2+1";
    let legacy_first = measure_with_style(latex, BASE, false, ColorRole::Body, &legacy()).unwrap();
    let clarity_first =
        measure_with_style(latex, BASE, false, ColorRole::Body, &clarity()).unwrap();
    assert!(
        !std::sync::Arc::ptr_eq(&legacy_first, &clarity_first),
        "不同清晰度档不得命中同一缓存条目"
    );
    let clarity_again =
        measure_with_style(latex, BASE, false, ColorRole::Body, &clarity()).unwrap();
    assert!(
        std::sync::Arc::ptr_eq(&clarity_first, &clarity_again),
        "同档同输入应命中缓存"
    );
    let legacy_again = measure_with_palette_and_style(
        latex,
        BASE,
        false,
        ColorRole::Body,
        &pod_math::Palette::DARK,
        &legacy(),
    )
    .unwrap();
    assert!(std::sync::Arc::ptr_eq(&legacy_first, &legacy_again));
    let stats = pod_math::cache_stats();
    assert_eq!(stats.entries, 2, "两档各一条缓存");
    assert_eq!(stats.misses, 2);
    assert_eq!(stats.hits, 2);
}
