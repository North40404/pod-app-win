//! Markdown → 块模型（U3 解析层 · `desktop/03` §3.1/§3.2/§11）。
//!
//! 解析层与布局层严格分离（U3-D1）：本文件产出**纯数据** [`Block`]（无字体/像素信息），
//! 布局层（[`super::layout`]）再按宽度/字号生成 galley。Markdown 用 `pulldown-cmark`
//! （CommonMark + GFM 表格 + 删除线 + `ENABLE_MATH`），不手写解析器（U3-D2）。
//!
//! 安全边界（`desktop/03` §11）：
//! - HTML（块级/行内）一律按**纯文本**进入块模型，不解析属性、不建节点（§11.1）；
//! - Markdown 图片语法不支持（U3-D6）：`![alt](url)` 只保留 alt 文本，不产生出站请求；
//! - 链接只放行 `http`/`https`/`mailto`，其它 scheme 按纯文本降级（§11.2）；
//! - 资源上限（§11.4）：代码块 / 表格 / 嵌套 / 块数超限一律截断降级，**不 panic**。
//!
//! 测试：GFM 表格、嵌套列表、代码围栏、行内样式、公式提取、坏输入不 panic。

use pulldown_cmark::{CodeBlockKind, Event, HeadingLevel, Options, Parser, Tag, TagEnd};

/// 单条消息正文上限（§11.4；超过则整条降级纯文本，由 [`super`] 分派层判断）。
pub const MAX_BODY_BYTES: usize = 256 * 1024;
/// 单条消息块数上限（§11.5；防千万级单字符行拖死布局）。
pub const MAX_BLOCK_COUNT: usize = 2000;
/// 代码块源码上限（§11.4）。
pub const MAX_CODE_BYTES: usize = 128 * 1024;
/// 代码块渲染行数上限（§11.4）。
pub const MAX_CODE_LINES: usize = 500;
/// 表格列数上限（§11.4）。
pub const MAX_TABLE_COLS: usize = 24;
/// 表格行数上限（§11.4）。
pub const MAX_TABLE_ROWS: usize = 500;
/// 列表/引用嵌套深度上限（§11.4）。
pub const MAX_NESTING: usize = 12;

/// 行内片段样式（可叠加）。
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub struct RunStyle {
    /// `**粗体**`（egui 默认字体无粗体字重：布局层用高亮色表达，见 README 限制）。
    pub bold: bool,
    /// `*斜体*`（egui 合成斜体）。
    pub italic: bool,
    /// `~~删除线~~`。
    pub strike: bool,
    /// 行内代码 `` `code` ``。
    pub code: bool,
    /// 链接样式（只放行 http/https/mailto，且**不自动打开**）。
    pub link: bool,
}

/// 行内公式标记（`$...$` / `$$...$$`）。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct MathRun {
    /// `true` = 块级（`$$...$$`），`false` = 行内。
    pub display: bool,
}

/// 行内片段：一段同样式文本或一条公式（`text` 为 LaTeX 源码）。
#[derive(Clone, Debug, PartialEq)]
pub struct Run {
    /// 文本内容；公式片段保存 LaTeX 源码。
    pub text: String,
    /// 样式。
    pub style: RunStyle,
    /// 链接目标（已按白名单过滤；只用于展示，不打开）。
    pub link: Option<String>,
    /// 非空 = 公式片段。
    pub math: Option<MathRun>,
}

impl Run {
    /// 纯文本片段。
    #[must_use]
    pub fn plain(text: impl Into<String>) -> Self {
        Self {
            text: text.into(),
            style: RunStyle::default(),
            link: None,
            math: None,
        }
    }

    /// 是否为公式片段。
    #[must_use]
    pub const fn is_math(&self) -> bool {
        self.math.is_some()
    }
}

/// GFM 表格列对齐（映射 `pulldown_cmark::Alignment`）。
#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub enum Align {
    /// 未指定（布局层按内容启发式：数字右对齐，其余左对齐）。
    #[default]
    None,
    /// `:---`
    Left,
    /// `:---:`
    Center,
    /// `---:`
    Right,
}

