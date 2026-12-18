//! 布局管线：`normalize → parse → layout → emit shapes(ppp=1.0) → 按角色色替换`。
//!
//! 对应 03 §9.3 的步骤 ②③④ 与 08 §5.1 的三步 API（不用 `latex_to_shapes` 的
//! rect 当基线：ascent/descent 必须来自 `MathBox.height/depth`）。

use std::sync::Arc;

use egui::{Color32, FontFamily, FontId, Galley, Pos2, Rect, Shape, Vec2};
use latex_rust::{Color, Dim, EguiOptions, MathBox, MathFont, MathParams, MathStyle};

use crate::aa;
use crate::error::{MathError, map_error, map_parse_error};
use crate::palette::{ColorRole, Palette};
use crate::stix;
use crate::style::FormulaStyle;

/// 字体/上游版本修订号：进缓存键。
///
/// **升级 vendor 时必须 +1**（见 `vendor/latex-rust/VENDOR.md` 的升级流程）；
/// 否则旧布局会对新字体/新引擎继续命中缓存。
pub const FONT_REV: u64 = 1;

/// 单条公式输入字节上限（03 §11.4：≤ 4 KB）。
pub const MAX_INPUT_BYTES: usize = 4096;

/// 单条公式 shape 数上限（08 §5.6 的双门禁之一）。超出即 [`MathError::Budget`]。
pub const MAX_SHAPES: usize = 2048;

/// 单条公式顶点数上限（08 §5.6 的双门禁之一）。超出即 [`MathError::Budget`]。
///
/// 口径是**羽化抗锯齿之前**的三角网顶点数（与 1.0.0 前一致，行为不回退）；
/// 抗锯齿后实际顶点数最多约 ×3（见 [`crate::FormulaStyle::antialias`]）。
pub const MAX_VERTICES: usize = 20_000;

/// 字号量化粒度：1/32 pt（03 §9.4「字号按 0.125 档取整」）。
pub(crate) const SIZE_QUANT: f32 = 1.0 / 32.0;

/// 允许的最小 `size_px`。
const MIN_SIZE_PX: f32 = 4.0;

/// 允许的最大 `size_px`。
const MAX_SIZE_PX: f32 = 256.0;

/// 发射期哨兵墨色：shape 生成后把哨兵色替换成角色色，显式 `\color` 保留不动。
const SENTINEL_INK: Color = Color::rgb(1, 2, 3);

/// 宿主需要用自己的中文字体补画的一段 CJK 文本（D-76-2 overlay 方案）。
///
/// STIX Two Math 是单 face 字体、没有中文字形。适配层在布局期把每个 CJK 字符
/// 排成 **1 em 宽**的占位盒（88 % 在基线以上、12 % 以下），沿 STIX 矢量公式的
/// 同一坐标系记录位置；宿主（pod-app-win，egui 已注入系统中文字体）用
/// [`Self::paint`] 或 [`MathLayout::paint_text`] 在 shapes 之后绘制。
///
/// 坐标语义与 [`MathLayout::shapes`] 完全一致：原点在**布局盒左上角**，y 向下，
/// 单位是逻辑像素（`ppp = 1.0` 发射，DPR 由 egui 自己处理）；渲染时随
/// [`MathLayout::overlays_at`] / [`Self::translated`] 平移到 `origin`。
#[derive(Clone, Debug, PartialEq)]
pub struct TextOverlay {
    /// 要绘制的单个 CJK 字符（一个占位盒一个字符，不做连字/整形）。
    pub text: String,
    /// 占位盒左边缘 x（逻辑像素，相对布局盒左上角）。
    pub x: f32,
    /// 基线 y（逻辑像素，相对布局盒左上角，y 向下）。
    pub y: f32,
    /// 该字符的字号（em 大小，逻辑像素，等于占位盒宽度）。分式/上下标等
    /// 脚本样式里小于正文 `size_px`。
    pub size_px: f32,
    /// 颜色：默认是布局的角色色；显式 `\textcolor` / `\color` 时保留原色。
    pub color: Color32,
}

impl TextOverlay {
    /// 生成平移到 `origin` 的副本（与 [`MathLayout::shapes_at`] 的原点语义一致）。
    #[must_use]
    pub fn translated(&self, origin: Pos2) -> Self {
        Self {
            text: self.text.clone(),
            x: self.x + origin.x,
            y: self.y + origin.y,
            size_px: self.size_px,
            color: self.color,
        }
    }

