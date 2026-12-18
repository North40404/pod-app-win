//! 块布局（U3 布局层 · `desktop/03` §3.3/§4/§5/§9.6）。
//!
//! 输入：块模型（[`super::parse::BlockModel`]）+ 内容宽 + 字号档 + 主题 token；
//! 输出：[`RichLayout`]（每块 `y/height/galley/表格列宽/公式盒`）。布局层**不含颜色语义**
//! 之外的运行时状态、无 IO、无异步；measure 与 paint 共用同一份布局（S1→S2 不变量）。
//!
//! 要点：
//! - 文本块：多 section `LayoutJob` → 一个 `Galley`；行内公式用两个 NBSP 占位 +
//!   `extra_letter_spacing` 精确预留宽度，绘制期用 `Galley::pos_from_cursor` 回填公式（§9.6）；
//! - 表格：三步列宽（自然宽 → 等比压缩 → 横滚，§4.1），单元格单行截断（§4.2）；
//! - 代码块：等宽 `no_max_width`（保留空格/换行，超宽走横滚，§5）；
//! - 公式：`pod_math::measure`（缓存命中只 Arc 克隆）；失败/超宽/含 CJK → 整条回退源码（§9.5）。
//!
//! 颜色：语义 run（行内代码/链接/引用）会烘焙进 `TextFormat`，因此布局缓存键含主题 rev
//! （与 05 §4.6 方案 A 的差异已在 README 记录）。

use std::sync::Arc;

use eframe::egui::{
    self, Color32, FontId, Galley, Margin, TextFormat,
    text::{ByteIndex, LayoutJob, LayoutSection, TextWrapping},
};

use crate::theme::ThemeTokens;

use super::parse::{Align, Block, BlockModel, Run, RunStyle};

// 富内容布局常量已 token 化（`desktop/10` §5.1）：
// 块间距/列表缩进/引用缩进与竖线/代码与表格内边距/最小列宽/公式留白 → `theme.sizes.*`；
// 标题 h1–h6 字号 → `theme.sizes.heading_levels`；代码/行内码/公式回退字号 → `theme.sizes.*`。
// 布局缓存键含主题 `rev`（语义色烘焙进 `TextFormat`，见模块注释）。

/// 整条消息的富内容布局（measure 产物；render 零排版回放）。
#[derive(Debug)]
pub struct RichLayout {
    /// 按绘制顺序排列的块。
    pub blocks: Vec<BlockLayout>,
    /// 内容总高（含块间距，不含气泡 padding/meta）。
    pub height: f32,
    /// 内容自然宽（fit-content 气泡用；块级元素时为可用宽）。
    pub content_width: f32,
    /// 含块级元素（表格/代码/块级公式）→ 气泡取满宽。
    pub has_block_level: bool,
    /// 有表格进入横向滚动模式（诊断/README 限制说明）。
    #[allow(dead_code, reason = "诊断字段：README/后续阅读器统计用")]
    pub table_scroll: bool,
    /// 回退为源码的公式条数（诊断；`cache_stats` 不聚合，单条布局可查）。
    #[allow(dead_code, reason = "诊断字段：README/后续诊断面板用")]
    pub math_fallbacks: usize,
}

impl RichLayout {
    /// 粗估内存占用（缓存预算用；galley 按文本长 + 行数估算）。
    pub fn estimated_bytes(&self) -> usize {
        let mut bytes = 64 + self.blocks.len() * 128;
        for block in &self.blocks {
            bytes += block.estimated_bytes();
        }
        bytes
    }
}

/// 单个块的布局产物（`height` 为块自身高，不含 `gap_after`）。
#[derive(Debug)]
pub struct BlockLayout {
    /// 块高。
    pub height: f32,
    /// 左侧缩进（列表/引用嵌套累积）。
    pub indent: f32,
    /// 块绘制宽（不含缩进）。
    pub width: f32,
    /// 引用内（画左侧竖线、正文降级颜色）。
    pub quote: bool,
    /// 与下一个块的间距（末尾块为 0）。
    pub gap_after: f32,
    /// 列表项标记（项目符号/序号），画在 `indent - marker_width - 4` 处。
    pub marker: Option<Arc<Galley>>,
    /// 标记列宽。
    pub marker_width: f32,
    /// 块内容。
    pub kind: BlockKind,
}

impl BlockLayout {
    fn estimated_bytes(&self) -> usize {
        let mut bytes = 96;
        if let Some(marker) = &self.marker {
            bytes += marker.text().len() + marker.rows.len() * 48;
        }
        bytes + self.kind.estimated_bytes()
    }

    /// 该块的自然内容宽（含缩进）。
    fn right_edge(&self) -> f32 {
        self.indent + self.width
    }
}

/// 块内容类型。
#[derive(Debug)]
pub enum BlockKind {
    /// 段落/标题/列表项文本。
    Text(TextBlock),
    /// 水平分隔线。
    Rule,
    /// 代码块（等宽占位 + 语言标签 + 复制）。
    Code(CodeBlockLayout),
    /// GFM 表格。
    Table(TableLayout),
    /// 公式（矢量绘制或源码回退）。
    Math(MathBlockLayout),
}

impl BlockKind {
    fn estimated_bytes(&self) -> usize {
        match self {
            Self::Text(text) => {
                48 + text.galley.text().len()
                    + text.galley.rows.len() * 48
                    + text.inline_math.iter().map(|_| 512).sum::<usize>()
            }
            Self::Rule => 8,
            Self::Code(code) => {
                48 + code.text.len()
                    + code.galley.text().len()
                    + code.galley.rows.len() * 48
                    + code.lang.as_ref().map_or(0, String::len)
            }
            Self::Table(table) => {
                let rows: usize = table
                    .rows
                    .iter()
                    .map(|row| {
                        48 + row
                            .cells
                            .iter()
                            .map(|cell| cell.galley.text().len() + 48)
                            .sum::<usize>()
                    })
                    .sum();
                48 + table.col_widths.len() * 8 + rows
            }
            Self::Math(math) => {
                128 + math.source.len()
                    + match &math.body {
                        MathBody::Layout { .. } => 1024,
                        MathBody::Source { galley, .. } => {
                            galley.text().len() + galley.rows.len() * 48
                        }
                    }
            }
        }
    }
}