/// 表格一行（`header = true` 时是表头）。
#[derive(Clone, Debug, PartialEq)]
pub struct TableRow {
    /// 是否表头。
    pub header: bool,
    /// 单元格行内片段（长度可能小于列数，布局层补空）。
    pub cells: Vec<Vec<Run>>,
}

/// 块模型节点（§3.2；不含任何像素信息，可跨宽度复用）。
#[derive(Clone, Debug, PartialEq)]
pub enum Block {
    /// 段落。
    Paragraph(Vec<Run>),
    /// ATX 标题（`level` = 1..=6）。
    Heading {
        /// 级别 1–6。
        level: u8,
        /// 行内片段。
        runs: Vec<Run>,
    },
    /// 围栏/缩进代码块（阶段 R1 只做等宽占位，不高亮）。
    Code {
        /// 代码文本（超限已截断；`truncated` 标记）。
        text: String,
        /// 围栏语言标签（`None` = 无标签；`math` 围栏已升级为 [`Block::Math`]）。
        lang: Option<String>,
        /// 是否因 §11.4 上限被截断。
        truncated: bool,
    },
    /// GFM 表格。
    Table {
        /// 列对齐。
        aligns: Vec<Align>,
        /// 行（第 0 行为表头）。
        rows: Vec<TableRow>,
        /// 是否因 §11.4 上限被截断。
        truncated: bool,
    },
    /// 公式（`$$...$$` / ```` ```math ````）。
    Math {
        /// LaTeX 源码。
        latex: String,
        /// 块级（`true`）/行内（`false`）。
        display: bool,
    },
    /// 列表（无序 / 有序，可嵌套）。
    List {
        /// 是否有序。
        ordered: bool,
        /// 有序列表起始序号。
        start: u64,
        /// 每项的子块数组。
        items: Vec<Vec<Block>>,
    },
    /// 引用（可含任意子块）。
    Quote(Vec<Block>),
    /// 水平线。
    Rule,
}

/// 解析结果（块模型 + 截断标记）。
#[derive(Clone, Debug, Default, PartialEq)]
pub struct BlockModel {
    /// 顶层块。
    pub blocks: Vec<Block>,
    /// 是否有内容因 §11.4 上限被截断（渲染层显示提示）。
    pub truncated: bool,
}

impl BlockModel {
    /// 空模型（空正文 / 全部被过滤）。
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.blocks.is_empty()
    }
}

/// Markdown → 块模型（纯函数，无 IO、不 panic）。
#[must_use]
pub fn parse_markdown(text: &str) -> BlockModel {
    let mut options = Options::empty();
    options.insert(Options::ENABLE_TABLES);
    options.insert(Options::ENABLE_STRIKETHROUGH);
    options.insert(Options::ENABLE_MATH);
    let mut builder = Builder::default();
    for event in Parser::new_ext(text, options) {
        builder.handle(event);
    }
    builder.finish()
}

/// 链接 scheme 白名单：只放行 `http`/`https`/`mailto`（§11.2）。
#[must_use]
pub fn safe_link(url: &str) -> bool {
    let lower = url.trim().to_ascii_lowercase();
    lower.starts_with("http://") || lower.starts_with("https://") || lower.starts_with("mailto:")
}

/// 单元格/代码文本的安全截断（按 UTF-8 字符边界）。
fn truncate_utf8(text: &str, max_bytes: usize) -> &str {
    if text.len() <= max_bytes {
        return text;
    }
    let mut end = max_bytes;
    while end > 0 && !text.is_char_boundary(end) {
        end -= 1;
    }
    &text[..end]
}

/// 代码块截断：按字节/行数上限保留前 N 行（§11.4）。
fn truncate_code(text: &str) -> (String, bool) {
    let mut truncated = false;
    if text.len() > MAX_CODE_BYTES {
        truncated = true;
    }
    let mut lines: Vec<&str> = text.lines().collect();
    if lines.len() > MAX_CODE_LINES {
        lines.truncate(MAX_CODE_LINES);
        truncated = true;
    }
    let joined = lines.join("\n");
    let capped = truncate_utf8(&joined, MAX_CODE_BYTES);
    if capped.len() < joined.len() {
        truncated = true;
    }
    (capped.to_owned(), truncated)
}