    /// 用 egui 字体绘制该字符。
    ///
    /// `font_id` 应当是宿主**已注入中文字形**的字体，字号取 `self.size_px`
    /// （例如 `egui::FontId::new(overlay.size_px, family.clone())`）。
    /// 绘制点为布局盒左上角 `origin`；函数内部按 galley 基线把文本对到
    /// [`Self::y`]，因此与 STIX 矢量的基线严格对齐。
    pub fn paint(&self, painter: &egui::Painter, origin: Pos2, font_id: FontId) {
        let galley = painter.layout_no_wrap(self.text.clone(), font_id, self.color);
        let baseline = galley_baseline(&galley);
        painter.galley(
            Pos2::new(origin.x + self.x, origin.y + self.y - baseline),
            galley,
            self.color,
        );
    }
}

/// `galley` 首行基线相对 galley 左上角的偏移（像素）。
fn galley_baseline(galley: &Galley) -> f32 {
    galley.rows.first().map_or(0.0, |row| {
        row.glyphs
            .first()
            .map_or(0.0, |glyph| row.pos.y + glyph.pos.y)
    })
}

/// 一次公式布局的结果（缓存条目）：
/// 已按角色色着色的 `egui::Shape` 序列 + CJK 文本 overlay + 布局盒度量。
///
/// - `width`/`ascent`/`descent` 单位是**逻辑像素**（ppp = 1.0 发射）；
/// - `ascent` 是基线以上高度（`MathBox.height`），`descent` 是基线以下深度
///   （`MathBox.depth`），二者用于 U2 行高与行内基线对齐（03 §9.6）；
/// - `shapes` 的坐标原点在公式布局盒左上角，绘制时整体平移（见 [`crate::paint`]）；
/// - `text_overlays` 是 STIX 画不了的 CJK 字符，坐标原点同上，宿主用 egui 中文字体
///   补画（见 [`TextOverlay`] 与 `README.md`「宿主契约」）。
///
/// 新增字段时请用 [`MathLayout::new`] / [`Default`] 构造，避免结构体字面量
/// 在版本升级时破坏下游代码。
#[derive(Clone, Debug, Default)]
pub struct MathLayout {
    /// 矢量图形（字形三角网 `Shape::Mesh` + 分数线/背景 `Shape::Rect` 等）。
    pub shapes: Vec<Shape>,
    /// 布局盒宽度（像素）。
    pub width: f32,
    /// 基线以上高度（像素）。
    pub ascent: f32,
    /// 基线以下深度（像素）。
    pub descent: f32,
    /// 宿主需要用中文字体补画的 CJK 文本（按发射顺序，左到右/深度优先）。
    pub text_overlays: Vec<TextOverlay>,
}

impl MathLayout {
    /// 用 4 个基础度量构造布局（无 CJK overlay）。
    ///
    /// 这是给「只关心度量」或手工构造场景的稳定入口；新增字段不会破坏它。
    #[must_use]
    pub fn new(shapes: Vec<Shape>, width: f32, ascent: f32, descent: f32) -> Self {
        Self {
            shapes,
            width,
            ascent,
            descent,
            text_overlays: Vec::new(),
        }
    }

    /// 布局盒总高 = `ascent + descent`。
    #[must_use]
    pub fn height(&self) -> f32 {
        self.ascent + self.descent
    }

    /// 以 `origin` 为左上角的布局盒矩形。
    #[must_use]
    pub fn rect(&self, origin: Pos2) -> Rect {
        Rect::from_min_size(origin, Vec2::new(self.width, self.height()))
    }

    /// 生成平移到 `origin` 的 shape 副本（缓存回放：clone + translate，实测 0.9–4.4 µs）。
    #[must_use]
    pub fn shapes_at(&self, origin: Pos2) -> Vec<Shape> {
        let delta = origin.to_vec2();
        let mut shapes = self.shapes.clone();
        for shape in &mut shapes {
            shape.translate(delta);
        }
        shapes
    }

    /// 生成平移到 `origin` 的 CJK overlay 副本（与 [`Self::shapes_at`] 配套）。
    #[must_use]
    pub fn overlays_at(&self, origin: Pos2) -> Vec<TextOverlay> {
        self.text_overlays
            .iter()
            .map(|overlay| overlay.translated(origin))
            .collect()
    }

