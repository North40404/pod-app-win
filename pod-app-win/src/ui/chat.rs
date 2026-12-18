//! 聊天详情页（`desktop/01` §4.1 详情区；`desktop/02` §7 输入区的最小版）。
//!
//! P2-B1 范围：agent 消息富内容（U3）+ 消息列表虚拟化（U2）+ 真实内核数据：
//! 消息窗口来自 `Core::messages_page`（本地库窗口分页），发送走 `Command::SendText` →
//! `Core::send_message`（乐观 pending → 结算/失败），失败消息可点「重试」复用同幂等键。
//! U3 富内容：agent 消息走 `ui::rich`（Markdown/表格/代码/公式），user/system 保持纯文本。
//! 1.1 起键盘发送不再由本控件判定：输入区只绘制 + 更新焦点/IME 状态，Enter→`SendMessage`
//! 由 `crate::input` 的 [`KeyMap`](crate::input::KeyMap) 在 `app` 分发（绘制后），
//! Shift+Enter 换行仍由 `TextEdit::return_key` 自己处理（1.0.0-rc3 语义不变）。
//! IME 组合态（U-02）的验收仍是后续交付（`desktop/02` §10）。

use eframe::egui::{self, RichText};

use crate::app::{ClearChatConfirm, PodApp};
use crate::demo::DeliveryState;
use crate::input;
use crate::theme::ThemeTokens;
use crate::ui::buttons::{self, ButtonKind, ButtonSize};
use crate::ui::contacts;
use crate::ui::dialog::{ActionStyle, ModalFrame};
use crate::ui::list;

/// 输入区状态行的默认提示（保留基础键盘说明，不写附件/实现细节）。
const INPUT_HINT: &str = "Enter 发送 · Shift+Enter 换行";

/// 输入框最多可见行数：1 行起步随内容增高，超过 6 行在输入框内部滚动（`desktop/02` §7）。
const INPUT_MAX_ROWS: usize = 6;

