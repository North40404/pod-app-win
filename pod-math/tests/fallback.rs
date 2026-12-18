//! 回退语义测试（03 §9.5、07 §6.1 的「应回退」10 例、08 §4.3/§5.6）：
//! 坏输入必须返回 `Err`（绝不 panic、绝不半解析），且分类可映射到「整条回退源码」。

#![forbid(unsafe_code)]

use pod_math::{ColorRole, MAX_INPUT_BYTES, MathError, layout, normalize};

fn err(latex: &str) -> MathError {
    layout(latex, 16.0, false, ColorRole::Body).expect_err("应失败")
}

#[test]
fn unsupported_constructs_are_errors() {
    // 07 §6.1「应回退」清单里 5 条语法类（`\tag` 在 3.0.3 已可渲染，不列入；
    // 超长见专用用例、40 层嵌套见深嵌套用例、未闭合 \left 见 malformed 用例）。
    for latex in [
        r"\newcommand{\R}{\mathbb{R}}",
        r"\ce{H2O}",
        r"\begin{CD}A \to B\end{CD}",
        r"\includegraphics{x}",
        r"\raisebox{1em}{x}",
    ] {
        let error = err(latex);
        assert!(
            matches!(
                error,
                MathError::Parse(_) | MathError::Unsupported(_) | MathError::Font(_)
            ),
            "{latex}: 意外分类 {error:?}"
        );
    }
}

#[test]
fn malformed_input_is_an_error() {
    for latex in [
        r"\left( x",           // 未闭合 \left
        r"\frac{a}{b",         // 未闭合分组
        r"\frac{a}{b}}",       // 多余右括号
        r"\unknowncommand{x}", // 未知命令
    ] {
        let error = err(latex);
        assert!(
            matches!(error, MathError::Parse(_) | MathError::Unsupported(_)),
            "{latex}: 意外分类 {error:?}"
        );
    }
}

#[test]
fn deep_nesting_is_rejected_without_stack_overflow() {
    let deep = format!("{}x{}", r"\frac{".repeat(40), "}".repeat(40));
    let error = err(&deep);
    assert!(
        matches!(error, MathError::Parse(_) | MathError::Unsupported(_)),
        "深嵌套: 意外分类 {error:?}"
    );
}

#[test]
fn empty_and_whitespace_inputs() {
    for latex in ["", "   ", "\t\r\n "] {
        assert!(matches!(err(latex), MathError::Empty), "{latex:?}");
    }
    assert_eq!(normalize(" \n "), "");
}

#[test]
fn oversized_input_is_rejected_before_parsing() {
    let big = "x".repeat(MAX_INPUT_BYTES + 1);
    match err(&big) {
        MathError::TooLong { bytes, max } => {
            assert_eq!(bytes, MAX_INPUT_BYTES + 1);
            assert_eq!(max, MAX_INPUT_BYTES);
        }
        other => panic!("应返回 TooLong，实际 {other:?}"),
    }
}

#[test]
fn output_budget_is_enforced() {
    // 4 KB 内的合法但病态公式：shape 数远超 2048 → Budget（08 §5.6 双门禁）。
    let long = "x".repeat(3000);
    match err(&long) {
        MathError::Budget(message) => assert!(
            message.contains("shapes"),
            "Budget 应说明 shapes 超限: {message}"
        ),
        other => panic!("应返回 Budget，实际 {other:?}"),
    }
}

#[test]
fn invalid_sizes_are_rejected() {
    for size in [f32::NAN, f32::INFINITY, 0.0, -1.0, 1.0, 1024.0] {
        assert!(
            matches!(
                layout(r"x", size, false, ColorRole::Body),
                Err(MathError::InvalidSize { .. })
            ),
            "size={size} 应被拒绝"
        );
    }
}

#[test]
fn cjk_text_renders_as_host_overlays_not_errors() {
    // D-76-2 overlay 方案：CJK 不再整条回退，而是占位排版 + 宿主补画。
    for (latex, want) in [
        (r"\text{速度}", "速度"),
        (r"\text{中文}", "中文"),
        ("中国", "中国"),
        (r"\operatorname{求和}", "求和"),
        (r"\textbf{结果}", "结果"),
    ] {
        let out = layout(latex, 16.0, false, ColorRole::Body)
            .unwrap_or_else(|error| panic!("{latex}: 应成功，实际 {error}"));
        let texts: String = out
            .text_overlays
            .iter()
            .map(|overlay| overlay.text.as_str())
            .collect();
        assert_eq!(texts, want, "{latex}: overlay 文本");
        assert!(
            out.text_overlays.iter().all(|overlay| (overlay.size_px
                - pod_math::FormulaStyle::CLARITY.resolve_size(16.0))
            .abs()
                < 1e-4),
            "{latex}: 正文 overlay 字号应等于 size_px + 清晰度字号档"
        );
    }
    // 英文 \text 不受影响（仍走 STIX 字形，无 overlay）。
    let out = layout(r"\text{hello}", 16.0, false, ColorRole::Body).expect("英文 \\text 应可渲染");
    assert!(out.width > 0.0);
    assert!(out.text_overlays.is_empty());
}

#[test]
fn emoji_missing_glyph_is_font_error() {
    let error = err("🙂");
    assert!(
        matches!(error, MathError::Font(_) | MathError::Parse(_)),
        "emoji: 意外分类 {error:?}"
    );
}

#[test]
fn truncated_prefixes_never_panic() {
    // 08 §5.6 的截断 fuzz 缩小版：每个字符前缀都必须 Ok/Err，不得 panic。
    let sources = [
        r"\frac{a}{b}+x^2",
        r"\begin{pmatrix}1&2\\3&4\end{pmatrix}",
        r"\text{速度}=\frac{\text{路程}}{\text{时间}}",
        r"\left( \int_0^\infty e^{-x^2} dx \right)",
        r"a^{b^{c^{d}}} + \sqrt[3]{x+1}",
    ];
    for source in sources {
        for (index, _) in source.char_indices() {
            let prefix = &source[..index];
            let _ = layout(prefix, 16.0, false, ColorRole::Body);
        }
        let _ = layout(source, 16.0, false, ColorRole::Body);
    }
}