    /// 用 egui 中文字体绘制全部 CJK overlay（在 [`crate::paint`] 之后调用）。
    ///
    /// `family` 必须是宿主已注入中文字形的字体族（egui 默认的
    /// [`FontFamily::Proportional`] 在 pod-app-win 里已挂载系统中文字体）。
    /// 每个 overlay 使用自己的 `size_px`，因此分式/上下标里的中文字号正确。
    pub fn paint_text(&self, painter: &egui::Painter, origin: Pos2, family: &FontFamily) -> Rect {
        for overlay in &self.text_overlays {
            let font_id = FontId::new(overlay.size_px, family.clone());
            overlay.paint(painter, origin, font_id);
        }
        self.rect(origin)
    }

    /// 估算内存占用（字节），用于缓存预算（顶点 20 B + 索引 4 B 的保守口径）。
    #[must_use]
    pub fn estimated_bytes(&self) -> usize {
        let shapes: usize = self.shapes.iter().map(shape_estimated_bytes).sum();
        let overlays: usize = self
            .text_overlays
            .iter()
            .map(|overlay| core::mem::size_of::<TextOverlay>() + overlay.text.capacity())
            .sum();
        core::mem::size_of::<Self>() + shapes + overlays
    }
}

fn shape_estimated_bytes(shape: &Shape) -> usize {
    match shape {
        Shape::Mesh(mesh) => {
            // Arc 头 16 B + Mesh 结构 + 顶点(20 B) + 索引(4 B)。
            64 + mesh.vertices.len() * 20 + mesh.indices.len() * 4
        }
        Shape::Rect(_) => 80,
        Shape::LineSegment { .. } => 48,
        Shape::Vec(children) => 24 + children.iter().map(shape_estimated_bytes).sum::<usize>(),
        _ => 64,
    }
}

/// 布局一条公式（默认深色调色板），不经过缓存。
///
/// 这是纯函数；需要跨帧复用时用 [`crate::measure`]（带缓存）。
/// 失败语义见 [`MathError`]；调用方按 03 §9.5 整条回退源码。
///
/// `\text{中文}` 等 CJK 文本**不会失败**：STIX 画不了的部分按 1 em 占位排版，
/// 逐个记录在 [`MathLayout::text_overlays`]，由宿主用 egui 中文字体补画。
///
/// # Examples
///
/// ```
/// use pod_math::{layout, ColorRole};
///
/// let out = layout(r"\frac{a}{b}+x^2", 16.0, false, ColorRole::Body).unwrap();
/// assert!(out.width > 0.0);
/// assert!(out.ascent > 0.0);
/// assert!(out.descent >= 0.0);
/// assert!(!out.shapes.is_empty());
/// assert!(out.text_overlays.is_empty());
///
/// // CJK：占位宽度 2 em，2 个 overlay 由宿主绘制。
/// let cjk = layout(r"\text{中文}", 16.0, false, ColorRole::Body).unwrap();
/// assert_eq!(cjk.text_overlays.len(), 2);
/// ```
///
/// # Errors
///
/// - [`MathError::Empty`] / [`MathError::TooLong`] / [`MathError::InvalidSize`] — 输入门禁；
/// - [`MathError::Parse`] / [`MathError::Unsupported`] / [`MathError::Font`] — 上游失败
///   （非 CJK 缺字，例如 emoji）；
/// - [`MathError::Budget`] — 输出规模超限。
pub fn layout(
    latex: &str,
    size_px: f32,
    display: bool,
    role: ColorRole,
) -> Result<MathLayout, MathError> {
    layout_with_palette(latex, size_px, display, role, &Palette::default())
}

/// 布局一条公式并使用指定调色板（主题切换时用），不经过缓存。
///
/// 使用进程默认清晰度档（[`FormulaStyle::current`]，可用 `POD_MATH_STYLE=legacy`
/// 回退旧观感）。
///
/// # Errors
///
/// 同 [`layout`]。
pub fn layout_with_palette(
    latex: &str,
    size_px: f32,
    display: bool,
    role: ColorRole,
    palette: &Palette,
) -> Result<MathLayout, MathError> {
    layout_with_palette_and_style(
        latex,
        size_px,
        display,
        role,
        palette,
        &FormulaStyle::current(),
    )
}