/// 会话详情页：无选中会话时显示空态。
pub fn detail(ui: &mut egui::Ui, app: &mut PodApp) {
    let Some(conversation_id) = app.selected else {
        empty_detail(ui, app);
        return;
    };
    // M4：本地合成的「Pod系统」只读会话 —— 独立详情页（无输入区/不可发送；待批准卡片）。
    if app.selected_is_pod_system() {
        crate::ui::pod_system::detail(ui, app);
        return;
    }
    // 先取头部需要的只读快照，避免与输入区的可变借用冲突。
    let Some((title, subtitle, has_messages)) = app
        .conversations
        .iter()
        .find(|c| c.id == conversation_id)
        .map(|c| {
            (
                c.title.clone(),
                subtitle_of(app, c.messages.len()),
                !c.messages.is_empty(),
            )
        })
    else {
        empty_detail(ui, app);
        return;
    };
    let failed = app
        .conversations
        .iter()
        .find(|c| c.id == conversation_id)
        .map_or(0, |c| {
            c.messages
                .iter()
                .filter(|message| message.delivery == DeliveryState::Failed)
                .count()
        });
    let pending = app
        .conversations
        .iter()
        .find(|c| c.id == conversation_id)
        .map_or(0, |c| {
            c.messages
                .iter()
                .filter(|message| message.delivery == DeliveryState::Pending)
                .count()
        });
    // M4：已删除联系人的会话保留历史，但只读（隐藏输入区/禁止发送/重试）。
    let read_only = app.selected_is_read_only();

    let theme = app.theme.clone();
    let colors = theme.colors;
    let sizes = theme.sizes;
    let now = ui.input(|input| input.time);

    let header_action = egui::Panel::top("pod_chat_header")
        .exact_size(sizes.bar_top_height)
        .frame(
            egui::Frame::new()
                .fill(colors.panel)
                .inner_margin(theme.margin(sizes.space_m, sizes.space_xs)),
        )
        .show(ui, |ui| {
            chat_header(ui, &theme, &title, &subtitle, failed, has_messages)
        })
        .inner;
    match header_action {
        Some(ChatHeaderAction::Hide) => app.hide_conversation(conversation_id),
        Some(ChatHeaderAction::Clear) => app.request_clear_chat(conversation_id),
        None => {}
    }

    let status = app.notice.as_ref().map_or_else(
        || {
            if read_only {
                "该联系人已删除：历史消息保留，只读".to_owned()
            } else if failed > 0 {
                format!("有 {failed} 条消息发送失败 · 点击上方「重试失败消息」可重新发送")
            } else if pending > 0 {
                format!("有 {pending} 条消息发送中")
            } else {
                // 1.0.0-rc2：未接入 agent 的会话可打开，但发送会得到 409 agent_not_attached；
                // 提前说明「等待桥接接入」，避免把它当成网络错误。
                contacts::detached_agent_hint(&app.agents, app.selected_protocol_id())
                    .unwrap_or_else(|| INPUT_HINT.to_owned())
            }
        },
        |(notice, _)| notice.clone(),
    );
    let sending = app.send_in_flight > 0;
    let retrying = app.retry_in_flight > 0;
    let mut composer = InputAreaOutput::default();
    egui::Panel::bottom("pod_chat_input")
        .frame(
            egui::Frame::new()
                .fill(colors.panel)
                .corner_radius(sizes.radius_l as u8)
                .inner_margin(theme.margin(sizes.space_s, sizes.space_s)),
        )
        .show(ui, |ui| {
            if read_only {
                // 只读会话：不绘制输入框/发送键（历史消息仍可滚动查看）。
                ui.label(
                    RichText::new("该联系人已删除：历史消息保留，只读")
                        .size(theme.font_small())
                        .color(colors.muted),
                );
            } else {
                composer = input_area(
                    ui,
                    &theme,
                    &status,
                    &mut app.draft,
                    SendingFlags {
                        sending,
                        retrying,
                        has_failed: failed > 0,
                    },
                );
            }
        });

    // 消息列表：U2 虚拟化（只绘制可见 ±overscan + 自管高度索引 + 锚点/贴底）。
    // 真实模式：窗口由 worker 按页维护（最新 200 + 上滑 `beforeSeq` 每页 50）；列表只渲染
    // 已装载窗口，到顶时经 `ListRequests::load_earlier` 让 app 入队 worker 命令。
    let external_paging = !app.demo_mode;
    let history_state = app.history.state(conversation_id);
    let history_has_more = history_state.is_some_and(|state| state.has_more);
    let history_loading = history_state.is_some_and(|state| state.loading());
    let mut requests = list::ListRequests::default();
    egui::CentralPanel::default()
        .frame(egui::Frame::new().fill(colors.bg))
        .show(ui, |ui| {
            let Some(conversation) = app
                .conversations
                .iter()
                .find(|conversation| conversation.id == conversation_id)
            else {
                return;
            };
            app.chat_list
                .set_show_diagnostics(app.ui_settings.diagnostics_hud);
            let messages = &conversation.messages;
            app.chat_list
                .set_history_paging(external_paging, history_has_more, history_loading);
            requests = app
                .chat_list
                .show(ui, conversation_id, messages, &app.theme);
        });
    if requests.load_earlier {
        app.load_earlier_messages(conversation_id);
    }

    if composer.retry {
        app.retry_failed_selected(now);
    }
    // 键盘 Enter→SendMessage 已由 `crate::input` 动作层在 `app` 分发；这里只处理指针点击
    // 「发送」（两种入口最终都走同一个 `send_draft`，语义与 1.0.0-rc3 一致）。
    if composer.send_clicked {
        app.send_draft(now);
    }
}

/// 详情页副标题：演示模式 vs 真实模式（连接状态 + 本地窗口条数）。
fn subtitle_of(app: &PodApp, message_count: usize) -> String {
    if app.demo_mode {
        format!("演示会话 · {message_count} 条消息")
    } else {
        let connection = if app.connected {
            app.connection.as_str()
        } else {
            "离线"
        };
        format!("{connection} · 已加载 {message_count} 条消息")
    }
}

/// 聊天页头部「⋯」菜单动作。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ChatHeaderAction {
    /// 隐藏当前会话（仅本机列表隐藏）。
    Hide,
    /// 打开「清空聊天记录」二次确认。
    Clear,
}

/// 聊天页头部：会话名/成员（`desktop/01` §4.1 顶栏）+ 右上角「⋯」会话操作。
fn chat_header(
    ui: &mut egui::Ui,
    theme: &ThemeTokens,
    title: &str,
    subtitle: &str,
    failed: usize,
    has_messages: bool,
) -> Option<ChatHeaderAction> {
    let colors = theme.colors;
    let mut action = None;
    ui.horizontal_centered(|ui| {
        ui.vertical(|ui| {
            // 两行（16 + 12）在 `bar.top.height = 48` 内放得下，行距收紧避免被面板裁切。
            ui.spacing_mut().item_spacing.y = 0.0;
            ui.label(
                RichText::new(title)
                    .size(theme.font_title())
                    .strong()
                    .color(colors.text),
            );
            ui.label(
                RichText::new(subtitle)
                    .size(theme.font_small())
                    .color(colors.muted),
            );
        });
        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
            let _ = crate::ui::menu_button::more_button(ui, theme, |ui| {
                if ui.button("隐藏会话").clicked() {
                    action = Some(ChatHeaderAction::Hide);
                    ui.close();
                }
                if ui
                    .add_enabled(has_messages, egui::Button::new("清空聊天记录"))
                    .clicked()
                {
                    action = Some(ChatHeaderAction::Clear);
                    ui.close();
                }
            });
            if failed > 0 {
                ui.label(
                    RichText::new(format!("{failed} 条失败"))
                        .size(theme.font_small())
                        .color(colors.danger),
                );
            }
        });
    });
    action
}