fn alignment_of(align: pulldown_cmark::Alignment) -> Align {
    match align {
        pulldown_cmark::Alignment::None => Align::None,
        pulldown_cmark::Alignment::Left => Align::Left,
        pulldown_cmark::Alignment::Center => Align::Center,
        pulldown_cmark::Alignment::Right => Align::Right,
    }
}

fn heading_level(level: HeadingLevel) -> u8 {
    match level {
        HeadingLevel::H1 => 1,
        HeadingLevel::H2 => 2,
        HeadingLevel::H3 => 3,
        HeadingLevel::H4 => 4,
        HeadingLevel::H5 => 5,
        HeadingLevel::H6 => 6,
    }
}

/// 解析状态机的容器帧。
enum Frame {
    Quote {
        blocks: Vec<Block>,
    },
    List {
        ordered: bool,
        start: u64,
        items: Vec<Vec<Block>>,
    },
    Item {
        blocks: Vec<Block>,
    },
    Table(TableBuf),
}

/// 表格累积缓冲。
struct TableBuf {
    aligns: Vec<Align>,
    rows: Vec<TableRow>,
    current: Option<TableRow>,
    truncated: bool,
}

/// 代码块累积缓冲。
struct CodeBuf {
    lang: Option<String>,
    text: String,
}

/// 解析状态机。
#[derive(Default)]
struct Builder {
    blocks: Vec<Block>,
    stack: Vec<Frame>,
    runs: Vec<Run>,
    style: RunStyle,
    link: Option<String>,
    heading: Option<u8>,
    code: Option<CodeBuf>,
    block_count: usize,
    truncated: bool,
}

impl Builder {
    fn handle(&mut self, event: Event<'_>) {
        match event {
            Event::Start(tag) => self.start(tag),
            Event::End(tag) => self.end(tag),
            Event::Text(text) => {
                if let Some(code) = self.code.as_mut() {
                    code.text.push_str(&text);
                } else {
                    self.push_text(&text);
                }
            }
            Event::Code(code) => {
                let mut style = self.style;
                style.code = true;
                self.push_run(Run {
                    text: code.into_string(),
                    style,
                    link: self.link.clone(),
                    math: None,
                });
            }
            Event::Html(html) => {
                // §11.1：HTML 块按纯文本渲染为源码字面量（不解析标签）。
                self.flush_inline();
                let text = html.trim_end();
                if !text.is_empty() {
                    self.push_block(Block::Paragraph(vec![Run::plain(text)]));
                }
            }
            Event::InlineHtml(html) => self.push_text(&html),
            Event::InlineMath(latex) => self.push_math(&latex, false),
            Event::DisplayMath(latex) => self.push_math(&latex, true),
            Event::SoftBreak => self.push_text(" "),
            Event::HardBreak => self.push_text("\n"),
            Event::Rule => {
                self.flush_inline();
                self.push_block(Block::Rule);
            }
            Event::FootnoteReference(name) => self.push_text(&format!("[^{name}]")),
            Event::TaskListMarker(checked) => {
                self.push_text(if checked { "[x] " } else { "[ ] " });
            }
        }
    }

