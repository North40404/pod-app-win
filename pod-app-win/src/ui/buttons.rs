//! 统一按钮组件与层级/尺寸/分组规范（1.0 前 D11 全站按钮清理）。
//!
//! 页面**不再**直接写 `.small()` / `small_button(...)` 或零散手调最小尺寸，统一走这里：
//!
//! - 层级 [`ButtonKind`]：
//!   - `Primary`：强调实底（enabled：`accent_strong` + `on_accent`）；disabled 显式用 U-08
//!     语义 token（`primary_disabled_bg/text/border`），不走 egui 半透明叠色；每屏/每个确认组最多一个；
//!   - `Secondary`：ghost 次按钮：常态无边框透明底；鼠标 hover 只显示浅底不描边；
//!     只有键盘导航 focus（`keyboard_focus_visible`）才画 `focus_ring` 描边；
//!   - `Danger`：危险操作**入口**：红字 ghost（hover 浅红底无红边；键盘 focus 红 focus ring）；
//!   - `DangerConfirm`：危险操作**最终确认**：同样红字 ghost；鼠标 hover 浅红底无红边；
//!     键盘 focus 红 focus ring（不再红底白字，如「确认删除」）；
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
//! - ghost 状态统一由 [`ButtonWidget`] 的 `Widget::ui` 在 `ui.style` 局部覆盖后绘制：
//!   inactive/noninteractive 无 fill/stroke；hovered 只上浅底（不描边）；active（含 clicked /
//!   pointer-down）只上浅底、不画描边；disabled 显式 `colors.disabled_text`、无边框、不依赖
//!   半透明叠色。**所有 ButtonWidget 的 focus ring 只在 `keyboard_focus_visible`（真实键盘
//!   导航焦点）时由 `ButtonWidget::ui` 手动画**，鼠标点击/request_focus 不留蓝边（task-29）。
//!   Primary enabled 蓝底白字与 TextLink 原样保留；disabled Primary 使用 U-08 雾蓝 token。

use std::ops::Deref;

use eframe::egui::{self, RichText};

use crate::theme::ThemeTokens;

/// 按钮层级（见模块注释）。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ButtonKind {
    /// 强调实底主按钮。
    Primary,
    /// 普通次按钮（ghost：常态无边框透明底，hover 浅底；键盘 focus 才 focus ring）。
    Secondary,
    /// 危险操作入口（红字 ghost；hover 浅红底、键焦红 focus ring）。
    Danger,
    /// 危险操作最终确认（红字 ghost；hover 浅红底、键焦红 focus ring）。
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
            Self::Primary => theme.colors.on_accent,
            Self::Danger | Self::DangerConfirm => theme.colors.danger,
            Self::TextLink => theme.colors.accent,
            Self::Secondary => theme.colors.text,
        }
    }

    /// 是否走 ghost 规范（Secondary / Danger / DangerConfirm）。Primary 与 TextLink 保持原样。
    #[must_use]
    pub const fn is_ghost(self) -> bool {
        matches!(self, Self::Secondary | Self::Danger | Self::DangerConfirm)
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

/// 按钮文字内容（用于 disabled 时按 `disabled_text` 重建；正常态直接复用 inner）。
#[derive(Clone, Debug)]
enum ButtonContent {
    Text(String),
    IconText {
        icon: String,
        label: String,
    },
    /// 纯图标 + 自定义字形字号（task-56：📎视觉 18–20px 但命中区仍按 ButtonSize 高度）。
    IconOnly {
        icon: String,
        font_size: f32,
    },
}

impl ButtonContent {
    fn to_button(
        &self,
        theme: &ThemeTokens,
        size: ButtonSize,
        text_color: egui::Color32,
    ) -> egui::Button<'static> {
        let font_size = size.font_size(theme);
        match self {
            Self::Text(text) => egui::Button::new(
                RichText::new(text.clone())
                    .size(font_size)
                    .color(text_color),
            ),
            Self::IconText { icon, label } => egui::Button::new((
                RichText::new(icon.clone())
                    .size(font_size)
                    .color(text_color),
                RichText::new(label.clone())
                    .size(font_size)
                    .color(text_color),
            ))
            .gap(theme.sizes.button_icon_gap),
            Self::IconOnly {
                icon,
                font_size: glyph_size,
            } => egui::Button::new(
                RichText::new(icon.clone())
                    .size(*glyph_size)
                    // task-56：22–24px 字号的行高会撑破 32 高按钮；行高上限 24px，
                    // 让 32px 高 token 与发送按钮保持同一行中线。
                    .line_height(Some((*glyph_size).min(24.0)))
                    .color(text_color),
            ),
        }
    }
}