/// 文本块（一个 galley + 行内公式回填点）。
#[derive(Debug)]
pub struct TextBlock {
    /// 段落 galley（多 section：粗/斜/删/码/链接/公式占位）。
    pub galley: Arc<Galley>,
    /// 行内公式：占位字符 index → 公式盒（绘制期回填）。
    pub inline_math: Vec<InlineMathItem>,
}

/// 行内公式回填点。
#[derive(Debug)]
pub struct InlineMathItem {
    /// 占位符首字符在 `galley.text()` 中的 char index。
    pub char_index: usize,
    /// 公式盒（`pod_math` 缓存产物，跨帧共享）。
    pub layout: Arc<pod_math::MathLayout>,
}

/// 代码块布局。
#[derive(Debug)]
pub struct CodeBlockLayout {
    /// 代码 galley（`no_max_width`，保留空白/换行）。
    pub galley: Arc<Galley>,
    /// 语言标签（围栏原文，可能为空）。
    pub lang: Option<String>,
    /// 原始代码文本（复制用）。
    pub text: String,
    /// 是否因 §11.4 上限截断。
    pub truncated: bool,
    /// 代码内容宽（含 padding；超气泡宽 → 横滚）。
    pub content_width: f32,
    /// 标题栏高。
    pub header_height: f32,
}

/// GFM 表格布局。
#[derive(Debug)]
pub struct TableLayout {
    /// 列宽。
    pub col_widths: Vec<f32>,
    /// 表格内容总宽（横滚时 > 可用宽）。
    pub total_width: f32,
    /// 表头行数。
    pub header_rows: usize,
    /// 行布局。
    pub rows: Vec<TableRowLayout>,
    /// 是否横向滚动（§4.1 第三步）。
    pub scrollable: bool,
}

/// 表格行布局。
#[derive(Debug)]
pub struct TableRowLayout {
    /// 行高。
    pub height: f32,
    /// 单元格（按列顺序；缺列已补空）。
    pub cells: Vec<TableTextCell>,
}

/// 表格单元格文本。
#[derive(Debug)]
pub struct TableTextCell {
    /// 相对表格左边缘的 x（含单元格内边距）。
    pub x: f32,
    /// 列宽。
    pub width: f32,
    /// 单行（截断）galley。
    pub galley: Arc<Galley>,
    /// 对齐方式（含数字启发式的最终结果）。
    pub align: Align,
}

/// 块级公式布局。
#[derive(Debug)]
pub struct MathBlockLayout {
    /// LaTeX 源码（复制/回退展示）。
    pub source: String,
    /// 公式盒或源码回退。
    pub body: MathBody,
}

/// 公式内容。
#[derive(Debug)]
pub enum MathBody {
    /// 矢量绘制（`pod_math::paint`）。
    Layout {
        /// 公式盒。
        layout: Arc<pod_math::MathLayout>,
        /// 盒宽。
        width: f32,
        /// 盒高（ascent + descent）。
        height: f32,
    },
    /// 整条回退源码（§9.5）。
    Source {
        /// 源码等宽排版。
        galley: Arc<Galley>,
        /// 回退原因（tooltip/诊断）。
        #[allow(dead_code, reason = "诊断字段：tooltip/后续阅读器用")]
        reason: &'static str,
    },
}

/// 布局上下文（一帧内的只读参数）。
pub struct LayoutCtx<'a> {
    /// 排版器（`ctx.fonts_mut` 的入口）。
    pub painter: &'a egui::Painter,
    /// 主题 token。
    pub theme: &'a ThemeTokens,
    /// 字号缩放（`font_scale.as_ratio()`）。
    pub font_scale: f32,
    /// 块内容可用宽（已扣除气泡 padding/头像）。
    pub content_width: f32,
}

impl LayoutCtx<'_> {
    fn body_size(&self) -> f32 {
        self.theme.sizes.font_size_body * self.font_scale
    }

    fn line_height(&self) -> f32 {
        self.theme.sizes.line_height_body * self.font_scale
    }

    fn body_font(&self) -> FontId {
        FontId::new(self.body_size(), self.theme.sizes.body_family.family())
    }

    fn mono_font(&self, size: f32) -> FontId {
        FontId::new(size, self.theme.sizes.mono_family.family())
    }

    /// 可用内容宽（减去缩进，至少 1px）。
    fn width_from(&self, indent: f32) -> f32 {
        (self.content_width - indent).max(1.0)
    }
}

/// 整条消息测量入口（解析产物 → 布局；纯测量，可单测）。
#[must_use]
pub fn measure_model(ctx: &LayoutCtx<'_>, model: &BlockModel) -> RichLayout {
    let mut blocks = Vec::new();
    if !model.is_empty() {
        measure_blocks_into(
            ctx,
            &model.blocks,
            0.0,
            false,
            ctx.theme.sizes.block_gap,
            &mut blocks,
        );
        if model.truncated {
            blocks.extend(note_block(ctx, 0.0, false, "内容超出显示上限，已截断"));
        }
    }
    finalize(blocks, ctx.content_width)
}

fn finalize(mut blocks: Vec<BlockLayout>, content_width: f32) -> RichLayout {
    if let Some(last) = blocks.last_mut() {
        last.gap_after = 0.0;
    }
    let height = blocks
        .iter()
        .map(|block| block.height + block.gap_after)
        .sum::<f32>()
        .max(0.0);
    let mut natural_width: f32 = 0.0;
    let mut has_block_level = false;
    let mut table_scroll = false;
    let mut math_fallbacks = 0usize;
    for block in &blocks {
        natural_width = natural_width.max(block.right_edge());
        match &block.kind {
            BlockKind::Text(_) => {}
            BlockKind::Rule => {}
            BlockKind::Code(_) => has_block_level = true,
            BlockKind::Math(math) => {
                has_block_level = true;
                if matches!(math.body, MathBody::Source { .. }) {
                    math_fallbacks += 1;
                }
            }
            BlockKind::Table(table) => {
                has_block_level = true;
                table_scroll |= table.scrollable;
            }
        }
    }
    RichLayout {
        blocks,
        height,
        content_width: natural_width.clamp(1.0, content_width.max(1.0)),
        has_block_level,
        table_scroll,
        math_fallbacks,
    }
}