    fn start(&mut self, tag: Tag<'_>) {
        let nesting = self.stack.len();
        match tag {
            Tag::Paragraph => {
                // 新段落开始：清空也许残留的行内片段。
                self.runs.clear();
            }
            Tag::Heading { level, .. } => {
                self.runs.clear();
                self.heading = Some(heading_level(level));
            }
            Tag::BlockQuote(_) => {
                self.flush_inline();
                if nesting >= MAX_NESTING {
                    self.truncated = true;
                } else {
                    self.stack.push(Frame::Quote { blocks: Vec::new() });
                }
            }
            Tag::List(start) => {
                self.flush_inline();
                if nesting >= MAX_NESTING {
                    self.truncated = true;
                } else {
                    self.stack.push(Frame::List {
                        ordered: start.is_some(),
                        start: start.unwrap_or(1),
                        items: Vec::new(),
                    });
                }
            }
            Tag::Item => {
                self.flush_inline();
                self.stack.push(Frame::Item { blocks: Vec::new() });
            }
            Tag::CodeBlock(kind) => {
                self.flush_inline();
                let lang = match kind {
                    CodeBlockKind::Fenced(info) => info
                        .split_whitespace()
                        .next()
                        .filter(|value| !value.is_empty())
                        .map(str::to_owned),
                    CodeBlockKind::Indented => None,
                };
                self.code = Some(CodeBuf {
                    lang,
                    text: String::new(),
                });
            }
            Tag::HtmlBlock => {
                self.flush_inline();
            }
            Tag::Table(aligns) => {
                self.flush_inline();
                let mut aligns: Vec<Align> = aligns.into_iter().map(alignment_of).collect();
                let mut truncated = false;
                if aligns.len() > MAX_TABLE_COLS {
                    aligns.truncate(MAX_TABLE_COLS);
                    truncated = true;
                }
                if aligns.is_empty() {
                    aligns.push(Align::None);
                }
                self.stack.push(Frame::Table(TableBuf {
                    aligns,
                    rows: Vec::new(),
                    current: None,
                    truncated,
                }));
            }
            Tag::TableHead => self.begin_table_row(true),
            Tag::TableRow => self.begin_table_row(false),
            Tag::TableCell => {
                self.runs.clear();
            }
            Tag::Emphasis => self.style.italic = true,
            Tag::Strong => self.style.bold = true,
            Tag::Strikethrough => self.style.strike = true,
            Tag::Link { dest_url, .. } => {
                if safe_link(&dest_url) {
                    self.link = Some(dest_url.into_string());
                    self.style.link = true;
                }
                // 不支持的 scheme 按纯文本降级（不产生可点击目标）。
            }
            Tag::Image { .. } => {
                // U3-D6：不解析图片语法，alt 文本按普通文本保留。
            }
            _ => {}
        }
    }

    fn end(&mut self, tag: TagEnd) {
        match tag {
            TagEnd::Paragraph => {
                let runs = std::mem::take(&mut self.runs);
                if runs.is_empty() {
                    return;
                }
                // 整段只有一条块级公式 → 升级为 Math 块（`$$...$$` 独占段落）。
                let math_only: Vec<&Run> = runs
                    .iter()
                    .filter(|run| !(run.math.is_none() && run.text.trim().is_empty()))
                    .collect();
                if math_only.len() == 1
                    && let Some(math) = math_only[0].math
                    && math.display
                {
                    self.push_block(Block::Math {
                        latex: math_only[0].text.clone(),
                        display: true,
                    });
                    return;
                }
                self.push_block(Block::Paragraph(runs));
            }
            TagEnd::Heading(_) => {
                let runs = std::mem::take(&mut self.runs);
                let level = self.heading.take().unwrap_or(1);
                if !runs.is_empty() {
                    self.push_block(Block::Heading { level, runs });
                }
            }
            TagEnd::BlockQuote(_) => {
                self.flush_inline();
                if let Some(Frame::Quote { blocks }) = self.pop_frame() {
                    self.push_block(Block::Quote(blocks));
                }
            }
            TagEnd::List(ordered) => {
                self.flush_inline();
                if let Some(Frame::List {
                    ordered: was_ordered,
                    start,
                    items,
                }) = self.pop_frame()
                {
                    self.push_block(Block::List {
                        ordered: was_ordered || ordered,
                        start,
                        items,
                    });
                }
            }
            TagEnd::Item => {
                // 紧凑列表项没有 `Tag::Paragraph`（CommonMark tight list）→ 结束项时补段落。
                self.flush_inline();
                if let Some(Frame::Item { blocks }) = self.pop_frame()
                    && let Some(Frame::List { items, .. }) = self.stack.last_mut()
                {
                    items.push(blocks);
                }
            }
            TagEnd::CodeBlock => {
                if let Some(code) = self.code.take() {
                    let (text, truncated) = truncate_code(&code.text);
                    self.truncated |= truncated;
                    if code.lang.as_deref() == Some("math") {
                        self.push_block(Block::Math {
                            latex: text,
                            display: true,
                        });
                    } else {
                        self.push_block(Block::Code {
                            text,
                            lang: code.lang,
                            truncated,
                        });
                    }
                }
            }
            TagEnd::Table => {
                if let Some(Frame::Table(mut table)) = self.pop_frame() {
                    self.truncated |= table.truncated;
                    self.push_block(Block::Table {
                        aligns: std::mem::take(&mut table.aligns),
                        rows: std::mem::take(&mut table.rows),
                        truncated: table.truncated,
                    });
                }
            }
            TagEnd::TableHead | TagEnd::TableRow => self.finish_table_row(),
            TagEnd::TableCell => {
                let runs = std::mem::take(&mut self.runs);
                if let Some(Frame::Table(table)) = self.stack.last_mut()
                    && let Some(row) = table.current.as_mut()
                    && row.cells.len() < table.aligns.len()
                {
                    row.cells.push(runs);
                }
            }
            TagEnd::Emphasis => self.style.italic = false,
            TagEnd::Strong => self.style.bold = false,
            TagEnd::Strikethrough => self.style.strike = false,
            TagEnd::Link => {
                self.style.link = false;
                self.link = None;
            }
            TagEnd::Image => {}
            _ => {}
        }
    }