/// 统一按钮 widget：返回类型兼容旧 `egui::Button` 只读访问（`Deref`）与 `.min_size(...)`，
/// 但绘制走 [`ButtonWidget::ui`] 的 ghost 状态层。
pub struct ButtonWidget {
    inner: egui::Button<'static>,
    theme: ThemeTokens,
    kind: ButtonKind,
    size: ButtonSize,
    content: ButtonContent,
    min_size: egui::Vec2,
}

impl ButtonWidget {
    /// 与 `egui::Button::min_size` 同名同义：覆盖组宽/图标正方形命中区。
    #[must_use]
    pub fn min_size(mut self, min_size: egui::Vec2) -> Self {
        self.min_size = min_size;
        self.inner = self.inner.min_size(min_size);
        self
    }
}

impl Deref for ButtonWidget {
    type Target = egui::Button<'static>;

    fn deref(&self) -> &Self::Target {
        &self.inner
    }
}

impl egui::Widget for ButtonWidget {
    fn ui(self, ui: &mut egui::Ui) -> egui::Response {
        let Self {
            inner,
            theme,
            kind,
            size,
            content,
            min_size,
        } = self;
        let enabled = ui.is_enabled();
        // task-57：`IconOnly`（24px 大字形）若沿用 12px 左右 button_padding 会把 32px 命中区
        // 撑宽成 48.7px 长条；该专用类型清掉横向 padding，字形在 min_size 方框内自行居中。
        let scaled_icon = matches!(&content, ButtonContent::IconOnly { .. });
        // U-08：Primary disabled 用专用雾蓝语义 token 显式绘制，不走 egui 半透明叠加。
        let primary_disabled = kind == ButtonKind::Primary && !enabled;
        let button = if kind.is_ghost() {
            if enabled {
                inner
            } else {
                // disabled：不靠 `ui.disable()` 的半透明叠色（红字会被染粉）；显式灰字 + 清掉 opacity。
                // 顺序关键：先 finish_inner（它会写默认 min_size），再套调用方的自定义 min_size，
                // 否则 disabled 会丢组宽 / icon_only 正方形命中区（task-24 必修）。
                finish_inner(
                    content.to_button(&theme, size, theme.colors.disabled_text),
                    &theme,
                    kind,
                    size,
                )
                .min_size(min_size)
            }
        } else if primary_disabled {
            // 2026-12-21 无蓝底回调：bg/border transparent + text #68646D（手机深色 disabled 参照）；min_size 与 enabled 完全一致。
            finish_inner(
                content.to_button(&theme, size, theme.colors.primary_disabled_text),
                &theme,
                kind,
                size,
            )
            .min_size(min_size)
            .fill(theme.colors.primary_disabled_bg)
            .stroke(egui::Stroke::new(
                theme.sizes.line_width,
                theme.colors.primary_disabled_border,
            ))
        } else {
            inner
        };
        let old_style = ui.style().clone();
        let mut style = (*old_style).clone();
        if kind.is_ghost() {
            apply_ghost_visuals(&mut style, &theme, kind, enabled);
        } else {
            // egui 把 has_focus / clicked / pointer-down 都算 WidgetState::Active，且默认
            // active.bg_stroke=accent；鼠标点击/request_focus 后会遗留蓝边（task-29 反馈）。
            // 统一由下方 `keyboard_focus_visible` 手动画键盘焦点环，先清默认 active 描边。
            style.visuals.widgets.active.bg_stroke = egui::Stroke::NONE;
        }
        if scaled_icon {
            style.spacing.button_padding.x = 0.0;
        }
        ui.set_style(style);
        let old_opacity = ui.opacity();
        // ghost disabled 与 Primary disabled 都显式配色，清掉 ui.disable() 的全局半透明叠色。
        let force_opaque = !enabled && (kind.is_ghost() || primary_disabled);
        if force_opaque {
            ui.set_opacity(1.0);
        }
        let response = ui.add(button);
        if force_opaque {
            ui.set_opacity(old_opacity);
        }
        ui.set_style(old_style);
        if enabled && crate::ui::keyboard_focus_visible(&response) {
            paint_button_focus_ring(ui, &theme, &response, kind);
        }
        response
    }
}

/// 纯图标按钮：命中区是正方形（边长取该尺寸档高度，28/32），不套用文字按钮最小宽。
/// 必须再配合 `.accessible_name(...)` / hover 文案使用。
pub fn icon_only(
    theme: &ThemeTokens,
    kind: ButtonKind,
    size: ButtonSize,
    icon: &str,
) -> ButtonWidget {
    let content = ButtonContent::Text(icon.to_owned());
    finish(
        content.to_button(theme, size, kind.text_color(theme)),
        theme,
        kind,
        size,
        content,
    )
    .min_size(egui::vec2(size.height(theme), size.height(theme)))
}

