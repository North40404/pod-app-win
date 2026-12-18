//! 公式清晰度风格（D-77）：小字号下的字重/角标/线条宽度档位。
//!
//! 背景：STIX Two Math 的变量/数字 stem 只有约 0.07–0.08 em，正文 14 px 时
//! ≈1.0–1.1 px；而 egui 0.38 对 `Shape::Mesh`（latex-rust 的字形三角网）**不做抗
//! 锯齿**（`Tessellator::tessellate_mesh` 原样 append），所以 stem 落不到整像素时
//! 会出现「有的笔画 1 px、有的断掉、有的 2 px」——这正是用户截图里
//! 「字母、数字、角标粗细不一」的直接原因（基线 PNG 只有 2 种颜色可复现）。
//!
//! 本模块把低风险可调项收敛成一个值类型，默认档 [`FormulaStyle::CLARITY`]：
//!
//! | 项 | legacy（旧观感） | clarity（默认） | 说明 |
//! |---|---|---|---|
//! | `size_bump_px` | 0.0 | **+1.0** | 基础字号 +1 px（再按 1/32 档量化） |
//! | `script_percent` | 70 | **75** | 上/下标比例（STIX MATH 常量是 70） |
//! | `script_script_percent` | 55 | **60** | 二级上/下标比例（STIX 是 55） |
//! | `rule_scale` | 1.0 | **0.75** | 分数线/根号/上下划线线宽 ×0.75（0.068 em → 0.051 em） |
//! | `antialias` | false | **true** | 给字形三角网加 1 圈 alpha 羽化边（`src/aa.rs`） |
//! | `aa_width_px` | 0.5 | **0.5** | 羽化宽度（逻辑像素；DPR 由 egui 缩放） |
//!
//! **回退旧观感**：环境变量 `POD_MATH_STYLE=legacy`（进程启动时读取一次，
//! 见 [`FormulaStyle::current`]）；测试/A-B 用显式
//! `layout_with_style` / `measure_with_style`，不受环境变量影响。
//!
//! 所有值都进缓存键（[`FormulaStyle::fingerprint`]），同一进程内混用多档不会互相命中。

use std::sync::OnceLock;

/// 环境变量：`POD_MATH_STYLE=legacy|clarity`（默认 `clarity`）。
pub const STYLE_ENV: &str = "POD_MATH_STYLE";

/// 公式清晰度风格：小字号字重/角标/线宽/抗锯齿档位。
///
/// 字段是**解析后**的最终值（比例用百分数、尺寸用逻辑像素），构造后直接生效；
/// 例如 `FormulaStyle { size_bump_px: 2.0, ..FormulaStyle::CLARITY }`。
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct FormulaStyle {
    /// 基础字号增量（逻辑像素，加到调用方传入的 `size_px` 上，再按 1/32 档量化）。
    ///
    /// 公式比正文多半档（+1 px）能显著提高小字号下的笔画覆盖率；`0.0` = 旧行为。
    pub size_bump_px: f32,
    /// 一级上/下标比例（百分数）；STIX Two Math 的 MATH 常量是 70。
    pub script_percent: i16,
    /// 二级上/下标比例（百分数）；STIX Two Math 的 MATH 常量是 55。
    pub script_script_percent: i16,
    /// 规则线（分数线/根号/上下划线）线宽倍率；`1.0` = 用字体 MATH 常量（0.068 em）。
    pub rule_scale: f32,
    /// 是否给字形三角网加 alpha 羽化边（egui 的 `Shape::Mesh` 本身无 AA）。
    pub antialias: bool,
    /// 羽化宽度（逻辑像素）。`0.5` 在 DPR 1–2 下约等于 0.5–1 个物理像素。
    pub aa_width_px: f32,
}

impl FormulaStyle {
    /// 旧观感档（默认关闭新特性；用于 A/B 与回归对照）。
    pub const LEGACY: Self = Self {
        size_bump_px: 0.0,
        script_percent: 70,
        script_script_percent: 55,
        rule_scale: 1.0,
        antialias: false,
        aa_width_px: 0.5,
    };

    /// 默认清晰度档（1.0.0 起）：+1 px、角标 75/60 %、线宽 ×0.75、字形羽化 AA。
    pub const CLARITY: Self = Self {
        size_bump_px: 1.0,
        script_percent: 75,
        script_script_percent: 60,
        rule_scale: 0.75,
        antialias: true,
        aa_width_px: 0.5,
    };

    /// 默认档（= [`Self::CLARITY`]）。
    #[must_use]
    pub const fn new() -> Self {
        Self::CLARITY
    }