/// 布局一条公式并使用显式清晰度档（A/B 对比、单测与宿主自定义档用），不经过缓存。
///
/// `size_px` 是**调用方基准字号**（例如正文 14 px）；实际 em =
/// `size_px + style.size_bump_px` 再按 1/32 档量化。其余档位见 [`FormulaStyle`]。
///
/// # Examples
///
/// ```
/// use pod_math::{layout_with_style, ColorRole, FormulaStyle};
///
/// let legacy = layout_with_style(r"E=mc^2", 16.0, false, ColorRole::Body, &FormulaStyle::LEGACY)
///     .unwrap();
/// let clarity = layout_with_style(r"E=mc^2", 16.0, false, ColorRole::Body, &FormulaStyle::CLARITY)
///     .unwrap();
/// // 默认档公式更大（+1 px），并且字形三角网带羽化边（顶点数更多）。
/// assert!(clarity.width > legacy.width);
/// ```
///
/// # Errors
///
/// 同 [`layout`]。
pub fn layout_with_style(
    latex: &str,
    size_px: f32,
    display: bool,
    role: ColorRole,
    style: &FormulaStyle,
) -> Result<MathLayout, MathError> {
    layout_with_palette_and_style(latex, size_px, display, role, &Palette::default(), style)
}

/// [`layout_with_style`] + 指定调色板：完整显式入口（不走缓存）。
///
/// # Errors
///
/// 同 [`layout`]。
pub fn layout_with_palette_and_style(
    latex: &str,
    size_px: f32,
    display: bool,
    role: ColorRole,
    palette: &Palette,
    style: &FormulaStyle,
) -> Result<MathLayout, MathError> {
    let normalized = crate::normalize(latex);
    let size_q = styled_size_q(size_px, style)?;
    build(&normalized, size_q, display, role, palette, style)
}

/// 绘制一条已布局的公式：把 shapes 平移到 `origin` 后交给 painter。
///
/// 返回布局盒矩形（供 U2/U3 记录命中区域与块高）。
/// 禁用上游 `paint_egui`（DPR 双重缩放，08 §5.2）；本函数不读取 `pixels_per_point`。
///
/// 本函数**只画 STIX 矢量**；含 CJK 的公式还要用同一 `origin` 调
/// [`MathLayout::paint_text`]（宿主契约见 `README.md` §5）。
///
/// # Examples
///
/// ```no_run
/// # fn demo(painter: &egui::Painter, layout: &pod_math::MathLayout) {
/// let rect = pod_math::paint(painter, layout, egui::pos2(8.0, 8.0));
/// layout.paint_text(painter, egui::pos2(8.0, 8.0), &egui::FontFamily::Proportional);
/// assert!(rect.width() > 0.0);
/// # }
/// ```
pub fn paint(painter: &egui::Painter, layout: &MathLayout, origin: Pos2) -> Rect {
    painter.extend(layout.shapes_at(origin));
    layout.rect(origin)
}

/// 把 `size_px` 量化到 1/32 pt 并校验范围。
pub(crate) fn quantize_size(size_px: f32) -> Result<u32, MathError> {
    if !size_px.is_finite() || !(MIN_SIZE_PX..=MAX_SIZE_PX).contains(&size_px) {
        return Err(MathError::InvalidSize { size_px });
    }
    let quantized = (size_px / SIZE_QUANT).round();
    // 输入已在范围内，quantized ∈ [128, 8192]；`as u32` 仅为消除浮点→整数转换的歧义。
    Ok(quantized as u32)
}

/// 按 [`FormulaStyle::size_bump_px`] 调整字号并量化到 1/32 档。
///
/// 先按调用方传入的原始字号做范围校验（保持 1.0.0 前的 `InvalidSize` 语义），
/// 再加档位增量；结果夹到 `[MIN_SIZE_PX, MAX_SIZE_PX]` 并重新量化。
pub(crate) fn styled_size_q(size_px: f32, style: &FormulaStyle) -> Result<u32, MathError> {
    let base_q = quantize_size(size_px)?;
    let base = (base_q as f32) * SIZE_QUANT;
    let bumped = base + style.size_bump_px;
    if !bumped.is_finite() {
        return Err(MathError::Internal(format!(
            "non-finite styled size: base={base}, bump={}",
            style.size_bump_px
        )));
    }
    let clamped = bumped.clamp(MIN_SIZE_PX, MAX_SIZE_PX);
    Ok((clamped / SIZE_QUANT).round() as u32)
}

