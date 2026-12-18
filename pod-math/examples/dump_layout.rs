//! 公式矢量 dump 工具：把 `MathLayout.shapes` 的三角网/矩形/线段写成纯文本，
//! 供离线 A/B 重采样（`tmp/formula-clarity/rasterize.py`）与清晰度回归对比。
//!
//! 用法（在 `project-dev/` 下）：
//! ```text
//! cargo run -p pod-math --example dump_layout -- <out_dir> <legacy|clarity> [base_size]
//! ```
//! 缺省 `<out_dir>` = `../tmp/formula-clarity/raw`、档位 = `clarity`、基准字号 = 16。
//! 应用内行内/块级公式传入的是正文 14 px，想看真机尺寸就传 14。
//!
//! 输出格式（每行一条，坐标是逻辑像素、原点 = 布局盒左上角）：
//! - `BOX <width> <ascent> <descent> <shape_count> <vertex_count>`
//! - `MESH <顶点数> <索引数>` 后跟 `V x y r g b a` 与 `I i0 i1 i2`
//! - `RECT x0 y0 x1 y1 r g b a`
//! - `LINE x0 y0 x1 y1 w r g b a`
//! - `OVERLAY <text> <x> <y> <size_px> <r> <g> <b> <a>`（CJK 由宿主补画，仅记录）

#![forbid(unsafe_code)]

use std::fmt::Write as _;
use std::fs;
use std::path::PathBuf;

use egui::Shape;
use pod_math::{ColorRole, FormulaStyle, MathLayout, layout_with_style};

fn main() {
    let mut args = std::env::args().skip(1);
    let out_dir = args
        .next()
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("../tmp/formula-clarity/raw"));
    let style = match args.next().as_deref() {
        Some("legacy") => FormulaStyle::LEGACY,
        Some("clarity") | None => FormulaStyle::CLARITY,
        Some(other) => {
            eprintln!("未知档位: {other}（legacy | clarity）");
            std::process::exit(2);
        }
    };
    let base_size: f32 = args
        .next()
        .and_then(|value| value.parse().ok())
        .unwrap_or(16.0);
    fs::create_dir_all(&out_dir).expect("create out dir");

    // 基线截图的两条公式 + 几条代表语料（上下标/分式/根号/矩阵/中文）。
    let cases: [(&str, &str, bool); 7] = [
        ("integral", r"\int_0^1 x^2\,dx=\frac{1}{3}", true),
        ("emc2", r"E=mc^2", false),
        ("nested", r"x_{n+1}=x_n-\frac{f(x_n)}{f'(x_n)}", false),
        (
            "fraction",
            r"\frac{\partial f}{\partial x}+\sum_{i=1}^{n}\sqrt{x_i}",
            false,
        ),
        ("matrix", r"\begin{pmatrix}1&2\\3&4\end{pmatrix}", true),
        ("glyphs", r"ab08eB\pi\sigma", false),
        ("cjk", r"\text{速度}=\frac{\text{路程}}{\text{时间}}", false),
    ];

    for (name, latex, display) in cases {
        let layout = layout_with_style(latex, base_size, display, ColorRole::Body, &style)
            .unwrap_or_else(|error| panic!("{name}: {error}"));
        let text = dump(&layout);
        let path = out_dir.join(format!("{name}.{}.{base_size}.tri", style.label()));
        fs::write(&path, &text).expect("write dump");
        let (vertices, shapes) = stats(&layout);
        println!(
            "{name} [{}] base={base_size}: w={:.3} asc={:.3} desc={:.3} shapes={shapes} verts={vertices} -> {}",
            style.label(),
            layout.width,
            layout.ascent,
            layout.descent,
            path.display(),
        );
    }
}

/// 统计 (顶点数, 顶层 shape 数)。
fn stats(layout: &MathLayout) -> (usize, usize) {
    fn count(shape: &Shape) -> usize {
        match shape {
            Shape::Mesh(mesh) => mesh.vertices.len(),
            Shape::Vec(children) => children.iter().map(count).sum(),
            _ => 0,
        }
    }
    let vertices: usize = layout.shapes.iter().map(count).sum();
    (vertices, layout.shapes.len())
}

fn dump(layout: &MathLayout) -> String {
    let mut out = String::new();
    let _ = writeln!(
        out,
        "BOX {} {} {} {} {}",
        layout.width,
        layout.ascent,
        layout.descent,
        layout.shapes.len(),
        stats(layout).0
    );
    for shape in &layout.shapes {
        dump_shape(shape, &mut out);
    }
    for overlay in &layout.text_overlays {
        let [r, g, b, a] = overlay.color.to_srgba_unmultiplied();
        let _ = writeln!(
            out,
            "OVERLAY {} {} {} {} {} {} {} {}",
            overlay.text, overlay.x, overlay.y, overlay.size_px, r, g, b, a
        );
    }
    out
}

fn dump_shape(shape: &Shape, out: &mut String) {
    match shape {
        Shape::Mesh(mesh) => {
            let _ = writeln!(out, "MESH {} {}", mesh.vertices.len(), mesh.indices.len());
            for vertex in &mesh.vertices {
                let [r, g, b, a] = vertex.color.to_srgba_unmultiplied();
                let _ = writeln!(
                    out,
                    "V {} {} {} {} {} {}",
                    vertex.pos.x, vertex.pos.y, r, g, b, a
                );
            }
            for triangle in mesh.indices.chunks(3) {
                let _ = writeln!(out, "I {} {} {}", triangle[0], triangle[1], triangle[2]);
            }
        }
        Shape::Rect(rect) => {
            let [r, g, b, a] = rect.fill.to_srgba_unmultiplied();
            let min = rect.rect.min;
            let max = rect.rect.max;
            let _ = writeln!(
                out,
                "RECT {} {} {} {} {} {} {} {}",
                min.x, min.y, max.x, max.y, r, g, b, a
            );
        }
        Shape::LineSegment { points, stroke } => {
            let [r, g, b, a] = stroke.color.to_srgba_unmultiplied();
            let _ = writeln!(
                out,
                "LINE {} {} {} {} {} {} {} {} {}",
                points[0].x, points[0].y, points[1].x, points[1].y, stroke.width, r, g, b, a
            );
        }
        Shape::Vec(children) => {
            for child in children {
                dump_shape(child, out);
            }
        }
        other => {
            let rect = other.visual_bounding_rect();
            let _ = writeln!(
                out,
                "OTHER {} {} {} {}",
                rect.min.x, rect.min.y, rect.max.x, rect.max.y
            );
        }
    }
}