/// 「清空聊天记录 / 清空所有聊天记录」普通二次确认弹窗（`app.update` 最后统一绘制）。
pub fn clear_chat_modal(ctx: &egui::Context, app: &mut PodApp) {
    let Some(confirm) = app.clear_chat_confirm.clone() else {
        return;
    };
    let theme = app.theme.clone();
    let (title, body, confirm_label) = match &confirm {
        ClearChatConfirm::Conversation { .. } => (
            "清空聊天记录？",
            "将只清除本机该会话的聊天记录与列表预览；服务端消息和其他设备不受影响。",
            "清空聊天记录",
        ),
        ClearChatConfirm::All => (
            "清空所有聊天记录？",
            "将清除本机所有会话的消息、列表预览与未读标记，并向服务端上报全部已读；服务端消息和其他设备不受影响。Pod系统通知不在范围内。",
            "清空所有聊天记录",
        ),
    };
    let outcome = ModalFrame::new("pod_clear_chat_modal", title)
        .danger_title()
        .confirm_label(confirm_label)
        .confirm_style(ActionStyle::Danger)
        .footer_note("本机删除后无法恢复。")
        .show(ctx, &theme, |ui, _controls| {
            ui.label(
                RichText::new(body)
                    .size(theme.font_small())
                    .color(theme.colors.text),
            );
        });
    if outcome.buttons.confirm_clicked() {
        app.confirm_clear_chat();
    } else if outcome.buttons.cancel_clicked() || outcome.closed {
        app.cancel_clear_chat();
    }
}

/// 输入区 loading 标志（P2-C：发送/重试在后台结算，按钮显示进行中）。
#[derive(Clone, Copy, Debug, Default)]
struct SendingFlags {
    /// 有在途发送命令（乐观行已入队、等待结算）。
    sending: bool,
    /// 有在途重试命令。
    retrying: bool,
    /// 当前会话存在发送失败的消息（无失败时不显示重试入口）。
    has_failed: bool,
}

/// 输入区一帧的结果。
#[derive(Clone, Copy, Debug)]
struct InputAreaOutput {
    /// 本帧是否点击「发送」按钮（键盘 Enter 由动作层 `UiAction::SendMessage` 判定）。
    send_clicked: bool,
    /// 本帧是否点「重试失败消息」。
    retry: bool,
    /// 输入框可见区域（`ScrollArea` 视口；无头测试断言 1–6 行自动增高与封顶）。
    #[allow(
        dead_code,
        reason = "1.0.0 输入框自动增高：仅供无头 UI 测试断言可见高度"
    )]
    input_rect: egui::Rect,
    /// 发送按钮矩形（无头测试模拟指针点击）。
    #[allow(dead_code, reason = "1.0.0 输入框按键修复：仅供无头 UI 测试模拟点击")]
    send_button_rect: egui::Rect,
}

impl Default for InputAreaOutput {
    fn default() -> Self {
        Self {
            send_clicked: false,
            retry: false,
            input_rect: egui::Rect::NOTHING,
            send_button_rect: egui::Rect::NOTHING,
        }
    }
}

/// 输入文本的显示行数（含末尾换行；`"a\n"` 算 2 行，Shift+Enter 后高度立即增加）。
///
/// 只数显式换行：自动折行由 `TextEdit` 的 galley 高度自行反映，不在这里重复计算。
fn input_rows(text: &str) -> usize {
    text.split('\n').count().clamp(1, INPUT_MAX_ROWS)
}

/// 输入框单行高度：主题正文字号在 egui 中的行高 + 主题额外行距（token 派生，不写字面量）。
fn input_line_height(ui: &egui::Ui, theme: &ThemeTokens) -> f32 {
    let font_id = egui::FontId::new(theme.font_body(), theme.sizes.body_family.family());
    ui.ctx().fonts_mut(|fonts| fonts.row_height(&font_id)) + ui.spacing().extra_text_line_spacing
}

