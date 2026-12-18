//! CJK 字符判定（D-76-2 overlay 方案）。
//!
//! STIX Two Math 是**单 face** 设计（`MathFont` 没有 fallback 链），不含任何 CJK
//! 字形。vendor 补丁（`vendor/latex-rust/src/layout/engine.rs`）把 CJK 字符排成
//! **1 em 宽的占位盒**，egui 后端不再生成三角网，而是返回
//! [`latex_rust::TextOverlay`]；本层把它转成 [`TextOverlay`](crate::TextOverlay)，
//! 宿主用 egui 已注入的中文字体补画（宿主契约见 crate `README.md` §5）。
//!
//! 这里的 [`is_cjk`] 与 vendor 的同名判定**逐区段保持一致**，只用于错误分类兜底：
//! 若上游将来以别的方式报 CJK 缺字，仍归到
//! [`MathError::UnsupportedCjkText`](crate::MathError::UnsupportedCjkText) 而不是
//! 泛化的字体错误。它不是布局门禁（CJK 输入不再被拒绝）。

/// 是否是需要宿主 CJK 回退字体的字符。
///
/// 覆盖：CJK 部首/标点、假名、谚文兼容字母、CJK 扩展 A/B+、兼容汉字、
/// 全角/半角形式。emoji 不在其中（按字体缺字处理）。
#[must_use]
pub(crate) fn is_cjk(ch: char) -> bool {
    matches!(
        ch as u32,
        0x2E80..=0x2EFF        // CJK Radicals Supplement
        | 0x2F00..=0x2FDF      // Kangxi Radicals
        | 0x3000..=0x303F      // CJK Symbols and Punctuation
        | 0x3040..=0x30FF      // Hiragana + Katakana
        | 0x3100..=0x312F      // Bopomofo
        | 0x3130..=0x318F      // Hangul Compatibility Jamo
        | 0x31C0..=0x31EF      // CJK Strokes
        | 0x1100..=0x11FF      // Hangul Jamo
        | 0x3400..=0x4DBF      // CJK Unified Ideographs Extension A
        | 0x4E00..=0x9FFF      // CJK Unified Ideographs
        | 0xAC00..=0xD7AF      // Hangul Syllables
        | 0xF900..=0xFAFF      // CJK Compatibility Ideographs
        | 0xFE30..=0xFE4F      // CJK Compatibility Forms
        | 0xFF00..=0xFFEF      // Halfwidth and Fullwidth Forms
        | 0x1F200..=0x1F2FF     // Enclosed Alphanumeric Supplement (CJK)
        | 0x20000..=0x3FFFF     // CJK Unified Ideographs Extension B+
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cjk_ranges() {
        for ch in ['速', '度', 'あ', 'ア', '한', '。', '（', 'Ａ', '\u{20000}'] {
            assert!(is_cjk(ch), "expected CJK: {ch:?}");
        }
        for ch in ['a', 'Z', '0', 'α', '🙂', 'é'] {
            assert!(!is_cjk(ch), "unexpected CJK: {ch:?}");
        }
    }
}