/// 单块测量入口（供阅读器/后续附件区复用；返回该块展开后的布局序列，列表会展开为多项）。
///
/// `ctx.content_width` 为该块可用宽（引用/列表缩进由 `indent` 叠加）；纯测量、无 IO、
/// 可单测。消息级入口见 [`measure_model`]。
#[must_use]
pub fn measure_block(
    ctx: &LayoutCtx<'_>,
    block: &Block,
    indent: f32,
    quote: bool,
) -> Vec<BlockLayout> {
    match block {
        Block::Paragraph(runs) => vec![text_block(ctx, runs, None, indent, quote)],
        Block::Heading { level, runs } => {
            vec![text_block(ctx, runs, Some(*level), indent, quote)]
        }
        Block::Rule => {
            let available = ctx.width_from(indent);
            vec![BlockLayout {
                // 水平线高 = 线宽 token（原硬编码 1.0）。
                height: ctx.theme.sizes.line_width,
                indent,
                width: available,
                quote,
                gap_after: 0.0,
                marker: None,
                marker_width: 0.0,
                kind: BlockKind::Rule,
            }]
        }
        Block::Code {
            text,
            lang,
            truncated,
        } => vec![code_block(
            ctx,
            text,
            lang.as_deref(),
            *truncated,
            indent,
            quote,
        )],
        Block::Table { aligns, rows, .. } => vec![table_block(ctx, aligns, rows, indent, quote)],
        Block::Math { latex, display } => {
            vec![math_block(ctx, latex, *display, indent, quote)]
        }
        Block::List {
            ordered,
            start,
            items,
        } => measure_list(ctx, *ordered, *start, items, indent, quote),
        Block::Quote(inner) => {
            let mut out = Vec::new();
            measure_blocks_into(
                ctx,
                inner,
                indent + ctx.theme.sizes.quote_indent,
                true,
                ctx.theme.sizes.block_gap,
                &mut out,
            );
            for block in &mut out {
                block.quote = true;
            }
            out
        }
    }
}

fn measure_blocks_into(
    ctx: &LayoutCtx<'_>,
    blocks: &[Block],
    indent: f32,
    quote: bool,
    gap: f32,
    out: &mut Vec<BlockLayout>,
) {
    let count = blocks.len();
    for (index, block) in blocks.iter().enumerate() {
        let mut layouts = measure_block(ctx, block, indent, quote);
        let is_last = index + 1 == count;
        if let Some(last) = layouts.last_mut() {
            last.gap_after = if is_last { 0.0 } else { gap };
        }
        out.extend(layouts);
    }
}

fn note_block(ctx: &LayoutCtx<'_>, indent: f32, quote: bool, text: &str) -> Vec<BlockLayout> {
    let runs = vec![Run::plain(text)];
    vec![text_block(ctx, &runs, None, indent, quote)]
}

fn heading_size(ctx: &LayoutCtx<'_>, level: u8) -> f32 {
    let index = usize::from(level.saturating_sub(1).min(5));
    ctx.theme.sizes.heading_levels[index]
}

fn text_block(
    ctx: &LayoutCtx<'_>,
    runs: &[Run],
    heading: Option<u8>,
    indent: f32,
    quote: bool,
) -> BlockLayout {
    let (font_size, line_height, base_color) = match heading {
        Some(level) => {
            let size = heading_size(ctx, level) * ctx.font_scale;
            (
                size,
                size * ctx.theme.sizes.heading_line_ratio,
                ctx.theme.colors.text,
            )
        }
        None => (
            ctx.body_size(),
            ctx.line_height(),
            if quote {
                ctx.theme.content.quote_text
            } else {
                ctx.theme.colors.bubble_them_text
            },
        ),
    };
    let bold_default = heading.is_some();
    let wrap = ctx.width_from(indent);
    let (galley, inline_math) = build_text_galley(
        ctx,
        runs,
        font_size,
        line_height,
        base_color,
        wrap,
        bold_default,
    );
    // 行尾公式的占位可能被「行尾空白不参与行宽」裁掉：按公式盒末端补足块宽。
    let mut width = galley.size().x;
    for item in &inline_math {
        let x = galley
            .pos_from_cursor(egui::text::CCursor::new(item.char_index))
            .left();
        width = width.max(x + item.layout.width);
    }
    let width = width.max(1.0);
    BlockLayout {
        height: galley.size().y.max(line_height),
        indent,
        width,
        quote,
        gap_after: 0.0,
        marker: None,
        marker_width: 0.0,
        kind: BlockKind::Text(TextBlock {
            galley,
            inline_math,
        }),
    }
}

/// 行内公式占位：等宽 NBSP 分段 + `background_margin.right` 预留宽度。
///
/// 不用 `extra_letter_spacing`：实测它在 section 首个 cluster 前也会生效（多出前导空隙，
/// 公式与前置文字之间出现空档）。这里每段放 1 个 NBSP + 右 margin（`i8` ≤ 127）累加到
/// 公式盒宽；NBSP 不可见，绘制期按占位字符起点回填矢量公式（§9.6）。
const PLACEHOLDER_MARGIN_MAX: f32 = 120.0;
/// 单条行内公式的占位段上限（防御：异常超大公式不至于撑爆 LayoutJob）。
const PLACEHOLDER_MAX_CHUNKS: usize = 16;

