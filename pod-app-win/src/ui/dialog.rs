//! 通用对话框组件（1.0.0-rc4 · task-105）：消除每个弹窗各自用 `egui::Modal` 编码。
//!
//! - [`ModalFrame`]：统一宽度（[`ThemeTokens::modal_width`]）、标题、内容区、底部动作按钮；
//! - [`NumericConfirm`]：本地 6 位随机数字确认（危险操作 / 一次性凭证的「强制确认」，
//!   防止误触；不是安全凭证，不落盘、不写日志）；
//! - 纯函数 [`generate_code`] / [`code_matches`] 集中在本文件，单测覆盖前导 0/长度/空白/错误。
//!
//! 语义约束（与抽取前各弹窗的实现逐一保持一致）：
//! - **可关闭**弹窗（新建/编辑 Agent、清空本机数据）：Esc 与点击遮罩 = 取消；
//!   `should_close()` 只在 `closable` 时调用（它会消费 Esc，避免与动作层双关）；
//! - **不可关闭**弹窗（一次性找回码）：Esc/点遮罩无效，唯一出口是确认按钮；
//!   [`ModalFrame::not_closable`] 时**不调用** `should_close()`，Esc 也不被本组件消费；
//! - 按钮尺寸/字号/间距/右对齐全部取 theme token（`dialog_button_size` /
//!   `font_body` / `dialog_action_gap`），确认/取消同宽同高。
//!
//! 分层（`desktop/01` §1.3）：本模块只做绘制与本地纯逻辑，不出现 HTTP/磁盘/SQL/密钥类型。

use eframe::egui::{self, RichText};

use crate::theme::ThemeTokens;
use crate::ui::buttons::{self, ButtonKind, ButtonSize};

/// 标题字号风格（保留抽取前各弹窗的既有观感：Agent 弹窗 `title`，找回码/清空数据 `heading`）。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DialogTitleStyle {
    /// `font.size.title`（普通弹窗）。
    Title,
    /// `font.size.heading`（一次性凭证/危险操作的大标题）。
    Heading,
}

/// 确认按钮样式。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ActionStyle {
    /// 默认 ghost 确认（Secondary：常态无边框透明底，hover 浅底；键盘 focus 才 focus ring）。
    Normal,
    /// 主操作：`accent_strong` 实心 + `on_accent` 文字（一次性找回码的「我已保存」）。
    Accent,
    /// 危险操作：红字 ghost（`DangerConfirm`；hover 浅红底无红边；键盘 focus 红 focus ring，不再红底白字）。
    Danger,
}

/// 内容区可调整的底部动作状态（构建器给默认值；内容区按本帧输入改写）。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct DialogControls {
    /// 确认按钮是否可用（如数字确认未匹配时禁用）。
    pub confirm_enabled: bool,
    /// 取消按钮是否可用（如提交中两个按钮一起禁用）。
    pub cancel_enabled: bool,
}

/// 底部动作按钮的响应（无「取消」时 `cancel` 为 `None`）。
#[derive(Debug)]
pub struct DialogButtons {
    /// 确认按钮（创建/保存/我已保存/确认清空）。
    pub confirm: egui::Response,
    /// 取消按钮（仅 [`ModalFrame::no_cancel`] 之外存在）。
    pub cancel: Option<egui::Response>,
}

impl DialogButtons {
    /// 本帧是否点了确认。
    #[must_use]
    pub fn confirm_clicked(&self) -> bool {
        self.confirm.clicked()
    }

    /// 本帧是否点了取消（无取消按钮时恒 `false`）。
    #[must_use]
    pub fn cancel_clicked(&self) -> bool {
        self.cancel.as_ref().is_some_and(egui::Response::clicked)
    }
}

/// 弹窗本帧结果（内容区返回值 + 底部按钮响应 + 关闭请求）。
#[derive(Debug)]
pub struct ModalOutcome<R> {
    /// 内容区闭包的返回值（如输入框响应）。
    pub content: R,
    /// 底部按钮响应。
    pub buttons: DialogButtons,
    /// Esc 或点击遮罩请求关闭（`not_closable` 时恒 `false`，且不会消费 Esc）。
    pub closed: bool,
}

