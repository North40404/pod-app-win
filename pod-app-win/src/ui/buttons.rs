//! 统一按钮组件与层级/尺寸/分组规范（1.0 前 D11 全站按钮清理）。
//!
//! 页面**不再**直接写 `.small()` / `small_button(...)` 或零散手调最小尺寸，统一走这里：
//!
//! - 层级 [`ButtonKind`]：
//!   - `Primary`：强调实底（`accent_strong` + `on_accent`），每屏/每个确认组最多一个；
//!   - `Secondary`：普通描边按钮（默认 egui 外观），取消/刷新/复制/打开目录等；
//!   - `Danger`：危险操作**入口**（danger 文字色 + 普通按钮外观，如「删除联系人…」）；
//!   - `DangerConfirm`：危险操作**最终确认**（danger 实底 + `on_accent`，如「确认删除」）；
//!   - `TextLink`：无边框强调文字入口（如「加载更早的动态」），只用于低强调非危险动作。
//! - 尺寸 [`ButtonSize`]：`Regular` 高 32（弹窗/表单/主按钮/设置页动作），`Compact` 高 28
//!   （页头工具栏/行内操作）。Regular 字号 `font_body`、最小宽 84（`button_min_width_em`）；
//!   Compact 字号 `font_small`、最小宽 56（`button_compact_min_width_em`）。同一组的按钮
//!   必须是同一个 `ButtonSize`。
//! - 分组：弹窗/二次确认组右对齐且**同宽**（取 Regular 最小宽 84 / `dialog_button_size`，
//!   间距 `dialog_action_gap`）；工具栏组右对齐且同高；一行多个平行动作（文件与缓存的
//!   三个按钮）用 [`group_width`] 取共同最小宽。
//! - 图标 + 文字：用 [`icon_button`]（`theme.sizes.button_icon_gap` = 6，可访问文本仍为
//!   「图标 空格 文字」）；不要手拼半角空格或直接放两段文字。

use eframe::egui::{self, RichText};

use crate::theme::ThemeTokens;

/// 按钮层级（见模块注释）。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ButtonKind {
    /// 强调实底主按钮。
    Primary,
    /// 普通次按钮。
    Secondary,
    /// 危险操作入口（danger 文字色 + 普通边框）。
    Danger,
    /// 危险操作最终确认（danger 实底）。
    DangerConfirm,
    /// 无边框文字链接式按钮。
    TextLink,
}

/// 按钮尺寸档。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ButtonSize {
    /// 常规：高 32、字号 `font_body`、最小宽 84（与 `dialog_button_size` 一致）。
    Regular,
    /// 紧凑：高 28、字号 `font_small`、最小宽 56（页头/行内）。
    Compact,
}

impl ButtonKind {
    /// 文字色（填充色见 [`button`]）。
    #[must_use]
    pub const fn text_color(self, theme: &ThemeTokens) -> egui::Color32 {
        match self {
            Self::Primary | Self::DangerConfirm => theme.colors.on_accent,
            Self::Danger => theme.colors.danger,
            Self::TextLink => theme.colors.accent,
            Self::Secondary => theme.colors.text,
        }
    }
}

impl ButtonSize {
    /// 按钮高（点；字号缩放不改固定高度 token）。
    #[must_use]
    pub const fn height(self, theme: &ThemeTokens) -> f32 {
        match self {
            Self::Regular => theme.sizes.control_button_height,
            Self::Compact => theme.sizes.control_button_height_compact,
        }
    }

    /// 按钮字号（Regular = 正文，Compact = 小字）。
    #[must_use]
    pub fn font_size(self, theme: &ThemeTokens) -> f32 {
        match self {
            Self::Regular => theme.font_body(),
            Self::Compact => theme.font_small(),
        }
    }

    /// 单个按钮的最小宽（Regular = `dialog_button_size.x`，Compact = font_body×4）。
    #[must_use]
    pub fn min_width(self, theme: &ThemeTokens) -> f32 {
        match self {
            Self::Regular => theme.dialog_button_size().x,
            Self::Compact => theme.font_body() * theme.sizes.button_compact_min_width_em,
        }
    }

    /// 单个按钮的最小尺寸。
    #[must_use]
    pub fn min_size(self, theme: &ThemeTokens) -> egui::Vec2 {
        egui::vec2(self.min_width(theme), self.height(theme))
    }
}

/// 同一水平组多个按钮的共同最小宽 = max(单按钮最小宽, 最长文案估算宽 + 左右内边距)。
///
/// 文案按字符数估算（CJK 全宽、英文按同宽保守计算）；只用于把同组按钮拉到同宽，
/// 不用于精确排版。`labels` 为空时回落到单按钮最小宽。
#[must_use]
pub fn group_width(theme: &ThemeTokens, size: ButtonSize, labels: &[&str]) -> f32 {
    let font_size = size.font_size(theme);
    let padding = theme.sizes.control_button_padding_x * 2.0;
    labels.iter().fold(size.min_width(theme), |widest, label| {
        widest.max(label.chars().count() as f32 * font_size + padding)
    })
}

/// 同组按钮的共同尺寸（[`group_width`] × 该尺寸档高度），直接传给 `.min_size(...)`。
#[must_use]
pub fn group_size(theme: &ThemeTokens, size: ButtonSize, labels: &[&str]) -> egui::Vec2 {
    egui::vec2(group_width(theme, size, labels), size.height(theme))
}