    fn begin_table_row(&mut self, header: bool) {
        self.runs.clear();
        if let Some(Frame::Table(table)) = self.stack.last_mut() {
            table.current = Some(TableRow {
                header,
                cells: Vec::new(),
            });
        }
    }

    fn finish_table_row(&mut self) {
        if let Some(Frame::Table(table)) = self.stack.last_mut()
            && let Some(mut row) = table.current.take()
        {
            if table.rows.len() >= MAX_TABLE_ROWS {
                table.truncated = true;
                return;
            }
            row.cells.truncate(table.aligns.len());
            table.rows.push(row);
        }
    }

    fn pop_frame(&mut self) -> Option<Frame> {
        self.stack.pop()
    }

    /// 是否正在表格单元格内（单元格行内片段由 `TagEnd::TableCell` 单独收走）。
    fn in_table(&self) -> bool {
        self.stack
            .iter()
            .any(|frame| matches!(frame, Frame::Table(_)))
    }

    /// 把挂起的行内片段收束成段落块（紧凑列表没有 `Tag::Paragraph`，需在容器边界补）。
    fn flush_inline(&mut self) {
        if self.in_table() || self.runs.is_empty() {
            return;
        }
        let runs = std::mem::take(&mut self.runs);
        self.push_block(Block::Paragraph(runs));
    }

    fn push_block(&mut self, block: Block) {
        if self.block_count >= MAX_BLOCK_COUNT {
            self.truncated = true;
            return;
        }
        self.block_count += 1;
        match self.stack.last_mut() {
            Some(Frame::Quote { blocks }) | Some(Frame::Item { blocks }) => blocks.push(block),
            _ => self.blocks.push(block),
        }
    }

    fn push_text(&mut self, text: &str) {
        self.push_run(Run {
            text: text.to_owned(),
            style: self.style,
            link: self.link.clone(),
            math: None,
        });
    }

    fn push_math(&mut self, latex: &str, display: bool) {
        let latex = latex.trim();
        if latex.is_empty() {
            return;
        }
        self.push_run(Run {
            text: latex.to_owned(),
            style: self.style,
            link: None,
            math: Some(MathRun { display }),
        });
    }

    fn push_run(&mut self, run: Run) {
        if run.text.is_empty() {
            return;
        }
        if run.math.is_none()
            && let Some(last) = self.runs.last_mut()
            && last.math.is_none()
            && last.style == run.style
            && last.link == run.link
        {
            last.text.push_str(&run.text);
            return;
        }
        self.runs.push(run);
    }