/// 通用模态框（`egui::Modal` 的统一封装：宽度/标题/内容区/底部动作按钮）。
///
/// 绘制顺序：标题 → 内容区（闭包）→ 可选脚注 → 底部动作按钮（右对齐）。
/// 内容区通过 [`DialogControls`] 可改写按钮可用性（如数字确认输对后才允许确认）。
pub struct ModalFrame<'a> {
    id: egui::Id,
    title: &'a str,
    title_style: DialogTitleStyle,
    title_danger: bool,
    closable: bool,
    confirm_label: &'a str,
    confirm_style: ActionStyle,
    confirm_enabled: bool,
    cancel_label: Option<&'a str>,
    cancel_enabled: bool,
    footer_note: Option<&'a str>,
}

impl<'a> ModalFrame<'a> {
    /// 新建模态框：默认 `title` 字号、可关闭、确认按钮「确定」+ 取消按钮「取消」。
    #[must_use]
    pub fn new(id: &'a str, title: &'a str) -> Self {
        Self {
            id: egui::Id::unique(id),
            title,
            title_style: DialogTitleStyle::Title,
            title_danger: false,
            closable: true,
            confirm_label: "确定",
            confirm_style: ActionStyle::Normal,
            confirm_enabled: true,
            cancel_label: Some("取消"),
            cancel_enabled: true,
            footer_note: None,
        }
    }

    /// 标题使用 `font.size.heading`（找回码/清空数据等大标题弹窗）。
    #[must_use]
    pub fn heading(mut self) -> Self {
        self.title_style = DialogTitleStyle::Heading;
        self
    }

    /// 标题使用危险色（清空本机数据）。
    #[must_use]
    pub fn danger_title(mut self) -> Self {
        self.title_danger = true;
        self
    }

    /// 禁止 Esc/点击遮罩关闭（唯一出口 = 确认按钮；一次性找回码）。
    #[must_use]
    pub fn not_closable(mut self) -> Self {
        self.closable = false;
        self
    }

    /// 确认按钮文案。
    #[must_use]
    pub fn confirm_label(mut self, label: &'a str) -> Self {
        self.confirm_label = label;
        self
    }

    /// 取消按钮文案（如「新设备请求」弹窗把取消按钮用作「拒绝」；默认「取消」）。
    #[must_use]
    pub fn cancel_label(mut self, label: &'a str) -> Self {
        self.cancel_label = Some(label);
        self
    }

    /// 确认按钮样式。
    #[must_use]
    pub fn confirm_style(mut self, style: ActionStyle) -> Self {
        self.confirm_style = style;
        self
    }

    /// 确认按钮默认可用性（内容区可再改写）。
    #[must_use]
    pub fn confirm_enabled(mut self, enabled: bool) -> Self {
        self.confirm_enabled = enabled;
        self
    }

    /// 不显示取消按钮（一次性找回码只有「我已保存」）。
    #[must_use]
    pub fn no_cancel(mut self) -> Self {
        self.cancel_label = None;
        self
    }

    /// 取消按钮默认可用性（内容区可再改写；提交中与确认按钮一起禁用）。
    #[must_use]
    pub fn cancel_enabled(mut self, enabled: bool) -> Self {
        self.cancel_enabled = enabled;
        self
    }

    /// 动作按钮上方的脚注（左对齐、small、muted）。
    #[must_use]
    pub fn footer_note(mut self, note: &'a str) -> Self {
        self.footer_note = Some(note);
        self
    }