/// 纯图标按钮（可指定字形字号）：仍走 `ButtonWidget` 的 ghost / 键盘 focus / min_size 规范，
/// 默认命中区为 `size.height(theme)` 正方形；需要更宽命中区（如 task-56 📎 72×32）时由调用方
/// 继续 `.min_size(...)`。与 [`icon_only`] 相同，必须配 `.accessible_name(...)` / hover 文案。
pub fn icon_only_sized(
    theme: &ThemeTokens,
    kind: ButtonKind,
    size: ButtonSize,
    icon: &str,
    glyph_size: f32,
) -> ButtonWidget {
    let content = ButtonContent::IconOnly {
        icon: icon.to_owned(),
        font_size: glyph_size,
    };
    finish(
        content.to_button(theme, size, kind.text_color(theme)),
        theme,
        kind,
        size,
        content,
    )
    .min_size(egui::vec2(size.height(theme), size.height(theme)))
}

/// 生成统一外观的按钮（最小宽/高内置，可继续 `.min_size(...)` 覆盖为组宽）。
pub fn button(
    theme: &ThemeTokens,
    kind: ButtonKind,
    size: ButtonSize,
    label: impl Into<String>,
) -> ButtonWidget {
    let content = ButtonContent::Text(label.into());
    finish(
        content.to_button(theme, size, kind.text_color(theme)),
        theme,
        kind,
        size,
        content,
    )
}

/// 图标 + 文字按钮：两个 atom 之间用 `button_icon_gap` 间距；可访问文本自动拼为「图标 文字」。
pub fn icon_button(
    theme: &ThemeTokens,
    kind: ButtonKind,
    size: ButtonSize,
    icon: &str,
    label: &str,
) -> ButtonWidget {
    let content = ButtonContent::IconText {
        icon: icon.to_owned(),
        label: label.to_owned(),
    };
    finish(
        content.to_button(theme, size, kind.text_color(theme)),
        theme,
        kind,
        size,
        content,
    )
}

fn finish(
    button: egui::Button<'static>,
    theme: &ThemeTokens,
    kind: ButtonKind,
    size: ButtonSize,
    content: ButtonContent,
) -> ButtonWidget {
    let min_size = size.min_size(theme);
    let inner = finish_inner(button.min_size(min_size), theme, kind, size);
    ButtonWidget {
        inner,
        theme: theme.clone(),
        kind,
        size,
        content,
        min_size,
    }
}

fn finish_inner(
    mut button: egui::Button<'static>,
    theme: &ThemeTokens,
    kind: ButtonKind,
    size: ButtonSize,
) -> egui::Button<'static> {
    button = button.min_size(size.min_size(theme));
    match kind {
        ButtonKind::Primary => button.fill(theme.colors.accent_strong),
        ButtonKind::TextLink => button.frame(false),
        // ghost：常态透明无边框；hovered/active 只浅底；focus ring 由 ButtonWidget::ui 手动画。
        ButtonKind::Secondary | ButtonKind::Danger | ButtonKind::DangerConfirm => {
            button.frame_when_inactive(false)
        }
    }
}

/// 危险 ghost 的 hover/focus 浅红底（danger token 的低透明度混合；不写死 RGB；无 hover 边）。
fn danger_ghost_fill(theme: &ThemeTokens) -> egui::Color32 {
    let danger = theme.colors.danger;
    egui::Color32::from_rgba_unmultiplied(danger.r(), danger.g(), danger.b(), 36)
}

/// 把局部 `Style` 的按钮状态视觉改成 ghost 规范。
///
/// - idle（inactive/noninteractive）：fill/stroke 全透明、无 expansion（不改布局）。
/// - hovered（鼠标悬停、无键盘 focus）：只画浅底，**不画描边**（Danger* 为浅红底、无红边）。
/// - active（egui 也把 clicked / pointer-down 当 active）：只保留浅底，不画描边；
///   键盘 focus ring 统一由 [`ButtonWidget`] 的 `keyboard_focus_visible` 分支手动画
///   （Secondary 用 `focus_ring`，Danger/DangerConfirm 用红 `danger`）。
/// - disabled：所有状态透明无边框、灰字（按钮文字也显式用 `disabled_text`）。
fn apply_ghost_visuals(
    style: &mut egui::Style,
    theme: &ThemeTokens,
    kind: ButtonKind,
    enabled: bool,
) {
    let line = theme.sizes.line_width;
    let widgets = &mut style.visuals.widgets;
    let all = [
        &mut widgets.inactive,
        &mut widgets.hovered,
        &mut widgets.active,
        &mut widgets.noninteractive,
    ];
    for visuals in all {
        visuals.weak_bg_fill = egui::Color32::TRANSPARENT;
        visuals.bg_fill = egui::Color32::TRANSPARENT;
        visuals.bg_stroke = egui::Stroke::NONE;
        visuals.expansion = 0.0;
    }
    if enabled {
        let danger_kind = kind == ButtonKind::Danger || kind == ButtonKind::DangerConfirm;
        let hover_fill = if danger_kind {
            danger_ghost_fill(theme)
        } else {
            theme.colors.selected_bg
        };
        // hover（非键盘 focus）只显示浅底；不画蓝边/红边。
        widgets.hovered.weak_bg_fill = hover_fill;
        widgets.hovered.bg_fill = hover_fill;
        widgets.hovered.bg_stroke = egui::Stroke::NONE;
        // active（egui: has_focus || clicked || pointer-down）：只保留浅底、不画描边。
        // 键盘 focus ring 由 ButtonWidget::ui 按 focused_via 手动画（task-29）。
        widgets.active.weak_bg_fill = hover_fill;
        widgets.active.bg_fill = hover_fill;
        widgets.active.bg_stroke = egui::Stroke::NONE;
    } else {
        let disabled = egui::Stroke::new(line, theme.colors.disabled_text);
        for visuals in [
            &mut widgets.inactive,
            &mut widgets.hovered,
            &mut widgets.active,
            &mut widgets.noninteractive,
        ] {
            visuals.fg_stroke = disabled;
        }
    }
}