    fn finish(mut self) -> BlockModel {
        self.flush_inline();
        // 正常输入下 pulldown-cmark 的 Start/End 成对；这里只做防御性收敛。
        while let Some(frame) = self.pop_frame() {
            let blocks = match frame {
                Frame::Quote { blocks } | Frame::Item { blocks } => blocks,
                Frame::List {
                    ordered,
                    start,
                    items,
                } => vec![Block::List {
                    ordered,
                    start,
                    items,
                }],
                Frame::Table(table) => {
                    self.truncated |= table.truncated;
                    vec![Block::Table {
                        aligns: table.aligns,
                        rows: table.rows,
                        truncated: table.truncated,
                    }]
                }
            };
            for block in blocks {
                if self.block_count >= MAX_BLOCK_COUNT {
                    self.truncated = true;
                    break;
                }
                self.block_count += 1;
                self.blocks.push(block);
            }
        }
        BlockModel {
            blocks: self.blocks,
            truncated: self.truncated,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn text_of(runs: &[Run]) -> String {
        runs.iter().map(|run| run.text.as_str()).collect()
    }

    #[test]
    fn parses_gfm_table_with_alignment_and_inline_styles() {
        let model = parse_markdown(
            "| 名称 | 数量 | 说明 |\n|:---|---:|:---:|\n| `a` | **3** | *斜* |\n| b | 12 | 普通 |\n",
        );
        let Block::Table {
            aligns,
            rows,
            truncated,
        } = &model.blocks[0]
        else {
            panic!("应解析为表格：{:?}", model.blocks);
        };
        assert!(!truncated);
        assert_eq!(*aligns, vec![Align::Left, Align::Right, Align::Center]);
        assert_eq!(rows.len(), 3, "表头 + 2 数据行");
        assert!(rows[0].header && !rows[1].header);
        assert_eq!(rows[0].cells.len(), 3);
        assert_eq!(text_of(&rows[0].cells[0]), "名称");
        assert_eq!(text_of(&rows[1].cells[1]), "3");
        assert!(rows[1].cells[1][0].style.bold);
        assert!(rows[1].cells[0][0].style.code);
        assert!(rows[1].cells[2][0].style.italic);
    }

    #[test]
    fn parses_nested_lists() {
        let model = parse_markdown("- 一\n  - 一一\n  - 一二\n- 二\n\n1. 有序\n2. 第二个\n");
        assert_eq!(model.blocks.len(), 2);
        let Block::List {
            ordered,
            start,
            items,
        } = &model.blocks[0]
        else {
            panic!("应为无序列表：{:?}", model.blocks);
        };
        assert!(!ordered);
        assert_eq!(*start, 1);
        assert_eq!(items.len(), 2);
        assert_eq!(items[0].len(), 2, "第一项含段落 + 嵌套列表");
        assert!(matches!(items[0][1], Block::List { items: ref sub, .. } if sub.len() == 2));
        let Block::List { ordered, start, .. } = &model.blocks[1] else {
            panic!("应为有序列表");
        };
        assert!(ordered);
        assert_eq!(*start, 1);
    }

    #[test]
    fn parses_fenced_code_and_math_fence() {
        let model = parse_markdown(
            "```rust\nfn main() {\n    println!(\"hi\");\n}\n```\n\n```math\n\\frac{a}{b}\n```\n",
        );
        assert_eq!(model.blocks.len(), 2);
        let Block::Code {
            text,
            lang,
            truncated,
        } = &model.blocks[0]
        else {
            panic!("应为代码块：{:?}", model.blocks);
        };
        assert_eq!(lang.as_deref(), Some("rust"));
        assert!(text.contains("println!"));
        assert!(!truncated);
        let Block::Math { latex, display } = &model.blocks[1] else {
            panic!("```math 围栏应升级为 Math 块：{:?}", model.blocks);
        };
        assert!(display);
        assert_eq!(latex, "\\frac{a}{b}");
    }

    #[test]
    fn parses_inline_styles_links_and_breaks() {
        let model = parse_markdown("普通 **粗** *斜* ~~删~~ `码` [链接](https://example.com) 尾\n");
        let Block::Paragraph(runs) = &model.blocks[0] else {
            panic!("应为段落");
        };
        let joined = text_of(runs);
        assert!(joined.contains("粗") && joined.contains("码"));
        assert!(runs.iter().any(|run| run.style.bold));
        assert!(runs.iter().any(|run| run.style.strike));
        let link = runs
            .iter()
            .find(|run| run.style.link)
            .expect("应有链接片段");
        assert_eq!(link.link.as_deref(), Some("https://example.com"));
        assert_eq!(link.text, "链接");
        // 软换行 = 空格，不产生新段落。
        let wrapped = parse_markdown("第一行\n第二行\n");
        assert_eq!(wrapped.blocks.len(), 1);
    }

    #[test]
    fn extracts_inline_and_display_math() {
        let model = parse_markdown("质能方程 $E=mc^2$ 很经典。\n\n$$\\sum_{i=1}^n i$$\n");
        let Block::Paragraph(runs) = &model.blocks[0] else {
            panic!("应为段落");
        };
        let math = runs.iter().find(|run| run.is_math()).expect("应有行内公式");
        assert_eq!(math.text, "E=mc^2");
        assert_eq!(math.math, Some(MathRun { display: false }));
        assert!(matches!(model.blocks[1], Block::Math { display: true, .. }));
    }

    #[test]
    fn html_and_images_degrade_to_plain_text() {
        let model = parse_markdown("<div onclick=\"x\">hi</div>\n\n![图](http://evil/x.png)\n");
        let joined: String = model
            .blocks
            .iter()
            .filter_map(|block| match block {
                Block::Paragraph(runs) => Some(text_of(runs)),
                _ => None,
            })
            .collect();
        assert!(
            joined.contains("<div onclick=\"x\">hi</div>"),
            "HTML 按源码文本保留"
        );
        assert!(joined.contains("图"), "图片只保留 alt 文本");
        assert!(!joined.contains("http://evil"), "图片 URL 不进入渲染");
    }

    #[test]
    fn unsafe_link_scheme_is_downgraded() {
        assert!(safe_link("https://example.com"));
        assert!(safe_link("MAILTO:a@b.c"));
        assert!(!safe_link("javascript:alert(1)"));
        assert!(!safe_link("file:///C:/x"));
        assert!(!safe_link("data:text/html,hi"));
        let model = parse_markdown("[点我](javascript:alert(1))\n");
        let Block::Paragraph(runs) = &model.blocks[0] else {
            panic!("应为段落");
        };
        assert!(runs.iter().all(|run| run.link.is_none() && !run.style.link));
        assert_eq!(text_of(runs), "点我");
    }

    #[test]
    fn oversized_code_is_truncated() {
        let code = (0..MAX_CODE_LINES + 50)
            .map(|index| format!("line {index}"))
            .collect::<Vec<_>>()
            .join("\n");
        let model = parse_markdown(&format!("```\n{code}\n```\n"));
        let Block::Code {
            text, truncated, ..
        } = &model.blocks[0]
        else {
            panic!("应为代码块");
        };
        assert!(truncated);
        assert_eq!(text.lines().count(), MAX_CODE_LINES);
    }

    #[test]
    fn bad_input_never_panics() {
        let cases = [
            "",
            "   ",
            "#",
            "```",
            "```math",
            "| a |",
            "| --- |",
            "- ",
            "> > > > > > > > > > > > > > > 深层引用",
            "**未闭合 粗体",
            "`未闭合代码",
            "$",
            "$$",
            "$x$",
            "\u{0}\u{1}\u{2}",
            "😀 **中文** 😀",
            "| 超宽 | 表 |\n|---|---|\n| a | b |",
        ];
        for case in cases {
            let model = parse_markdown(case);
            // 只要求不 panic 且结果自洽（顶层块数不超过上限）。
            assert!(model.blocks.len() <= MAX_BLOCK_COUNT);
        }
        // 任意截断前缀都不 panic（fuzz 缩小版）。
        let sample =
            "# 标题\n- a\n  - b\n> c\n```rust\nlet x = 1;\n```\n| a | b |\n|---|---|\n| 1 | 2 |\n";
        for end in 0..=sample.len() {
            if sample.is_char_boundary(end) {
                let _ = parse_markdown(&sample[..end]);
            }
        }
    }
}