    /// 绘制并返回本帧结果。
    ///
    /// 内容区闭包拿到 `&mut Ui` 与 `&mut DialogControls`；返回值经
    /// [`ModalOutcome::content`] 带回（调用方据此处理 Enter 提交等）。
    pub fn show<R>(
        self,
        ctx: &egui::Context,
        theme: &ThemeTokens,
        body: impl FnOnce(&mut egui::Ui, &mut DialogControls) -> R,
    ) -> ModalOutcome<R> {
        let Self {
            id,
            title,
            title_style,
            title_danger,
            closable,
            confirm_label,
            confirm_style,
            confirm_enabled,
            cancel_label,
            cancel_enabled,
            footer_note,
        } = self;
        let mut controls = DialogControls {
            confirm_enabled,
            cancel_enabled,
        };
        let modal = egui::Modal::new(id).show(ctx, |ui| {
            ui.set_width(theme.modal_width());
            let title_size = match title_style {
                DialogTitleStyle::Title => theme.font_title(),
                DialogTitleStyle::Heading => theme.font_heading(),
            };
            let title_color = if title_danger {
                theme.colors.danger
            } else {
                theme.colors.text
            };
            ui.label(
                RichText::new(title)
                    .size(title_size)
                    .strong()
                    .color(title_color),
            );
            let content = body(ui, &mut controls);
            if let Some(note) = footer_note {
                ui.add_space(theme.sizes.space_xs);
                ui.label(
                    RichText::new(note)
                        .size(theme.font_small())
                        .color(theme.colors.muted),
                );
            }
            ui.add_space(theme.sizes.space_m);
            let buttons = action_buttons(
                ui,
                theme,
                confirm_label,
                controls.confirm_enabled,
                confirm_style,
                cancel_label.map(|label| (label, controls.cancel_enabled)),
            );
            (content, buttons)
        });
        // AccessKit：模态根节点（UiKind::Modal → Role::Dialog）的可读 name 取弹窗标题。
        ctx.accesskit_node_builder(modal.response.id, |node| node.set_label(title.to_owned()));
        // 不可关闭弹窗（一次性找回码）：不调用 should_close（Esc 也不被本组件消费）。
        let closed = closable && modal.should_close();
        let (content, buttons) = modal.inner;
        ModalOutcome {
            content,
            buttons,
            closed,
        }
    }
}

/// 底部动作按钮（[`ModalFrame`] 内部与无头测试共用的渲染件）。
///
/// 右对齐；确认/取消**同宽同高**（[`ThemeTokens::dialog_button_size`]）、同字号
/// （`font_body`）、间距取 `dialog_action_gap`；`cancel` 为 `None` 时只画确认按钮。
pub fn action_buttons(
    ui: &mut egui::Ui,
    theme: &ThemeTokens,
    confirm_label: &str,
    confirm_enabled: bool,
    confirm_style: ActionStyle,
    cancel: Option<(&str, bool)>,
) -> DialogButtons {
    let mut confirm = None;
    let mut cancel_response = None;
    // 确认/取消必须同宽：组宽取两者文案较宽者（短文案仍保持 84×32）。
    let mut group_labels = vec![confirm_label];
    if let Some((cancel_label, _)) = cancel {
        group_labels.push(cancel_label);
    }
    let button_size = buttons::group_size(theme, ButtonSize::Regular, &group_labels);
    ui.horizontal(|ui| {
        ui.spacing_mut().item_spacing.x = theme.sizes.dialog_action_gap;
        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
            let confirm_kind = match confirm_style {
                ActionStyle::Normal => ButtonKind::Secondary,
                ActionStyle::Accent => ButtonKind::Primary,
                ActionStyle::Danger => ButtonKind::DangerConfirm,
            };
            let confirm_button =
                buttons::button(theme, confirm_kind, ButtonSize::Regular, confirm_label)
                    .min_size(button_size);
            confirm = Some(ui.add_enabled(confirm_enabled, confirm_button));
            if let Some((cancel_label, cancel_enabled)) = cancel {
                let cancel_button = buttons::button(
                    theme,
                    ButtonKind::Secondary,
                    ButtonSize::Regular,
                    cancel_label,
                )
                .min_size(button_size);
                cancel_response = Some(ui.add_enabled(cancel_enabled, cancel_button));
            }
        });
    });
    DialogButtons {
        confirm: confirm
            .unwrap_or_else(|| ui.allocate_response(egui::Vec2::ZERO, egui::Sense::hover())),
        cancel: cancel_response,
    }
}

/// 弹窗内错误条（本地校验 / 服务端错误码文案；[`ThemeTokens::font_small`] + danger 色）。
pub fn error_label(ui: &mut egui::Ui, theme: &ThemeTokens, error: &str) {
    ui.add_space(theme.sizes.space_s);
    ui.label(
        RichText::new(error)
            .size(theme.font_small())
            .color(theme.colors.danger),
    );
}

