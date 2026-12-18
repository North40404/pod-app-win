//! 颜色角色与调色板（D-76-4：颜色烘进 shapes，因此**角色进缓存键**）。
//!
//! 上游 `latex-rust` 在发射每个 shape 时把颜色写进顶点/矩形填色。本适配层先用
//! 哨兵色发射，再按角色色统一替换（显式 `\color` / `\textcolor` 保留不动），
//! 因此调色板变化 = 换缓存 key + 重排，而不是每帧重着色。

use egui::Color32;

/// 公式语义颜色角色（03 §9.4 的 L1 缓存键之一）。
///
/// 角色由上层富内容层决定：正文段落用 [`Self::Body`]，弱化说明用
/// [`Self::Secondary`]，链接内公式用 [`Self::Link`]，代码/行内代码用
/// [`Self::Code`]，错误提示用 [`Self::Error`]，强调/选中用 [`Self::Accent`]。
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum ColorRole {
    /// 正文（主题 `text_color`）。
    Body,
    /// 次要文本（主题 `weak_text_color`）。
    Secondary,
    /// 链接（主题 `hyperlink_color`）。
    Link,
    /// 代码/等宽语境（monospace 前景色）。
    Code,
    /// 错误（主题 `error_fg_color`）。
    Error,
    /// 强调/选中（主题选中描边色）。
    Accent,
}

impl ColorRole {
    /// 全部角色，便于上层遍历/预热缓存。
    pub const ALL: [Self; 6] = [
        Self::Body,
        Self::Secondary,
        Self::Link,
        Self::Code,
        Self::Error,
        Self::Accent,
    ];

    /// 稳定序号（进缓存键，禁止改变已有取值）。
    #[must_use]
    pub const fn index(self) -> u8 {
        match self {
            Self::Body => 0,
            Self::Secondary => 1,
            Self::Link => 2,
            Self::Code => 3,
            Self::Error => 4,
            Self::Accent => 5,
        }
    }
}

/// 角色 → `Color32` 的调色板。
///
/// 默认是 [`Palette::DARK`]。U1/U3 主题切换时用 [`Palette::from_visuals`] 从
/// `egui::Visuals` 生成，或直接构造后传给 [`crate::measure_with_palette`]。
/// 调色板指纹进缓存键，因此换主题自然换 key。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Palette {
    /// 正文色。
    pub body: Color32,
    /// 次要文本色。
    pub secondary: Color32,
    /// 链接色。
    pub link: Color32,
    /// 代码/等宽前景色。
    pub code: Color32,
    /// 错误色。
    pub error: Color32,
    /// 强调/选中色。
    pub accent: Color32,
}

impl Palette {
    /// 深色主题默认配色（与 `desktop/01` 的深色 token 近似；U1 可覆盖）。
    pub const DARK: Self = Self {
        body: Color32::from_rgb(0xE6, 0xED, 0xF3),
        secondary: Color32::from_rgb(0x9B, 0xA7, 0xB4),
        link: Color32::from_rgb(0x6C, 0xB6, 0xFF),
        code: Color32::from_rgb(0xE0, 0x6C, 0x75),
        error: Color32::from_rgb(0xF4, 0x71, 0x71),
        accent: Color32::from_rgb(0xC5, 0x8A, 0xFF),
    };

    /// 浅色主题默认配色。
    pub const LIGHT: Self = Self {
        body: Color32::from_rgb(0x1F, 0x23, 0x28),
        secondary: Color32::from_rgb(0x59, 0x63, 0x6E),
        link: Color32::from_rgb(0x09, 0x69, 0xDA),
        code: Color32::from_rgb(0x95, 0x38, 0x00),
        error: Color32::from_rgb(0xCF, 0x22, 0x2E),
        accent: Color32::from_rgb(0x82, 0x50, 0xDF),
    };

    /// 深色默认调色板（[`Self::DARK`]）。
    #[must_use]
    pub const fn dark() -> Self {
        Self::DARK
    }

    /// 浅色默认调色板（[`Self::LIGHT`]）。
    #[must_use]
    pub const fn light() -> Self {
        Self::LIGHT
    }

    /// 从 egui 主题生成（U1 `Visuals` 直接可用）。
    ///
    /// egui 没有独立的代码前景色，`Code` 取正文色；`Accent` 取选中描边色。
    #[must_use]
    pub fn from_visuals(visuals: &egui::Visuals) -> Self {
        Self {
            body: visuals.text_color(),
            secondary: visuals.weak_text_color(),
            link: visuals.hyperlink_color,
            code: visuals.text_color(),
            error: visuals.error_fg_color,
            accent: visuals.selection.stroke.color,
        }
    }

    /// 取角色对应颜色。
    #[must_use]
    pub const fn color(&self, role: ColorRole) -> Color32 {
        match role {
            ColorRole::Body => self.body,
            ColorRole::Secondary => self.secondary,
            ColorRole::Link => self.link,
            ColorRole::Code => self.code,
            ColorRole::Error => self.error,
            ColorRole::Accent => self.accent,
        }
    }

    /// 调色板指纹（进缓存键；颜色变化 → 新 key → 重排一次）。
    #[must_use]
    pub fn fingerprint(&self) -> u64 {
        // FNV-1a：不依赖 std 的随机播种，跨调用稳定。
        let mut hash = 0xcbf2_9ce4_8422_2325_u64;
        for color in [
            self.body,
            self.secondary,
            self.link,
            self.code,
            self.error,
            self.accent,
        ] {
            for byte in color.to_array() {
                hash ^= u64::from(byte);
                hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
            }
        }
        hash
    }
}

impl Default for Palette {
    fn default() -> Self {
        Self::DARK
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fingerprint_changes_with_color() {
        let dark = Palette::DARK;
        let mut light = Palette::LIGHT;
        assert_ne!(dark.fingerprint(), light.fingerprint());
        light.body = dark.body;
        assert_ne!(dark.fingerprint(), light.fingerprint());
        assert_eq!(dark.fingerprint(), Palette::DARK.fingerprint());
    }

    #[test]
    fn role_indices_are_unique() {
        let mut seen = [false; 6];
        for role in ColorRole::ALL {
            let index = usize::from(role.index());
            assert!(!seen[index], "duplicate index for {role:?}");
            seen[index] = true;
        }
    }

    #[test]
    fn from_visuals_maps_theme_fields() {
        let visuals = egui::Visuals::dark();
        let palette = Palette::from_visuals(&visuals);
        assert_eq!(palette.body, visuals.text_color());
        assert_eq!(palette.link, visuals.hyperlink_color);
        assert_eq!(palette.error, visuals.error_fg_color);
        assert_eq!(palette.color(ColorRole::Body), palette.body);
    }
}