/// 输入框可见高度上限：单行控件高 token + (`INPUT_MAX_ROWS` - 1) 行行高。
///
/// 单行时 `TextEdit` 的最小高就是 `control.input.height`；每多显示一行只增加一行行高，
/// 因此这个上限刚好容纳 6 行，第 7 行起由 `ScrollArea` 内部滚动。
fn input_max_height(theme: &ThemeTokens, line_height: f32) -> f32 {
    theme.sizes.control_input_height + line_height * (INPUT_MAX_ROWS.saturating_sub(1) as f32)
}

/// 输入框控件（多行、Shift+Enter 换行；普通 Enter→发送由 `crate::input` 动作层精确判定）。
///
/// 控件 Id 用 [`crate::input::composer_id`]：焦点、IME 组合态与动作层分发（`app`）绑定同一个 Id。
fn input_text_edit<'a>(
    draft: &'a mut String,
    width: f32,
    rows: usize,
    min_height: f32,
) -> egui::TextEdit<'a> {
    egui::TextEdit::multiline(draft)
        .id(input::composer_id())
        .desired_rows(rows)
        .desired_width(width)
        .min_size(egui::vec2(width, min_height))
        .hint_text("输入消息…")
        .return_key(egui::KeyboardShortcut::new(
            egui::Modifiers::SHIFT,
            egui::Key::Enter,
        ))
}

/// 输入框的**可见行数**（显式换行 + 自动折行），只用于判断是否需要内部滚动。
///
/// `wrap_width` 需按 `TextEdit` 的内边距预扣，取值偏小只会让判断更保守（最多多留 1 行空白），
/// 不会裁掉最后一行。
fn input_visual_rows(ui: &egui::Ui, theme: &ThemeTokens, text: &str, wrap_width: f32) -> usize {
    if text.is_empty() {
        return 1;
    }
    let line_height = input_line_height(ui, theme);
    let mut job = egui::text::LayoutJob::simple(
        text.to_owned(),
        egui::FontId::new(theme.font_body(), theme.sizes.body_family.family()),
        theme.colors.text,
        wrap_width.max(1.0),
    );
    // 与 `TextEdit` 的默认排版一致：保留行尾空白、行高取主题行高 token。
    job.keep_trailing_whitespace = true;
    for section in &mut job.sections {
        section.format.line_height = Some(line_height);
    }
    let rows = ui.ctx().fonts_mut(|fonts| fonts.layout_job(job)).rows.len();
    rows.min(INPUT_MAX_ROWS + 1)
}