/// 本地 6 位随机数字确认（危险操作 / 一次性凭证防误触；不是安全凭证）。
///
/// 只在本进程内存里展示到用户确认：不落盘、不写日志、不进 `Debug` 之外的持久化路径。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct NumericConfirm {
    /// 本次随机 6 位数字（允许前导 0；纯函数 [`generate_code`] 生成）。
    pub code: String,
    /// 用户输入（严格匹配，首尾空白忽略）。
    pub input: String,
}

/// 数字确认内容区绘制结果。
#[derive(Debug)]
pub struct NumericConfirmResponse {
    /// 输入框失焦且本帧按了 Enter（调用方可视为「提交」）。
    pub submitted: bool,
    /// 当前输入是否与展示的 6 位数字严格一致。
    pub matched: bool,
}

impl NumericConfirm {
    /// 以给定确认码构造（输入为空）。
    #[must_use]
    pub fn new(code: impl Into<String>) -> Self {
        Self {
            code: code.into(),
            input: String::new(),
        }
    }

    /// 生成新的随机 6 位确认码（系统时间 + pid + 进程内计数混合）。
    #[must_use]
    pub fn generate() -> Self {
        Self::new(generate_code())
    }

    /// 输入是否与确认码严格一致（首尾空白忽略；纯函数 [`code_matches`]）。
    #[must_use]
    pub fn matches(&self) -> bool {
        code_matches(&self.code, &self.input)
    }

    /// 绘制确认码 + 输入框（同一视觉：`panel_alt` 底 + `warning` 色等宽数字）。
    ///
    /// 返回本帧输入响应/提交/匹配状态；调用方决定错误条与确认按钮可用性。
    pub fn show(&mut self, ui: &mut egui::Ui, theme: &ThemeTokens) -> NumericConfirmResponse {
        let colors = theme.colors;
        let sizes = theme.sizes;
        egui::Frame::new()
            .fill(colors.panel_alt)
            .corner_radius(sizes.radius_m as u8)
            .inner_margin(theme.margin(sizes.space_m, sizes.space_s))
            .show(ui, |ui| {
                ui.label(
                    RichText::new("请输入下面的 6 位数字以确认：")
                        .size(theme.font_small())
                        .color(colors.muted),
                );
                ui.label(
                    RichText::new(&self.code)
                        .size(theme.font_title())
                        .monospace()
                        .strong()
                        .color(colors.warning),
                );
            });
        ui.add_space(sizes.space_s);
        let response = ui.add(
            egui::TextEdit::singleline(&mut self.input)
                .hint_text("000000")
                .desired_width(f32::INFINITY)
                .margin(theme.margin(sizes.space_s, sizes.space_xs)),
        );
        let response = crate::a11y::name_text_input(response, "6 位确认数字");
        let submitted =
            response.lost_focus() && ui.input(|input| input.key_pressed(egui::Key::Enter));
        NumericConfirmResponse {
            submitted,
            matched: self.matches(),
        }
    }
}

/// 6 位确认码（纯函数；`seed` 由系统时间/进程/计数混合得到）。
///
/// 只作「二次确认」的防误触，不是安全凭证；固定 6 位十进制、允许前导 0。
#[must_use]
pub fn code_from_seed(seed: u64) -> String {
    // 混合一次（避免同一毫秒内连续点击得到相同序列；无需密码学强度）。
    let mixed = seed
        .wrapping_mul(6_364_136_223_846_793_005)
        .wrapping_add(1_442_695_040_888_963_407);
    format!("{:06}", (mixed >> 16) % 1_000_000)
}

/// 生成新的 6 位随机确认码（系统时间 nanos + pid + 进程内计数）。
#[must_use]
pub fn generate_code() -> String {
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::time::{SystemTime, UNIX_EPOCH};
    static SEQUENCE: AtomicU64 = AtomicU64::new(0);
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |elapsed| elapsed.as_nanos() as u64);
    let sequence = SEQUENCE.fetch_add(1, Ordering::Relaxed);
    code_from_seed(nanos ^ (u64::from(std::process::id()) << 32) ^ sequence)
}