/// 文本排版：样式 run + 行内公式占位（§9.6）。
fn build_text_galley(
    ctx: &LayoutCtx<'_>,
    runs: &[Run],
    font_size: f32,
    line_height: f32,
    base_color: Color32,
    wrap_width: f32,
    bold_default: bool,
) -> (Arc<Galley>, Vec<InlineMathItem>) {
    let mut job = LayoutJob {
        wrap: TextWrapping::wrap_at_width(wrap_width),
        ..Default::default()
    };
    let mut inline_math = Vec::new();
    let mut char_index = 0usize;
    for run in runs {
        if run.is_math() {
            // 行内公式：先测量，成功则用 NBSP 占位精确预留宽度，失败整条回退源码。
            // 调色板来自主题 token（`math_palette()`；默认值 = `pod_math::Palette::DARK`，
            // 指纹不变 → 缓存行为与改造前一致）。
            let palette = ctx.theme.math_palette();
            match pod_math::measure_with_palette(
                &run.text,
                font_size,
                false,
                pod_math::ColorRole::Body,
                &palette,
            ) {
                Ok(layout) => {
                    let formula_width = layout.width.max(1.0);
                    let formula_height = layout.height().max(1.0);
                    let space_font = ctx.body_font();
                    let pair = ctx
                        .painter
                        .layout_no_wrap("\u{00A0}\u{00A0}".to_owned(), space_font, base_color)
                        .size()
                        .x;
                    let advance = (pair / 2.0).max(0.5);
                    let line = line_height.max(formula_height);
                    let mut remaining = (formula_width - advance).max(0.0);
                    let first = char_index;
                    let mut chunks = 0usize;
                    while chunks < PLACEHOLDER_MAX_CHUNKS {
                        let margin = remaining.min(PLACEHOLDER_MARGIN_MAX).round();
                        let mut format = TextFormat::simple(
                            FontId::new(font_size, ctx.theme.sizes.body_family.family()),
                            base_color,
                        );
                        format.line_height = Some(line);
                        let mut background_margin = Margin::ZERO;
                        background_margin.right = margin as i8;
                        format.background_margin = background_margin;
                        let start = job.text.len();
                        job.text.push('\u{00A0}');
                        job.sections.push(LayoutSection::new(
                            ByteIndex(start)..ByteIndex(job.text.len()),
                            format,
                        ));
                        char_index += 1;
                        chunks += 1;
                        remaining -= margin;
                        if remaining <= 0.5 {
                            break;
                        }
                    }
                    inline_math.push(InlineMathItem {
                        char_index: first,
                        layout,
                    });
                }
                Err(_) => {
                    // §9.5：整条公式回退等宽源码（不显示 `$` 定界符）。
                    let mut style = run.style;
                    style.code = true;
                    let format = run_format(
                        ctx,
                        &Run {
                            text: String::new(),
                            style,
                            link: None,
                            math: None,
                        },
                        font_size,
                        line_height,
                        ctx.theme.colors.muted,
                        false,
                    );
                    let start = job.text.len();
                    job.text.push_str(&run.text);
                    job.sections.push(LayoutSection::new(
                        ByteIndex(start)..ByteIndex(job.text.len()),
                        format,
                    ));
                    char_index += run.text.chars().count();
                }
            }
            continue;
        }
        let format = run_format(ctx, run, font_size, line_height, base_color, bold_default);
        let start = job.text.len();
        job.text.push_str(&run.text);
        job.sections.push(LayoutSection::new(
            ByteIndex(start)..ByteIndex(job.text.len()),
            format,
        ));
        char_index += run.text.chars().count();
    }
    // 空 job 至少给一个 section，避免 egui 断言（sections 覆盖 text 的不变量）。
    if job.sections.is_empty() {
        let format = TextFormat::simple(
            FontId::new(font_size, ctx.theme.sizes.body_family.family()),
            base_color,
        );
        job.sections
            .push(LayoutSection::new(ByteIndex(0)..ByteIndex(0), format));
    }
    (ctx.painter.layout_job(job), inline_math)
}

fn run_format(
    ctx: &LayoutCtx<'_>,
    run: &Run,
    font_size: f32,
    line_height: f32,
    base_color: Color32,
    bold_default: bool,
) -> TextFormat {
    let colors = ctx.theme.colors;
    let content = ctx.theme.content;
    let sizes = ctx.theme.sizes;
    let style: RunStyle = run.style;
    let bold = style.bold || bold_default;
    let mut format = TextFormat {
        font_id: FontId::new(font_size, sizes.body_family.family()),
        color: if bold { colors.text } else { base_color },
        line_height: Some(line_height),
        ..Default::default()
    };
    if style.italic {
        format.italics = true;
    }
    if style.strike {
        format.strikethrough = egui::Stroke::new(sizes.line_width, colors.muted);
    }
    if style.code {
        format.font_id = ctx.mono_font(sizes.inline_code_px * ctx.font_scale);
        format.color = content.inline_code_text;
        format.background = content.inline_code_bg;
        format.background_margin =
            Margin::symmetric(sizes.inline_code_pad_x as i8, sizes.inline_code_pad_y as i8);
        format.background_corner_radius = egui::CornerRadius::same(sizes.radius_xs as u8);
    }
    if style.link && run.link.is_some() {
        format.color = colors.link;
        format.underline = egui::Stroke::new(sizes.line_width, colors.link);
    }
    format
}

fn code_block(
    ctx: &LayoutCtx<'_>,
    text: &str,
    lang: Option<&str>,
    truncated: bool,
    indent: f32,
    quote: bool,
) -> BlockLayout {
    let content = ctx.theme.content;
    let sizes = ctx.theme.sizes;
    let mono_size = sizes.code_px * ctx.font_scale;
    let mono_line = (sizes.code_line_px * ctx.font_scale).max(1.0);
    let mut job = LayoutJob {
        wrap: TextWrapping::no_max_width(),
        ..Default::default()
    };
    let mut format = TextFormat::simple(ctx.mono_font(mono_size), content.code_text);
    format.line_height = Some(mono_line);
    let mut source = text.to_owned();
    if source.is_empty() {
        source.push(' ');
    }
    job.text.push_str(&source);
    job.sections.push(LayoutSection::new(
        ByteIndex(0)..ByteIndex(job.text.len()),
        format,
    ));
    let galley = ctx.painter.layout_job(job);
    let code_height = galley.size().y.max(mono_line);
    let available = ctx.width_from(indent);
    BlockLayout {
        height: sizes.code_padding * 2.0 + sizes.code_header + code_height,
        indent,
        width: available,
        quote,
        gap_after: 0.0,
        marker: None,
        marker_width: 0.0,
        kind: BlockKind::Code(CodeBlockLayout {
            content_width: galley.size().x.max(1.0) + sizes.code_padding * 2.0,
            galley,
            lang: lang.map(str::to_owned),
            text: text.to_owned(),
            truncated,
            header_height: sizes.code_header,
        }),
    }
}