    /// 进程级默认风格：读 `POD_MATH_STYLE`（只读一次并缓存）。
    ///
    /// - `legacy` / `old` / `off` → [`Self::LEGACY`]；
    /// - `clarity` / `default` / 未设置 / 无法识别 → [`Self::CLARITY`]。
    #[must_use]
    pub fn current() -> Self {
        static CURRENT: OnceLock<FormulaStyle> = OnceLock::new();
        *CURRENT.get_or_init(|| {
            let raw = std::env::var(STYLE_ENV).ok();
            Self::from_env_value(raw.as_deref())
        })
    }

    /// [`Self::current`] 的纯函数版本（便于测试与宿主显式选择）。
    #[must_use]
    pub fn from_env_value(value: Option<&str>) -> Self {
        let Some(value) = value else {
            return Self::CLARITY;
        };
        match value.trim().to_ascii_lowercase().as_str() {
            "legacy" | "old" | "off" => Self::LEGACY,
            _ => Self::CLARITY,
        }
    }

    /// 应用字号增量后的 em（未量化；量化/范围校验由 `engine` 负责）。
    #[must_use]
    pub fn resolve_size(&self, size_px: f32) -> f32 {
        size_px + self.size_bump_px
    }

    /// 风格指纹（进 L1/L2 缓存键）：字段 bits 的 FNV-1a。
    ///
    /// 同一进程内 A/B 两档不会互相命中；`FONT_REV` 仍单独负责字体/引擎修订。
    #[must_use]
    pub fn fingerprint(&self) -> u64 {
        let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
        let mut feed = |bytes: &[u8]| {
            for byte in bytes {
                hash ^= u64::from(*byte);
                hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
            }
        };
        feed(b"pod-math-style-v1");
        feed(&self.size_bump_px.to_bits().to_le_bytes());
        feed(&self.script_percent.to_le_bytes());
        feed(&self.script_script_percent.to_le_bytes());
        feed(&self.rule_scale.to_bits().to_le_bytes());
        feed(&[u8::from(self.antialias)]);
        feed(&self.aa_width_px.to_bits().to_le_bytes());
        hash
    }

    /// 诊断标签（`legacy` / `clarity` / `custom`）。
    #[must_use]
    pub fn label(&self) -> &'static str {
        if *self == Self::LEGACY {
            "legacy"
        } else if *self == Self::CLARITY {
            "clarity"
        } else {
            "custom"
        }
    }
}

impl Default for FormulaStyle {
    fn default() -> Self {
        Self::CLARITY
    }
}

#[cfg(test)]
mod tests {
    use super::FormulaStyle;

    #[test]
    fn presets_are_stable_and_distinct() {
        let legacy = FormulaStyle::LEGACY;
        let clarity = FormulaStyle::CLARITY;
        assert_eq!(FormulaStyle::default(), clarity);
        assert_ne!(legacy, clarity);
        assert_eq!(legacy.label(), "legacy");
        assert_eq!(clarity.label(), "clarity");
        // clarity 必须比 legacy 更大、更粗、有 AA（否则默认档没有意义）。
        assert!(clarity.size_bump_px - legacy.size_bump_px > 0.5);
        assert!(clarity.script_percent - legacy.script_percent >= 5);
        assert!(clarity.script_script_percent - legacy.script_script_percent >= 5);
        assert!(legacy.rule_scale - clarity.rule_scale > 0.1);
        assert!(clarity.antialias && !legacy.antialias);
    }

    #[test]
    fn fingerprint_is_stable_and_sensitive() {
        assert_eq!(
            FormulaStyle::CLARITY.fingerprint(),
            FormulaStyle::CLARITY.fingerprint()
        );
        assert_ne!(
            FormulaStyle::LEGACY.fingerprint(),
            FormulaStyle::CLARITY.fingerprint()
        );
        let tweaked = FormulaStyle {
            size_bump_px: 1.125,
            ..FormulaStyle::CLARITY
        };
        assert_ne!(tweaked.fingerprint(), FormulaStyle::CLARITY.fingerprint());
    }

    #[test]
    fn env_values_parse_with_safe_default() {
        assert_eq!(FormulaStyle::from_env_value(None), FormulaStyle::CLARITY);
        assert_eq!(
            FormulaStyle::from_env_value(Some("legacy")),
            FormulaStyle::LEGACY
        );
        assert_eq!(
            FormulaStyle::from_env_value(Some("  LeGaCy ")),
            FormulaStyle::LEGACY
        );
        assert_eq!(
            FormulaStyle::from_env_value(Some("clarity")),
            FormulaStyle::CLARITY
        );
        assert_eq!(
            FormulaStyle::from_env_value(Some("bogus")),
            FormulaStyle::CLARITY
        );
    }

    #[test]
    fn resolve_size_adds_bump() {
        assert!((FormulaStyle::LEGACY.resolve_size(14.0) - 14.0).abs() < 1e-6);
        assert!((FormulaStyle::CLARITY.resolve_size(14.0) - 15.0).abs() < 1e-6);
    }
}
