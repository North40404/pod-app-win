//! 07 §6.1 的 50 条 agent 语料（03 §9.7 验收：≥49/50 可渲染）。
//!
//! 断言口径（07 §6.2 / 03 §9.7）：
//! - 解析成功、无 NaN/负宽、方程序列非空、ascent/descent 合理；
//! - 同一输入两次布局结果一致（确定性）；
//! - D-76-2 overlay 方案后 **50/50** 全部可布局：唯一含 CJK 的 #44 不再失败，
//!   CJK 字符转为 `text_overlays`（位置/字号由宿主补画），其余公式 overlay 为空。

#![forbid(unsafe_code)]

use pod_math::{ColorRole, MathLayout, layout};

/// `(编号, LaTeX, 级别)`；级别 P0/P1 与 07 §6.1 表格一致。
const CORPUS: &[(u32, &str, &str)] = &[
    (1, r"\frac{a}{b}", "P0"),
    (2, r"\frac{x^2+1}{2x}", "P0"),
    (3, r"\frac{\partial f}{\partial x}", "P0"),
    (4, r"\sqrt{x}", "P0"),
    (5, r"\sqrt[3]{x+1}", "P1"),
    (6, r"x^2 + y^2 = z^2", "P0"),
    (7, r"e^{i\pi} + 1 = 0", "P0"),
    (8, r"a_{i,j}", "P0"),
    (9, r"x_{n+1} = x_n - \frac{f(x_n)}{f'(x_n)}", "P0"),
    (10, r"\sum_{i=1}^{n} i = \frac{n(n+1)}{2}", "P0"),
    (11, r"\prod_{k=1}^{n} k = n!", "P0"),
    (
        12,
        r"\int_{0}^{\infty} e^{-x^2} dx = \frac{\sqrt{\pi}}{2}",
        "P0",
    ),
    (13, r"\oint_C \vec{F} \cdot d\vec{r}", "P0"),
    (14, r"\lim_{x \to 0} \frac{\sin x}{x} = 1", "P0"),
    (
        15,
        r"\lim_{n \to \infty} \left(1+\frac{1}{n}\right)^n = e",
        "P0",
    ),
    (16, r"\left( \frac{a+b}{2} \right)", "P0"),
    (17, r"\left[ \frac{1}{2} \right]", "P0"),
    (18, r"\lVert x \rVert_2 = \sqrt{\sum_i x_i^2}", "P0"),
    (19, r"\lfloor x \rfloor \le x \le \lceil x \rceil", "P0"),
    (20, r"\{x \mid x > 0\}", "P0"),
    (21, r"\begin{pmatrix}1&2\\3&4\end{pmatrix}", "P0"),
    (22, r"\begin{bmatrix} a & b \\ c & d \end{bmatrix}", "P0"),
    (23, r"\det(A) = ad - bc", "P0"),
    (
        24,
        r"f(x)=\begin{cases}1 & x>0\\0 & x\le 0\end{cases}",
        "P0",
    ),
    (
        25,
        r"\begin{aligned} a &= b+c \\ &= d+e \end{aligned}",
        "P0",
    ),
    (26, r"\hat{y} = \mathbf{w}^T \mathbf{x} + b", "P0"),
    (27, r"\bar{x} = \frac{1}{n}\sum_{i=1}^{n} x_i", "P0"),
    (28, r"\vec{v} = (v_1, \ldots, v_n)", "P0"),
    (29, r"\overline{AB} \cong \overline{CD}", "P0"),
    (30, r"\mathbb{R}^n", "P0"),
    (31, r"\mathcal{L}(\theta) = \sum_i \ell(y_i, f(x_i))", "P0"),
    (32, r"\alpha + \beta + \gamma = \theta", "P0"),
    (33, r"\Omega(n \log n)", "P0"),
    (34, r"x \in \mathbb{R}", "P0"),
    (35, r"\forall \epsilon > 0, \exists \delta > 0", "P0"),
    (36, r"A \subseteq B \cup C", "P0"),
    (37, r"A \cap B = \emptyset", "P0"),
    (38, r"a \le b \le c", "P0"),
    (39, r"x \ne y", "P0"),
    (40, r"\hat{H}\psi = E\psi", "P0"),
    (
        41,
        r"\nabla \cdot \mathbf{E} = \frac{\rho}{\varepsilon_0}",
        "P0",
    ),
    (42, r"\frac{d}{dx}\left(\int_a^x f(t)dt\right) = f(x)", "P0"),
    (43, r"\binom{n}{k} = \frac{n!}{k!(n-k)!}", "P1"),
    (44, r"\text{速度} = \frac{\text{路程}}{\text{时间}}", "P0"),
    (45, r"\sigma(z) = \frac{1}{1+e^{-z}}", "P0"),
    (
        46,
        r"\operatorname{softmax}(z_i) = \frac{e^{z_i}}{\sum_j e^{z_j}}",
        "P0",
    ),
    (47, r"f'(x) = \lim_{h \to 0} \frac{f(x+h)-f(x)}{h}", "P0"),
    (48, r"\arg\min_\theta L(\theta)", "P0"),
    (
        49,
        r"\int_{-\infty}^{\infty} \delta(x-a) f(x) \, dx = f(a)",
        "P0",
    ),
    (
        50,
        r"\begin{pmatrix}\cos\theta & -\sin\theta\\\sin\theta & \cos\theta\end{pmatrix}",
        "P0",
    ),
];