fn math_block(
    ctx: &LayoutCtx<'_>,
    latex: &str,
    display: bool,
    indent: f32,
    quote: bool,
) -> BlockLayout {
    let available = ctx.width_from(indent);
    // 公式调色板来自主题 token（`math_palette()`）；默认值 = `pod_math::Palette::DARK`，
    // 指纹与改造前一致（缓存键不变），后续主题换色只需改 token。
    let palette = ctx.theme.math_palette();
    let result = if display {
        pod_math::measure_with_palette(
            latex,
            ctx.body_size(),
            true,
            pod_math::ColorRole::Body,
            &palette,
        )
    } else {
        pod_math::measure_with_palette(
            latex,
            ctx.body_size(),
            false,
            pod_math::ColorRole::Body,
            &palette,
        )
    };
    let (body, width, height) = match result {
        Ok(layout) => {
            let width = layout.width.max(1.0);
            let height = layout.height().max(1.0);
            if width > available {
                // §9.6：超可用宽不横滚；整条回退源码（不做 90% 缩放，README 记录）。
                let (galley, galley_height) = source_galley(ctx, latex, available);
                (
                    MathBody::Source {
                        galley,
                        reason: "公式过宽",
                    },
                    available,
                    galley_height,
                )
            } else {
                (
                    MathBody::Layout {
                        layout,
                        width,
                        height,
                    },
                    width,
                    height,
                )
            }
        }
        Err(_) => {
            let (galley, galley_height) = source_galley(ctx, latex, available);
            (
                MathBody::Source {
                    galley,
                    reason: "公式不支持",
                },
                available,
                galley_height,
            )
        }
    };
    BlockLayout {
        height: height + ctx.theme.sizes.math_padding_y * 2.0,
        indent,
        width,
        quote,
        gap_after: 0.0,
        marker: None,
        marker_width: 0.0,
        kind: BlockKind::Math(MathBlockLayout {
            source: latex.to_owned(),
            body,
        }),
    }
}

fn source_galley(ctx: &LayoutCtx<'_>, latex: &str, available: f32) -> (Arc<Galley>, f32) {
    let colors = ctx.theme.colors;
    let sizes = ctx.theme.sizes;
    let mono_size = sizes.formula_fallback_px * ctx.font_scale;
    let mono_line = sizes.formula_fallback_line * ctx.font_scale;
    let mut job = LayoutJob {
        wrap: TextWrapping::wrap_at_width(available.max(1.0)),
        ..Default::default()
    };
    let mut format = TextFormat::simple(ctx.mono_font(mono_size), colors.muted);
    format.line_height = Some(mono_line);
    job.text.push_str(latex);
    job.sections.push(LayoutSection::new(
        ByteIndex(0)..ByteIndex(job.text.len()),
        format,
    ));
    let galley = ctx.painter.layout_job(job);
    let height = galley.size().y.max(mono_line);
    (galley, height)
}

fn measure_list(
    ctx: &LayoutCtx<'_>,
    ordered: bool,
    start: u64,
    items: &[Vec<Block>],
    indent: f32,
    quote: bool,
) -> Vec<BlockLayout> {
    let mut out = Vec::new();
    if items.is_empty() {
        return out;
    }
    let sizes = ctx.theme.sizes;
    let marker_font = FontId::new(ctx.body_size(), sizes.body_family.family());
    let color = if quote {
        ctx.theme.content.quote_text
    } else {
        ctx.theme.colors.bubble_them_text
    };
    let marker_galleys: Vec<Arc<Galley>> = items
        .iter()
        .enumerate()
        .map(|(index, _)| {
            let label = if ordered {
                format!("{}.", start.saturating_add(index as u64))
            } else {
                "•".to_owned()
            };
            ctx.painter
                .layout_no_wrap(label, marker_font.clone(), color)
        })
        .collect();
    let marker_width = marker_galleys
        .iter()
        .map(|galley| galley.size().x)
        .fold(0.0f32, f32::max)
        .max(sizes.space_xs);
    for (index, item) in items.iter().enumerate() {
        let item_indent = indent + sizes.list_indent + marker_width + sizes.list_marker_gap;
        let mut item_layouts = Vec::new();
        measure_blocks_into(
            ctx,
            item,
            item_indent,
            quote,
            sizes.block_gap,
            &mut item_layouts,
        );
        if let Some(first) = item_layouts.first_mut() {
            first.marker = Some(marker_galleys[index].clone());
            first.marker_width = marker_width;
        }
        if let Some(last) = item_layouts.last_mut() {
            last.gap_after = if index + 1 < items.len() {
                sizes.list_item_gap
            } else {
                0.0
            };
        }
        out.extend(item_layouts);
    }
    out
}