/// 从字体 MATH 常量派生本次布局用的参数，并应用 [`FormulaStyle`] 的覆盖。
fn math_params(font: &MathFont, style: &FormulaStyle) -> Result<MathParams, MathError> {
    let mut params = MathParams::from_font(font).map_err(map_error)?;
    params.script_percent_scale_down = style.script_percent;
    params.script_script_percent_scale_down = style.script_script_percent;
    if (style.rule_scale - 1.0).abs() > f32::EPSILON {
        let scale = Dim::from_ieee32_bits(style.rule_scale.to_bits());
        params.fraction_rule_thickness = &params.fraction_rule_thickness * &scale;
        params.radical_rule_thickness = &params.radical_rule_thickness * &scale;
        params.overbar_rule_thickness = &params.overbar_rule_thickness * &scale;
        params.underbar_rule_thickness = &params.underbar_rule_thickness * &scale;
    }
    Ok(params)
}

fn size_q_to_em(size_q: u32) -> Dim {
    let em_px = (size_q as f32) * SIZE_QUANT;
    Dim::from_ieee32_bits(em_px.to_bits())
}

/// 输入门禁：空输入 / 字节上限（不依赖字体，先于解析）。
///
/// CJK 不再在这里拦截：vendor 把 CJK 字符排成 1 em 占位盒，由
/// `shapes_with_overlays` 返回给宿主补画（D-76-2 overlay 方案）。
fn precheck(normalized: &str) -> Result<(), MathError> {
    if normalized.is_empty() {
        return Err(MathError::Empty);
    }
    if normalized.len() > MAX_INPUT_BYTES {
        return Err(MathError::TooLong {
            bytes: normalized.len(),
            max: MAX_INPUT_BYTES,
        });
    }
    Ok(())
}

/// 缓存未命中时的完整布局（输入已规范化、字号已按档位量化）。
pub(crate) fn build(
    normalized: &str,
    size_q: u32,
    display: bool,
    role: ColorRole,
    palette: &Palette,
    style: &FormulaStyle,
) -> Result<MathLayout, MathError> {
    precheck(normalized)?;

    let font = stix::font()?;
    let ast = latex_rust::parse(normalized).map_err(map_parse_error)?;
    let tex_style = if display {
        MathStyle::Display
    } else {
        MathStyle::Text
    };
    let em = size_q_to_em(size_q);
    let params = math_params(font, style)?;
    let tree = latex_rust::layout_with_em_size_pt_and_params(&ast, font, tex_style, &em, &params)
        .map_err(map_error)?;

    let width = dim_to_px(&tree.width, &em);
    let ascent = dim_to_px(&tree.height, &em);
    let descent = dim_to_px(&tree.depth, &em);
    if !width.is_finite()
        || !ascent.is_finite()
        || !descent.is_finite()
        || width < 0.0
        || ascent < 0.0
        || descent < 0.0
    {
        return Err(MathError::Internal(format!(
            "non-finite metrics: width={width}, ascent={ascent}, descent={descent}"
        )));
    }

    let options = EguiOptions {
        font_size_pt: em,
        color: SENTINEL_INK,
        display,
    };
    let (mut shapes, _rect, vendor_overlays) =
        latex_rust::shapes_with_overlays(&tree, font, &options, Pos2::ZERO, 1.0)
            .map_err(map_error)?;
    let mut overlays: Vec<TextOverlay> = vendor_overlays
        .into_iter()
        .map(|overlay| TextOverlay {
            text: overlay.text,
            x: overlay.x,
            y: overlay.y,
            size_px: overlay.size_px,
            color: overlay.color,
        })
        .collect();

    // CJK overlay 也是绘制项：与 shapes 一起受同一输出预算约束。
    // 口径是羽化 AA 之前（与 1.0.0 前一致）：AA 只让顶点变多，不应把原本可渲染的
    // 公式判成超限，所以先按原始三角网结算预算，再加羽化边。
    let vertices: usize = shapes.iter().map(count_vertices).sum();
    let drawables = shapes.len() + overlays.len();
    if drawables > MAX_SHAPES || vertices > MAX_VERTICES {
        return Err(MathError::Budget(format!(
            "{} shapes / {} vertices exceed limits ({MAX_SHAPES} / {MAX_VERTICES})",
            drawables, vertices
        )));
    }

    let color = palette.color(role);
    recolor(&mut shapes, color);
    for overlay in &mut overlays {
        if overlay.color == sentinel_color() {
            overlay.color = color;
        }
    }
    // D-77 清晰度：egui 的 Shape::Mesh 无抗锯齿，这里补 1 圈 alpha 羽化边。
    if style.antialias {
        aa::antialias_shapes(&mut shapes, style.aa_width_px);
    }
    Ok(MathLayout {
        shapes,
        width,
        ascent,
        descent,
        text_overlays: overlays,
    })
}