/// 纯图标按钮：命中区是正方形（边长取该尺寸档高度，28/32），不套用文字按钮最小宽。
/// 必须再配合 `.accessible_name(...)` / hover 文案使用。
pub fn icon_only(
    theme: &ThemeTokens,
    kind: ButtonKind,
    size: ButtonSize,
    icon: &str,
) -> egui::Button<'static> {
    let text = RichText::new(icon.to_owned())
        .size(size.font_size(theme))
        .color(kind.text_color(theme));
    let side = size.height(theme);
    finish(egui::Button::new(text), theme, kind, size).min_size(egui::vec2(side, side))
}

/// 生成统一外观的按钮（最小宽/高内置，可继续 `.min_size(...)` 覆盖为组宽）。
pub fn button(
    theme: &ThemeTokens,
    kind: ButtonKind,
    size: ButtonSize,
    label: impl Into<String>,
) -> egui::Button<'static> {
    let text = RichText::new(label.into())
        .size(size.font_size(theme))
        .color(kind.text_color(theme));
    finish(egui::Button::new(text), theme, kind, size)
}

/// 图标 + 文字按钮：两个 atom 之间用 `button_icon_gap` 间距；可访问文本自动拼为「图标 文字」。
pub fn icon_button(
    theme: &ThemeTokens,
    kind: ButtonKind,
    size: ButtonSize,
    icon: &str,
    label: &str,
) -> egui::Button<'static> {
    let color = kind.text_color(theme);
    let font_size = size.font_size(theme);
    let atoms = (
        RichText::new(icon.to_owned()).size(font_size).color(color),
        RichText::new(label.to_owned()).size(font_size).color(color),
    );
    finish(
        egui::Button::new(atoms).gap(theme.sizes.button_icon_gap),
        theme,
        kind,
        size,
    )
}

fn finish<'a>(
    mut button: egui::Button<'a>,
    theme: &ThemeTokens,
    kind: ButtonKind,
    size: ButtonSize,
) -> egui::Button<'a> {
    button = button.min_size(size.min_size(theme));
    match kind {
        ButtonKind::Primary => button.fill(theme.colors.accent_strong),
        ButtonKind::DangerConfirm => button.fill(theme.colors.danger),
        ButtonKind::TextLink => button.frame(false),
        ButtonKind::Secondary | ButtonKind::Danger => button,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn button_size_tokens_are_32_and_28_with_84_and_56_min_widths() {
        let theme = ThemeTokens::dark();
        assert_eq!(ButtonSize::Regular.height(&theme), 32.0);
        assert_eq!(ButtonSize::Compact.height(&theme), 28.0);
        assert_eq!(ButtonSize::Regular.font_size(&theme), 14.0);
        assert_eq!(ButtonSize::Compact.font_size(&theme), 12.0);
        assert_eq!(ButtonSize::Regular.min_width(&theme), 84.0);
        assert_eq!(
            ButtonSize::Regular.min_size(&theme),
            theme.dialog_button_size()
        );
        assert_eq!(ButtonSize::Compact.min_width(&theme), 56.0);
        assert_eq!(ButtonSize::Compact.min_size(&theme), egui::vec2(56.0, 28.0));
        assert_eq!(theme.sizes.button_icon_gap, 6.0);
        // 字号档只放大文字/派生最小宽，不改固定高度 token。
        let large = ThemeTokens::with_font_scale(1.25);
        assert_eq!(ButtonSize::Regular.height(&large), 32.0);
        assert_eq!(ButtonSize::Compact.height(&large), 28.0);
        assert!((ButtonSize::Regular.min_width(&large) - 105.0).abs() < 0.01);
    }

    #[test]
    fn button_levels_map_to_expected_colors() {
        let theme = ThemeTokens::dark();
        assert_eq!(
            ButtonKind::Primary.text_color(&theme),
            theme.colors.on_accent
        );
        assert_eq!(
            ButtonKind::DangerConfirm.text_color(&theme),
            theme.colors.on_accent
        );
        assert_eq!(ButtonKind::Danger.text_color(&theme), theme.colors.danger);
        assert_eq!(ButtonKind::TextLink.text_color(&theme), theme.colors.accent);
        assert_eq!(ButtonKind::Secondary.text_color(&theme), theme.colors.text);
    }

    #[test]
    fn group_width_gives_parallel_actions_one_shared_width() {
        let theme = ThemeTokens::dark();
        let labels = ["打开数据目录", "打开日志目录", "清空本地缓存"];
        let width = group_width(&theme, ButtonSize::Regular, &labels);
        for label in labels {
            assert_eq!(width, group_width(&theme, ButtonSize::Regular, &[label]));
        }
        // 6 个汉字 × 14 + 左右 12 内边距 = 108 > 最小宽 84。
        assert_eq!(width, 108.0);
        assert_eq!(
            group_width(&theme, ButtonSize::Regular, &["取消", "确认删除"]),
            84.0,
            "短文案不能低于 Regular 最小宽"
        );
        assert_eq!(group_width(&theme, ButtonSize::Regular, &[]), 84.0);
    }

    #[test]
    fn icon_button_accessible_text_keeps_space_separator() {
        let theme = ThemeTokens::dark();
        let button = icon_button(
            &theme,
            ButtonKind::Secondary,
            ButtonSize::Compact,
            "＋",
            "新建 Agent",
        );
        assert_eq!(button.atoms().text().as_deref(), Some("＋ 新建 Agent"));
    }
}
