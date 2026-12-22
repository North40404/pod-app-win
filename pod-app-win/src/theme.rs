//! 主题与设计 token（U1 · `docs/pod-app/rust-rewrite/desktop/01-外壳与页面.md` §5）。
//!
//! 约定（§5.3 末条 / §5.5）：
//! - 页面只读 token 名，不写字面颜色、字号、间距、圆角；
//! - token 由本模块统一展开为 egui `Visuals` + `Style`（控件默认/悬停/按下/禁用由主题层定义，
//!   页面不得覆写）；
//! - 本版只交付暗色板（`01` §5.4 / Q6：跟随系统与亮色板为 P2 待定项），数值与
//!   `01` §5.3.1 具名 token 表对齐；暗色配色是本版初始映射（正文对比度 ≥ 4.5:1）。
//!
//! # 主题 token 化第一步（`desktop/10-主题与可配置UI.md` §5.1）
//!
//! 本文件同时是「散落硬编码 → token」的唯一归属地：
//! - `Sizes` 增补线宽/圆角档/富内容布局/标题档/代码与公式字号/气泡圆角/导航项高等 token；
//! - `Colors` 增补 `link`/`overlay`/`focus_ring`/`disabled_text`/`border_strong` 语义槽位；
//!   U-08 增补 `primary_disabled_bg`/`primary_disabled_text`/`primary_disabled_border`（Primary 禁用雾蓝）；
//! - `ContentColors`（代码/表格/引用/公式语义色）与 `FormulaColors`（`pod_math::Palette` 同源）；
//! - `ThemeTokens` 派生 helper（`font_*`/`margin`/页面专用尺寸）收敛 U1 魔法倍率；
//! - `ThemeTokens::rev()` 全量 token 指纹，供 U3 布局缓存失效。
//!
//! 默认 `pod-dark` 逐值不变（观感零变化）：新增 token 的默认值全部等于原硬编码数值，
//! `FontScale`/`font_scale` 仍为 1.0（缩放不启用）；后续任务只改 `from_preset` 的取值来源，
//! 不改消费点。

use std::sync::Arc;

use egui::{
    Color32, CornerRadius, FontData, FontDefinitions, FontFamily, FontId, Margin, Stroke, TextStyle,
};

/// 字体族 token（`desktop/10` §3.3 的 `FontFamilyId`）。
///
/// P2 不做运行时字体族切换（`01` §11 Q5 / 清单 U-04），这里先把「字体族」从
/// `FontFamily::*` 字面量收进 token；切换字体族仍需重载系统字体 + bump `pod-math` 的
/// `FONT_REV`，属 P3。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FontFamilyId {
    /// 系统比例字体（egui 默认比例族；注入中文字体后为微软雅黑回退链）。
    SystemProportional,
    /// 系统等宽字体。
    SystemMonospace,
}

impl FontFamilyId {
    /// 展开为 egui 字体族。
    #[must_use]
    pub fn family(self) -> FontFamily {
        match self {
            Self::SystemProportional => FontFamily::Proportional,
            Self::SystemMonospace => FontFamily::Monospace,
        }
    }
}

/// 颜色 token（暗色板）。
#[derive(Clone, Copy, Debug)]
pub struct Colors {
    /// 窗口/内容区底色
    pub bg: Color32,
    /// 面板、列表、输入区
    pub panel: Color32,
    /// 面板内浅一档：悬停行、系统消息底
    pub panel_alt: Color32,
    /// 分隔线、边框
    pub line: Color32,
    /// 主文本
    pub text: Color32,
    /// 次要文本、时间、说明
    pub muted: Color32,
    /// 强调色（选中、链接、图标）
    pub accent: Color32,
    /// 强调色实心底（未读角标、自己气泡）
    pub accent_strong: Color32,
    /// 实心强调底上的文字
    pub on_accent: Color32,
    /// 在线/成功
    pub success: Color32,
    /// 重连中、占位标记
    pub warning: Color32,
    /// 错误、危险操作
    pub danger: Color32,
    /// 选中行底色
    pub selected_bg: Color32,
    /// 自己气泡底色 / 文字
    pub bubble_me: Color32,
    pub bubble_me_text: Color32,
    /// 对方气泡底色 / 文字
    pub bubble_them: Color32,
    pub bubble_them_text: Color32,
    /// 头像底色 / 文字
    pub avatar_bg: Color32,
    pub avatar_text: Color32,
    /// 正文链接（默认 = `accent`；富内容链接/公式 Link 角色使用，可单独调对比度）。
    pub link: Color32,
    /// 浮层遮罩（默认黑 40%）。
    #[allow(
        dead_code,
        reason = "1.0.0 预留：聊天背景/模态遮罩在后续主题任务启用，默认值先入 token"
    )]
    pub overlay: Color32,
    /// 焦点环（默认 = `accent`；`build_visuals` 写选中描边，后续无障碍任务扩展）。
    pub focus_ring: Color32,
    /// 禁用文字（默认 = `text` 与 `bg` 的 55% 混合；预设/控件禁用态后续启用）。
    #[allow(
        dead_code,
        reason = "1.0.0 预留：控件禁用态自定义在后续主题任务启用，默认值先入 token"
    )]
    pub disabled_text: Color32,
    /// 可交互控件描边（对比度 ≥3:1；预设/输入框描边后续启用）。
    #[allow(
        dead_code,
        reason = "1.0.0 预留：输入框/可交互控件描边在后续主题任务启用，默认值先入 token"
    )]
    pub border_strong: Color32,
    /// U-08：Primary 禁用底色（2026-12-21 按手机深色参照改为无填充 → 透明；不再依赖 egui 半透明叠加）。
    pub primary_disabled_bg: Color32,
    /// U-08：Primary 禁用文字（2026-12-21 取手机深色 disabled「清理…」实测 #68646D）。
    pub primary_disabled_text: Color32,
    /// U-08：Primary 禁用描边（透明 = 无边框；手机 disabled 为无框文字）。
    pub primary_disabled_border: Color32,
}

impl Colors {
    /// 暗色板（本版唯一主题；亮色板与「跟随系统」为 `01` §5.4 / Q6 待定）。
    pub const fn dark() -> Self {
        Self {
            bg: Color32::from_rgb(0x1B, 0x1E, 0x23),
            panel: Color32::from_rgb(0x23, 0x27, 0x2E),
            panel_alt: Color32::from_rgb(0x2C, 0x31, 0x39),
            line: Color32::from_rgb(0x35, 0x3C, 0x46),
            text: Color32::from_rgb(0xE6, 0xE8, 0xEB),
            muted: Color32::from_rgb(0x9C, 0xA4, 0xAF),
            accent: Color32::from_rgb(0x60, 0xA5, 0xFA),
            accent_strong: Color32::from_rgb(0x25, 0x63, 0xEB),
            on_accent: Color32::from_rgb(0xFF, 0xFF, 0xFF),
            success: Color32::from_rgb(0x4A, 0xDE, 0x80),
            warning: Color32::from_rgb(0xFB, 0xBF, 0x24),
            danger: Color32::from_rgb(0xF8, 0x71, 0x71),
            selected_bg: Color32::from_rgb(0x2F, 0x3A, 0x4B),
            bubble_me: Color32::from_rgb(0x25, 0x63, 0xEB),
            bubble_me_text: Color32::from_rgb(0xFF, 0xFF, 0xFF),
            bubble_them: Color32::from_rgb(0x2E, 0x34, 0x3D),
            bubble_them_text: Color32::from_rgb(0xE6, 0xE8, 0xEB),
            avatar_bg: Color32::from_rgb(0x3A, 0x43, 0x50),
            avatar_text: Color32::from_rgb(0xE6, 0xE8, 0xEB),
            // —— 新增语义槽位（默认值保持现有观感，见 desktop/10 §3.2）——
            link: Color32::from_rgb(0x60, 0xA5, 0xFA),
            overlay: Color32::from_rgba_premultiplied(0x00, 0x00, 0x00, 0x66),
            focus_ring: Color32::from_rgb(0x60, 0xA5, 0xFA),
            disabled_text: Color32::from_rgb(0x8B, 0x8D, 0x91),
            border_strong: Color32::from_rgb(0x6B, 0x72, 0x80),
            // U-08：Primary disabled 亮雾蓝语义组（用户 2026-12-21 二审回调：
            // bg/border = transparent（2026-12-21 无蓝底回调），text #68646D（手机同款）；对比度由主题测试约束）。
            primary_disabled_bg: Color32::TRANSPARENT,
            primary_disabled_text: Color32::from_rgb(0x68, 0x64, 0x6D),
            primary_disabled_border: Color32::TRANSPARENT,
        }
    }
}