/// ghost/按钮 keyboard focus 的 ring 颜色（与旧 active 口径一致：Danger* 红，其余 focus_ring）。
fn button_focus_color(theme: &ThemeTokens, kind: ButtonKind) -> egui::Color32 {
    if kind == ButtonKind::Danger || kind == ButtonKind::DangerConfirm {
        theme.colors.danger
    } else {
        theme.colors.focus_ring
    }
}

/// 按钮的 keyboard-only focus ring（1px Inside，radius_m，与 collapsible/rows 同套）。
fn paint_button_focus_ring(
    ui: &egui::Ui,
    theme: &ThemeTokens,
    response: &egui::Response,
    kind: ButtonKind,
) {
    ui.painter().rect_stroke(
        response.rect,
        theme.sizes.radius_m as u8,
        egui::Stroke::new(theme.sizes.line_width, button_focus_color(theme, kind)),
        egui::StrokeKind::Inside,
    );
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
            theme.colors.danger,
            "危险最终确认也必须是红字 ghost（不再红底白字）"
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
    fn ghost_kinds_are_secondary_danger_and_danger_confirm_only() {
        assert!(ButtonKind::Secondary.is_ghost());
        assert!(ButtonKind::Danger.is_ghost());
        assert!(ButtonKind::DangerConfirm.is_ghost());
        assert!(!ButtonKind::Primary.is_ghost());
        assert!(!ButtonKind::TextLink.is_ghost());
    }

    #[test]
    fn ghost_visuals_idle_flat_hover_fill_only_and_active_state_has_no_stroke() {
        let theme = ThemeTokens::dark();
        for kind in [
            ButtonKind::Secondary,
            ButtonKind::Danger,
            ButtonKind::DangerConfirm,
        ] {
            let mut style = egui::Style::default();
            apply_ghost_visuals(&mut style, &theme, kind, true);
            let widgets = &style.visuals.widgets;
            for idle in [&widgets.inactive, &widgets.noninteractive] {
                assert_eq!(
                    idle.weak_bg_fill,
                    egui::Color32::TRANSPARENT,
                    "{kind:?} 常态透明底"
                );
                assert_eq!(
                    idle.bg_fill,
                    egui::Color32::TRANSPARENT,
                    "{kind:?} 常态透明底"
                );
                assert_eq!(idle.bg_stroke, egui::Stroke::NONE, "{kind:?} 常态无边框");
                assert_eq!(idle.expansion, 0.0, "{kind:?} 常态不改布局");
            }
            let danger_kind = matches!(kind, ButtonKind::Danger | ButtonKind::DangerConfirm);
            let hover_fill = if danger_kind {
                danger_ghost_fill(&theme)
            } else {
                theme.colors.selected_bg
            };
            // 鼠标 hover：只浅底、无描边（Danger 是浅红底 + 无红边）。
            assert_eq!(widgets.hovered.weak_bg_fill, hover_fill);
            assert_eq!(widgets.hovered.bg_fill, hover_fill);
            assert_eq!(
                widgets.hovered.bg_stroke,
                egui::Stroke::NONE,
                "{kind:?} hover 不得显示蓝边/红边"
            );
            // task-29：egui active 还包含 clicked / pointer-down，不得在 style 里画 focus 描边；
            // 键盘焦点环改由 ButtonWidget::ui 用 focused_via 手动画。
            assert_eq!(widgets.active.weak_bg_fill, hover_fill);
            assert_eq!(widgets.active.bg_fill, hover_fill);
            assert_eq!(
                widgets.active.bg_stroke,
                egui::Stroke::NONE,
                "{kind:?} active state 不得自画蓝边/红边"
            );
            if danger_kind {
                assert_eq!(kind.text_color(&theme), theme.colors.danger);
            }
        }
    }

    #[test]
    fn ghost_disabled_is_gray_text_without_border_or_fill() {
        let theme = ThemeTokens::dark();
        for kind in [
            ButtonKind::Secondary,
            ButtonKind::Danger,
            ButtonKind::DangerConfirm,
        ] {
            let mut style = egui::Style::default();
            apply_ghost_visuals(&mut style, &theme, kind, false);
            let widgets = &style.visuals.widgets;
            for visuals in [
                &widgets.inactive,
                &widgets.hovered,
                &widgets.active,
                &widgets.noninteractive,
            ] {
                assert_eq!(visuals.weak_bg_fill, egui::Color32::TRANSPARENT);
                assert_eq!(visuals.bg_fill, egui::Color32::TRANSPARENT);
                assert_eq!(visuals.bg_stroke, egui::Stroke::NONE);
                assert_eq!(visuals.fg_stroke.color, theme.colors.disabled_text);
            }
        }
    }

    #[test]
    fn button_widget_keeps_egui_atoms_and_custom_min_size_for_group_width() {
        let theme = ThemeTokens::dark();
        let button = button(&theme, ButtonKind::Secondary, ButtonSize::Regular, "取消")
            .min_size(egui::vec2(108.0, 32.0));
        assert_eq!(button.min_size, egui::vec2(108.0, 32.0));
        assert_eq!(button.atoms().text().as_deref(), Some("取消"));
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

    #[test]
    fn ghost_button_render_is_idle_flat_then_hover_shows_light_fill_without_border() {
        use crate::ui::dialog::test_support;

        let ctx = egui::Context::default();
        let theme = ThemeTokens::dark();
        theme.apply(&ctx);
        let (rect, idle) = test_support::run(&ctx, Vec::new(), |ui| {
            ui.add(button(
                &theme,
                ButtonKind::Secondary,
                ButtonSize::Compact,
                "取消",
            ))
            .rect
        });
        let idle_surfaces: Vec<(egui::Color32, egui::Stroke)> = idle
            .shapes
            .iter()
            .filter_map(|clipped| match &clipped.shape {
                egui::Shape::Rect(shape) if shape.rect.intersects(rect) => {
                    Some((shape.fill, shape.stroke))
                }
                _ => None,
            })
            .collect();
        idle.drop_without_applying_deltas();
        assert!(
            idle_surfaces.iter().all(|(fill, stroke)| {
                *fill == egui::Color32::TRANSPARENT && stroke.width == 0.0
            }),
            "ghost 常态必须透明底、无描边：{idle_surfaces:?}"
        );
        // 指针移入 → 下一帧读取上一帧 Hovered 状态：只绘制浅底、不画描边（task-25 最新口径）。
        let center = rect.center();
        let (_, moved) = test_support::run(&ctx, vec![egui::Event::PointerMoved(center)], |ui| {
            ui.add(button(
                &theme,
                ButtonKind::Secondary,
                ButtonSize::Compact,
                "取消",
            ));
        });
        moved.drop_without_applying_deltas();
        let (_, hover) = test_support::run(&ctx, Vec::new(), |ui| {
            ui.add(button(
                &theme,
                ButtonKind::Secondary,
                ButtonSize::Compact,
                "取消",
            ));
        });
        let hover_surfaces: Vec<(egui::Color32, egui::Stroke)> = hover
            .shapes
            .iter()
            .filter_map(|clipped| match &clipped.shape {
                egui::Shape::Rect(shape) if shape.rect.intersects(rect) => {
                    Some((shape.fill, shape.stroke))
                }
                _ => None,
            })
            .collect();
        hover.drop_without_applying_deltas();
        assert!(
            hover_surfaces
                .iter()
                .any(|(fill, stroke)| *fill == theme.colors.selected_bg && stroke.width == 0.0),
            "ghost hover 应只有 selected_bg 浅底、无描边：{hover_surfaces:?}"
        );
        assert!(
            hover_surfaces.iter().all(|(_, stroke)| stroke.width == 0.0),
            "ghost hover 不得显示蓝边/红边：{hover_surfaces:?}"
        );
    }
    fn button_focus_stroke_count(
        output: &egui::FullOutput,
        theme: &ThemeTokens,
        kind: ButtonKind,
        rect: egui::Rect,
    ) -> usize {
        let color = button_focus_color(theme, kind);
        output
            .shapes
            .iter()
            .filter(|clipped| match &clipped.shape {
                egui::Shape::Rect(shape) => {
                    shape.stroke.width > 0.0
                        && shape.stroke.color == color
                        && shape.rect.intersects(rect)
                }
                _ => false,
            })
            .count()
    }

    /// task-29：所有 ButtonWidget 类型只有真实 Tab（focused_via=Next）才画焦点环；
    /// request_focus（via=None，即使 has_focus=true）不画。
    #[test]
    fn button_focus_ring_is_keyboard_only_for_all_kinds() {
        use crate::ui::dialog::test_support;
        use crate::ui::{keyboard_focus_visible, tab_key_event};

        for kind in [
            ButtonKind::Secondary,
            ButtonKind::Danger,
            ButtonKind::DangerConfirm,
            ButtonKind::Primary,
            ButtonKind::TextLink,
        ] {
            // Tab 正例：从无焦点开始。
            let theme = ThemeTokens::dark();
            let ctx = egui::Context::default();
            theme.apply(&ctx);
            let (rect, first) = test_support::run(&ctx, Vec::new(), |ui| {
                ui.add(button(&theme, kind, ButtonSize::Compact, "取消"))
            });
            let rect = rect.rect;
            assert_eq!(button_focus_stroke_count(&first, &theme, kind, rect), 0);
            first.drop_without_applying_deltas();
            let mut via = None;
            let mut visible = false;
            let (_, tabbed) = test_support::run(&ctx, vec![tab_key_event()], |ui| {
                let response = ui.add(button(&theme, kind, ButtonSize::Compact, "取消"));
                via = response.focused_via();
                visible = keyboard_focus_visible(&response);
            });
            assert_eq!(via, Some(egui::FocusDirection::Next), "{kind:?} Tab via");
            assert!(visible, "{kind:?} Tab 必须判 keyboard focus");
            assert_eq!(
                button_focus_stroke_count(&tabbed, &theme, kind, rect),
                1,
                "{kind:?} Tab focus 必须恰好 1 个 focus_ring"
            );
            tabbed.drop_without_applying_deltas();

            // request_focus 反例：has_focus=true 但 via=None → no ring。
            let ctx = egui::Context::default();
            theme.apply(&ctx);
            let mut id = None;
            let (_, warm) = test_support::run(&ctx, Vec::new(), |ui| {
                let response = ui.add(button(&theme, kind, ButtonSize::Compact, "取消"));
                id = Some(response.id);
                response.rect
            });
            warm.drop_without_applying_deltas();
            ctx.memory_mut(|memory| memory.request_focus(id.expect("button id")));
            let mut request_via = None;
            let mut request_visible = true;
            let (rect, requested) = test_support::run(&ctx, Vec::new(), |ui| {
                let response = ui.add(button(&theme, kind, ButtonSize::Compact, "取消"));
                request_via = response.focused_via();
                request_visible = keyboard_focus_visible(&response);
                response.rect
            });
            assert_eq!(request_via, Some(egui::FocusDirection::None));
            assert!(!request_visible);
            assert_eq!(
                button_focus_stroke_count(&requested, &theme, kind, rect),
                0,
                "{kind:?} request_focus 不得显示 focus_ring"
            );
            requested.drop_without_applying_deltas();
        }
    }

    /// task-29：鼠标点击（无键盘焦点前置）不产生 focus ring，也不再有默认 active 蓝边。
    #[test]
    fn button_pointer_click_does_not_leave_focus_ring() {
        use crate::ui::dialog::test_support;
        use crate::ui::keyboard_focus_visible;

        for kind in [
            ButtonKind::Secondary,
            ButtonKind::Danger,
            ButtonKind::DangerConfirm,
            ButtonKind::Primary,
            ButtonKind::TextLink,
        ] {
            let theme = ThemeTokens::dark();
            let ctx = egui::Context::default();
            theme.apply(&ctx);
            let (rect, warm) = test_support::run(&ctx, Vec::new(), |ui| {
                ui.add(button(&theme, kind, ButtonSize::Compact, "取消"))
            });
            let rect = rect.rect;
            warm.drop_without_applying_deltas();
            let (click_state, clicked) = test_support::click(&ctx, rect.center(), |ui| {
                let response = ui.add(button(&theme, kind, ButtonSize::Compact, "取消"));
                (keyboard_focus_visible(&response), response.focused_via())
            });
            assert!(
                !click_state.0,
                "{kind:?} 点击不得产生 keyboard focus ring：{click_state:?}"
            );
            assert_eq!(
                button_focus_stroke_count(&clicked, &theme, kind, rect),
                0,
                "{kind:?} 点击后不得遗留 active 蓝边"
            );
            clicked.drop_without_applying_deltas();
        }
    }

    fn render_button_rect(
        ctx: &egui::Context,
        enabled: bool,
        mut build: impl FnMut() -> ButtonWidget,
    ) -> egui::Rect {
        let (rect, output) = crate::ui::dialog::test_support::run(ctx, Vec::new(), |ui| {
            ui.add_enabled(enabled, build()).rect
        });
        output.drop_without_applying_deltas();
        rect
    }

    #[test]
    fn disabled_ghost_preserves_custom_group_width_and_icon_hit_area() {
        let ctx = egui::Context::default();
        let theme = ThemeTokens::dark();
        theme.apply(&ctx);

        // 设置「文件与缓存」：下载组「更改下载位置… / 恢复默认」同宽；恢复默认 disabled 仍保持组宽。
        let download_group =
            group_size(&theme, ButtonSize::Regular, &["更改下载位置…", "恢复默认"]);
        assert!(download_group.x > ButtonSize::Regular.min_width(&theme));
        let enabled_rect = render_button_rect(&ctx, true, || {
            button(
                &theme,
                ButtonKind::Secondary,
                ButtonSize::Regular,
                "恢复默认",
            )
            .min_size(download_group)
        });
        let disabled_rect = render_button_rect(&ctx, false, || {
            button(
                &theme,
                ButtonKind::Secondary,
                ButtonSize::Regular,
                "恢复默认",
            )
            .min_size(download_group)
        });
        assert_eq!(enabled_rect.size(), download_group);
        assert_eq!(
            disabled_rect.size(),
            download_group,
            "disabled 的「恢复默认」不得回退到默认 84 宽"
        );

        // 设置「账号与设备」：Compact 组「复制设备 ID / 登出 / 忘记本机密钥」；危险入口 disabled 仍同宽。
        let account_group = group_size(
            &theme,
            ButtonSize::Compact,
            &["复制设备 ID", "登出", "忘记本机密钥"],
        );
        assert!(account_group.x > ButtonSize::Compact.min_width(&theme));
        let enabled_rect = render_button_rect(&ctx, true, || {
            button(
                &theme,
                ButtonKind::Danger,
                ButtonSize::Compact,
                "忘记本机密钥",
            )
            .min_size(account_group)
        });
        let disabled_rect = render_button_rect(&ctx, false, || {
            button(
                &theme,
                ButtonKind::Danger,
                ButtonSize::Compact,
                "忘记本机密钥",
            )
            .min_size(account_group)
        });
        assert_eq!(enabled_rect.width(), account_group.x);
        assert_eq!(disabled_rect.width(), account_group.x);
        assert_eq!(enabled_rect.height(), disabled_rect.height());

        // icon_only 的自定义命中区 disabled 时不得回退成 Compact 默认 56 宽。
        // 注：实际命中区由图标内容宽 + button padding（34.8×32）决定，不是理想 28×28；
        // 本回归只要求 disabled 与 enabled 完全一致（修复前会变成 56×32）。
        let enabled_icon = render_button_rect(&ctx, true, || {
            icon_only(&theme, ButtonKind::Secondary, ButtonSize::Compact, "⚙")
        });
        let disabled_icon = render_button_rect(&ctx, false, || {
            icon_only(&theme, ButtonKind::Secondary, ButtonSize::Compact, "⚙")
        });
        assert_eq!(enabled_icon, disabled_icon);
        assert!(
            disabled_icon.width() < ButtonSize::Compact.min_width(&theme),
            "disabled icon 不得回退到 Compact 默认宽度：{disabled_icon:?}"
        );
    }
    /// U-08：Primary disabled 用显式雾蓝语义 token（非 egui 半透明叠加），enabled 主蓝不变；
    /// min_size/字号不变；disabled 仍不可点击。
    #[test]
    fn primary_disabled_uses_semantic_tokens_same_geometry_and_is_not_clickable() {
        use crate::ui::dialog::test_support;

        let theme = ThemeTokens::dark();
        let ctx = egui::Context::default();
        theme.apply(&ctx);
        let required = egui::vec2(120.0, 32.0);
        let mut enabled_rect = egui::Rect::NOTHING;
        let mut disabled_rect = egui::Rect::NOTHING;
        let render = |ctx: &egui::Context, er: &mut egui::Rect, dr: &mut egui::Rect| {
            let (_, output) = test_support::run(ctx, Vec::new(), |ui| {
                ui.horizontal(|ui| {
                    *er = ui
                        .add(
                            button(&theme, ButtonKind::Primary, ButtonSize::Regular, "保存")
                                .min_size(required),
                        )
                        .rect;
                    *dr = ui
                        .add_enabled(
                            false,
                            button(&theme, ButtonKind::Primary, ButtonSize::Regular, "保存")
                                .min_size(required),
                        )
                        .rect;
                });
            });
            output
        };
        for _ in 0..2 {
            let out = render(&ctx, &mut enabled_rect, &mut disabled_rect);
            out.drop_without_applying_deltas();
        }
        let output = render(&ctx, &mut enabled_rect, &mut disabled_rect);

        // 几何/字号：自定义 min_size 与 Regular 字号都保持，enabled/disabled 同尺寸。
        assert_eq!(disabled_rect.size(), enabled_rect.size());
        assert_eq!(disabled_rect.width(), 120.0);
        assert_eq!(disabled_rect.height(), 32.0);
        let text_items: Vec<(String, egui::Rect, f32, egui::Color32)> = output
            .shapes
            .iter()
            .filter_map(|clipped| match &clipped.shape {
                egui::Shape::Text(text) => {
                    let format = text.galley.job.sections.first().map(|s| &s.format);
                    Some((
                        text.galley.text().to_owned(),
                        text.galley.rect.translate(text.pos.to_vec2()),
                        format.map_or(0.0, |f| f.font_id.size),
                        format.map_or(egui::Color32::TRANSPARENT, |f| f.color),
                    ))
                }
                _ => None,
            })
            .collect();
        let disabled_text = text_items
            .iter()
            .find(|(text, rect, ..)| text == "保存" && rect.intersects(disabled_rect))
            .expect("disabled Primary 文字");
        assert_eq!(disabled_text.3, theme.colors.primary_disabled_text);
        assert_eq!(
            disabled_text.2,
            ButtonSize::Regular.font_size(&theme),
            "字号不因 disabled 改变"
        );
        let enabled_text = text_items
            .iter()
            .find(|(text, rect, ..)| text == "保存" && rect.intersects(enabled_rect))
            .expect("enabled Primary 文字");
        assert_eq!(enabled_text.3, theme.colors.on_accent);

        // 显式语义颜色：disabled 无填充/无边框（transparent），enabled 仍是 accent_strong。
        let rects: Vec<(egui::Rect, egui::Color32, egui::Stroke)> = output
            .shapes
            .iter()
            .filter_map(|clipped| match &clipped.shape {
                egui::Shape::Rect(shape) => Some((shape.rect, shape.fill, shape.stroke)),
                _ => None,
            })
            .collect();
        let disabled_surface = rects
            .iter()
            .find(|(rect, ..)| {
                rect.intersects(disabled_rect) && rect.width() >= disabled_rect.width() - 0.5
            })
            .expect("disabled Primary surface");
        assert_eq!(disabled_surface.1, theme.colors.primary_disabled_bg);
        assert_eq!(
            disabled_surface.2.color,
            theme.colors.primary_disabled_border
        );
        assert_eq!(disabled_surface.2.width, theme.sizes.line_width);
        assert_eq!(
            disabled_surface.1.a(),
            0,
            "disabled Primary 无填充（透明），不得画蓝底"
        );
        assert!(
            !rects
                .iter()
                .any(|(rect, fill, ..)| rect.intersects(disabled_rect)
                    && *fill == theme.colors.accent_strong),
            "disabled 不得再画 enabled 主蓝"
        );
        assert!(
            rects
                .iter()
                .any(|(rect, fill, ..)| rect.intersects(enabled_rect)
                    && *fill == theme.colors.accent_strong),
            "enabled Primary 主蓝不变"
        );
        output.drop_without_applying_deltas();

        // disabled 仍不可点击；同样的 enabled 可点击。
        let ctx_disabled = egui::Context::default();
        theme.apply(&ctx_disabled);
        let mut rect = egui::Rect::NOTHING;
        let (_, warm) = test_support::run(&ctx_disabled, Vec::new(), |ui| {
            rect = ui
                .add_enabled(
                    false,
                    button(&theme, ButtonKind::Primary, ButtonSize::Regular, "保存"),
                )
                .rect;
        });
        warm.drop_without_applying_deltas();
        let (clicked, out) = test_support::click(&ctx_disabled, rect.center(), |ui| {
            ui.add_enabled(
                false,
                button(&theme, ButtonKind::Primary, ButtonSize::Regular, "保存"),
            )
            .clicked()
        });
        out.drop_without_applying_deltas();
        assert!(!clicked, "disabled Primary 不得可点击");

        let ctx_enabled = egui::Context::default();
        theme.apply(&ctx_enabled);
        let mut rect = egui::Rect::NOTHING;
        let (_, warm) = test_support::run(&ctx_enabled, Vec::new(), |ui| {
            rect = ui
                .add(button(
                    &theme,
                    ButtonKind::Primary,
                    ButtonSize::Regular,
                    "保存",
                ))
                .rect;
        });
        warm.drop_without_applying_deltas();
        let (clicked, out) = test_support::click(&ctx_enabled, rect.center(), |ui| {
            ui.add(button(
                &theme,
                ButtonKind::Primary,
                ButtonSize::Regular,
                "保存",
            ))
            .clicked()
        });
        out.drop_without_applying_deltas();
        assert!(clicked, "enabled Primary 仍可点击");
    }
}