fn table_block(
    ctx: &LayoutCtx<'_>,
    aligns: &[Align],
    rows: &[super::parse::TableRow],
    indent: f32,
    quote: bool,
) -> BlockLayout {
    let content = ctx.theme.content;
    let sizes = ctx.theme.sizes;
    let available = ctx.width_from(indent);
    let columns = aligns.len().max(1);
    let mut widths = vec![0.0f32; columns];
    let body_font = ctx.body_font();
    let line_height = ctx.line_height();
    let cell_text: Vec<Vec<String>> = rows
        .iter()
        .map(|row| {
            (0..columns)
                .map(|column| {
                    row.cells
                        .get(column)
                        .map_or_else(String::new, |runs| cell_plain_text(runs))
                })
                .collect()
        })
        .collect();
    // 第一步：自然宽 = 单元格单行文本宽 + 2×padding，夹到 [table.min_col, table.max_natural_col]。
    for row in &cell_text {
        for (column, text) in row.iter().enumerate() {
            let galley = ctx.painter.layout_no_wrap(
                text.clone(),
                body_font.clone(),
                content.table_cell_text,
            );
            let natural = galley.size().x + sizes.table_cell_pad_x * 2.0;
            let min_col = if column == 0 {
                sizes.table_min_col_first
            } else {
                sizes.table_min_col
            };
            let clamped = natural.clamp(min_col, sizes.table_max_natural_col);
            widths[column] = widths[column].max(clamped);
        }
    }
    for width in &mut widths {
        if *width <= 0.0 {
            *width = sizes.table_min_col;
        }
    }
    // 第二步：按比例压缩（每列不低于 min_col）；第三步：仍超 → 横向滚动。
    let natural_sum: f32 = widths.iter().sum();
    let min_sum: f32 = widths
        .iter()
        .enumerate()
        .map(|(index, _)| {
            if index == 0 {
                sizes.table_min_col_first
            } else {
                sizes.table_min_col
            }
        })
        .sum();
    let mut scrollable = false;
    if natural_sum > available {
        if min_sum > available {
            scrollable = true;
        } else {
            let scale = available / natural_sum;
            for (index, width) in widths.iter_mut().enumerate() {
                let min_col = if index == 0 {
                    sizes.table_min_col_first
                } else {
                    sizes.table_min_col
                };
                *width = (*width * scale).max(min_col);
            }
            let compressed: f32 = widths.iter().sum();
            if compressed > available {
                scrollable = true;
            }
        }
    }
    let total_width: f32 = widths.iter().sum();
    // 行高与单元格 galley（单行 + 尾部省略号，§4.2）。
    let mut table_rows = Vec::with_capacity(rows.len());
    let mut header_rows = 0usize;
    for (row_index, row) in rows.iter().enumerate() {
        let header = row.header;
        if header && row_index == header_rows {
            header_rows += 1;
        }
        let mut cells = Vec::with_capacity(columns);
        let mut x = 0.0f32;
        let mut max_height = line_height;
        for column in 0..columns {
            let cell_width = widths[column];
            let runs = row.cells.get(column).cloned().unwrap_or_default();
            let (galley, cell_align) = cell_galley(
                ctx,
                &runs,
                cell_width - sizes.table_cell_pad_x * 2.0,
                header,
                aligns.get(column).copied().unwrap_or(Align::None),
                &cell_text[row_index][column],
            );
            max_height = max_height.max(galley.size().y);
            cells.push(TableTextCell {
                x: x + sizes.table_cell_pad_x,
                width: cell_width,
                galley,
                align: cell_align,
            });
            x += cell_width;
        }
        table_rows.push(TableRowLayout {
            height: max_height
                + sizes.table_cell_pad_y * 2.0
                + if header {
                    sizes.table_header_border
                } else {
                    0.0
                },
            cells,
        });
    }
    let height: f32 = table_rows.iter().map(|row| row.height).sum();
    let drawn_width = if scrollable {
        available
    } else {
        total_width.min(available)
    };
    BlockLayout {
        height: height.max(line_height),
        indent,
        width: drawn_width.max(1.0),
        quote,
        gap_after: 0.0,
        marker: None,
        marker_width: 0.0,
        kind: BlockKind::Table(TableLayout {
            col_widths: widths,
            total_width,
            header_rows,
            rows: table_rows,
            scrollable,
        }),
    }
}

fn cell_plain_text(runs: &[Run]) -> String {
    runs.iter()
        .map(|run| run.text.as_str())
        .collect::<String>()
        .replace('\n', " ")
}

/// 单元格数字启发式：纯数字/货币/百分比/时长 → 右对齐（§4.1）。
fn looks_numeric(text: &str) -> bool {
    let text = text.trim();
    if text.is_empty() {
        return false;
    }
    let mut has_digit = false;
    for chr in text.chars() {
        if chr.is_ascii_digit() {
            has_digit = true;
        } else if !matches!(
            chr,
            '-' | '+' | '.' | ',' | '%' | ':' | '$' | '¥' | '€' | ' '
        ) {
            return false;
        }
    }
    has_digit
}

fn cell_galley(
    ctx: &LayoutCtx<'_>,
    runs: &[Run],
    max_width: f32,
    header: bool,
    align: Align,
    plain: &str,
) -> (Arc<Galley>, Align) {
    let colors = ctx.theme.colors;
    let content = ctx.theme.content;
    let sizes = ctx.theme.sizes;
    let size = ctx.body_size();
    let mut job = LayoutJob {
        wrap: TextWrapping::truncate_at_width(max_width.max(8.0)),
        ..Default::default()
    };
    // 对齐由渲染层按实际 galley 宽计算（截断后 galley 宽可能小于列宽）。
    let effective_align = match align {
        Align::None => {
            if looks_numeric(plain) {
                Align::Right
            } else {
                Align::Left
            }
        }
        other => other,
    };
    if runs.is_empty() {
        let format = TextFormat::simple(ctx.body_font(), content.table_cell_text);
        job.sections
            .push(LayoutSection::new(ByteIndex(0)..ByteIndex(0), format));
        return (ctx.painter.layout_job(job), effective_align);
    }
    // 单元格内容约束（§4.3）：允许行内码/粗斜体/链接；公式渲染为源码。
    for run in runs {
        let mut format = run_format(
            ctx,
            run,
            size,
            ctx.line_height(),
            content.table_cell_text,
            header,
        );
        if run.is_math() {
            // 单元格内公式按源码降级（§4.3 允许，但本版不高亮/不画矢量）。
            format.font_id = ctx.mono_font(sizes.table_math_px * ctx.font_scale);
            format.color = colors.muted;
            format.italics = true;
        }
        let start = job.text.len();
        job.text.push_str(&run.text);
        job.sections.push(LayoutSection::new(
            ByteIndex(start)..ByteIndex(job.text.len()),
            format,
        ));
    }
    (ctx.painter.layout_job(job), effective_align)
}

#[cfg(test)]
mod tests {
    use eframe::egui;

    use super::*;
    use crate::theme::ThemeTokens;
    use crate::ui::rich::parse::parse_markdown;

    fn theme() -> ThemeTokens {
        ThemeTokens::dark()
    }