/// 尺寸 token（`01` §5.3.1 具名 token 表：`font_scale = 1.0`、DPR 1.0 档逻辑像素）。
#[derive(Clone, Copy, Debug)]
pub struct Sizes {
    // —— `01` §5.3.1 具名 token（30 项，数值不变）——
    /// space.xs / s / m / l / xl
    pub space_xs: f32,
    pub space_s: f32,
    pub space_m: f32,
    pub space_l: f32,
    pub space_xl: f32,
    /// font.size.* / font.line_height.body
    pub font_size_heading: f32,
    pub font_size_title: f32,
    pub font_size_body: f32,
    pub font_size_small: f32,
    pub line_height_body: f32,
    /// 圆角 4 / 6 / 8
    pub radius_s: f32,
    pub radius_m: f32,
    pub radius_l: f32,
    /// row.height.list / row.height.compact
    pub row_height_list: f32,
    pub row_height_compact: f32,
    /// row.shell.padding_x / row.shell.padding_y / row.shell.gap_x（`01` §5.3.1）
    /// 行高 = 内容高 + 2 × row_shell_padding_y（D-01，U2 加）；行内左右留白 = row_shell_padding_x。
    pub row_shell_padding_x: f32,
    pub row_shell_padding_y: f32,
    /// 头像与气泡间距（`01` §5.3.1 `row.shell.gap_x`）。
    pub row_shell_gap_x: f32,
    /// avatar.size
    pub avatar_size: f32,
    /// bubble.padding_x / bubble.padding_y / bubble.radius
    pub bubble_padding_x: f32,
    pub bubble_padding_y: f32,
    pub bubble_radius: f32,
    /// control.button.height / control.input.height（常规按钮 / 输入框，32）
    pub control_button_height: f32,
    pub control_input_height: f32,
    /// 紧凑按钮高（页面工具栏 / 行内操作，28）
    pub control_button_height_compact: f32,
    /// 紧凑按钮最小宽 = `font_body × button_compact_min_width_em`（默认 4 → 56）
    pub button_compact_min_width_em: f32,
    /// 图标 + 文字按钮内原子间距（6）
    pub button_icon_gap: f32,
    /// bar.top.height / bar.status.height
    pub bar_top_height: f32,
    pub bar_status_height: f32,
    /// 左侧一级导航宽 / 列表面板宽（`01` §4.1：180–360 可拖拽，默认 260）
    pub nav_width: f32,
    pub list_width: f32,
    pub list_width_min: f32,
    pub list_width_max: f32,
    /// U-11：联系人页内容列最大宽（用户确认 840；可用宽度更窄时取 available）。
    pub contacts_content_max_width: f32,
    /// U-11：群聊信息页内容列最大宽（确认 720；可用宽度更窄时取 available）。
    pub group_info_content_max_width: f32,

    // —— 弹窗 / 对话框（1.0.0-rc3 · task-94；默认值 = 改造前硬编码，观感零变化）——
    //
    // 弹窗宽度与操作按钮尺寸此前是页面内的魔法倍率（`font_body × 24.0`）与 egui 默认尺寸，
    // 这里收成具名 token：页面只读 token，字号缩放时按 `font_body` 派生。
    /// 弹窗内容宽 = `font_body × modal_width_em`（默认 24 → 336；字号缩放时按比例派生）。
    pub modal_width_em: f32,
    /// 弹窗操作按钮最小宽 = `font_body × button_min_width_em`（默认 6 → 84）。
    ///
    /// 同一次弹窗里的「确认」（创建/保存）与「取消」共用同一尺寸（同宽同高）。
    pub button_min_width_em: f32,
    /// 弹窗操作按钮间距（默认 = `space.s`；右对齐按钮组）。
    pub dialog_action_gap: f32,
    /// 按钮内边距 x / y（`control.button.padding_x/y`；默认 12/4，与 `apply` 改造前一致）。
    pub control_button_padding_x: f32,
    pub control_button_padding_y: f32,

    // —— 主题 token 化第一步增补（`desktop/10` §3.4；默认值 = 原硬编码，观感零变化）——
    /// 描边宽度（原 18 处 `Stroke::new(1.0)` 的唯一来源）。
    pub line_width: f32,
    /// 无圆角（引用竖线、表格行底色填充）。
    pub radius_none: f32,
    /// 行内代码底圆角（原 `CornerRadius::same(3)`）。
    pub radius_xs: f32,
    /// 行内代码底横向/纵向内边距（原 `Margin::symmetric(3, 1)`）。
    pub inline_code_pad_x: f32,
    pub inline_code_pad_y: f32,
    /// 正文标题 h1–h6 字号（原 `rich::layout::HEADING_SIZES`，22/20/18/17/16/16）。
    pub heading_levels: [f32; 6],
    /// 标题行高倍率（原 `size × 1.4`）。
    pub heading_line_ratio: f32,
    /// 小字行高（`font_size_small × 1.4 = 16.8`；系统气泡估算/元信息行）。
    pub line_height_small: f32,
    /// 代码块字号（`body × 0.92`）与行高（`× 1.45`）。
    pub code_px: f32,
    pub code_line_px: f32,
    /// 行内代码字号（`body × 0.94`）。
    pub inline_code_px: f32,
    /// 表格内公式源码降级字号（`body × 0.9`）。
    pub table_math_px: f32,
    /// 公式回退源码字号（`body × 0.85`）与行高（`× 1.4`）。
    pub formula_fallback_px: f32,
    pub formula_fallback_line: f32,
    /// 富内容块间距（原 `BLOCK_GAP`）。
    pub block_gap: f32,
    /// 列表项间距（原 `LIST_ITEM_GAP`）。
    pub list_item_gap: f32,
    /// 列表每级缩进（原 `LIST_INDENT`）。
    pub list_indent: f32,
    /// 列表标记与文本间距（原 `4.0`：`indent + LIST_INDENT + marker + 4`）。
    pub list_marker_gap: f32,
    /// 引用缩进（原 `QUOTE_INDENT`）与竖线宽（原 `QUOTE_BAR_WIDTH`）。
    pub quote_indent: f32,
    pub quote_bar_width: f32,
    /// 代码块内边距（原 `CODE_PADDING`）与标题栏高（原 `CODE_HEADER`）。
    pub code_padding: f32,
    pub code_header: f32,
    /// 代码「已截断」提示的横向偏移（原 `CODE_PADDING + 96` 的 96）。
    pub code_truncated_hint_dx: f32,
    /// 表格单元格内边距（原 `TABLE_CELL_PADDING_X/Y`）。
    pub table_cell_pad_x: f32,
    pub table_cell_pad_y: f32,
    /// 表头行额外下边框（原 `if header { 2.0 }`）。
    pub table_header_border: f32,
    /// 表格列最小宽 / 首列最小宽 / 自然宽上限（原 `MIN_COL`/`MIN_COL_FIRST`/`MAX_NATURAL_COL`）。
    pub table_min_col: f32,
    pub table_min_col_first: f32,
    pub table_max_natural_col: f32,
    /// 块级公式上下留白（原 `MATH_PADDING_Y`）。
    pub math_padding_y: f32,
    /// 气泡圆角：自己 / 对方 / 系统（原 8/8/4）。
    pub bubble_radius_me: f32,
    pub bubble_radius_them: f32,
    pub bubble_radius_system: f32,
    /// 导航项高（原 `nav_width - space_l = 56`）。
    pub nav_item_height: f32,
    /// U2 未测行估算：系统气泡换行宽比例（原 `× 0.7`）与最小换行宽（原 `small × 8 = 96`）。
    pub system_wrap_ratio: f32,
    pub estimate_min_wrap_width: f32,
    /// 正文比例字体族（P2 不可运行时切换，见 [`FontFamilyId`]）。
    pub body_family: FontFamilyId,
    /// 等宽字体族。
    pub mono_family: FontFamilyId,
}