/// 输入区：状态行 + 自适应高度文本框 + 发送键。返回本帧的发送/重试与输入框几何。
fn input_area(
    ui: &mut egui::Ui,
    theme: &ThemeTokens,
    status: &str,
    draft: &mut String,
    flags: SendingFlags,
) -> InputAreaOutput {
    let colors = theme.colors;
    let sizes = theme.sizes;
    let mut output = InputAreaOutput::default();
    let mut focused = false;

    ui.horizontal(|ui| {
        // 状态行固定占位（`desktop/02` §8.2：单行、不挤动布局）。
        ui.label(
            RichText::new(status)
                .size(theme.font_small())
                .color(colors.muted),
        );
        if flags.has_failed || flags.retrying {
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                let label = if flags.retrying {
                    "重试中…"
                } else {
                    "重试失败消息"
                };
                if ui
                    .add_enabled(
                        !flags.retrying,
                        buttons::button(theme, ButtonKind::Secondary, ButtonSize::Compact, label),
                    )
                    .clicked()
                {
                    output.retry = true;
                }
            });
        }
    });
    ui.add_space(sizes.space_xs);

    ui.horizontal(|ui| {
        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
            let can_send = !draft.trim().is_empty() && !flags.sending;
            let send_label = if flags.sending {
                "发送中…"
            } else {
                "发送"
            };
            let send_width = theme
                .send_button_width()
                .max(ButtonSize::Regular.min_width(theme));
            let send_button =
                buttons::button(theme, ButtonKind::Primary, ButtonSize::Regular, send_label)
                    .min_size(egui::vec2(send_width, sizes.control_button_height));
            let send_response = ui.add_enabled(can_send, send_button);
            output.send_button_rect = send_response.rect;
            if send_response.clicked() {
                output.send_clicked = true;
            }

            // 输入框：1–6 行随内容自动增高（行高/上限取主题行高 token），超过 6 行内部滚动。
            // 横向行里 `ScrollArea` 的可用高度只有一行（行高基准），因此只能在「需要滚动」时
            // 显式分配 6 行高的区域；6 行以内不套滚动容器，交给 `TextEdit` 自然增高，
            // 保证 Shift+Enter 产生的换行当帧可见。
            let rows = input_rows(draft);
            let line_height = input_line_height(ui, theme);
            let max_height = input_max_height(theme, line_height);
            let input_width = ui.available_width();
            // `TextEdit` 的排版宽 = 控件宽 - 内边距（button_padding ×2）- 描边（line_width ×2）。
            let wrap_width = (input_width - sizes.space_m * 2.0 - sizes.line_width * 2.0).max(1.0);
            if input_visual_rows(ui, theme, draft, wrap_width) > INPUT_MAX_ROWS {
                let region = ui.allocate_ui_with_layout(
                    egui::vec2(input_width, max_height),
                    egui::Layout::top_down(egui::Align::Min),
                    |ui| {
                        egui::ScrollArea::vertical()
                            .id_salt(input::COMPOSER_ID_SALT)
                            .max_height(max_height)
                            .auto_shrink([false, false])
                            .show(ui, |ui| {
                                let width = ui.available_width();
                                let response = crate::a11y::name_text_input(
                                    ui.add(input_text_edit(
                                        draft,
                                        width,
                                        rows,
                                        sizes.control_input_height,
                                    )),
                                    "输入消息",
                                );
                                focused = response.has_focus();
                            });
                    },
                );
                output.input_rect = region.response.rect;
            } else {
                let response = crate::a11y::name_text_input(
                    ui.add(input_text_edit(
                        draft,
                        input_width,
                        rows,
                        sizes.control_input_height,
                    )),
                    "输入消息",
                );
                output.input_rect = response.rect;
                focused = response.has_focus();
            }
        });
    });

    // 逐帧更新 IME 组合态标记（跨帧存 egui 临时数据）：动作层在绘制后读同一份状态，
    // 组合态下 Enter 只上屏、不触发 `SendMessage`（1.0.0-rc3 的 U-02 守卫）。
    input::observe_composer_ime(ui.ctx(), focused);

    output
}

