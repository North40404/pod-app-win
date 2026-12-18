//! 几何与绘制接口测试：
//! - `measure_metrics` 与 `layout` 的度量一致；
//! - `shapes_at` 是纯平移（坐标增量精确等于 origin）；
//! - `paint` 在真实 egui 帧里把 shapes 加入绘制列表；
//! - 布局与 `pixels_per_point` 无关（ppp=1.0 发射，DPR 不失效缓存）。

#![forbid(unsafe_code)]

use egui::{Pos2, Rect, Vec2};
use pod_math::{ColorRole, layout, measure_metrics, paint};

fn mesh_positions(shape: &egui::Shape, out: &mut Vec<Pos2>) {
    match shape {
        egui::Shape::Mesh(mesh) => out.extend(mesh.vertices.iter().map(|vertex| vertex.pos)),
        egui::Shape::Vec(children) => {
            for child in children {
                mesh_positions(child, out);
            }
        }
        _ => {}
    }
}

#[test]
fn measure_metrics_matches_layout() {
    for latex in [
        r"\frac{a}{b}+x^2",
        r"\sum_{i=1}^{n} i = \frac{n(n+1)}{2}",
        r"\begin{pmatrix}1&2\\3&4\end{pmatrix}",
        r"e^{i\pi} + 1 = 0",
        // D-76-2：CJK 占位盒的度量也必须与 layout 一致（ascent/descent 由占位决定）。
        r"\text{中文}",
        r"\frac{\text{速度}}{\text{时间}}",
    ] {
        let out = layout(latex, 17.0, true, ColorRole::Body).expect("layout");
        let (width, ascent, descent) = measure_metrics(latex, 17.0, true).expect("metrics");
        assert_eq!(out.width, width, "{latex}: width");
        assert_eq!(out.ascent, ascent, "{latex}: ascent");
        assert_eq!(out.descent, descent, "{latex}: descent");
    }
}

#[test]
fn measure_metrics_rejects_bad_inputs_like_layout() {
    for latex in ["", r"\frac{a", r"\foo{x}", "🙂"] {
        let layout_error = layout(latex, 16.0, false, ColorRole::Body).expect_err("layout 应失败");
        let metrics_error = measure_metrics(latex, 16.0, false).expect_err("metrics 应失败");
        assert_eq!(
            std::mem::discriminant(&layout_error),
            std::mem::discriminant(&metrics_error),
            "{latex}: 两条路径的错误分类应一致"
        );
    }
}

#[test]
fn layout_rect_matches_metrics() {
    let out = layout(r"\frac{a}{b}+x^2", 16.0, false, ColorRole::Body).expect("layout");
    let rect = out.rect(Pos2::new(10.0, 20.0));
    assert_eq!(rect.min, Pos2::new(10.0, 20.0));
    // Rect 存的是 min+size，取回 width/height 可能有一次 f32 舍入：用 1e-3 容差。
    assert!(
        (rect.width() - out.width).abs() < 1e-3,
        "{rect:?} vs {out:?}"
    );
    assert!(
        (rect.height() - out.height()).abs() < 1e-3,
        "{rect:?} vs {out:?}"
    );
    assert!((out.height() - (out.ascent + out.descent)).abs() < 1e-6);
}

#[test]
fn shapes_at_is_pure_translation() {
    let out = layout(r"\frac{a}{b}+x^2", 16.0, false, ColorRole::Body).expect("layout");
    let delta = Vec2::new(10.0, 20.0);
    let origin = Pos2::ZERO + delta;

    let mut original = Vec::new();
    for shape in &out.shapes {
        mesh_positions(shape, &mut original);
    }
    let translated = out.shapes_at(origin);
    let mut moved = Vec::new();
    for shape in &translated {
        mesh_positions(shape, &mut moved);
    }
    assert_eq!(original.len(), moved.len());
    for (before, after) in original.iter().zip(&moved) {
        let expected = *before + delta;
        assert!(
            (after.x - expected.x).abs() < 1e-3 && (after.y - expected.y).abs() < 1e-3,
            "平移不正确: {before:?} -> {after:?}，期望 {expected:?}"
        );
    }
}

#[test]
fn paint_adds_shapes_to_egui_frame() {
    let out = layout(r"\frac{a}{b}+x^2", 16.0, false, ColorRole::Body).expect("layout");
    let ctx = egui::Context::default();
    let input = egui::RawInput {
        screen_rect: Some(Rect::from_min_size(Pos2::ZERO, Vec2::new(400.0, 300.0))),
        ..Default::default()
    };

    let mut output = ctx.run_pass(input, |ctx| {
        let painter = ctx.layer_painter(egui::LayerId::background());
        let rect = paint(&painter, &out, Pos2::new(10.0, 20.0));
        assert!(
            (rect.width() - out.width).abs() < 1e-3,
            "{rect:?} vs {out:?}"
        );
        assert!(
            (rect.height() - out.height()).abs() < 1e-3,
            "{rect:?} vs {out:?}"
        );
    });
    // 无渲染后端时纹理增量必须显式丢弃（epaint 的 `TexturesDelta` Drop 会 debug_assert）。
    output.textures_delta.clear();

    assert!(
        !output.shapes.is_empty(),
        "paint 应把公式 shapes 加入 egui 绘制列表"
    );
}

#[test]
fn layout_is_independent_of_egui_dpr() {
    // 同一布局在不同 DPR 的 Context 里复用：shape 坐标完全不变（DPR 不失效缓存）。
    let out = layout(r"x^2+y^2", 16.0, false, ColorRole::Body).expect("layout");
    let mut before = Vec::new();
    for shape in &out.shapes {
        mesh_positions(shape, &mut before);
    }

    for pixels_per_point in [1.0, 1.5, 2.0] {
        let ctx = egui::Context::default();
        ctx.set_pixels_per_point(pixels_per_point);
        let input = egui::RawInput {
            screen_rect: Some(Rect::from_min_size(Pos2::ZERO, Vec2::new(400.0, 300.0))),
            ..Default::default()
        };
        let mut output = ctx.run_pass(input, |ctx| {
            let painter = ctx.layer_painter(egui::LayerId::background());
            paint(&painter, &out, Pos2::ZERO);
        });
        output.textures_delta.clear();
        assert!(!output.shapes.is_empty());

        let mut after = Vec::new();
        for shape in &out.shapes {
            mesh_positions(shape, &mut after);
        }
        assert_eq!(before.len(), after.len());
        for (a, b) in before.iter().zip(&after) {
            assert_eq!(a, b, "DPR={pixels_per_point} 不应改变布局坐标");
        }
    }
}