impl Sizes {
    pub const fn base() -> Self {
        Self {
            space_xs: 4.0,
            space_s: 8.0,
            space_m: 12.0,
            space_l: 16.0,
            space_xl: 24.0,
            font_size_heading: 20.0,
            font_size_title: 16.0,
            font_size_body: 14.0,
            font_size_small: 12.0,
            line_height_body: 21.0,
            radius_s: 4.0,
            radius_m: 6.0,
            radius_l: 8.0,
            row_height_list: 44.0,
            row_height_compact: 36.0,
            row_shell_padding_x: 8.0,
            row_shell_padding_y: 4.0,
            row_shell_gap_x: 8.0,
            avatar_size: 32.0,
            bubble_padding_x: 10.0,
            bubble_padding_y: 8.0,
            bubble_radius: 8.0,
            control_button_height: 32.0,
            control_input_height: 32.0,
            control_button_height_compact: 28.0,
            button_compact_min_width_em: 4.0,
            button_icon_gap: 6.0,
            bar_top_height: 48.0,
            bar_status_height: 24.0,
            nav_width: crate::layout::NAV_WIDTH,
            list_width: crate::layout::CONVERSATION_LIST_WIDTH_DEFAULT,
            list_width_min: crate::layout::CONVERSATION_LIST_WIDTH_MIN,
            list_width_max: crate::layout::CONVERSATION_LIST_WIDTH_MAX,
            contacts_content_max_width: 840.0,
            group_info_content_max_width: 720.0,

            // 弹窗 / 对话框（rc3）：默认值与改造前一致（`font_body × 24 = 336`；按钮 84 × 32）。
            modal_width_em: 24.0,
            button_min_width_em: 6.0,
            dialog_action_gap: 8.0,
            control_button_padding_x: 12.0,
            control_button_padding_y: 4.0,

            line_width: 1.0,
            radius_none: 0.0,
            radius_xs: 3.0,
            inline_code_pad_x: 3.0,
            inline_code_pad_y: 1.0,
            heading_levels: [22.0, 20.0, 18.0, 17.0, 16.0, 16.0],
            heading_line_ratio: 1.4,
            // 值与旧算式逐位一致：`font_size_small × 1.4`、`body × 0.92/0.94/0.9/0.85`。
            line_height_small: 12.0 * 1.4,
            code_px: 14.0 * 0.92,
            code_line_px: 14.0 * 0.92 * 1.45,
            inline_code_px: 14.0 * 0.94,
            table_math_px: 14.0 * 0.9,
            formula_fallback_px: 14.0 * 0.85,
            formula_fallback_line: 14.0 * 0.85 * 1.4,
            block_gap: 6.0,
            list_item_gap: 2.0,
            list_indent: 16.0,
            list_marker_gap: 4.0,
            quote_indent: 12.0,
            quote_bar_width: 3.0,
            code_padding: 8.0,
            code_header: 22.0,
            code_truncated_hint_dx: 96.0,
            table_cell_pad_x: 8.0,
            table_cell_pad_y: 4.0,
            table_header_border: 2.0,
            table_min_col: 72.0,
            table_min_col_first: 96.0,
            table_max_natural_col: 360.0,
            math_padding_y: 4.0,
            bubble_radius_me: 8.0,
            bubble_radius_them: 8.0,
            bubble_radius_system: 4.0,
            nav_item_height: 72.0 - 16.0,
            system_wrap_ratio: 0.7,
            estimate_min_wrap_width: 12.0 * 8.0,
            body_family: FontFamilyId::SystemProportional,
            mono_family: FontFamilyId::SystemMonospace,
        }
    }
}

/// 公式语义色（1:1 映射 `pod_math::Palette`，供 `measure_with_palette` 与缓存指纹使用）。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct FormulaColors {
    /// 正文。
    pub body: Color32,
    /// 次要文本。
    pub secondary: Color32,
    /// 链接。
    pub link: Color32,
    /// 代码/等宽。
    pub code: Color32,
    /// 错误。
    pub error: Color32,
    /// 强调。
    pub accent: Color32,
}

impl FormulaColors {
    /// 1.0.0 默认值 = `pod_math::Palette::DARK` 逐值复制（公式观感零变化，缓存指纹不变）。
    ///
    /// 主题换色能力已就位（见 [`Self::to_palette`]）；「公式跟随主题色」的默认映射
    /// （`body = colors.text` 等，`desktop/10` §6.1）在后续 `formula_follow_theme` 任务启用，
    /// 避免本步改变默认观感。
    #[must_use]
    pub const fn legacy_dark() -> Self {
        let palette = pod_math::Palette::DARK;
        Self {
            body: palette.body,
            secondary: palette.secondary,
            link: palette.link,
            code: palette.code,
            error: palette.error,
            accent: palette.accent,
        }
    }

    /// 由当前主题色板派生（`formula_follow_theme = true` 的目标映射）。
    ///
    /// 映射（`desktop/10` §6.1）：body = `colors.text`、secondary = `colors.muted`、
    /// link = `colors.link`、code = `colors.bubble_them_text`、error = `colors.danger`、
    /// accent = `colors.accent`。1.0.0 默认不启用。
    #[must_use]
    #[allow(
        dead_code,
        reason = "1.0.0 预留：formula_follow_theme 开关在后续主题任务启用（本步只保证默认观感不变）"
    )]
    pub const fn follow_theme(colors: &Colors) -> Self {
        Self {
            body: colors.text,
            secondary: colors.muted,
            link: colors.link,
            code: colors.bubble_them_text,
            error: colors.danger,
            accent: colors.accent,
        }
    }

    /// 展开为 `pod_math::Palette`（布局层 `measure_with_palette` 的入参）。
    #[must_use]
    pub const fn to_palette(self) -> pod_math::Palette {
        pod_math::Palette {
            body: self.body,
            secondary: self.secondary,
            link: self.link,
            code: self.code,
            error: self.error,
            accent: self.accent,
        }
    }
}

/// 富内容语义色（代码/表格/引用/公式；默认值等于改造前各绘制点的取色，观感零变化）。
#[derive(Clone, Copy, Debug)]
pub struct ContentColors {
    /// 代码块底 / 文字 / 边框 / 语言标签（原 `bg` / `bubble_them_text` / `line` / `muted`）。
    pub code_bg: Color32,
    pub code_text: Color32,
    pub code_border: Color32,
    pub code_label: Color32,
    /// 行内代码底 / 文字（原 `panel_alt` / `bubble_them_text`）。
    pub inline_code_bg: Color32,
    pub inline_code_text: Color32,
    /// 表头底（原 `bg`）/ 单元格文字（原 `bubble_them_text`）/ 边框（原 `line`）。
    pub table_header_bg: Color32,
    pub table_cell_text: Color32,
    pub table_border: Color32,
    /// 引用竖线（原 `line`）/ 引用正文（原 `muted`）。
    pub quote_bar: Color32,
    pub quote_text: Color32,
    /// 公式语义色（与 `pod_math::Palette` 同源）。
    pub formula: FormulaColors,
}

impl ContentColors {
    /// 由基础色板派生（`pod-dark` 默认值逐值等于改造前绘制点取色）。
    #[must_use]
    pub const fn dark(colors: &Colors) -> Self {
        Self {
            code_bg: colors.bg,
            code_text: colors.bubble_them_text,
            code_border: colors.line,
            code_label: colors.muted,
            inline_code_bg: colors.panel_alt,
            inline_code_text: colors.bubble_them_text,
            table_header_bg: colors.bg,
            table_cell_text: colors.bubble_them_text,
            table_border: colors.line,
            quote_bar: colors.line,
            quote_text: colors.muted,
            formula: FormulaColors::legacy_dark(),
        }
    }
}