/// 未选中会话时的详情区空态（`desktop/01` §4.2 `Empty` 态）。
fn empty_detail(ui: &mut egui::Ui, app: &PodApp) {
    let theme = app.theme.clone();
    let colors = theme.colors;
    let sizes = theme.sizes;
    ui.vertical_centered(|ui| {
        ui.add_space(theme.page_top_gap());
        ui.label(
            RichText::new("💬")
                .size(theme.icon_size())
                .color(colors.muted),
        );
        ui.add_space(sizes.space_m);
        ui.label(
            RichText::new("从左侧选择一个会话开始")
                .size(theme.font_body())
                .color(colors.text),
        );
        ui.add_space(sizes.space_xs);
        if app.demo_mode {
            ui.label(
                RichText::new("--demo 演示模式：消息列表已虚拟化（HeightIndex + 锚点/贴底）")
                    .size(theme.font_small())
                    .color(colors.muted),
            );
            ui.label(
                RichText::new("用 --perf-demo 启动可在「性能演示 · 10,000 条」会话自测滚动")
                    .size(theme.font_small())
                    .color(colors.muted),
            );
        } else {
            ui.label(
                RichText::new("真实模式：会话来自服务端 /sync，消息来自本地库窗口分页")
                    .size(theme.font_small())
                    .color(colors.muted),
            );
            let sync_hint = if app.ui_settings.manual_refresh_enabled {
                "在服务端创建 dm_agent 会话后，点左侧「刷新」重新同步"
            } else {
                "在服务端创建 dm_agent 会话后，会自动同步到左侧列表"
            };
            ui.label(
                RichText::new(sync_hint)
                    .size(theme.font_small())
                    .color(colors.muted),
            );
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 无头输入区驱动器：一个 egui `Context` + 稳定的输入框焦点 + 动作层解析结果。
    ///
    /// 键盘发送由 `crate::input` 动作层（[`input::KeyMap::resolve_composer_entry`]）在**绘制后**
    /// 判定，与 `app::PodApp::dispatch_input_actions(AfterUi)` 同一条路径（只差 `send_draft` 的应用）。
    struct Harness {
        ctx: egui::Context,
        theme: ThemeTokens,
        draft: String,
        output: InputAreaOutput,
        /// 本帧动作层解析结果（`Some(input::UiAction::SendMessage)` = 键盘 Enter 发送）。
        action: Option<input::UiAction>,
    }

    impl Harness {
        fn new() -> Self {
            let ctx = egui::Context::default();
            let theme = ThemeTokens::dark();
            theme.apply(&ctx);
            Self {
                ctx,
                theme,
                draft: String::new(),
                output: InputAreaOutput::default(),
                action: None,
            }
        }

        /// 跑一帧；`focus` 为 `true` 时把焦点给输入框（模拟用户点进输入框/保持焦点）。
        fn frame_with(&mut self, events: Vec<egui::Event>, focus: bool) -> InputAreaOutput {
            if focus {
                self.ctx
                    .memory_mut(|memory| memory.request_focus(input::composer_id()));
            }
            let ctx = self.ctx.clone();
            let theme = &self.theme;
            let draft = &mut self.draft;
            let output = &mut self.output;
            let action = &mut self.action;
            let screen = egui::Rect::from_min_size(egui::pos2(0.0, 0.0), egui::vec2(1024.0, 768.0));
            let full = ctx.run_ui(
                egui::RawInput {
                    screen_rect: Some(screen),
                    events,
                    ..egui::RawInput::default()
                },
                |ui| {
                    *output = input_area(ui, theme, "状态行", draft, SendingFlags::default());
                    // 与 app 分发同一路径：TextEdit 之后解析输入框上下文（Enter → SendMessage）。
                    *action = input::KeyMap::default().resolve_composer_entry(ui.ctx());
                },
            );
            full.drop_without_applying_deltas();
            *output
        }

        /// 跑一帧（输入框保持焦点）。
        fn frame(&mut self, events: Vec<egui::Event>) -> InputAreaOutput {
            self.frame_with(events, true)
        }

        /// 输入框有焦点时按一次键（单独一帧）。
        fn press(&mut self, key: egui::Key, modifiers: egui::Modifiers) -> InputAreaOutput {
            self.frame(vec![egui::Event::Key {
                key,
                physical_key: None,
                pressed: true,
                repeat: false,
                modifiers,
            }])
        }

        /// 本帧动作层结果（键盘发送判定）。
        fn action(&self) -> Option<input::UiAction> {
            self.action
        }

        /// 单行输入框的可见高度（`control.input.height` token）。
        fn single_row_height(&self) -> f32 {
            self.theme.sizes.control_input_height
        }
    }

    fn assert_height(actual: f32, expected: f32, what: &str) {
        assert!(
            (actual - expected).abs() <= 0.5,
            "{what}：实际 {actual}，期望 {expected}"
        );
    }

    /// 普通 Enter 发送且不插入换行（动作层 `SendMessage`，回归保护）。
    #[test]
    fn plain_enter_sends_and_inserts_no_newline() {
        let mut h = Harness::new();
        h.draft = "你好".to_owned();
        h.frame(Vec::new()); // 建立控件与焦点

        let output = h.press(egui::Key::Enter, egui::Modifiers::NONE);

        assert_eq!(
            h.action(),
            Some(input::UiAction::SendMessage),
            "普通 Enter 应触发发送（动作层）"
        );
        assert!(!output.send_clicked, "键盘发送不是按钮点击");
        assert!(
            !h.draft.contains('\n'),
            "普通 Enter 不应插入换行：{:?}",
            h.draft
        );
        assert_eq!(h.draft, "你好");
    }

    /// 用户复现路径：先按住 Shift、再按 Enter → 只换行、不发送，且换行立即可见（输入框增高）。
    ///
    /// 根因回归：旧实现用 `consume_key(Modifiers::NONE, Enter)`，其 `matches_logically`
    /// 忽略事件上多余的 Shift，于是 Shift+Enter 同时被 TextEdit 插入 `\n` 又被当成发送消费。
    /// 1.1 起动作层用 `matches_exact`，Shift+Enter 只对应「控件自处理」占位（无动作）。
    #[test]
    fn shift_enter_inserts_visible_newline_without_sending() {
        let mut h = Harness::new();
        h.draft = "第一行".to_owned();
        let before = h.frame(Vec::new());
        assert_height(
            before.input_rect.height(),
            h.single_row_height(),
            "单行高度",
        );

        h.frame(vec![egui::Event::ModifiersChanged(egui::Modifiers::SHIFT)]);
        let after = h.press(egui::Key::Enter, egui::Modifiers::SHIFT);

        assert!(
            h.action().is_none(),
            "Shift+Enter 不能触发发送（rc1/rc2 根因，动作层精确修饰键）"
        );
        assert!(!after.send_clicked);
        assert!(
            h.draft.contains('\n'),
            "Shift+Enter 必须插入换行：{:?}",
            h.draft
        );
        assert_eq!(h.draft, "第一行\n");
        assert!(
            after.input_rect.height() > before.input_rect.height() + 1.0,
            "换行必须让输入框增高（换行可见）：{} → {}",
            before.input_rect.height(),
            after.input_rect.height()
        );
    }

    /// 其它修饰键组合的 Enter 都不发送（只认无修饰键 Enter）。
    #[test]
    fn only_unmodified_enter_sends() {
        for modifiers in [
            egui::Modifiers::SHIFT,
            egui::Modifiers::CTRL,
            egui::Modifiers::ALT,
            egui::Modifiers::CTRL | egui::Modifiers::SHIFT,
        ] {
            let mut h = Harness::new();
            h.draft = "abc".to_owned();
            h.frame(Vec::new());
            let output = h.press(egui::Key::Enter, modifiers);
            assert_eq!(
                h.action(),
                None,
                "带修饰键 {modifiers:?} 的 Enter 不能发送（只认无修饰键 Enter）"
            );
            assert!(!output.send_clicked);
        }
    }

    /// IME 组合态（`desktop/02` §10 / U-02）：组合中 Enter 是上屏、不发送；上屏后恢复发送。
    #[test]
    fn ime_composition_enter_does_not_send_until_committed() {
        let mut h = Harness::new();
        h.draft = "你好".to_owned();
        h.frame(Vec::new());

        // 组合中（Preedit）：进入组合态。
        h.frame(vec![egui::Event::Ime(egui::ImeEvent::Preedit {
            text: "nihao".to_owned(),
            active_range_chars: None,
        })]);
        assert!(
            input::composer_ime_composing(&h.ctx),
            "Preedit 应进入组合态"
        );

        // 组合态跨帧保持：下一帧没有 IME 事件、只有 Enter，也不能发送。
        h.press(egui::Key::Enter, egui::Modifiers::NONE);
        assert_eq!(h.action(), None, "IME 组合态下 Enter（上屏）不能发送");

        // 上屏（Commit）后恢复：Enter 正常发送。
        h.frame(vec![egui::Event::Ime(egui::ImeEvent::Commit(
            "你好".to_owned(),
        ))]);
        h.press(egui::Key::Enter, egui::Modifiers::NONE);
        assert_eq!(
            h.action(),
            Some(input::UiAction::SendMessage),
            "IME 上屏后 Enter 应恢复发送"
        );
    }

    /// 输入框失焦时 Enter 不误发。
    #[test]
    fn enter_without_focus_does_not_send() {
        let mut h = Harness::new();
        h.draft = "abc".to_owned();
        // 不请求焦点：输入框没有焦点。
        h.frame_with(
            vec![egui::Event::Key {
                key: egui::Key::Enter,
                physical_key: None,
                pressed: true,
                repeat: false,
                modifiers: egui::Modifiers::NONE,
            }],
            false,
        );
        assert_eq!(h.action(), None, "输入框失焦时 Enter 不能误发");
        assert_eq!(h.draft, "abc");
    }

    /// 点击发送按钮仍可发送（指针按下 + 抬起两帧）。
    #[test]
    fn click_send_button_sends() {
        let mut h = Harness::new();
        h.draft = "abc".to_owned();
        let first = h.frame(Vec::new());
        let pos = first.send_button_rect.center();
        assert!(first.send_button_rect.is_positive(), "发送按钮应已绘制");

        h.frame(vec![
            egui::Event::PointerMoved(pos),
            egui::Event::PointerButton {
                pos,
                button: egui::PointerButton::Primary,
                pressed: true,
                modifiers: egui::Modifiers::NONE,
            },
        ]);
        let released = h.frame(vec![egui::Event::PointerButton {
            pos,
            button: egui::PointerButton::Primary,
            pressed: false,
            modifiers: egui::Modifiers::NONE,
        }]);

        assert!(released.send_clicked, "点击发送按钮必须发送");
    }

    /// 多行文本发送后清空、恢复单行高度、焦点保留（app 在 `send_draft` 成功后清空草稿）。
    #[test]
    fn multiline_send_restores_single_row_and_keeps_focus() {
        let mut h = Harness::new();
        h.draft = "第一行\n第二行\n第三行".to_owned();
        let multiline = h.frame(Vec::new());
        assert!(
            multiline.input_rect.height() > h.single_row_height() + 1.0,
            "3 行草稿应让输入框更高：{}",
            multiline.input_rect.height()
        );

        h.press(egui::Key::Enter, egui::Modifiers::NONE);
        assert_eq!(h.action(), Some(input::UiAction::SendMessage));
        h.draft.clear(); // 模拟 app.send_draft 成功后 `draft.clear()`

        // 不再主动请求焦点：验证焦点是「保留」而不是测试每帧重设的。
        let restored = h.frame_with(Vec::new(), false);
        assert_height(
            restored.input_rect.height(),
            h.single_row_height(),
            "发送后恢复单行高度",
        );
        assert!(input::composer_focused(&h.ctx), "发送后输入框应保留焦点");
    }

    /// 自动增高：行数增加 → 高度增加；超过 `INPUT_MAX_ROWS` 行后高度封顶（内部滚动）。
    #[test]
    fn composer_grows_with_lines_then_caps_at_six_rows() {
        let mut h = Harness::new();
        let height_for = |draft: &str, h: &mut Harness| {
            h.draft = draft.to_owned();
            h.frame(Vec::new()).input_rect.height()
        };

        let one = height_for("1", &mut h);
        let three = height_for("1\n2\n3", &mut h);
        let six = height_for("1\n2\n3\n4\n5\n6", &mut h);
        let seven = height_for("1\n2\n3\n4\n5\n6\n7", &mut h);
        let many_draft = "行\n".repeat(30);
        let many = height_for(many_draft.trim_end(), &mut h);

        assert_height(one, h.single_row_height(), "1 行高度");
        assert!(three > one + 1.0, "3 行应比 1 行高：{one} → {three}");
        assert!(six > three + 1.0, "6 行应比 3 行高：{three} → {six}");
        assert!(seven > six, "7 行应继续增高到封顶：{six} → {seven}");
        assert_height(seven, many, "超过 6 行后高度封顶（内部滚动）");
        assert!(many > six, "封顶高度应大于 6 行内容高度（6 行仍完整可见）");
    }

    /// 行数计算：末尾换行也算一行（否则 Shift+Enter 后看不到新增行），并夹取到 1–6。
    #[test]
    fn input_rows_counts_trailing_newline_and_caps() {
        assert_eq!(input_rows(""), 1);
        assert_eq!(input_rows("一行"), 1);
        assert_eq!(input_rows("一行\n"), 2, "末尾换行必须算一行");
        assert_eq!(input_rows("1\n2\n3"), 3);
        assert_eq!(input_rows(&"行\n".repeat(20)), INPUT_MAX_ROWS);
    }

    /// 高度上限由 token 派生（单行控件高 + 5 行行高），不写死像素。
    #[test]
    fn input_max_height_is_token_derived() {
        let theme = ThemeTokens::dark();
        let mut expected = theme.sizes.control_input_height;
        for _ in 1..INPUT_MAX_ROWS {
            expected += theme.line_height_body();
        }
        assert_height(
            input_max_height(&theme, theme.line_height_body()),
            expected,
            "高度上限",
        );
    }

    /// 自动折行同样计入可见行数：超长单行超过 6 行时也封顶并内部滚动。
    #[test]
    fn long_wrapped_line_caps_like_explicit_lines() {
        let mut h = Harness::new();
        h.draft = "1\n2\n3\n4\n5\n6\n7".to_owned();
        let explicit = h.frame(Vec::new()).input_rect.height();

        h.draft = "长".repeat(2000);
        let wrapped = h.frame(Vec::new()).input_rect.height();

        assert_height(wrapped, explicit, "自动折行超过 6 行同样封顶（内部滚动）");
    }

    /// 内部滚动分支（>6 行）里动作层语义不变：Shift+Enter 换行不发送、普通 Enter 发送。
    #[test]
    fn scroll_branch_keeps_enter_and_shift_enter_semantics() {
        let mut h = Harness::new();
        h.draft = "1\n2\n3\n4\n5\n6\n7\n8".to_owned();
        h.frame(Vec::new());

        // Shift+Enter：只加一行（末尾换行），不发送。
        h.press(egui::Key::Enter, egui::Modifiers::SHIFT);
        assert!(h.action().is_none(), "滚动分支 Shift+Enter 不能发送");
        assert!(
            h.draft.ends_with('\n'),
            "Shift+Enter 应插入换行：{:?}",
            h.draft
        );
        assert_eq!(h.draft.split('\n').count(), 9, "Shift+Enter 应新增一行");

        // 普通 Enter：发送（draft 由 app 在 send_draft 成功后清空，这里只断言本帧动作）。
        h.press(egui::Key::Enter, egui::Modifiers::NONE);
        assert_eq!(
            h.action(),
            Some(input::UiAction::SendMessage),
            "滚动分支普通 Enter 仍应发送"
        );
    }
}