/// 数字确认是否通过（忽略首尾空白；必须 6 位全等）。
#[must_use]
pub fn code_matches(expected: &str, input: &str) -> bool {
    !expected.is_empty() && expected == input.trim()
}

/// 无头测试辅助（点击按钮/定位文字；仅测试构建，供 `ui::dialog`/`recovery`/`settings` 共用）。
#[cfg(test)]
pub(crate) mod test_support {
    use super::*;

    /// 无头跑一帧：返回内容区/闭包返回值与完整绘制输出（可继续用 [`text_center`] 定位）。
    pub(crate) fn run<A>(
        ctx: &egui::Context,
        events: Vec<egui::Event>,
        mut f: impl FnMut(&mut egui::Ui) -> A,
    ) -> (A, egui::FullOutput) {
        let screen = egui::Rect::from_min_size(egui::pos2(0.0, 0.0), egui::vec2(1024.0, 768.0));
        let mut value = None;
        let output = ctx.run_ui(
            egui::RawInput {
                screen_rect: Some(screen),
                events,
                ..egui::RawInput::default()
            },
            |ui| {
                value = Some(f(ui));
            },
        );
        (value.expect("一帧必须执行闭包"), output)
    }

    /// 从绘制结果定位某段文字的中心（测试点击按钮；不依赖内部 rect API）。
    pub(crate) fn text_center(output: &egui::FullOutput, text: &str) -> Option<egui::Pos2> {
        output
            .shapes
            .iter()
            .find_map(|clipped| match &clipped.shape {
                egui::Shape::Text(text_shape) if text_shape.galley.text() == text => {
                    Some(text_shape.pos + text_shape.galley.size() / 2.0)
                }
                _ => None,
            })
    }