/// 一份主题 = 一套 token 值（`01` §5.5）。
#[derive(Clone, Debug)]
pub struct ThemeTokens {
    pub colors: Colors,
    pub sizes: Sizes,
    /// 富内容语义色（代码/表格/引用/公式）。
    pub content: ContentColors,
    /// 用户字号缩放（P2 设置 87.5%–150%；本版固定 1.0，缩放未启用）。
    pub font_scale: f32,
}

impl ThemeTokens {
    /// 默认 `pod-dark`（逐值等于改造前的 `Colors::dark()` + `Sizes::base()`）。
    pub fn dark() -> Self {
        let colors = Colors::dark();
        Self {
            content: ContentColors::dark(&colors),
            colors,
            sizes: Sizes::base(),
            font_scale: 1.0,
        }
    }

    /// 带用户字号的 `pod-dark`（`settings.json` 的 `font_scale`；`desktop/10` §3.3/§5.2）。
    ///
    /// 只改 [`ThemeTokens::font_scale`]：`Sizes` 存基准值，实际像素由 `font_*()` 派生
    /// （S5 冻结的 6 个布局 token 不随字号缩放，`desktop/10` §3.9.3）。非法值回 1.0。
    #[must_use]
    pub fn with_font_scale(font_scale: f32) -> Self {
        let mut theme = Self::dark();
        theme.font_scale = if font_scale.is_finite() && font_scale > 0.0 {
            font_scale
        } else {
            1.0
        };
        theme
    }

    /// 全量 token 指纹（U3 布局缓存 `theme_rev`；任一 token 变化必变）。
    ///
    /// 覆盖 `Colors`/`Sizes`/`ContentColors`/`font_scale` 的全部字段：语义色烘焙进
    /// `TextFormat`、布局常量进入块模型，因此布局缓存必须对全部 token 敏感。
    #[must_use]
    pub fn rev(&self) -> u64 {
        use std::hash::{DefaultHasher, Hasher};

        let mut hasher = DefaultHasher::new();
        hash_colors(&mut hasher, &self.colors);
        hash_sizes(&mut hasher, &self.sizes);
        hash_content(&mut hasher, &self.content);
        hasher.write_u32(self.font_scale.to_bits());
        hasher.finish()
    }

    /// 字号缩放后的正文 px（`font.size.body × font_scale`）。
    #[must_use]
    pub fn font_body(&self) -> f32 {
        self.sizes.font_size_body * self.font_scale
    }

    /// 字号缩放后的小字 px。
    #[must_use]
    pub fn font_small(&self) -> f32 {
        self.sizes.font_size_small * self.font_scale
    }

    /// 字号缩放后的标题 px（`font.size.title`）。
    #[must_use]
    pub fn font_title(&self) -> f32 {
        self.sizes.font_size_title * self.font_scale
    }

    /// 字号缩放后的页面级标题 px（`font.size.heading`）。
    #[must_use]
    pub fn font_heading(&self) -> f32 {
        self.sizes.font_size_heading * self.font_scale
    }

    /// 字号缩放后的正文行高 px（`font.line_height.body`）。
    #[must_use]
    pub fn line_height_body(&self) -> f32 {
        self.sizes.line_height_body * self.font_scale
    }

    /// 空态/占位图标字号（`heading × 1.6`，原 chat/placeholders 魔法倍率）。
    #[must_use]
    pub fn icon_size(&self) -> f32 {
        self.font_heading() * 1.6
    }

    /// 动态空态图标字号（`heading × 1.8`，原 moments 魔法倍率）。
    #[must_use]
    pub fn icon_size_large(&self) -> f32 {
        self.font_heading() * 1.8
    }

    /// 登录页品牌字号（`heading × 2.0`，原 login 魔法倍率）。
    #[must_use]
    pub fn brand_size(&self) -> f32 {
        self.font_heading() * 2.0
    }

    /// 空态/登录页顶部留白（`space.xl × 2`，原 4 处 `space_xl * 2.0`）。
    #[must_use]
    pub fn page_top_gap(&self) -> f32 {
        self.sizes.space_xl * 2.0
    }

    /// 发送按钮最小宽（`font.size.body × 4.5`，原 chat 魔法倍率）。
    #[must_use]
    pub fn send_button_width(&self) -> f32 {
        self.font_body() * 4.5
    }

    /// HUD「回到底部」按钮最小宽（`max(body × 8, avatar × 4)`，原 list 魔法倍率）。
    #[must_use]
    pub fn hud_button_width(&self) -> f32 {
        (self.font_body() * 8.0).max(self.sizes.avatar_size * 4.0)
    }

    /// HUD 按钮中心距 HUD 顶部偏移（`space.m + control.button.height × 0.5`）。
    #[must_use]
    pub fn hud_button_offset_y(&self) -> f32 {
        self.sizes.space_m + self.sizes.control_button_height * 0.5
    }

    /// 会话行右侧元信息预留宽（`font.size.small × 4 + space.l`，原 conversations 魔法倍率）。
    #[must_use]
    pub fn conversation_meta_width(&self) -> f32 {
        self.font_small() * 4.0 + self.sizes.space_l
    }

    /// 会话行标题区宽（原 `inner - avatar - space.s × 3 - meta`，下限 `space.xl × 3`）。
    #[must_use]
    pub fn conversation_text_width(&self, inner_width: f32, meta_width: f32) -> f32 {
        (inner_width - self.sizes.avatar_size - self.sizes.space_s * 3.0 - meta_width)
            .max(self.sizes.space_xl * 3.0)
    }

    /// 登录表单卡片宽（`list_width × 1.5`，原 login 魔法倍率）。
    #[must_use]
    pub fn login_card_width(&self) -> f32 {
        self.sizes.list_width * 1.5
    }

    /// 弹窗内容宽（`font_body × modal_width_em`；创建/编辑 Agent 等对话框共用）。
    ///
    /// 字号缩放时按比例派生（`font_scale` 1.25 → 420），不再在页面写 `font_body() * 24.0`。
    #[must_use]
    pub fn modal_width(&self) -> f32 {
        self.font_body() * self.sizes.modal_width_em
    }

    /// 弹窗操作按钮尺寸（确认/取消**同宽同高**：`font_body × button_min_width_em` ×
    /// `control_button_height`；默认 84 × 32）。
    ///
    /// 作为 `egui::Button::min_size` 使用：两个按钮共用同一尺寸 → 文字不同也保持同宽。
    #[must_use]
    pub fn dialog_button_size(&self) -> egui::Vec2 {
        egui::vec2(
            self.font_body() * self.sizes.button_min_width_em,
            self.sizes.control_button_height,
        )
    }

    /// 占位页卡片宽（`list_width × 1.6`，原 placeholders 魔法倍率）。
    #[must_use]
    pub fn placeholder_card_width(&self) -> f32 {
        self.sizes.list_width * 1.6
    }

    /// 代码块「复制」按钮横向内边距（`space.m × 1.5`，原 rich::render 魔法倍率）。
    #[must_use]
    pub fn code_copy_button_pad(&self) -> f32 {
        self.sizes.space_m * 1.5
    }

    /// 代码块「复制」按钮高（`space.l + space.xs`，原 rich::render 魔法倍率）。
    #[must_use]
    pub fn code_copy_button_height(&self) -> f32 {
        self.sizes.space_l + self.sizes.space_xs
    }

    /// U2 未测行估算的系统气泡换行宽（原 `max(width × 0.7, small × 8)`）。
    #[must_use]
    pub fn system_wrap_width(&self, width: f32) -> f32 {
        (width * self.sizes.system_wrap_ratio).max(self.sizes.estimate_min_wrap_width)
    }

