#![forbid(unsafe_code)]
#![deny(missing_docs)]
//! Pod App 公式适配层（U3）：把 fork 的 `latex-rust 3.0.3` 包装成
//! 「一次布局 → 多次回放」的 egui 矢量公式。
//!
//! 设计依据：
//! - `docs/pod-app/rust-rewrite/desktop/03-富内容与公式.md` §9（v0.3 决策 D-76-1..5）
//! - `docs/pod-app/rust-rewrite/desktop/08-latex-rust-spike.md`（egui 0.38 兼容、DPR、颜色、缓存实测）
//! - `docs/pod-app/rust-rewrite/desktop/07-公式实现参考.md` §6（50 条 agent 语料）
//!
//! 上游 crate 已 vendor 到 `project-dev/vendor/latex-rust`（见该目录 `VENDOR.md`），
//! 根 workspace 通过 `[patch.crates-io]` 指向它。
//!
//! # 快速开始
//!
//! ```no_run
//! # fn demo(painter: &egui::Painter) {
//! use pod_math::{measure, paint, ColorRole};
//!
//! // 命中缓存时只是 Arc 克隆（<1 µs）；未命中才做 parse+layout+emit。
//! let layout = measure(r"\frac{a}{b}+x^2", 16.0, false, ColorRole::Body).unwrap();
//! paint(painter, &layout, egui::pos2(8.0, 8.0));
//! // 公式含 CJK 时再补画 overlay（宿主已注入中文字体；无 CJK 时为空操作）。
//! layout.paint_text(painter, egui::pos2(8.0, 8.0), &egui::FontFamily::Proportional);
//! # }
//! ```
//!
//! # 关键约束
//!
//! - **不暴露 `paint_egui`**：spike 实测它在 `pixels_per_point != 1` 时会 DPR 双重缩放
//!   （03 §9.3 / 08 §5.2）。本 crate 一律以 `ppp = 1.0` 发射（逻辑像素），由 egui
//!   自身做 DPR 缩放，所以 DPR 变化不失效缓存。
//! - **颜色角色进缓存键**（D-76-4）：shapes 生成后按角色色统一替换，主题切换换 key，
//!   不重排公式（同角色内）。
//! - **失败整条回退**（03 §9.5）：所有错误都收敛到 [`MathError`]，不 panic、不留半成品。
//! - **CJK 文本（D-76-2 overlay 方案）**：STIX Two Math 无中文字形，vendor 把每个
//!   CJK 字符排成 1 em 占位盒，位置记录在 [`MathLayout::text_overlays`]
//!   （[`TextOverlay`]），宿主用 egui 中文字体补画；`\text{中文}` 不再报错。
//!   宿主契约见 `README.md` §5。

mod aa;
mod cache;
mod cjk;
mod engine;
mod error;
mod normalize;
mod palette;
mod stix;
mod style;

pub use cache::{
    CACHE_BYTE_BUDGET, CACHE_ENTRY_LIMIT, CacheStats, cache_stats, clear_cache, measure,
    measure_with_palette, measure_with_palette_and_style, measure_with_style,
};
pub use engine::{
    FONT_REV, MAX_INPUT_BYTES, MAX_SHAPES, MAX_VERTICES, MathLayout, TextOverlay, layout,
    layout_with_palette, layout_with_palette_and_style, layout_with_style, measure_metrics,
    measure_metrics_with_style, paint,
};
pub use error::MathError;
pub use normalize::normalize;
pub use palette::{ColorRole, Palette};
pub use style::{FormulaStyle, STYLE_ENV};