    fn with_ctx<R>(content_width: f32, mut run: impl FnMut(&LayoutCtx<'_>) -> R) -> R {
        let ctx = egui::Context::default();
        let mut result = None;
        let output = ctx.run_ui(egui::RawInput::default(), |ui| {
            let theme = theme();
            let painter = ui.painter();
            let layout_ctx = LayoutCtx {
                painter,
                theme: &theme,
                font_scale: 1.0,
                content_width,
            };
            result = Some(run(&layout_ctx));
        });
        output.drop_without_applying_deltas();
        result.expect("闭包应执行")
    }

    #[test]
    fn measures_paragraph_and_heading_heights() {
        with_ctx(320.0, |ctx| {
            let model = parse_markdown("# 标题\n\n正文段落，会自动换行。\n");
            let layout = measure_model(ctx, &model);
            assert_eq!(layout.blocks.len(), 2);
            assert!(layout.height > 0.0);
            assert!(layout.blocks[0].height > layout.blocks[1].height / 2.0);
        });
    }

    #[test]
    fn table_column_widths_compress_and_scroll() {
        let model = parse_markdown(
            "| 名称 | 数量 | 说明 |\n|---|---:|---|\n| 项 | 3 | 很长很长的一段说明文字 |\n",
        );
        // 宽：按自然宽分配（左对齐不撑满）。
        with_ctx(1200.0, |ctx| {
            let layout = measure_model(ctx, &model);
            let BlockKind::Table(table) = &layout.blocks[0].kind else {
                panic!("应为表格");
            };
            assert!(!table.scrollable);
            assert!(table.total_width <= 1200.0);
            assert_eq!(table.col_widths.len(), 3);
            assert!(table.col_widths[0] >= 96.0);
        });
        // 窄：压缩后仍不足 → 横向滚动，且每列不低于最小宽。
        with_ctx(160.0, |ctx| {
            let layout = measure_model(ctx, &model);
            let BlockKind::Table(table) = &layout.blocks[0].kind else {
                panic!("应为表格");
            };
            assert!(table.scrollable, "窄宽应进入横向滚动：{table:?}");
            assert!(table.total_width > 160.0);
            assert!(table.col_widths[0] >= 96.0);
            assert!(table.col_widths[1] >= 72.0);
            assert!(table.header_rows >= 1);
        });
    }

    #[test]
    fn math_falls_back_to_source_when_unsupported() {
        with_ctx(320.0, |ctx| {
            let model = parse_markdown("$$\\notacommand{x}$$\n\n$$\\definitelynotacommand{y}$$\n");
            let layout = measure_model(ctx, &model);
            assert_eq!(layout.math_fallbacks, 2, "未知命令都应整条回退");
            for block in &layout.blocks {
                let BlockKind::Math(math) = &block.kind else {
                    panic!("应为公式块");
                };
                assert!(matches!(math.body, MathBody::Source { .. }));
            }
        });
    }

    #[test]
    fn cjk_text_formula_is_layouted_with_overlay() {
        // pod-math 的 CJK overlay 方案：`\text{中文}` 不再报错，由渲染层补画 overlay。
        with_ctx(400.0, |ctx| {
            let model = parse_markdown("$$\\text{中文}$$\n");
            let layout = measure_model(ctx, &model);
            assert_eq!(layout.math_fallbacks, 0, "CJK 公式应布局成功");
            let BlockKind::Math(math) = &layout.blocks[0].kind else {
                panic!("应为公式块");
            };
            assert!(matches!(math.body, MathBody::Layout { .. }));
        });
    }

    #[test]
    fn math_layout_is_used_for_supported_formula() {
        with_ctx(400.0, |ctx| {
            let model = parse_markdown("$$\\frac{a}{b}+x^2$$\n");
            let layout = measure_model(ctx, &model);
            let BlockKind::Math(math) = &layout.blocks[0].kind else {
                panic!("应为公式块");
            };
            let MathBody::Layout { width, height, .. } = &math.body else {
                panic!("应成功布局公式：{:?}", math.body);
            };
            assert!(*width > 1.0 && *height > 1.0);
            assert!(layout.math_fallbacks == 0);
        });
    }

    #[test]
    fn inline_math_reserves_width_in_paragraph() {
        with_ctx(400.0, |ctx| {
            let model = parse_markdown("质能方程 $E=mc^2$ 很经典。\n");
            let layout = measure_model(ctx, &model);
            let BlockKind::Text(text) = &layout.blocks[0].kind else {
                panic!("应为文本块");
            };
            assert_eq!(text.inline_math.len(), 1);
            assert!(
                text.galley.text().contains('\u{00A0}'),
                "行内公式应有占位字符"
            );
            assert!(
                text.galley.size().y >= ctx.line_height(),
                "行高应覆盖公式行高"
            );
            // 占位宽度 ≈ 公式盒宽：用「去掉公式的同文本」对比差分。
            let formula_width = text.inline_math[0].layout.width;
            let plain_model = parse_markdown("质能方程  很经典。\n");
            let plain_layout = measure_model(ctx, &plain_model);
            let BlockKind::Text(plain) = &plain_layout.blocks[0].kind else {
                panic!("应为文本块");
            };
            let reserved = text.galley.size().x - plain.galley.size().x;
            assert!(
                (reserved - formula_width).abs() <= 3.0,
                "占位宽 {reserved} 应≈公式宽 {formula_width}"
            );
        });
    }

    #[test]
    fn nested_list_indents_and_markers() {
        with_ctx(400.0, |ctx| {
            let model = parse_markdown("- 一\n  - 一一\n- 二\n");
            let layout = measure_model(ctx, &model);
            let markers: Vec<f32> = layout
                .blocks
                .iter()
                .filter_map(|block| block.marker.as_ref().map(|_| block.indent))
                .collect();
            assert_eq!(markers.len(), 3, "三个列表项都有标记：{markers:?}");
            assert!(markers[1] > markers[0], "嵌套项缩进更大");
        });
    }

    #[test]
    fn code_block_keeps_long_lines_unwrapped() {
        with_ctx(200.0, |ctx| {
            let long = "x".repeat(400);
            let model = parse_markdown(&format!("```rust\n{long}\n```\n"));
            let layout = measure_model(ctx, &model);
            let BlockKind::Code(code) = &layout.blocks[0].kind else {
                panic!("应为代码块");
            };
            assert!(
                code.content_width > 200.0,
                "长行不换行：{}",
                code.content_width
            );
            assert_eq!(code.lang.as_deref(), Some("rust"));
        });
    }

    /// 标题字号来自 `theme.sizes.heading_levels`（原 `HEADING_SIZES` 硬编码已 token 化）。
    #[test]
    fn heading_sizes_come_from_theme_tokens() {
        let mut theme = theme();
        theme.sizes.heading_levels = [40.0, 20.0, 18.0, 17.0, 16.0, 16.0];
        let ctx = egui::Context::default();
        let output = ctx.run_ui(egui::RawInput::default(), |ui| {
            let painter = ui.painter();
            let layout_ctx = LayoutCtx {
                painter,
                theme: &theme,
                font_scale: 1.0,
                content_width: 320.0,
            };
            let model = parse_markdown("# 标题\n");
            let layout = measure_model(&layout_ctx, &model);
            let BlockKind::Text(text) = &layout.blocks[0].kind else {
                panic!("应为文本块");
            };
            let format = &text.galley.job.sections[0].format;
            assert!(
                (format.font_id.size - 40.0).abs() <= 1e-3,
                "h1 字号应取自 heading_levels，实际 {}",
                format.font_id.size
            );
            // 标题行高 = 字号 × heading_line_ratio（token）。
            assert!(
                (layout.blocks[0].height - 40.0 * theme.sizes.heading_line_ratio).abs() <= 1.0,
                "标题行高应按 heading_line_ratio 派生：{}",
                layout.blocks[0].height
            );
        });
        output.drop_without_applying_deltas();
    }

    /// 行内代码的字体/底色/内边距/圆角来自 `theme.content` + `theme.sizes` token。
    #[test]
    fn inline_code_uses_content_and_size_tokens() {
        with_ctx(320.0, |ctx| {
            let model = parse_markdown("前文 `let x = 1;` 后文\n");
            let layout = measure_model(ctx, &model);
            let BlockKind::Text(text) = &layout.blocks[0].kind else {
                panic!("应为文本块");
            };
            let formats: Vec<&egui::TextFormat> = text
                .galley
                .job
                .sections
                .iter()
                .map(|section| &section.format)
                .collect();
            let code = formats
                .iter()
                .find(|format| format.background == ctx.theme.content.inline_code_bg)
                .expect("行内代码 section 应使用 content.inline_code_bg");
            let sizes = ctx.theme.sizes;
            assert_eq!(code.color, ctx.theme.content.inline_code_text);
            assert!(
                (code.font_id.size - sizes.inline_code_px).abs() <= 1e-3,
                "行内代码字号应取 inline_code_px：{}",
                code.font_id.size
            );
            assert_eq!(
                code.background_margin,
                Margin::symmetric(sizes.inline_code_pad_x as i8, sizes.inline_code_pad_y as i8)
            );
            assert_eq!(
                code.background_corner_radius,
                egui::CornerRadius::same(sizes.radius_xs as u8)
            );
        });
    }

    /// 公式调色板来自 `theme.math_palette()`（与 `pod_math::Palette` 同源）：
    /// 默认指纹 = `Palette::DARK`（观感/缓存行为不变），换色只改调色板指纹、不改公式几何。
    #[test]
    fn math_uses_theme_palette() {
        let default_theme = theme();
        assert_eq!(default_theme.math_palette(), pod_math::Palette::DARK);
        let mut recolored = theme();
        recolored.content.formula.body = egui::Color32::RED;
        assert_ne!(
            recolored.math_palette().fingerprint(),
            pod_math::Palette::DARK.fingerprint(),
            "换色后调色板指纹应变（公式缓存 key 变）"
        );
        let default_height = math_display_height(&default_theme);
        let recolored_height = math_display_height(&recolored);
        assert!(
            (default_height - recolored_height).abs() <= 1e-6,
            "换色不应改变公式几何：{default_height} vs {recolored_height}"
        );
    }

    fn math_display_height(theme: &ThemeTokens) -> f32 {
        let ctx = egui::Context::default();
        let mut height = -1.0;
        let output = ctx.run_ui(egui::RawInput::default(), |ui| {
            let painter = ui.painter();
            let layout_ctx = LayoutCtx {
                painter,
                theme,
                font_scale: 1.0,
                content_width: 400.0,
            };
            let model = parse_markdown("$$\\frac{a}{b}+x^2$$\n");
            let layout = measure_model(&layout_ctx, &model);
            let BlockKind::Math(math) = &layout.blocks[0].kind else {
                panic!("应为公式块");
            };
            assert!(matches!(math.body, MathBody::Layout { .. }));
            height = layout.blocks[0].height;
        });
        output.drop_without_applying_deltas();
        height
    }

    /// 块间距/列表缩进/引用缩进来自 `theme.sizes` token（原 layout.rs 常量已 token 化）。
    #[test]
    fn block_gaps_and_indents_come_from_theme_tokens() {
        let mut theme = theme();
        theme.sizes.block_gap = 20.0;
        theme.sizes.list_indent = 30.0;
        theme.sizes.quote_indent = 18.0;
        let ctx = egui::Context::default();
        let output = ctx.run_ui(egui::RawInput::default(), |ui| {
            let painter = ui.painter();
            let layout_ctx = LayoutCtx {
                painter,
                theme: &theme,
                font_scale: 1.0,
                content_width: 320.0,
            };
            let model = parse_markdown("第一段\n\n第二段\n\n- 列表项\n");
            let layout = measure_model(&layout_ctx, &model);
            let text_blocks: Vec<&BlockLayout> = layout
                .blocks
                .iter()
                .filter(|block| matches!(block.kind, BlockKind::Text(_)))
                .collect();
            assert_eq!(text_blocks.len(), 3);
            assert!(
                (text_blocks[0].gap_after - theme.sizes.block_gap).abs() <= 1e-6,
                "块间距应取 block_gap：{}",
                text_blocks[0].gap_after
            );
            assert!(
                (text_blocks[2].indent
                    - theme.sizes.list_indent
                    - text_blocks[2].marker_width
                    - theme.sizes.list_marker_gap)
                    .abs()
                    <= 1e-3,
                "列表缩进应取 list_indent/marker_gap：{}",
                text_blocks[2].indent
            );
            let quote_model = parse_markdown("> 引用内容\n");
            let quote_layout = measure_model(&layout_ctx, &quote_model);
            assert!(
                (quote_layout.blocks[0].indent - theme.sizes.quote_indent).abs() <= 1e-6,
                "引用缩进应取 quote_indent：{}",
                quote_layout.blocks[0].indent
            );
        });
        output.drop_without_applying_deltas();
    }
}