    /// egui `Margin`（`i8` 逻辑 px；页面不再手写 `Margin::symmetric(x as i8, y as i8)`）。
    #[must_use]
    pub fn margin(&self, x: f32, y: f32) -> Margin {
        Margin::symmetric(x.round() as i8, y.round() as i8)
    }

    /// 公式调色板（`pod_math::measure_with_palette` 的入参；缓存键含其指纹）。
    #[must_use]
    pub fn math_palette(&self) -> pod_math::Palette {
        self.content.formula.to_palette()
    }

    /// 把 token 展开为全局 `Style`/`Visuals`（只在启动与主题切换时调用）。
    pub fn apply(&self, ctx: &egui::Context) {
        let colors = self.colors;
        let sizes = self.sizes;
        let visuals = build_visuals(&colors, &sizes);

        // 字号缩放只作用于字体/行高（`desktop/10` §3.9.3）；默认值为基准值。
        let font_heading = self.font_heading();
        let font_body = self.font_body();
        let font_small = self.font_small();
        let body_family = sizes.body_family.family();
        let mono_family = sizes.mono_family.family();

        // 本版固定暗色；「跟随系统」是 P2 待定项（01 §5.4 / Q6）。
        ctx.set_theme(egui::ThemePreference::Dark);
        ctx.all_styles_mut(move |style| {
            style.visuals = visuals.clone();

            style.spacing.item_spacing = egui::vec2(sizes.space_s, sizes.space_s);
            style.spacing.button_padding = egui::vec2(
                sizes.control_button_padding_x,
                sizes.control_button_padding_y,
            );
            style.spacing.interact_size =
                egui::vec2(sizes.row_height_compact, sizes.control_button_height);

            style.text_styles = [
                (
                    TextStyle::Heading,
                    FontId::new(font_heading, body_family.clone()),
                ),
                (TextStyle::Body, FontId::new(font_body, body_family.clone())),
                (
                    TextStyle::Button,
                    FontId::new(font_body, body_family.clone()),
                ),
                (
                    TextStyle::Small,
                    FontId::new(font_small, body_family.clone()),
                ),
                (
                    TextStyle::Monospace,
                    FontId::new(font_body, mono_family.clone()),
                ),
            ]
            .into();
        });
    }
}

fn hash_f32(hasher: &mut impl std::hash::Hasher, value: f32) {
    hasher.write_u32(value.to_bits());
}

fn hash_color(hasher: &mut impl std::hash::Hasher, color: Color32) {
    hasher.write_u32(u32::from_be_bytes(color.to_array()));
}

fn hash_colors(hasher: &mut impl std::hash::Hasher, colors: &Colors) {
    for color in [
        colors.bg,
        colors.panel,
        colors.panel_alt,
        colors.line,
        colors.text,
        colors.muted,
        colors.accent,
        colors.accent_strong,
        colors.on_accent,
        colors.success,
        colors.warning,
        colors.danger,
        colors.selected_bg,
        colors.bubble_me,
        colors.bubble_me_text,
        colors.bubble_them,
        colors.bubble_them_text,
        colors.avatar_bg,
        colors.avatar_text,
        colors.link,
        colors.overlay,
        colors.focus_ring,
        colors.disabled_text,
        colors.border_strong,
        colors.primary_disabled_bg,
        colors.primary_disabled_text,
        colors.primary_disabled_border,
    ] {
        hash_color(hasher, color);
    }
}

fn hash_sizes(hasher: &mut impl std::hash::Hasher, sizes: &Sizes) {
    for value in [
        sizes.space_xs,
        sizes.space_s,
        sizes.space_m,
        sizes.space_l,
        sizes.space_xl,
        sizes.font_size_heading,
        sizes.font_size_title,
        sizes.font_size_body,
        sizes.font_size_small,
        sizes.line_height_body,
        sizes.radius_s,
        sizes.radius_m,
        sizes.radius_l,
        sizes.row_height_list,
        sizes.row_height_compact,
        sizes.row_shell_padding_x,
        sizes.row_shell_padding_y,
        sizes.row_shell_gap_x,
        sizes.avatar_size,
        sizes.bubble_padding_x,
        sizes.bubble_padding_y,
        sizes.bubble_radius,
        sizes.control_button_height,
        sizes.control_input_height,
        sizes.control_button_height_compact,
        sizes.button_compact_min_width_em,
        sizes.button_icon_gap,
        sizes.bar_top_height,
        sizes.bar_status_height,
        sizes.nav_width,
        sizes.list_width,
        sizes.list_width_min,
        sizes.list_width_max,
        sizes.contacts_content_max_width,
        sizes.group_info_content_max_width,
        sizes.modal_width_em,
        sizes.button_min_width_em,
        sizes.dialog_action_gap,
        sizes.control_button_padding_x,
        sizes.control_button_padding_y,
        sizes.line_width,
        sizes.radius_none,
        sizes.radius_xs,
        sizes.inline_code_pad_x,
        sizes.inline_code_pad_y,
        sizes.heading_line_ratio,
        sizes.line_height_small,
        sizes.code_px,
        sizes.code_line_px,
        sizes.inline_code_px,
        sizes.table_math_px,
        sizes.formula_fallback_px,
        sizes.formula_fallback_line,
        sizes.block_gap,
        sizes.list_item_gap,
        sizes.list_indent,
        sizes.list_marker_gap,
        sizes.quote_indent,
        sizes.quote_bar_width,
        sizes.code_padding,
        sizes.code_header,
        sizes.code_truncated_hint_dx,
        sizes.table_cell_pad_x,
        sizes.table_cell_pad_y,
        sizes.table_header_border,
        sizes.table_min_col,
        sizes.table_min_col_first,
        sizes.table_max_natural_col,
        sizes.math_padding_y,
        sizes.bubble_radius_me,
        sizes.bubble_radius_them,
        sizes.bubble_radius_system,
        sizes.nav_item_height,
        sizes.system_wrap_ratio,
        sizes.estimate_min_wrap_width,
    ] {
        hash_f32(hasher, value);
    }
    for level in sizes.heading_levels {
        hash_f32(hasher, level);
    }
    hasher.write_u8(match sizes.body_family {
        FontFamilyId::SystemProportional => 0,
        FontFamilyId::SystemMonospace => 1,
    });
    hasher.write_u8(match sizes.mono_family {
        FontFamilyId::SystemProportional => 0,
        FontFamilyId::SystemMonospace => 1,
    });
}

fn hash_content(hasher: &mut impl std::hash::Hasher, content: &ContentColors) {
    for color in [
        content.code_bg,
        content.code_text,
        content.code_border,
        content.code_label,
        content.inline_code_bg,
        content.inline_code_text,
        content.table_header_bg,
        content.table_cell_text,
        content.table_border,
        content.quote_bar,
        content.quote_text,
        content.formula.body,
        content.formula.secondary,
        content.formula.link,
        content.formula.code,
        content.formula.error,
        content.formula.accent,
    ] {
        hash_color(hasher, color);
    }
}