/// 唯一含 CJK 的编号（D-76-2 overlay：不再失败，改为宿主补画的 text overlay）。
const CJK_CORPUS_ID: u32 = 44;

#[test]
fn corpus_50_renders_50_of_50() {
    let mut rendered = 0usize;
    for &(id, latex, level) in CORPUS {
        let out = layout(latex, 16.0, false, ColorRole::Body)
            .unwrap_or_else(|error| panic!("#{id} ({level}) {latex}: {error}"));
        assert_metrics(id, latex, &out);
        assert!(
            !out.shapes.is_empty(),
            "#{id} ({level}) {latex}: shapes 为空"
        );
        if id == CJK_CORPUS_ID {
            let texts: String = out
                .text_overlays
                .iter()
                .map(|overlay| overlay.text.as_str())
                .collect();
            assert_eq!(texts, "速度路程时间", "#{id}: CJK overlay 文本/顺序");
            assert!(
                out.text_overlays.iter().all(|overlay| overlay.size_px > 0.0
                    && overlay.x.is_finite()
                    && overlay.y.is_finite()),
                "#{id}: overlay 几何非法 {:#?}",
                out.text_overlays
            );
        } else {
            assert!(
                out.text_overlays.is_empty(),
                "#{id}: 非 CJK 公式不应有 overlay"
            );
        }
        rendered += 1;
    }
    assert_eq!(
        rendered,
        CORPUS.len(),
        "03 §9.7 / D-76-2：50 条语料应全部可渲染"
    );
}

#[test]
fn corpus_display_style_renders_same_coverage() {
    let mut rendered = 0usize;
    for &(id, latex, level) in CORPUS {
        let out = layout(latex, 16.0, true, ColorRole::Body)
            .unwrap_or_else(|error| panic!("#{id} display ({level}) {latex}: {error}"));
        assert_metrics(id, latex, &out);
        assert!(!out.shapes.is_empty(), "#{id} display: shapes 为空");
        if id == CJK_CORPUS_ID {
            assert_eq!(out.text_overlays.len(), 6, "#{id} display: overlay 数");
        }
        rendered += 1;
    }
    assert_eq!(rendered, CORPUS.len(), "display 风格下的覆盖率不应下降");
}

#[test]
fn corpus_is_deterministic() {
    let mut overlays_seen = 0usize;
    for &(id, latex, _) in CORPUS {
        let first = layout(latex, 16.0, false, ColorRole::Body).unwrap_or_else(|error| {
            panic!("#{id} {latex}: {error}");
        });
        let second = layout(latex, 16.0, false, ColorRole::Body).unwrap_or_else(|error| {
            panic!("#{id} 第二次 {latex}: {error}");
        });
        assert_eq!(first.width, second.width, "#{id} width 不确定");
        assert_eq!(first.ascent, second.ascent, "#{id} ascent 不确定");
        assert_eq!(first.descent, second.descent, "#{id} descent 不确定");
        assert_eq!(
            first.shapes.len(),
            second.shapes.len(),
            "#{id} shape 数不确定"
        );
        assert_eq!(
            first.text_overlays, second.text_overlays,
            "#{id} overlay 不确定"
        );
        overlays_seen += first.text_overlays.len();
    }
    assert_eq!(overlays_seen, 6, "#{CJK_CORPUS_ID}: 语料里的 CJK 字符总数");
}

fn assert_metrics(id: u32, latex: &str, out: &MathLayout) {
    assert!(out.width > 0.0, "#{id} {latex}: width={}", out.width);
    assert!(out.ascent > 0.0, "#{id} {latex}: ascent={}", out.ascent);
    assert!(out.descent >= 0.0, "#{id} {latex}: descent={}", out.descent);
    assert!(out.height().is_finite(), "#{id} {latex}: height 非有限");
    assert!(out.width.is_finite(), "#{id} {latex}: width 非有限");
    assert!(
        out.width <= out.height() * 1000.0,
        "#{id} {latex}: 宽高比异常 ({} x {})",
        out.width,
        out.height()
    );
}