    /// 在 `pos` 处点击（指针按下 + 抬起两帧），返回抬起帧的闭包结果与输出。
    pub(crate) fn click<A>(
        ctx: &egui::Context,
        pos: egui::Pos2,
        mut f: impl FnMut(&mut egui::Ui) -> A,
    ) -> (A, egui::FullOutput) {
        let press = vec![
            egui::Event::PointerMoved(pos),
            egui::Event::PointerButton {
                pos,
                button: egui::PointerButton::Primary,
                pressed: true,
                modifiers: egui::Modifiers::NONE,
            },
        ];
        let (_, output) = run(ctx, press, &mut f);
        output.drop_without_applying_deltas();
        run(
            ctx,
            vec![egui::Event::PointerButton {
                pos,
                button: egui::PointerButton::Primary,
                pressed: false,
                modifiers: egui::Modifiers::NONE,
            }],
            f,
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 无头跑一帧（根 Ui 上绘制 `ModalFrame`/`NumericConfirm`）。
    fn run_frame<R>(
        ctx: &egui::Context,
        events: Vec<egui::Event>,
        mut f: impl FnMut(&mut egui::Ui) -> R,
    ) -> R {
        let screen = egui::Rect::from_min_size(egui::pos2(0.0, 0.0), egui::vec2(1024.0, 768.0));
        let mut value = None;
        let output = ctx.run_ui(
            egui::RawInput {
                screen_rect: Some(screen),
                events,
                ..egui::RawInput::default()
            },
            |ui| {
                value = Some(f(ui));
            },
        );
        output.drop_without_applying_deltas();
        value.expect("一帧必须执行闭包")
    }

    /// Esc 事件（无修饰键，按下）。
    fn escape() -> egui::Event {
        egui::Event::Key {
            key: egui::Key::Escape,
            physical_key: None,
            pressed: true,
            repeat: false,
            modifiers: egui::Modifiers::NONE,
        }
    }

    #[test]
    fn codes_are_six_digits_and_require_exact_match() {
        for seed in [0_u64, 1, 42, 999, u64::MAX / 3, u64::MAX] {
            let code = code_from_seed(seed);
            assert_eq!(code.len(), 6, "确认码必须是 6 位：{code}");
            assert!(
                code.chars().all(|character| character.is_ascii_digit()),
                "确认码必须是数字：{code}"
            );
        }
        // 不同种子通常不同（防误触即可，不要求密码学强度）。
        assert_ne!(code_from_seed(1), code_from_seed(2));

        // 前导 0：固定种子可以生成以 0 开头的码（长度仍为 6，不被格式化截断）。
        assert!(
            (0..64).any(|seed| code_from_seed(seed).starts_with('0')),
            "6 位码必须允许前导 0"
        );

        let code = generate_code();
        assert_eq!(code.len(), 6);
        assert!(code_matches(&code, &code));
        assert!(code_matches(&code, &format!("  {code} ")), "忽略首尾空白");
        assert!(!code_matches(&code, "000000"), "错误确认码不得通过");
        assert!(!code_matches(&code, ""), "空输入不得通过");
        assert!(!code_matches("", ""), "空期望值不得通过");
    }

    #[test]
    fn numeric_confirm_tracks_match_state() {
        let mut confirm = NumericConfirm::new("012345");
        assert_eq!(confirm.input, "");
        assert!(!confirm.matches(), "未输入不得通过");
        confirm.input = "12345".to_owned();
        assert!(!confirm.matches(), "长度不足不得通过");
        confirm.input = "012346".to_owned();
        assert!(!confirm.matches(), "输错不得通过");
        confirm.input = "012345".to_owned();
        assert!(confirm.matches(), "输对应通过（前导 0 也必须原样输入）");
        confirm.input = " 012345 ".to_owned();
        assert!(confirm.matches(), "允许首尾空白");
        // generate 恒为 6 位数字且初始不匹配。
        let generated = NumericConfirm::generate();
        assert_eq!(generated.code.len(), 6);
        assert!(!generated.matches());
    }

    /// 数字确认无头绘制：确认码/输入框都绘制，输入正确时 `matched == true`。
    #[test]
    fn numeric_confirm_renders_and_reports_match() {
        let ctx = egui::Context::default();
        let theme = ThemeTokens::dark();
        theme.apply(&ctx);
        let mut confirm = NumericConfirm::new("012345");
        let (first, second) = run_frame(&ctx, Vec::new(), |ui| {
            let first = confirm.show(ui, &theme);
            confirm.input = "012345".to_owned();
            let second = confirm.show(ui, &theme);
            (first.matched, second.matched)
        });
        assert!(!first, "未输入时不得匹配");
        assert!(second, "输对后必须匹配");
    }

    /// `ModalFrame` 可关闭：Esc → `closed == true`；按钮同宽同高、右对齐、间距取 token。
    #[test]
    fn modal_frame_is_closable_and_buttons_share_token_size() {
        let ctx = egui::Context::default();
        let theme = ThemeTokens::dark();
        theme.apply(&ctx);
        let expected = theme.dialog_button_size();
        // 两帧：第一帧建立 modal layer（`is_top_modal` 在次帧才生效），第二帧按 Esc 验证关闭语义。
        let mut rects = None;
        let mut content_right = None;
        for events in [Vec::new(), vec![escape()]] {
            let (_, output) = test_support::run(&ctx, events, |ui| {
                let outcome = ModalFrame::new("pod_test_modal", "测试弹窗").show(
                    ui.ctx(),
                    &theme,
                    |ui, controls| {
                        content_right = Some(ui.available_rect_before_wrap().right());
                        ui.label("内容");
                        controls.confirm_enabled = true;
                        ui.allocate_response(egui::Vec2::ZERO, egui::Sense::hover())
                    },
                );
                rects = Some((
                    outcome.buttons.confirm.rect,
                    outcome
                        .buttons
                        .cancel
                        .as_ref()
                        .map(|response| response.rect)
                        .expect("默认有取消按钮"),
                    outcome.closed,
                ));
            });
            output.drop_without_applying_deltas();
        }
        let (confirm, cancel, closed) = rects.expect("必须绘制");
        let content_right = content_right.expect("内容区必须绘制");
        assert_eq!(confirm.size(), expected, "确认按钮尺寸取 theme token");
        assert_eq!(cancel.size(), expected, "取消按钮与确认同宽同高");
        assert!(
            (cancel.right() + theme.sizes.dialog_action_gap - confirm.left()).abs() <= 0.5,
            "按钮间距取 dialog_action_gap：{cancel:?} vs {confirm:?}"
        );
        assert!(
            (confirm.right() - content_right).abs() <= 0.5,
            "按钮组右对齐到内容区：{:?} vs {content_right}",
            confirm
        );
        assert!(closed, "可关闭弹窗按 Esc 必须返回 closed");
    }

    /// 不可关闭（一次性找回码）：Esc 不关闭，且按钮区没有取消按钮。
    #[test]
    fn modal_frame_not_closable_ignores_escape_and_hides_cancel() {
        let ctx = egui::Context::default();
        let theme = ThemeTokens::dark();
        theme.apply(&ctx);
        let output = ctx.run_ui(
            egui::RawInput {
                events: vec![escape()],
                ..egui::RawInput::default()
            },
            |ui| {
                let outcome = ModalFrame::new("pod_test_secret_modal", "一次性")
                    .heading()
                    .not_closable()
                    .no_cancel()
                    .confirm_label("我已保存")
                    .confirm_style(ActionStyle::Accent)
                    .confirm_enabled(false)
                    .show(ui.ctx(), &theme, |ui, _controls| {
                        ui.label("机密");
                    });
                assert!(!outcome.closed, "不可关闭弹窗 Esc 不得关闭");
                assert!(outcome.buttons.cancel.is_none(), "无取消按钮");
                assert!(
                    !outcome.buttons.confirm.enabled(),
                    "confirm_enabled=false 时必须禁用确认"
                );
            },
        );
        output.drop_without_applying_deltas();
    }

    /// 内容区可改写按钮可用性（数字确认未匹配 → 确认禁用；输对 → 可用）。
    #[test]
    fn modal_frame_content_can_override_button_state() {
        let ctx = egui::Context::default();
        let theme = ThemeTokens::dark();
        theme.apply(&ctx);
        for (input, expected_enabled) in [("", false), ("012345", true)] {
            let mut confirm = NumericConfirm::new("012345");
            confirm.input = input.to_owned();
            let output = ctx.run_ui(egui::RawInput::default(), |ui| {
                let outcome = ModalFrame::new("pod_test_numeric_modal", "确认")
                    .not_closable()
                    .show(ui.ctx(), &theme, |ui, controls| {
                        let response = confirm.show(ui, &theme);
                        controls.confirm_enabled = response.matched;
                    });
                assert_eq!(
                    outcome.buttons.confirm.enabled(),
                    expected_enabled,
                    "输入 {input:?} 的确认按钮可用性"
                );
            });
            output.drop_without_applying_deltas();
        }
    }
    /// disabled 的 ghost 确认按钮不得丢 action_buttons 的共享组宽（task-24 回归）。
    #[test]
    fn action_buttons_confirm_disabled_keeps_shared_width() {
        let ctx = egui::Context::default();
        let theme = ThemeTokens::dark();
        theme.apply(&ctx);
        let confirm_label = "确认清空本机数据";
        let cancel_label = "取消";
        let expected =
            buttons::group_size(&theme, ButtonSize::Regular, &[confirm_label, cancel_label]);
        assert!(
            expected.x > theme.dialog_button_size().x,
            "回归场景必须使用大于默认 84 的共享组宽：{expected:?}"
        );
        let mut enabled_widths = Vec::new();
        for enabled in [true, false] {
            let (buttons, output) = test_support::run(&ctx, Vec::new(), |ui| {
                action_buttons(
                    ui,
                    &theme,
                    confirm_label,
                    enabled,
                    ActionStyle::Danger,
                    Some((cancel_label, true)),
                )
            });
            output.drop_without_applying_deltas();
            assert_eq!(
                buttons.confirm.enabled(),
                enabled,
                "confirm_enabled={enabled} 的可用性"
            );
            let cancel = buttons.cancel.expect("有取消按钮");
            assert_eq!(buttons.confirm.rect.width(), cancel.rect.width());
            assert_eq!(buttons.confirm.rect.width(), expected.x);
            assert_eq!(buttons.confirm.rect.height(), expected.y);
            enabled_widths.push(buttons.confirm.rect.width());
        }
        assert_eq!(
            enabled_widths[0], enabled_widths[1],
            "enabled/disabled 确认同宽"
        );
    }
}