fn build_visuals(colors: &Colors, sizes: &Sizes) -> egui::Visuals {
    let line = sizes.line_width;
    let corner = CornerRadius::same(sizes.radius_m as u8);
    let mut visuals = egui::Visuals::dark();

    visuals.dark_mode = true;
    visuals.panel_fill = colors.panel;
    visuals.window_fill = colors.panel;
    visuals.extreme_bg_color = colors.bg;
    visuals.faint_bg_color = colors.panel_alt;
    visuals.window_stroke = Stroke::new(line, colors.line);
    visuals.override_text_color = Some(colors.text);
    visuals.hyperlink_color = colors.link;
    visuals.warn_fg_color = colors.warning;
    visuals.error_fg_color = colors.danger;
    visuals.selection.bg_fill = colors.selected_bg;
    visuals.selection.stroke = Stroke::new(line, colors.focus_ring);

    visuals.widgets.noninteractive.bg_fill = colors.panel;
    visuals.widgets.noninteractive.bg_stroke = Stroke::new(line, colors.line);
    visuals.widgets.noninteractive.fg_stroke = Stroke::new(line, colors.text);
    visuals.widgets.noninteractive.corner_radius = corner;

    visuals.widgets.inactive.bg_fill = colors.panel_alt;
    visuals.widgets.inactive.weak_bg_fill = colors.panel_alt;
    visuals.widgets.inactive.bg_stroke = Stroke::new(line, colors.line);
    visuals.widgets.inactive.fg_stroke = Stroke::new(line, colors.text);
    visuals.widgets.inactive.corner_radius = corner;

    visuals.widgets.hovered.bg_fill = colors.selected_bg;
    visuals.widgets.hovered.weak_bg_fill = colors.selected_bg;
    visuals.widgets.hovered.bg_stroke = Stroke::new(line, colors.accent);
    visuals.widgets.hovered.fg_stroke = Stroke::new(line, colors.text);
    visuals.widgets.hovered.corner_radius = corner;

    visuals.widgets.active.bg_fill = colors.accent_strong;
    visuals.widgets.active.weak_bg_fill = colors.accent_strong;
    visuals.widgets.active.bg_stroke = Stroke::new(line, colors.accent);
    visuals.widgets.active.fg_stroke = Stroke::new(line, colors.on_accent);
    visuals.widgets.active.corner_radius = corner;

    visuals
}