fn dim_to_px(dim: &Dim, em: &Dim) -> f32 {
    f32::from_bits((dim * em).to_ieee32_bits())
}

fn count_vertices(shape: &Shape) -> usize {
    match shape {
        Shape::Mesh(mesh) => mesh.vertices.len(),
        Shape::Vec(children) => children.iter().map(count_vertices).sum(),
        _ => 0,
    }
}

/// 把发射期哨兵色替换成角色色；显式 `\color` / `\textcolor` 的颜色保持不变。
fn recolor(shapes: &mut [Shape], color: Color32) {
    for shape in shapes {
        recolor_shape(shape, color);
    }
}

fn recolor_shape(shape: &mut Shape, color: Color32) {
    let sentinel = sentinel_color();
    match shape {
        Shape::Mesh(mesh) => {
            if mesh.vertices.iter().any(|vertex| vertex.color == sentinel) {
                let mesh = Arc::make_mut(mesh);
                for vertex in &mut mesh.vertices {
                    if vertex.color == sentinel {
                        vertex.color = color;
                    }
                }
            }
        }
        Shape::Rect(rect) => {
            if rect.fill == sentinel {
                rect.fill = color;
            }
            if rect.stroke.color == sentinel {
                rect.stroke.color = color;
            }
        }
        Shape::LineSegment { stroke, .. } => {
            if stroke.color == sentinel {
                stroke.color = color;
            }
        }
        Shape::Vec(children) => {
            for child in children {
                recolor_shape(child, color);
            }
        }
        _ => {}
    }
}

fn sentinel_color() -> Color32 {
    let [r, g, b, a] = SENTINEL_INK.to_rgba8();
    Color32::from_rgba_unmultiplied(r, g, b, a)
}

/// 计算布局盒（不含绘制）——供不需要 shapes 的测量场景使用（U2 行高预测量）。
///
/// 返回 `(width, ascent, descent)`；输入门禁与 [`layout`] 完全一致，但不做 emit，
/// 因此比 [`layout`] 便宜（spike 实测 parse+layout < 0.2 ms）。
///
/// # Errors
///
/// 同 [`layout`]（预算门禁对外部不可见：测量路径不产生 shapes）。
pub fn measure_metrics(
    latex: &str,
    size_px: f32,
    display: bool,
) -> Result<(f32, f32, f32), MathError> {
    measure_metrics_with_style(latex, size_px, display, &FormulaStyle::current())
}

/// [`measure_metrics`] 的显式档位版本（A/B 与测试用；不产生 shapes、不走缓存）。
///
/// # Errors
///
/// 同 [`measure_metrics`]。
pub fn measure_metrics_with_style(
    latex: &str,
    size_px: f32,
    display: bool,
    style: &FormulaStyle,
) -> Result<(f32, f32, f32), MathError> {
    let normalized = crate::normalize(latex);
    precheck(&normalized)?;
    let size_q = styled_size_q(size_px, style)?;
    let em = size_q_to_em(size_q);
    let font = stix::font()?;
    let ast = latex_rust::parse(&normalized).map_err(map_parse_error)?;
    let tex_style = if display {
        MathStyle::Display
    } else {
        MathStyle::Text
    };
    let params = math_params(font, style)?;
    let tree: MathBox =
        latex_rust::layout_with_em_size_pt_and_params(&ast, font, tex_style, &em, &params)
            .map_err(map_error)?;
    Ok((
        dim_to_px(&tree.width, &em),
        dim_to_px(&tree.height, &em),
        dim_to_px(&tree.depth, &em),
    ))
}
