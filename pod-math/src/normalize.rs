//! LaTeX 源码规范化（缓存键的稳定化步骤，03 §9.3 步骤 ①）。

/// 规范化公式源码，作为缓存键的一部分。
///
/// 规则刻意保持**语义中性**：
/// 1. 去掉首尾的 ASCII 空白；
/// 2. 把连续的 ASCII 空白（空格/Tab/CR/LF）折叠成一个半角空格。
///
/// 不做宏展开、不删命令、不碰 `\text{...}` 的内容字符。TeX 本身把连续空白
/// 当作一个空格胶（文本模式同样折叠），因此折叠不改变排版语义；这样同一公式
/// 的不同缩进/换行写法共享一条缓存。
///
/// # Examples
///
/// ```
/// use pod_math::normalize;
///
/// assert_eq!(normalize("  \\frac{a}{b}  "), r"\frac{a}{b}");
/// assert_eq!(normalize("x +\n\ty"), "x + y");
/// assert_eq!(normalize(r"\text{速度}"), r"\text{速度}");
/// ```
#[must_use]
pub fn normalize(latex: &str) -> String {
    let mut out = String::with_capacity(latex.len());
    let mut pending_space = false;
    for ch in latex.chars() {
        if ch.is_ascii_whitespace() {
            pending_space = !out.is_empty();
            continue;
        }
        if pending_space {
            out.push(' ');
            pending_space = false;
        }
        out.push(ch);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn trims_and_collapses() {
        assert_eq!(normalize(""), "");
        assert_eq!(normalize("   \t\r\n "), "");
        assert_eq!(normalize("  x  "), "x");
        assert_eq!(normalize("a   b"), "a b");
        assert_eq!(normalize("a\n\nb"), "a b");
        assert_eq!(normalize("a\r\nb"), "a b");
    }

    #[test]
    fn preserves_non_ascii_whitespace_and_content() {
        // 全角空格/不换行空格不是 ASCII 空白：不折叠，避免改变 \text 内容。
        assert_eq!(normalize("a\u{3000}b"), "a\u{3000}b");
        assert_eq!(normalize("a\u{00a0}b"), "a\u{00a0}b");
        assert_eq!(normalize(r"\text{a  b}"), r"\text{a b}");
    }

    #[test]
    fn idempotent() {
        for input in ["  x  ", "a\n\tb", r" \frac{ a }{ b } ", "\\text{速度}"] {
            let once = normalize(input);
            assert_eq!(once, normalize(&once));
        }
    }
}