/// 中文字体注入（`01` §5.3：egui 默认字体不含中文字形，不注入会全界面 tofu）。
///
/// 字体来源（系统加载 vs 内嵌子集、许可与体积）仍是 `01` §11 Q5 待定项；
/// 本版按 Q5 的「系统加载」方向做尽力而为的实现：只读本机 Windows 字体文件，
/// 附加为回退字体，失败不报错（退回 egui 默认字体 + 记录说明）。
///
/// 返回一行说明文案，供设置页「外观」展示。
pub fn install_cjk_font(ctx: &egui::Context) -> String {
    // 微软雅黑为首选，黑体/等线为单面 TTF 兜底（TTC 用 face index 0）。
    const CANDIDATES: &[(&str, u32)] = &[
        ("C:\\Windows\\Fonts\\msyh.ttc", 0),
        ("C:\\Windows\\Fonts\\msyhl.ttc", 0),
        ("C:\\Windows\\Fonts\\simhei.ttf", 0),
        ("C:\\Windows\\Fonts\\Deng.ttf", 0),
    ];

    for (path, index) in CANDIDATES {
        let Ok(bytes) = std::fs::read(path) else {
            continue;
        };
        if bytes.is_empty() {
            continue;
        }

        let name = "cjk_system_fallback".to_owned();
        let mut definitions = FontDefinitions::default();
        let data = FontData::from_blob(Arc::new(bytes), *index);
        definitions.font_data.insert(name.clone(), Arc::new(data));
        for family in [FontFamily::Proportional, FontFamily::Monospace] {
            definitions
                .families
                .entry(family)
                .or_default()
                .push(name.clone());
        }
        ctx.set_fonts(definitions);
        return format!("{path}（系统加载，face {index}）");
    }

    "未找到系统中文字体：中文可能显示为豆腐块（01 §11 Q5）".to_owned()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn approx(actual: f32, expected: f32) {
        assert!(
            (actual - expected).abs() <= 1e-6,
            "实际 {actual}，期望 {expected}"
        );
    }

    /// 默认 `pod-dark` 逐值回归：新增/既有颜色 token 全部等于改造前取值。
    #[test]
    fn dark_colors_match_legacy_values() {
        let colors = Colors::dark();
        for (actual, (r, g, b)) in [
            (colors.bg, (0x1B, 0x1E, 0x23)),
            (colors.panel, (0x23, 0x27, 0x2E)),
            (colors.panel_alt, (0x2C, 0x31, 0x39)),
            (colors.line, (0x35, 0x3C, 0x46)),
            (colors.text, (0xE6, 0xE8, 0xEB)),
            (colors.muted, (0x9C, 0xA4, 0xAF)),
            (colors.accent, (0x60, 0xA5, 0xFA)),
            (colors.accent_strong, (0x25, 0x63, 0xEB)),
            (colors.on_accent, (0xFF, 0xFF, 0xFF)),
            (colors.success, (0x4A, 0xDE, 0x80)),
            (colors.warning, (0xFB, 0xBF, 0x24)),
            (colors.danger, (0xF8, 0x71, 0x71)),
            (colors.selected_bg, (0x2F, 0x3A, 0x4B)),
            (colors.bubble_me, (0x25, 0x63, 0xEB)),
            (colors.bubble_me_text, (0xFF, 0xFF, 0xFF)),
            (colors.bubble_them, (0x2E, 0x34, 0x3D)),
            (colors.bubble_them_text, (0xE6, 0xE8, 0xEB)),
            (colors.avatar_bg, (0x3A, 0x43, 0x50)),
            (colors.avatar_text, (0xE6, 0xE8, 0xEB)),
            (colors.link, (0x60, 0xA5, 0xFA)),
            (colors.focus_ring, (0x60, 0xA5, 0xFA)),
            (colors.disabled_text, (0x8B, 0x8D, 0x91)),
            (colors.border_strong, (0x6B, 0x72, 0x80)),
        ] {
            assert_eq!(
                actual,
                Color32::from_rgb(r, g, b),
                "颜色 token 默认值应与改造前逐值一致"
            );
        }
        assert_eq!(colors.primary_disabled_bg, Color32::TRANSPARENT);
        assert_eq!(colors.primary_disabled_border, Color32::TRANSPARENT);
        assert_eq!(
            colors.primary_disabled_text,
            Color32::from_rgb(0x68, 0x64, 0x6D)
        );
        assert_eq!(
            colors.overlay,
            Color32::from_rgba_premultiplied(0x00, 0x00, 0x00, 0x66)
        );
    }

    /// 默认 `pod-dark` 尺寸 token 逐值回归（含新增：富内容/字号/线宽/气泡圆角）。
    #[test]
    fn dark_sizes_match_legacy_values() {
        let sizes = Sizes::base();
        for (actual, expected) in [
            (sizes.space_xs, 4.0),
            (sizes.space_s, 8.0),
            (sizes.space_m, 12.0),
            (sizes.space_l, 16.0),
            (sizes.space_xl, 24.0),
            (sizes.font_size_heading, 20.0),
            (sizes.font_size_title, 16.0),
            (sizes.font_size_body, 14.0),
            (sizes.font_size_small, 12.0),
            (sizes.line_height_body, 21.0),
            (sizes.radius_s, 4.0),
            (sizes.radius_m, 6.0),
            (sizes.radius_l, 8.0),
            (sizes.row_height_list, 44.0),
            (sizes.row_height_compact, 36.0),
            (sizes.row_shell_padding_x, 8.0),
            (sizes.row_shell_padding_y, 4.0),
            (sizes.row_shell_gap_x, 8.0),
            (sizes.avatar_size, 32.0),
            (sizes.bubble_padding_x, 10.0),
            (sizes.bubble_padding_y, 8.0),
            (sizes.bubble_radius, 8.0),
            (sizes.control_button_height, 32.0),
            (sizes.control_input_height, 32.0),
            (sizes.control_button_height_compact, 28.0),
            (sizes.button_compact_min_width_em, 4.0),
            (sizes.button_icon_gap, 6.0),
            (sizes.bar_top_height, 48.0),
            (sizes.bar_status_height, 24.0),
            (sizes.nav_width, 72.0),
            (sizes.list_width, 260.0),
            (sizes.list_width_min, 180.0),
            (sizes.list_width_max, 360.0),
            // —— U-11：确认的宽屏内容列上限（居中；窄窗取 available）——
            (sizes.contacts_content_max_width, 840.0),
            (sizes.group_info_content_max_width, 720.0),
            // —— 弹窗 / 对话框（rc3）：默认值 = 改造前硬编码 ——
            (sizes.modal_width_em, 24.0),
            (sizes.button_min_width_em, 6.0),
            (sizes.dialog_action_gap, 8.0),
            (sizes.control_button_padding_x, 12.0),
            (sizes.control_button_padding_y, 4.0),
            // —— 第一步新增 token：等于原硬编码（`desktop/10` §6.1）——
            (sizes.line_width, 1.0),
            (sizes.radius_none, 0.0),
            (sizes.radius_xs, 3.0),
            (sizes.inline_code_pad_x, 3.0),
            (sizes.inline_code_pad_y, 1.0),
            (sizes.heading_line_ratio, 1.4),
            (sizes.line_height_small, 16.8),
            (sizes.code_px, 12.88),
            (sizes.code_line_px, 12.88 * 1.45),
            (sizes.inline_code_px, 13.16),
            (sizes.table_math_px, 12.6),
            (sizes.formula_fallback_px, 11.9),
            (sizes.formula_fallback_line, 11.9 * 1.4),
            (sizes.block_gap, 6.0),
            (sizes.list_item_gap, 2.0),
            (sizes.list_indent, 16.0),
            (sizes.list_marker_gap, 4.0),
            (sizes.quote_indent, 12.0),
            (sizes.quote_bar_width, 3.0),
            (sizes.code_padding, 8.0),
            (sizes.code_header, 22.0),
            (sizes.code_truncated_hint_dx, 96.0),
            (sizes.table_cell_pad_x, 8.0),
            (sizes.table_cell_pad_y, 4.0),
            (sizes.table_header_border, 2.0),
            (sizes.table_min_col, 72.0),
            (sizes.table_min_col_first, 96.0),
            (sizes.table_max_natural_col, 360.0),
            (sizes.math_padding_y, 4.0),
            (sizes.bubble_radius_me, 8.0),
            (sizes.bubble_radius_them, 8.0),
            (sizes.bubble_radius_system, 4.0),
            (sizes.nav_item_height, 56.0),
            (sizes.system_wrap_ratio, 0.7),
            (sizes.estimate_min_wrap_width, 96.0),
        ] {
            approx(actual, expected);
        }
        assert_eq!(sizes.heading_levels, [22.0, 20.0, 18.0, 17.0, 16.0, 16.0]);
        assert_eq!(sizes.body_family, FontFamilyId::SystemProportional);
        assert_eq!(sizes.mono_family, FontFamilyId::SystemMonospace);
        assert_eq!(sizes.body_family.family(), FontFamily::Proportional);
        assert_eq!(sizes.mono_family.family(), FontFamily::Monospace);
    }

    /// 富内容语义色默认值与改造前各绘制点取色一致（代码/表格/引用/公式）。
    #[test]
    fn content_colors_default_to_legacy_painting_colors() {
        let colors = Colors::dark();
        let content = ContentColors::dark(&colors);
        assert_eq!(content.code_bg, colors.bg);
        assert_eq!(content.code_text, colors.bubble_them_text);
        assert_eq!(content.code_border, colors.line);
        assert_eq!(content.code_label, colors.muted);
        assert_eq!(content.inline_code_bg, colors.panel_alt);
        assert_eq!(content.inline_code_text, colors.bubble_them_text);
        assert_eq!(content.table_header_bg, colors.bg);
        assert_eq!(content.table_cell_text, colors.bubble_them_text);
        assert_eq!(content.table_border, colors.line);
        assert_eq!(content.quote_bar, colors.line);
        assert_eq!(content.quote_text, colors.muted);
        // 公式：1.0.0 默认与 `pod_math::Palette::DARK` 逐值一致（观感/缓存指纹不变）。
        let palette = pod_math::Palette::DARK;
        assert_eq!(content.formula, FormulaColors::legacy_dark());
        assert_eq!(content.formula.body, palette.body);
        assert_eq!(content.formula.secondary, palette.secondary);
        assert_eq!(content.formula.link, palette.link);
        assert_eq!(content.formula.code, palette.code);
        assert_eq!(content.formula.error, palette.error);
        assert_eq!(content.formula.accent, palette.accent);
        assert_eq!(
            content.formula.to_palette().fingerprint(),
            palette.fingerprint()
        );
    }

    /// 派生 helper 取值回归：默认档下全部等于改造前的魔法倍率结果。
    #[test]
    fn derived_helpers_keep_default_values() {
        let theme = ThemeTokens::dark();
        approx(theme.font_body(), 14.0);
        approx(theme.font_small(), 12.0);
        approx(theme.font_title(), 16.0);
        approx(theme.font_heading(), 20.0);
        approx(theme.line_height_body(), 21.0);
        approx(theme.icon_size(), 32.0);
        approx(theme.icon_size_large(), 36.0);
        approx(theme.brand_size(), 40.0);
        approx(theme.page_top_gap(), 48.0);
        approx(theme.send_button_width(), 63.0);
        approx(theme.hud_button_width(), 128.0);
        approx(theme.hud_button_offset_y(), 28.0);
        approx(theme.conversation_meta_width(), 64.0);
        approx(theme.conversation_text_width(200.0, 64.0), 80.0);
        approx(theme.login_card_width(), 390.0);
        approx(theme.placeholder_card_width(), 416.0);
        // rc3：弹窗宽 / 操作按钮尺寸由 token 派生（默认 336 × 84 × 32，与改造前弹窗宽一致）。
        approx(theme.modal_width(), 336.0);
        assert_eq!(theme.dialog_button_size(), egui::vec2(84.0, 32.0));
        approx(theme.code_copy_button_pad(), 18.0);
        approx(theme.code_copy_button_height(), 20.0);
        approx(theme.system_wrap_width(320.0), 224.0);
        approx(theme.system_wrap_width(10.0), 96.0);
        assert_eq!(
            theme.margin(12.0, 4.0),
            Margin::symmetric(12, 4),
            "Margin helper 应与手写 i8 转换一致"
        );
        assert_eq!(theme.math_palette(), pod_math::Palette::DARK);
    }

    /// `apply` 展开的 Style/Visuals 关键字段与改造前一致（无头 Context）。
    #[test]
    fn apply_expands_legacy_visuals_and_text_styles() {
        let theme = ThemeTokens::dark();
        let ctx = egui::Context::default();
        theme.apply(&ctx);
        {
            let style = ctx.style_of(egui::Theme::Dark);
            let visuals = &style.visuals;
            assert_eq!(visuals.panel_fill, theme.colors.panel);
            assert_eq!(visuals.extreme_bg_color, theme.colors.bg);
            assert_eq!(visuals.hyperlink_color, theme.colors.accent);
            assert_eq!(visuals.override_text_color, Some(theme.colors.text));
            assert_eq!(visuals.window_stroke.width, 1.0);
            assert_eq!(visuals.window_stroke.color, theme.colors.line);
            assert_eq!(visuals.selection.stroke.color, theme.colors.accent);
            assert_eq!(visuals.widgets.active.bg_fill, theme.colors.accent_strong);
            assert_eq!(
                visuals.widgets.active.fg_stroke.color,
                theme.colors.on_accent
            );
            assert_eq!(visuals.widgets.hovered.bg_stroke.color, theme.colors.accent);
            approx(style.spacing.item_spacing.x, 8.0);
            approx(style.spacing.button_padding.x, 12.0);
            approx(style.spacing.button_padding.y, 4.0);
            approx(style.spacing.interact_size.x, 36.0);
            approx(style.spacing.interact_size.y, 32.0);
            let heading = style.text_styles.get(&TextStyle::Heading).unwrap();
            let body = style.text_styles.get(&TextStyle::Body).unwrap();
            let small = style.text_styles.get(&TextStyle::Small).unwrap();
            approx(heading.size, 20.0);
            approx(body.size, 14.0);
            approx(small.size, 12.0);
            assert_eq!(heading.family, FontFamily::Proportional);
            let mono = style.text_styles.get(&TextStyle::Monospace).unwrap();
            assert_eq!(mono.family, FontFamily::Monospace);
        }
    }

    /// `rev` 对全部 token 敏感：改任一颜色/尺寸/富内容色/缩放都会变。
    #[test]
    fn rev_tracks_every_token_group() {
        let base = ThemeTokens::dark();
        assert_eq!(base.rev(), ThemeTokens::dark().rev());

        let mut colors = ThemeTokens::dark();
        colors.colors.link = Color32::RED;
        assert_ne!(base.rev(), colors.rev());

        let mut sizes = ThemeTokens::dark();
        sizes.sizes.block_gap = 7.0;
        assert_ne!(base.rev(), sizes.rev());

        let mut modal = ThemeTokens::dark();
        modal.sizes.modal_width_em = 25.0;
        assert_ne!(
            base.rev(),
            modal.rev(),
            "rc3 弹窗 token 必须进入 rev（主题指纹）"
        );

        let mut heading = ThemeTokens::dark();
        heading.sizes.heading_levels[0] = 23.0;
        assert_ne!(base.rev(), heading.rev());

        let mut content = ThemeTokens::dark();
        content.content.formula.body = Color32::GREEN;
        assert_ne!(base.rev(), content.rev());

        let mut family = ThemeTokens::dark();
        family.sizes.mono_family = FontFamilyId::SystemProportional;
        assert_ne!(base.rev(), family.rev());

        let mut scale = ThemeTokens::dark();
        scale.font_scale = 1.125;
        assert_ne!(base.rev(), scale.rev());
    }

    /// 无障碍门禁（`desktop/10` §6.4）：正文/次要文字/链接/气泡文字对比度 ≥ 4.5。
    #[test]
    fn contrast_matrix_meets_wcag_aa() {
        fn luminance(color: Color32) -> f32 {
            let [r, g, b, _] = color.to_array();
            let channel = |value: u8| {
                let value = f32::from(value) / 255.0;
                if value <= 0.039_28 {
                    value / 12.92
                } else {
                    ((value + 0.055) / 1.055).powf(2.4)
                }
            };
            0.2126 * channel(r) + 0.7152 * channel(g) + 0.0722 * channel(b)
        }
        fn contrast(foreground: Color32, background: Color32) -> f32 {
            let a = luminance(foreground) + 0.05;
            let b = luminance(background) + 0.05;
            if a > b { a / b } else { b / a }
        }
        let colors = Colors::dark();
        for (foreground, background) in [
            (colors.text, colors.bg),
            (colors.text, colors.panel),
            (colors.muted, colors.bg),
            (colors.muted, colors.panel),
            (colors.link, colors.bg),
            (colors.bubble_me_text, colors.bubble_me),
            (colors.bubble_them_text, colors.bubble_them),
            (colors.on_accent, colors.accent_strong),
        ] {
            let ratio = contrast(foreground, background);
            assert!(ratio >= 4.5, "正文组合对比度应 ≥4.5:1，实际 {ratio}");
        }
        // 装饰线不设 3:1 门槛；可交互描边 token 预留 ≥3:1（后续启用）。
        assert!(
            contrast(colors.border_strong, colors.bg) >= 3.0,
            "border_strong 与 bg 对比度应 ≥3:1"
        );
        // 2026-12-21 手机深色参照后，disabled Primary 改为无蓝底、无边框、手机同款灰字 #68646D：
        // 桌面弹窗 panel #23272E 上约 2.59:1（手机 #68646D on #2B2930 实测 2.48:1，disabled 属对比度豁免）。
        assert_eq!(
            colors.primary_disabled_bg,
            Color32::TRANSPARENT,
            "disabled Primary 不再有蓝底（无填充）"
        );
        assert_eq!(
            colors.primary_disabled_border,
            Color32::TRANSPARENT,
            "disabled Primary 不再有边框"
        );
        let text_vs_panel = contrast(colors.primary_disabled_text, colors.panel);
        assert!(
            (text_vs_panel - 2.59).abs() < 0.02,
            "primary_disabled_text 与弹窗 panel 对比度应约 2.59:1（手机深色 disabled 2.48:1 参照），实际 {text_vs_panel}"
        );
        assert_eq!(
            colors.accent_strong,
            Color32::from_rgb(0x25, 0x63, 0xEB),
            "enabled Primary 主蓝 accent_strong 不变"
        );
    }

    /// 字号缩放 helper：`font_scale` 只乘字体/行高（S5 冻结 token 不缩放）。
    #[test]
    fn font_scale_only_scales_typography() {
        let base = ThemeTokens::dark();
        let mut large = ThemeTokens::dark();
        large.font_scale = 1.25;
        approx(large.font_body(), 14.0 * 1.25);
        approx(large.font_small(), 12.0 * 1.25);
        approx(large.font_heading(), 20.0 * 1.25);
        approx(large.line_height_body(), 21.0 * 1.25);
        // rc3：弹窗宽 / 按钮最小宽按字号缩放派生；按钮高沿用 `control.button.height`。
        approx(large.modal_width(), 336.0 * 1.25);
        approx(large.dialog_button_size().x, 84.0 * 1.25);
        approx(
            large.dialog_button_size().y,
            base.sizes.control_button_height,
        );
        // S5 冻结 token 不随字号缩放（desktop/10 §3.9.3）。
        approx(large.sizes.avatar_size, base.sizes.avatar_size);
        approx(
            large.sizes.row_shell_padding_x,
            base.sizes.row_shell_padding_x,
        );
        approx(large.sizes.bubble_padding_y, base.sizes.bubble_padding_y);
    }

    /// `with_font_scale`：字号只改 `font_scale`（Sizes 保持基准值），非法值回 1.0。
    #[test]
    fn with_font_scale_keeps_frozen_tokens_and_rejects_invalid() {
        let base = ThemeTokens::dark();
        for scale in [0.875_f32, 1.0, 1.125, 1.25] {
            let theme = ThemeTokens::with_font_scale(scale);
            approx(theme.font_scale, scale);
            // S5 冻结 6 token 不随字号缩放（`desktop/10` §3.9.3）。
            approx(
                theme.sizes.row_shell_padding_x,
                base.sizes.row_shell_padding_x,
            );
            approx(
                theme.sizes.row_shell_padding_y,
                base.sizes.row_shell_padding_y,
            );
            approx(theme.sizes.row_shell_gap_x, base.sizes.row_shell_gap_x);
            approx(theme.sizes.avatar_size, base.sizes.avatar_size);
            approx(theme.sizes.bubble_padding_x, base.sizes.bubble_padding_x);
            approx(theme.sizes.bubble_padding_y, base.sizes.bubble_padding_y);
            // 颜色/富内容色不随字号变化，字号档只影响排版。
            assert_eq!(theme.colors.bg, base.colors.bg);
            assert_eq!(theme.content.formula, base.content.formula);
            // 字号档变化 → `rev` 必变（U3 布局缓存键）。
            if (scale - 1.0).abs() > f32::EPSILON {
                assert_ne!(theme.rev(), base.rev());
            }
        }
        approx(
            ThemeTokens::with_font_scale(1.125).font_body(),
            14.0 * 1.125,
        );
        approx(
            ThemeTokens::with_font_scale(1.125).line_height_body(),
            21.0 * 1.125,
        );
        for invalid in [f32::NAN, f32::INFINITY, 0.0, -1.0] {
            approx(ThemeTokens::with_font_scale(invalid).font_scale, 1.0);
        }
    }

    /// `formula_follow_theme` 目标映射已就位（本步不启用，只锁映射关系）。
    #[test]
    fn formula_follow_theme_maps_palette_to_theme_colors() {
        let colors = Colors::dark();
        let formula = FormulaColors::follow_theme(&colors);
        assert_eq!(formula.body, colors.text);
        assert_eq!(formula.secondary, colors.muted);
        assert_eq!(formula.link, colors.link);
        assert_eq!(formula.code, colors.bubble_them_text);
        assert_eq!(formula.error, colors.danger);
        assert_eq!(formula.accent, colors.accent);
        let palette = formula.to_palette();
        assert_eq!(palette.body, colors.text);
        assert_eq!(palette.accent, colors.accent);
    }
}
