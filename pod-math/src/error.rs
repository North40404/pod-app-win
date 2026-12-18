//! 错误模型：对齐 03 §9.5「整条公式回退源码」的分级口径。

use std::fmt;

/// 公式布局失败。调用方按 03 §9.5 把**整条公式**回退为等宽源码（不做局部红字）。
///
/// 所有变体都可映射到「解析/布局失败」；错误文本只用于诊断日志，不直接展示给
/// 用户（用户看源码 + tooltip）。
///
/// CJK 文本自 D-76-2 overlay 方案起**不再失败**（见
/// [`crate::MathLayout::text_overlays`]）；[`Self::UnsupportedCjkText`] 仅作为
/// 向后兼容的兜底分类保留（非 CJK 缺字仍归 [`Self::Font`]）。
#[derive(Clone, Debug, PartialEq)]
#[non_exhaustive]
pub enum MathError {
    /// 规范化后输入为空（只有空白）。
    Empty,
    /// 输入超过字节上限（03 §11.4：单公式 ≤ 4 KB）。
    TooLong {
        /// 规范化后的字节数。
        bytes: usize,
        /// 上限（[`crate::MAX_INPUT_BYTES`]）。
        max: usize,
    },
    /// 字号非法：`NaN`/无穷/小于 4 px/大于 256 px。
    InvalidSize {
        /// 调用方传入的 `size_px`。
        size_px: f32,
    },
    /// 含 CJK 文本的**兜底分类**（向后兼容保留）。
    ///
    /// D-76-2 修复后 `\text{中文}` / 裸中文走 overlay 方案正常出布局，本变体
    /// 不再产生；保留它只为不破坏既有调用方的 `match`。若上游将来以别的
    /// 方式报 CJK 缺字，仍会映射到这里（见 [`crate::error`] 的 `map_error`）。
    UnsupportedCjkText {
        /// 检测到的 CJK 片段，用于诊断/提示。
        text: String,
    },
    /// 解析失败（未知命令、括号不匹配、嵌套过深等）。
    Parse(String),
    /// 语法可解析但引擎明确不支持（子集外命令/环境）。
    Unsupported(String),
    /// 字体或字形失败（非 CJK 缺字，例如 emoji）。
    Font(String),
    /// 资源预算触发：输入长度、shape 数或顶点数超限。
    Budget(String),
    /// 适配层内部错误（例如内嵌字体加载失败）；理论上不应发生。
    Internal(String),
}

impl fmt::Display for MathError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Empty => f.write_str("empty formula"),
            Self::TooLong { bytes, max } => write!(f, "formula too long: {bytes} B > {max} B"),
            Self::InvalidSize { size_px } => write!(f, "invalid size: {size_px} px"),
            Self::UnsupportedCjkText { text } => {
                write!(f, "CJK text is not supported by STIX Two Math: {text:?}")
            }
            Self::Parse(message) => write!(f, "parse error: {message}"),
            Self::Unsupported(message) => write!(f, "unsupported: {message}"),
            Self::Font(message) => write!(f, "font error: {message}"),
            Self::Budget(message) => write!(f, "budget exceeded: {message}"),
            Self::Internal(message) => write!(f, "internal error: {message}"),
        }
    }
}

impl std::error::Error for MathError {}

pub(crate) fn map_parse_error(error: latex_rust::ParseError) -> MathError {
    use latex_rust::ParseError;
    match error {
        ParseError::Unsupported(what) => MathError::Unsupported(what),
        ParseError::Unknown(command) => MathError::Parse(format!("unknown command: {command}")),
        ParseError::Malformed(what) => MathError::Parse(format!("malformed: {what}")),
        ParseError::TrailingBackslash => MathError::Parse("trailing backslash".into()),
        ParseError::UnmatchedDelimiter => MathError::Parse("unmatched delimiter".into()),
        ParseError::RowBreakOutside => MathError::Parse("row break outside an environment".into()),
        // `ParseError` 是 non_exhaustive：新增变体按「解析失败」降级。
        other => MathError::Parse(other.to_string()),
    }
}

pub(crate) fn map_error(error: latex_rust::Error) -> MathError {
    use latex_rust::{Error, FontError};
    match error {
        Error::Parse(inner) => map_parse_error(inner),
        Error::Font(FontError::MissingGlyph { ch }) => {
            // 兜底：正常路径下 vendor 已把 CJK 排成 overlay 占位盒，不会再报
            // CJK 缺字；若上游将来改变行为，仍归到显式分类而不是泛化字体错误。
            if crate::cjk::is_cjk(ch) {
                MathError::UnsupportedCjkText {
                    text: ch.to_string(),
                }
            } else {
                MathError::Font(format!("missing glyph for {ch:?}"))
            }
        }
        Error::Font(FontError::InvalidFace) => {
            MathError::Internal("invalid STIX Two Math face".into())
        }
        Error::Unsupported { what } => MathError::Unsupported(what),
        Error::Malformed { what } => MathError::Parse(format!("malformed: {what}")),
        Error::InvalidOption { what } => MathError::Internal(format!("invalid option: {what}")),
    }
}
