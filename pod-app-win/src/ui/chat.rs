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
use crate::attachment_send::{AttachmentAction, attachment_send_gate};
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

/// chat 顶栏 frame：与 CentralPanel 消息区同底色，无独立灰底/圆角（任务 25 用户反馈）。
///
/// 只保留原左右/上下内边距，不改 CentralPanel 全局 margin，也不影响其它页面。
pub(crate) fn chat_header_frame(theme: &ThemeTokens) -> egui::Frame {
    let sizes = theme.sizes;
    egui::Frame::new()
        .fill(theme.colors.bg)
        .inner_margin(theme.margin(sizes.space_m, sizes.space_xs))
}

/// chat composer frame：同消息区底色，无大圆角灰底框；输入框/发送按钮/文字不改。
fn chat_composer_frame(theme: &ThemeTokens) -> egui::Frame {
    let sizes = theme.sizes;
    egui::Frame::new()
        .fill(theme.colors.bg)
        .inner_margin(theme.margin(sizes.space_s, sizes.space_s))
}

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
    let my_account_id = app
        .auth
        .as_ref()
        .map_or_else(String::new, |auth| auth.account_id.clone());
    let Some((title, subtitle, has_messages, is_group, group_owner, is_pinned, is_muted)) = app
        .conversations
        .iter()
        .find(|c| c.id == conversation_id)
        .map(|c| {
            let is_group = c.kind == crate::demo::ConversationKind::Group;
            (
                c.title.clone(),
                subtitle_of(c),
                !c.messages.is_empty(),
                is_group,
                is_group && crate::ui::group::group_is_owner(c, &my_account_id),
                c.pinned_at.is_some(),
                c.muted,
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
    // 粘贴：composer 聚焦时的 Ctrl+V / Paste 事件 → 后台探测剪贴板文件/图片；普通文本仍由
    // TextEdit 原样粘贴（探测返回 None，不拦截）。
    let paste_shortcut = ui.ctx().input(|input| {
        input.events.iter().any(|event| match event {
            egui::Event::Paste(_) => true,
            egui::Event::Key {
                key: egui::Key::V,
                pressed: true,
                modifiers,
                ..
            } => modifiers.command && !modifiers.alt,
            _ => false,
        })
    });
    if !read_only && paste_shortcut && input::composer_focused(ui.ctx()) {
        app.start_attachment_clipboard_probe();
    }
    let chat_drop_rect = ui.max_rect();
    let pointer_in_chat = ui.ctx().input(|input| {
        input
            .pointer
            .hover_pos()
            .is_some_and(|pos| chat_drop_rect.contains(pos))
    });
    let drag_hover = !read_only
        && pointer_in_chat
        && ui.ctx().input(|input| !input.raw.hovered_files.is_empty());
    // 拖放只在聊天详情页、非只读、指针落在本页内接受；只接受资源管理器绝对路径。
    if !read_only && pointer_in_chat && ui.ctx().input(|input| !input.raw.dropped_files.is_empty())
    {
        let dropped = ui.ctx().input(|input| input.raw.dropped_files.clone());
        let dropped_paths: Vec<std::path::PathBuf> = dropped
            .iter()
            .map(|file| file.path().to_path_buf())
            .collect();
        let (paths, pathless) = split_dropped_paths(dropped_paths);
        if !paths.is_empty() {
            app.add_dropped_attachment_paths(paths);
        } else if pathless {
            app.set_notice("请从资源管理器拖入文件", app.frame_time);
        }
    }

    let theme = app.theme.clone();
    let colors = theme.colors;
    let sizes = theme.sizes;
    let now = ui.input(|input| input.time);
    // 待发区快照/发送门：状态行与 send_draft 共用同一答案；发送按钮始终可点（task-58），
    // 点击是否真的发送由 `PodApp::send_draft` 的前置守卫决定。
    let attachment_state = app.attachment_uploads.clone();
    let attachment_items = attachment_state.for_conversation(conversation_id);
    let attachment_gate = attachment_send_gate(&attachment_items, crate::app::wall_now_ms());
    let attachment_block_reason = attachment_gate.block_reason().map(str::to_owned);

    let header_action = egui::Panel::top("pod_chat_header")
        .exact_size(sizes.bar_top_height)
        // task-25：去掉 chat 顶栏的灰底/圆角边（与 CentralPanel 的 message list 融为一体）；
        // 仅保留必要内边距，不改 CentralPanel 全局 margin。
        .frame(chat_header_frame(&theme))
        .show(ui, |ui| {
            chat_header(
                ui,
                &theme,
                &title,
                &subtitle,
                failed,
                has_messages,
                is_group,
                group_owner,
                is_pinned,
                is_muted,
                app.preference_in_flight,
                false,
            )
        })
        .inner;
    match header_action {
        Some(ChatHeaderAction::OpenGroupInfo) => app.open_group_info(conversation_id),
        Some(ChatHeaderAction::Pin) => app.set_selected_conversation_pinned(true),
        Some(ChatHeaderAction::Unpin) => app.set_selected_conversation_pinned(false),
        Some(ChatHeaderAction::Mute) => app.set_selected_conversation_muted(true),
        Some(ChatHeaderAction::Unmute) => app.set_selected_conversation_muted(false),
        Some(ChatHeaderAction::DissolveGroup) => app.request_group_dissolve(conversation_id),
        Some(ChatHeaderAction::Hide) => app.hide_conversation(conversation_id),
        Some(ChatHeaderAction::Clear) => app.request_clear_chat(conversation_id),
        None => {}
    }

    // H5：窗口外引用 → 临时只读 jump 页（无 composer/引用入口；不 markRead）；
    // 早于普通 composer/列表返回，避免 transient 消息进入发送/重试路径。
    if app.quote_jump.is_some() {
        quote_jump_detail(ui, app, conversation_id);
        return;
    }

    // H5：输入区引用预览（目标选中时的 sender · time · 80 scalar 摘要；无引用不占位）。
    let quote_target_present = app.quote_target.is_some() && !read_only;
    let composer_quote_preview = if quote_target_present {
        app.quote_target.as_ref().and_then(|target| {
            let messages = app
                .conversations
                .iter()
                .find(|conversation| conversation.id == conversation_id)
                .map_or(&[][..], |conversation| conversation.messages.as_slice());
            crate::quote::quote_preview_for_target(
                target,
                conversation_id,
                messages,
                &app.quote_cache,
            )
        })
    } else {
        None
    };

    let status = app.notice.as_ref().map_or_else(
        || {
            if read_only {
                "该联系人已删除：历史消息保留，只读".to_owned()
            } else if let Some(reason) = attachment_block_reason {
                reason
            } else if failed > 0 {
                failed_status_text(failed)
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
    let mut attachment_actions: Vec<AttachmentAction> = Vec::new();
    let mut cancel_quote_clicked = false;
    egui::Panel::bottom("pod_chat_input")
        // task-25：composer 同样去掉灰底 + 大圆角，保留内边距；输入框/发送按钮/文字不变。
        .frame(chat_composer_frame(&theme))
        .show(ui, |ui| {
            if read_only {
                // 只读会话：不绘制输入框/发送键（历史消息仍可滚动查看）。
                ui.label(
                    RichText::new("该联系人已删除：历史消息保留，只读")
                        .size(theme.font_small())
                        .color(colors.muted),
                );
            } else {
                if quote_target_present {
                    cancel_quote_clicked =
                        quote_preview_strip(ui, &theme, composer_quote_preview.as_ref());
                }
                attachment_actions.extend(
                    crate::ui::attachment_pending::pending_attachments_strip(
                        ui,
                        &theme,
                        &attachment_state,
                        &attachment_items,
                    ),
                );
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
    let history_remote_older = history_state.is_some_and(|state| state.remote_available());
    let history_loading = history_state.is_some_and(|state| state.loading());
    // U-15 blocker：空窗可能是 warm-pending 快照（history Some + warm_pending）；
    // 只有 State 存在且不是 warm_pending 才算 loaded-empty 证据。
    let history_loaded = history_state.is_some_and(|state| !state.warm_pending);
    let history_warm_pending = history_state.is_some_and(|state| state.warm_pending);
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
            // task-115：只读 DM 仍可看 quote block/点击 jump，只是无右键「引用」/发送入口
            // （Android 同口径 quoteEnabled=!readOnly, jump 恒可用；transient 单独关两开关）。
            let (allow_quote, allow_quote_jump) = quote_list_actions(read_only);
            app.chat_list
                .set_quote_interactions(allow_quote, allow_quote_jump);
            if app.highlight_message_seq.is_some() && now > app.highlight_until {
                app.highlight_message_seq = None;
            }
            app.chat_list.set_highlight_seq(app.highlight_message_seq);
            let messages = &conversation.messages;
            app.chat_list
                .set_history_paging(external_paging, history_has_more, history_loading);
            app.chat_list
                .set_history_remote_older(external_paging && history_remote_older);
            // U-15：已选会话 window 为空且 loaded 证据成立（state 存在、非 warm_pending、非 loading）
            // 才显示居中空态；warm-pending 空窗口显示加载态，不误称“还没有消息”。
            if should_show_empty_messages(
                app.demo_mode,
                messages.len(),
                history_loaded,
                history_loading,
            ) {
                empty_messages_state(ui, &app.theme, read_only);
            } else if messages.is_empty() && history_warm_pending {
                loading_messages_state(ui, &app.theme);
            } else {
                requests = app
                    .chat_list
                    .show(ui, conversation_id, messages, &app.theme);
            }
        });
    if requests.load_earlier {
        app.load_earlier_messages(conversation_id);
    }
    // task-126：右键「复制文本」→ 宿主写剪贴板 + 「已复制」notice（不依赖引用/只读状态）。
    if let Some(text) = requests.copy_text.clone() {
        app.copy_message_text(&text);
    }
    if let Some(target) = requests.quote.clone() {
        app.quote_message(target);
    }
    if let Some(target) = requests.jump_quote.clone() {
        app.jump_to_quote(&target);
    }

    if cancel_quote_clicked {
        app.cancel_quote();
    }
    for action in attachment_actions {
        app.handle_attachment_action(action);
    }
    if composer.add_attachment_clicked {
        app.open_attachment_picker();
    }
    if composer.retry {
        app.retry_failed_selected(now);
    }
    // 键盘 Enter→SendMessage 已由 `crate::input` 动作层在 `app` 分发；这里只处理指针点击
    // 「发送」（两种入口最终都走同一个 `send_draft`，语义与 1.0.0-rc3 一致）。
    if composer.send_clicked {
        app.send_draft(now);
    }

    if drag_hover {
        paint_chat_drop_highlight(ui, chat_drop_rect, &theme);
    }
}

/// 拖放路径筛选：只接受绝对路径（资源管理器拖入）；无路径/相对路径返回 `pathless=true`
/// 供 UI 提示「请从资源管理器拖入文件」，不静默上传来源不明的 bytes。
fn split_dropped_paths(
    paths: impl IntoIterator<Item = std::path::PathBuf>,
) -> (Vec<std::path::PathBuf>, bool) {
    let mut accepted = Vec::new();
    let mut pathless = false;
    for path in paths {
        if path.is_absolute() {
            accepted.push(path);
        } else {
            pathless = true;
        }
    }
    (accepted, pathless)
}

/// 聊天页拖拽悬停高亮（只在聊天详情页、非只读显示；不拦截文本输入/滚动）。
fn paint_chat_drop_highlight(ui: &egui::Ui, rect: egui::Rect, theme: &ThemeTokens) {
    let painter = ui.ctx().layer_painter(egui::LayerId::new(
        egui::Order::Foreground,
        egui::Id::unique("pod_chat_drop_highlight"),
    ));
    painter.rect_filled(rect, theme.sizes.radius_m as u8, theme.colors.selected_bg);
    painter.rect_stroke(
        rect,
        theme.sizes.radius_m as u8,
        egui::Stroke::new(theme.sizes.line_width * 2.0, theme.colors.accent),
        egui::StrokeKind::Inside,
    );
    painter.text(
        rect.center(),
        egui::Align2::CENTER_CENTER,
        "松开以添加附件",
        egui::FontId::proportional(theme.font_body()),
        theme.colors.text,
    );
}

/// 失败状态行文案：只报数量，不再写「点击上方」错方位（重试按钮在同行右侧由 `input_area` 绘制）。
/// 顶栏失败 badge 与重试按钮/重试逻辑保持原样。
fn failed_status_text(failed: usize) -> String {
    format!("有 {failed} 条消息发送失败")
}

/// 详情页副标题（U-01）：连接串只在顶栏出现，这里只留「已加载 N 条消息」；
/// 群聊追加 `成员 n/max`（从 Conversation.members/settings 的单一事实源读）。
fn subtitle_of(conversation: &crate::demo::Conversation) -> String {
    let loaded = format!("已加载 {} 条消息", conversation.messages.len());
    if conversation.kind != crate::demo::ConversationKind::Group {
        return loaded;
    }
    let member_count = crate::ui::group::group_member_count(conversation);
    let member_text = match crate::ui::group::group_max_members(conversation) {
        Some(max) if max > 0 => format!("成员 {member_count}/{max}"),
        _ => format!("成员 {member_count}"),
    };
    format!("{loaded} · {member_text}")
}

/// 聊天页头部「⋯」菜单动作。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ChatHeaderAction {
    /// 打开群聊信息（独立全屏子页；仅群聊）。
    OpenGroupInfo,
    /// H5：置顶/取消置顶当前会话（本地 core setter；成功后由 core 快照 canonical 排序）。
    Pin,
    Unpin,
    /// H5：消息免打扰/取消（Web 端不撤回已显示 toast；只保后续不 Show）。
    Mute,
    Unmute,
    /// 请求 owner 解散群聊（进入普通二次确认；仅群主）。
    DissolveGroup,
    /// 隐藏当前会话（仅本机列表隐藏）。
    Hide,
    /// 打开「清空聊天记录」二次确认。
    Clear,
}

/// 聊天页头部：会话名/成员（`desktop/01` §4.1 顶栏）+ 右上角「⋯」会话操作。
#[allow(clippy::too_many_arguments)]
fn chat_header(
    ui: &mut egui::Ui,
    theme: &ThemeTokens,
    title: &str,
    subtitle: &str,
    failed: usize,
    has_messages: bool,
    is_group: bool,
    group_owner: bool,
    is_pinned: bool,
    is_muted: bool,
    preference_in_flight: bool,
    // 保留参数位：PodSystem 不走 chat_header（独立 detail）；显式 false 供无头测试/未来复用。
    is_pod_system: bool,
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
                if is_group
                    && ui
                        .add(crate::ui::buttons::button(
                            theme,
                            crate::ui::buttons::ButtonKind::Secondary,
                            crate::ui::buttons::ButtonSize::Compact,
                            "群聊信息",
                        ))
                        .clicked()
                {
                    action = Some(ChatHeaderAction::OpenGroupInfo);
                    ui.close();
                }
                if !is_pod_system {
                    let pin_label = if is_pinned { "取消置顶" } else { "置顶" };
                    if ui
                        .add_enabled(
                            !preference_in_flight,
                            crate::ui::buttons::button(
                                theme,
                                crate::ui::buttons::ButtonKind::Secondary,
                                crate::ui::buttons::ButtonSize::Compact,
                                pin_label,
                            ),
                        )
                        .clicked()
                    {
                        action = Some(if is_pinned {
                            ChatHeaderAction::Unpin
                        } else {
                            ChatHeaderAction::Pin
                        });
                        ui.close();
                    }
                    let mute_label = if is_muted {
                        "取消消息免打扰"
                    } else {
                        "消息免打扰"
                    };
                    if ui
                        .add_enabled(
                            !preference_in_flight,
                            crate::ui::buttons::button(
                                theme,
                                crate::ui::buttons::ButtonKind::Secondary,
                                crate::ui::buttons::ButtonSize::Compact,
                                mute_label,
                            ),
                        )
                        .clicked()
                    {
                        action = Some(if is_muted {
                            ChatHeaderAction::Unmute
                        } else {
                            ChatHeaderAction::Mute
                        });
                        ui.close();
                    }
                }
                if ui
                    .add(crate::ui::buttons::button(
                        theme,
                        crate::ui::buttons::ButtonKind::Secondary,
                        crate::ui::buttons::ButtonSize::Compact,
                        "隐藏会话",
                    ))
                    .clicked()
                {
                    action = Some(ChatHeaderAction::Hide);
                    ui.close();
                }
                if ui
                    .add_enabled(
                        has_messages,
                        crate::ui::buttons::button(
                            theme,
                            crate::ui::buttons::ButtonKind::Danger,
                            crate::ui::buttons::ButtonSize::Compact,
                            "清空聊天记录",
                        ),
                    )
                    .clicked()
                {
                    action = Some(ChatHeaderAction::Clear);
                    ui.close();
                }
                if is_group && group_owner {
                    ui.separator();
                    if ui
                        .add(crate::ui::buttons::button(
                            theme,
                            crate::ui::buttons::ButtonKind::Danger,
                            crate::ui::buttons::ButtonSize::Compact,
                            "解散群聊…",
                        ))
                        .clicked()
                    {
                        action = Some(ChatHeaderAction::DissolveGroup);
                        ui.close();
                    }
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

/// task-115：只读 DM 仍允许点击 quote block 发起只读 jump；只禁「引用」选择（写入口）。
/// PodSystem 走独立 detail 不进入此路径；transient quote_jump 页单独 set(false,false)。
fn quote_list_actions(read_only: bool) -> (bool, bool) {
    (!read_only, true)
}

/// H5：输入区上方引用预览行（sender · time · 80 scalar 摘要 + 取消引用）；无引用不调用/不占位。
fn quote_preview_strip(
    ui: &mut egui::Ui,
    theme: &ThemeTokens,
    preview: Option<&crate::quote::QuotePreview>,
) -> bool {
    let colors = theme.colors;
    let sizes = theme.sizes;
    let mut cancel = false;
    egui::Frame::new()
        .fill(colors.panel_alt)
        .corner_radius(sizes.radius_s as u8)
        .inner_margin(theme.margin(sizes.space_s, sizes.space_xs))
        .show(ui, |ui| {
            ui.horizontal(|ui| {
                ui.vertical(|ui| {
                    ui.spacing_mut().item_spacing.y = 0.0;
                    let (header, summary) = match preview.filter(|preview| preview.available) {
                        Some(preview) => (
                            format!("引用 {} · {}", preview.sender, preview.time),
                            preview.summary.as_str(),
                        ),
                        None => ("引用原文不可用".to_owned(), ""),
                    };
                    ui.label(
                        RichText::new(header)
                            .size(theme.font_small())
                            .color(colors.muted),
                    );
                    if !summary.is_empty() {
                        ui.add(
                            egui::Label::new(
                                RichText::new(summary)
                                    .size(theme.font_body())
                                    .color(colors.text),
                            )
                            .truncate(),
                        );
                    }
                });
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    let response = ui.add(buttons::button(
                        theme,
                        ButtonKind::Secondary,
                        ButtonSize::Compact,
                        "取消引用",
                    ));
                    if response.clicked() {
                        cancel = true;
                    }
                });
            });
        });
    cancel
}

/// H5：窗口外引用上下文的临时只读 jump 页（隐藏 composer；无引用入口/不 markRead）。
/// 顶部「引用原文（只读）」+ after-fail banner/重试 +「回最新/返回」；列表读 clone 的
/// transient messages（不并入主窗口 messages / DB）。
fn quote_jump_detail(
    ui: &mut egui::Ui,
    app: &mut PodApp,
    _conversation_id: crate::demo::ConversationId,
) {
    let Some(jump) = app.quote_jump.clone() else {
        return;
    };
    let theme = app.theme.clone();
    let colors = theme.colors;
    let mut retry_clicked = false;
    let mut leave_clicked = false;
    egui::Panel::top("pod_quote_jump_bar")
        .frame(chat_header_frame(&theme))
        .show(ui, |ui| {
            ui.horizontal_centered(|ui| {
                ui.label(
                    RichText::new("引用原文（只读）")
                        .size(theme.font_body())
                        .strong()
                        .color(colors.text),
                );
                if jump.loading {
                    ui.label(
                        RichText::new("正在加载…")
                            .size(theme.font_small())
                            .color(colors.muted),
                    );
                }
                // after 非 auth 失败：after_loaded=false（partial before-only），显示非阻塞 banner+重试。
                if !jump.loading && !jump.after_loaded {
                    let banner = jump.after_error_code.as_deref().map_or_else(
                        || "后续消息未加载".to_owned(),
                        |code| format!("后续消息未加载（{code}）"),
                    );
                    ui.label(
                        RichText::new(banner)
                            .size(theme.font_small())
                            .color(colors.warning),
                    );
                    if ui
                        .add(buttons::button(
                            &theme,
                            ButtonKind::Secondary,
                            ButtonSize::Compact,
                            "重试",
                        ))
                        .clicked()
                    {
                        retry_clicked = true;
                    }
                }
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    if ui
                        .add(buttons::button(
                            &theme,
                            ButtonKind::Primary,
                            ButtonSize::Compact,
                            "回最新",
                        ))
                        .clicked()
                    {
                        leave_clicked = true;
                    }
                    if ui
                        .add(buttons::button(
                            &theme,
                            ButtonKind::Secondary,
                            ButtonSize::Compact,
                            "返回",
                        ))
                        .clicked()
                    {
                        leave_clicked = true;
                    }
                });
            });
        });
    if retry_clicked {
        app.retry_quote_jump();
        return;
    }
    if leave_clicked {
        app.return_from_quote_jump();
        return;
    }

    // 临时窗口：禁用右键引用与再次 jump；高亮 target；不重置历史/不 markRead。
    let diagnostics = app.ui_settings.diagnostics_hud;
    app.chat_list.set_show_diagnostics(diagnostics);
    app.chat_list.set_quote_interactions(false, false);
    app.chat_list.set_highlight_seq(Some(jump.target_seq));
    app.chat_list.set_history_paging(false, false, false);
    let view_id = jump.view_id;
    let messages = jump.messages;
    let theme_for_list = theme.clone();
    egui::CentralPanel::default()
        .frame(egui::Frame::new().fill(colors.bg))
        .show(ui, |ui| {
            if jump.loading && messages.is_empty() {
                ui.centered_and_justified(|ui| {
                    ui.label(
                        RichText::new("正在加载引用原文…")
                            .size(theme_for_list.font_body())
                            .color(colors.muted),
                    );
                });
            } else if !jump.target_found || messages.is_empty() {
                ui.centered_and_justified(|ui| {
                    ui.label(
                        RichText::new("原文不可用")
                            .size(theme_for_list.font_body())
                            .color(colors.muted),
                    );
                });
            } else {
                // task-126：transient 只读 jump 窗口禁用引用/jump，但右键菜单仍可「复制文本」。
                let requests = app.chat_list.show(ui, view_id, &messages, &theme_for_list);
                if let Some(text) = requests.copy_text {
                    app.copy_message_text(&text);
                }
            }
        });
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
/// task-58 后仅保留 loading/重试相关状态；发送门/Ready 标志不再传给按钮（始终可点）。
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
    /// 本帧是否点击「添加附件」。
    add_attachment_clicked: bool,
    /// 「添加附件」按钮矩形（无头测试模拟点击）。
    #[allow(dead_code, reason = "附件发送：无头测试模拟点击")]
    add_attachment_rect: egui::Rect,
}

impl Default for InputAreaOutput {
    fn default() -> Self {
        Self {
            send_clicked: false,
            retry: false,
            input_rect: egui::Rect::NOTHING,
            send_button_rect: egui::Rect::NOTHING,
            add_attachment_clicked: false,
            add_attachment_rect: egui::Rect::NOTHING,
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

/// 输入区：状态行 → 整行自适应输入框 → 下方工具栏（左 ghost 图标添加附件 / 右 Primary 发送）。
/// 返回本帧的发送/重试、输入框与按钮几何。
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
    // 输入框独占一行（整行宽）：1–6 行自动增高，>6 行内部滚动（task-55 图2：附件按钮下移）。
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

    ui.add_space(sizes.space_xs);

    // 第二行工具栏（task-55）：左侧 ghost 图标「添加附件」下移 + 右侧 Primary 发送。
    // 后续输入区按钮统一放输入框下方工具栏（Android 以后对齐）；状态行/待发区仍在上方。
    let send_width = theme
        .send_button_width()
        .max(ButtonSize::Regular.min_width(theme));
    // task-57：用户要求 hover 背景/命中区改回 32×32 圆角方（与发送同高、同中心线）；
    // glyph 保持 task-56 的 24px 字号 + 24px 行高（原 14px 过小；实测 bbox 约 18×19px）。
    // 圆角走 theme 的 `radius_m=6`（ghost hover 浅底沿用同一 widget 圆角）；ghost/focus 规范、左对齐不动。
    let attach_side = sizes.control_button_height;
    ui.horizontal(|ui| {
        // 简约回形针图标（不显示「添加附件」文字）：accessible name 固定「添加附件」。
        let attach_response = ui
            .add(
                buttons::icon_only_sized(
                    theme,
                    ButtonKind::Secondary,
                    ButtonSize::Regular,
                    "📎",
                    24.0,
                )
                .min_size(egui::vec2(attach_side, attach_side)),
            )
            .on_hover_text("添加附件（可多选）")
            .accessible_name("添加附件");
        output.add_attachment_rect = attach_response.rect;
        if attach_response.clicked() {
            output.add_attachment_clicked = true;
        }

        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
            // task-58：发送键不再禁用/不变灰，始终 Primary #2563EB；点击仍只置 send_clicked，
            // 由 app 在 `send_draft` 中按同一守卫判定（空文本 no-op / 门 Blocked 给 notice /
            // 发送中不重复入队）。这样按钮不再出现 disabled 外观。
            let send_label = if flags.sending {
                "发送中…"
            } else {
                "发送"
            };
            let send_button =
                buttons::button(theme, ButtonKind::Primary, ButtonSize::Regular, send_label)
                    .min_size(egui::vec2(send_width, sizes.control_button_height));
            let send_response = ui.add(send_button);
            output.send_button_rect = send_response.rect;
            if send_response.clicked() {
                output.send_clicked = true;
            }
        });
    });

    // 逐帧更新 IME 组合态标记（跨帧存 egui 临时数据）：动作层在绘制后读同一份状态，
    // 组合态下 Enter 只上屏、不触发 `SendMessage`（1.0.0-rc3 的 U-02 守卫）。
    input::observe_composer_ime(ui.ctx(), focused);

    output
}

/// U-15：空消息区文案（已过加载门后）。只读会话沿用既有只读口径；普通空会话提示可发第一条。
fn empty_messages_hint(read_only: bool) -> &'static str {
    if read_only {
        "该联系人已删除：历史消息保留，只读"
    } else {
        "还没有消息，发第一条吧"
    }
}

/// U-15 空态门：`messages 为空` 且 `加载完成` 才显示；真实模式尚未装载（history.state=None）、
/// warm-pending（history.warm_pending=true；history.state 会是 Some）或正在加载更早时都不显示，
/// 避免加载中闪现。调用方必须传 `history_state.is_some_and(|s| !s.warm_pending)` 作为
/// `history_loaded`；演示模式无异步装载，空即可显示。
pub(crate) fn should_show_empty_messages(
    demo_mode: bool,
    message_count: usize,
    history_loaded: bool,
    history_loading: bool,
) -> bool {
    message_count == 0 && !history_loading && (demo_mode || history_loaded)
}

/// U-15：warm-pending 等 loading 中的空消息区文案（不冒充“还没有消息”）。
fn loading_messages_state(ui: &mut egui::Ui, theme: &ThemeTokens) {
    ui.centered_and_justified(|ui| {
        ui.label(
            RichText::new("正在加载消息…")
                .size(theme.font_body())
                .color(theme.colors.muted),
        );
    });
}

/// U-15：已选会话的空消息区居中 muted 空态（不用虚拟列表）。
fn empty_messages_state(ui: &mut egui::Ui, theme: &ThemeTokens, read_only: bool) {
    let text = empty_messages_hint(read_only);
    ui.centered_and_justified(|ui| {
        ui.label(
            RichText::new(text)
                .size(theme.font_body())
                .color(theme.colors.muted),
        );
    });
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
    #[test]
    fn chat_header_and_composer_frames_use_message_bg_without_grey_rounded_block() {
        let theme = ThemeTokens::dark();
        let header = chat_header_frame(&theme);
        let composer = chat_composer_frame(&theme);
        for frame in [&header, &composer] {
            assert_eq!(frame.fill, theme.colors.bg, "与 CentralPanel 消息区同底色");
            assert_ne!(frame.fill, theme.colors.panel, "不得有独立灰底 panel");
            assert_eq!(
                frame.corner_radius,
                egui::CornerRadius::ZERO,
                "不得保留灰底块的圆角"
            );
        }
        // 只去底色/圆角，必要内边距原样保留（不改 CentralPanel 全局 margin）。
        assert_eq!(
            header.inner_margin,
            theme.margin(theme.sizes.space_m, theme.sizes.space_xs)
        );
        assert_eq!(
            composer.inner_margin,
            theme.margin(theme.sizes.space_s, theme.sizes.space_s)
        );
    }
    /// U-14：失败状态行不得再写「点击上方」；重试按钮仍在同行右侧且点击仍置 retry。
    #[test]
    fn failed_status_copy_removes_wrong_direction_and_retry_button_stays_working() {
        let ctx = egui::Context::default();
        let theme = ThemeTokens::dark();
        theme.apply(&ctx);
        let mut draft = String::new();
        let status = failed_status_text(2);
        assert_eq!(status, "有 2 条消息发送失败");
        assert!(
            !status.contains("点击") && !status.contains("上方"),
            "失败状态不得指错方向：{status}"
        );
        for _ in 0..2 {
            let (_, output) = crate::ui::dialog::test_support::run(&ctx, Vec::new(), |ui| {
                input_area(
                    ui,
                    &theme,
                    &status,
                    &mut draft,
                    SendingFlags {
                        has_failed: true,
                        ..SendingFlags::default()
                    },
                )
            });
            output.drop_without_applying_deltas();
        }
        let (_, output) = crate::ui::dialog::test_support::run(&ctx, Vec::new(), |ui| {
            input_area(
                ui,
                &theme,
                &status,
                &mut draft,
                SendingFlags {
                    has_failed: true,
                    ..SendingFlags::default()
                },
            )
        });
        let texts: Vec<String> = output
            .shapes
            .iter()
            .filter_map(|clipped| match &clipped.shape {
                egui::Shape::Text(text) => Some(text.galley.text().to_owned()),
                _ => None,
            })
            .collect();
        assert!(texts.iter().any(|text| text == "有 2 条消息发送失败"));
        assert!(!texts.iter().any(|text| text.contains("点击上方")));
        let retry_pos = crate::ui::dialog::test_support::text_center(&output, "重试失败消息")
            .expect("失败时同行右侧仍有重试按钮");
        let status_pos =
            crate::ui::dialog::test_support::text_center(&output, "有 2 条消息发送失败")
                .expect("失败状态行");
        assert!(
            retry_pos.x > status_pos.x,
            "重试按钮在状态文案右侧：{retry_pos:?} vs {status_pos:?}"
        );
        output.drop_without_applying_deltas();
        let (retry_out, full) = crate::ui::dialog::test_support::click(&ctx, retry_pos, |ui| {
            input_area(
                ui,
                &theme,
                &status,
                &mut draft,
                SendingFlags {
                    has_failed: true,
                    ..SendingFlags::default()
                },
            )
        });
        assert!(retry_out.retry, "点击「重试失败消息」仍应置 retry");
        full.drop_without_applying_deltas();
    }

    /// U-01：聊天副标题只留「已加载 N 条消息」+ 群聊成员 n/max；不再重复连接串。
    #[test]
    fn chat_subtitle_is_loaded_count_and_optional_group_members_without_connection() {
        use pod_core::net::GroupSettings;
        use pod_core::protocol::types::{ConversationMember, MemberKind, MemberRole};

        let mut conversation = crate::demo::conversations()
            .into_iter()
            .next()
            .expect("demo conversation");
        conversation.messages.truncate(3);
        conversation.kind = crate::demo::ConversationKind::Normal;
        let dm = subtitle_of(&conversation);
        assert_eq!(dm, "已加载 3 条消息");
        assert!(
            !dm.contains("已连接") && !dm.contains("离线"),
            "连接串只在顶栏：{dm}"
        );

        let member = |kind, id: &str, role, name: &str| ConversationMember {
            kind,
            id: id.to_owned(),
            role,
            display_name: name.to_owned(),
            avatar: String::new(),
            joined_at: 0,
        };
        conversation.kind = crate::demo::ConversationKind::Group;
        conversation.members = vec![
            member(
                MemberKind::Account,
                "acc0000000001",
                MemberRole::Owner,
                "阿岚",
            ),
            member(MemberKind::Agent, "a1", MemberRole::Member, "助手一"),
        ];
        conversation.settings = Some(GroupSettings {
            user_invite_policy: "owner_only".to_owned(),
            agent_invite_enabled: true,
            max_members: 50,
        });
        let group = subtitle_of(&conversation);
        assert_eq!(group, "已加载 3 条消息 · 成员 2/50");
        assert!(!group.contains("已连接"));

        // settings 缺失时优雅降级为 成员 N（不 panic）；仍保留 loaded 前缀。
        conversation.settings = None;
        assert_eq!(subtitle_of(&conversation), "已加载 3 条消息 · 成员 2");
    }

    /// U-15：空态只在 messages 空且加载完成后显示；未装载（history None）、warm_pending
    ///（调用方传 history_loaded=false）或加载更早时不闪现；演示模式无异步装载可直接空态。
    #[test]
    fn empty_messages_state_gate_waits_for_loaded_history() {
        assert!(should_show_empty_messages(false, 0, true, false));
        assert!(
            !should_show_empty_messages(false, 0, false, false),
            "尚未装载或 warm_pending（history_loaded=false）=加载中，不显示空态"
        );
        assert!(
            !should_show_empty_messages(false, 0, true, true),
            "仍 loading 不闪空态"
        );
        assert!(
            !should_show_empty_messages(false, 1, true, false),
            "有消息不显示空态"
        );
        assert!(
            should_show_empty_messages(true, 0, false, false),
            "demo 无 history 也可空态"
        );
        assert!(!should_show_empty_messages(true, 1, false, false));
    }

    /// U-15：空消息区居中 muted 文案；普通空会话与只读会话（既有口径）文案不同。
    #[test]
    fn empty_messages_state_is_centered_muted_and_read_only_copy_differs() {
        let theme = ThemeTokens::dark();
        for read_only in [false, true] {
            let expected = empty_messages_hint(read_only);
            let ctx = egui::Context::default();
            theme.apply(&ctx);
            let screen = egui::Rect::from_min_size(egui::pos2(0.0, 0.0), egui::vec2(640.0, 480.0));
            let output = ctx.run_ui(
                egui::RawInput {
                    screen_rect: Some(screen),
                    ..egui::RawInput::default()
                },
                |ui| empty_messages_state(ui, &theme, read_only),
            );
            let items: Vec<(String, egui::Rect, egui::Color32)> = output
                .shapes
                .iter()
                .filter_map(|clipped| match &clipped.shape {
                    egui::Shape::Text(text) => {
                        let color = text
                            .galley
                            .job
                            .sections
                            .first()
                            .map_or(egui::Color32::TRANSPARENT, |s| s.format.color);
                        Some((
                            text.galley.text().to_owned(),
                            text.galley.rect.translate(text.pos.to_vec2()),
                            color,
                        ))
                    }
                    _ => None,
                })
                .collect();
            output.drop_without_applying_deltas();
            assert_eq!(items.len(), 1, "空态只画一条文案：{items:?}");
            let (text, rect, color) = &items[0];
            assert_eq!(text, expected);
            assert_eq!(*color, theme.colors.muted, "空态必须 muted");
            assert!(
                (rect.center().x - screen.center().x).abs() <= 1.5
                    && (rect.center().y - screen.center().y).abs() <= 1.5,
                "空态需在消息区水平+垂直居中：text={rect:?} screen={screen:?}"
            );
        }
        assert_eq!(empty_messages_hint(false), "还没有消息，发第一条吧");
        assert_eq!(
            empty_messages_hint(true),
            "该联系人已删除：历史消息保留，只读"
        );

        // warm-pending 时显示的是 loading 文案，而非空态文案；同样居中 muted。
        let ctx = egui::Context::default();
        theme.apply(&ctx);
        let screen = egui::Rect::from_min_size(egui::pos2(0.0, 0.0), egui::vec2(640.0, 480.0));
        let output = ctx.run_ui(
            egui::RawInput {
                screen_rect: Some(screen),
                ..egui::RawInput::default()
            },
            |ui| loading_messages_state(ui, &theme),
        );
        let loading: Vec<(String, egui::Rect, egui::Color32)> = output
            .shapes
            .iter()
            .filter_map(|clipped| match &clipped.shape {
                egui::Shape::Text(text) => Some((
                    text.galley.text().to_owned(),
                    text.galley.rect.translate(text.pos.to_vec2()),
                    text.galley
                        .job
                        .sections
                        .first()
                        .map_or(egui::Color32::TRANSPARENT, |s| s.format.color),
                )),
                _ => None,
            })
            .collect();
        output.drop_without_applying_deltas();
        assert_eq!(loading.len(), 1);
        assert_eq!(loading[0].0, "正在加载消息…");
        assert_eq!(loading[0].2, theme.colors.muted);
        assert!(
            (loading[0].1.center().x - screen.center().x).abs() <= 1.5
                && (loading[0].1.center().y - screen.center().y).abs() <= 1.5
        );
        assert_ne!(
            loading[0].0,
            empty_messages_hint(false),
            "loading 不得冒充空态"
        );
    }
    /// task-58：发送键始终 Primary 主蓝可点（空文本 / 附件门 Blocked / 发送中都不再 disabled）；
    /// 点击只置 `send_clicked`，真正是否发送由 `PodApp::send_draft` 同一守卫决定（见 app/tests/actions.rs）。
    /// 同一测试保留「添加附件」icon button 的 AccessKit/点击语义。
    #[test]
    fn send_button_always_primary_clickable_and_add_button_works() {
        use crate::ui::dialog::test_support;

        let theme = ThemeTokens::dark();
        let has_send_fill = |output: &egui::FullOutput, rect: egui::Rect, color: egui::Color32| {
            output.shapes.iter().any(|clipped| match &clipped.shape {
                egui::Shape::Rect(shape) => shape.rect.intersects(rect) && shape.fill == color,
                _ => false,
            })
        };

        // 1) 附件门 Blocked：按钮仍可点（旧 disabled 实现这里会 send_clicked=false），且仍主蓝。
        let ctx = egui::Context::default();
        theme.apply(&ctx);
        let mut draft = "你好".to_owned();
        let (first, out1) = test_support::run(&ctx, Vec::new(), |ui| {
            input_area(
                ui,
                &theme,
                "附件仍在上传，全部就绪后才能发送",
                &mut draft,
                SendingFlags::default(),
            )
        });
        assert!(first.send_button_rect.is_positive(), "发送按钮应绘制");
        assert!(
            has_send_fill(&out1, first.send_button_rect, theme.colors.accent_strong),
            "附件未就绪时发送键仍应 Primary #2563EB（不得走 disabled 雾蓝）"
        );
        assert!(
            !has_send_fill(
                &out1,
                first.send_button_rect,
                theme.colors.primary_disabled_bg
            ),
            "发送键不得再绘制 primary_disabled 外观"
        );
        out1.drop_without_applying_deltas();
        let (clicked, out2) = test_support::click(&ctx, first.send_button_rect.center(), |ui| {
            input_area(
                ui,
                &theme,
                "附件仍在上传，全部就绪后才能发送",
                &mut draft,
                SendingFlags::default(),
            )
        });
        out2.drop_without_applying_deltas();
        assert!(
            clicked.send_clicked,
            "附件未就绪时发送键仍可点，交 app.send_draft 给出 notice"
        );

        // 2) 空文本：按钮可点 → send_clicked=true；app.send_draft 的同守卫会 no-op。
        let ctx_empty = egui::Context::default();
        theme.apply(&ctx_empty);
        let mut empty_draft = String::new();
        let (first_empty, e1) = test_support::run(&ctx_empty, Vec::new(), |ui| {
            input_area(
                ui,
                &theme,
                "Enter 发送 · Shift+Enter 换行",
                &mut empty_draft,
                SendingFlags::default(),
            )
        });
        assert!(
            has_send_fill(
                &e1,
                first_empty.send_button_rect,
                theme.colors.accent_strong
            ),
            "空文本时发送键也应始终 Primary 主蓝"
        );
        e1.drop_without_applying_deltas();
        let (clicked_empty, e2) =
            test_support::click(&ctx_empty, first_empty.send_button_rect.center(), |ui| {
                input_area(
                    ui,
                    &theme,
                    "Enter 发送 · Shift+Enter 换行",
                    &mut empty_draft,
                    SendingFlags::default(),
                )
            });
        e2.drop_without_applying_deltas();
        assert!(
            clicked_empty.send_clicked,
            "空文本点击发送仍回传 send_clicked；app.send_draft 守卫 no-op"
        );

        // 3) 发送中：仍主蓝可点 + 文案「发送中…」；app.send_draft 在飞守卫不重复入队。
        let ctx_sending = egui::Context::default();
        theme.apply(&ctx_sending);
        let mut sending_draft = "你好".to_owned();
        let sending_flags = SendingFlags {
            sending: true,
            ..SendingFlags::default()
        };
        let (first_sending, s1) = test_support::run(&ctx_sending, Vec::new(), |ui| {
            input_area(
                ui,
                &theme,
                "有 1 条消息发送中",
                &mut sending_draft,
                sending_flags,
            )
        });
        assert!(
            test_support::text_center(&s1, "发送中…").is_some(),
            "发送中仍应显示「发送中…」文案"
        );
        assert!(
            has_send_fill(
                &s1,
                first_sending.send_button_rect,
                theme.colors.accent_strong
            ),
            "发送中按钮仍应 Primary 主蓝（不 disabled）"
        );
        s1.drop_without_applying_deltas();
        let (clicked_sending, s2) = test_support::click(
            &ctx_sending,
            first_sending.send_button_rect.center(),
            |ui| {
                input_area(
                    ui,
                    &theme,
                    "有 1 条消息发送中",
                    &mut sending_draft,
                    sending_flags,
                )
            },
        );
        s2.drop_without_applying_deltas();
        assert!(
            clicked_sending.send_clicked,
            "发送中仍可点 → send_clicked；app.send_draft in-flight 守卫阻止重复入队"
        );

        // 「添加附件」按钮：task-55 后是 ghost 图标（无可见文字），按 AccessKit accessible name 找。
        let ctx_add = egui::Context::default();
        ctx_add.enable_accesskit();
        theme.apply(&ctx_add);
        let mut add_draft = String::new();
        let (first_add, a1) = test_support::run(&ctx_add, Vec::new(), |ui| {
            input_area(
                ui,
                &theme,
                "状态行",
                &mut add_draft,
                SendingFlags::default(),
            )
        });
        assert!(first_add.add_attachment_rect.is_positive());
        let labels: Vec<String> = a1
            .platform_output
            .accesskit_update
            .as_ref()
            .map(|update| {
                update
                    .nodes
                    .iter()
                    .filter_map(|(_, node)| node.label().map(str::to_owned))
                    .collect()
            })
            .unwrap_or_default();
        assert!(
            labels.iter().any(|label| label == "添加附件"),
            "图标按钮的 AccessKit 可访问名应为固定「添加附件」：{labels:?}"
        );
        let visible_texts: Vec<String> = a1
            .shapes
            .iter()
            .filter_map(|clipped| match &clipped.shape {
                egui::Shape::Text(text) => Some(text.galley.text().to_owned()),
                _ => None,
            })
            .collect();
        assert!(
            !visible_texts.iter().any(|text| text == "添加附件"),
            "图标按钮不得再显示「添加附件」文字：{visible_texts:?}"
        );
        assert!(
            visible_texts.iter().any(|text| text == "📎"),
            "简约回形针图标应可见：{visible_texts:?}"
        );
        let icon_size = a1
            .shapes
            .iter()
            .find_map(|clipped| match &clipped.shape {
                egui::Shape::Text(text) if text.galley.text() == "📎" => text
                    .galley
                    .job
                    .sections
                    .first()
                    .map(|section| section.format.font_id.size),
                _ => None,
            })
            .expect("📎 text shape");
        assert!(
            (22.0..=26.0).contains(&icon_size),
            "task-56：📎 字号应放大到 24px（实际字形 bbox 约 18–19px），实际 font_size={icon_size}"
        );
        a1.drop_without_applying_deltas();
        let (clicked_add, a2) =
            test_support::click(&ctx_add, first_add.add_attachment_rect.center(), |ui| {
                input_area(
                    ui,
                    &theme,
                    "状态行",
                    &mut add_draft,
                    SendingFlags::default(),
                )
            });
        a2.drop_without_applying_deltas();
        assert!(
            clicked_add.add_attachment_clicked,
            "点击添加附件应回传 picker 请求"
        );
    }
    /// task-55 图2：输入框独占一整行；下方工具栏左侧 ghost 图标添加附件、右侧 Primary 发送；
    /// 不再有可见「添加附件」文字，也验证 7 行内部滚动分支按钮仍在输入框下方。
    #[test]
    fn composer_input_is_full_row_and_toolbar_is_below_with_attach_left_send_right() {
        use crate::ui::dialog::test_support;

        let theme = ThemeTokens::dark();
        let ctx = egui::Context::default();
        theme.apply(&ctx);
        let mut draft = "你好".to_owned();
        let (value, full) = test_support::run(&ctx, Vec::new(), |ui| {
            let width = ui.available_width();
            let out = input_area(ui, &theme, "状态行", &mut draft, SendingFlags::default());
            (out, width)
        });
        let (out, width) = value;
        let texts: Vec<String> = full
            .shapes
            .iter()
            .filter_map(|clipped| match &clipped.shape {
                egui::Shape::Text(text) => Some(text.galley.text().to_owned()),
                _ => None,
            })
            .collect();
        full.drop_without_applying_deltas();
        assert!(out.input_rect.is_positive());
        assert!(out.add_attachment_rect.is_positive());
        assert!(out.send_button_rect.is_positive());
        // task-57：添加附件命中区=32×32 圆角方（不是 task-56 的 72×32 长条）；
        // 与发送同高 32、同中心线，仍左对齐。
        let add_width = out.add_attachment_rect.width();
        let add_height = out.add_attachment_rect.height();
        let send_width = out.send_button_rect.width();
        let send_height = out.send_button_rect.height();
        assert!(
            (32.0..=36.0).contains(&add_width),
            "添加附件命中区宽应 32–36px：add={:?}",
            out.add_attachment_rect
        );
        assert!(
            (32.0..=36.0).contains(&add_height),
            "添加附件命中区高应 32–36px：add={:?}",
            out.add_attachment_rect
        );
        assert!(
            (add_width - add_height).abs() < 1.0,
            "添加附件应按方形：add={:?}",
            out.add_attachment_rect
        );
        assert!(
            (add_width - theme.sizes.control_button_height).abs() < 0.5,
            "添加附件应 32 宽（与发送同高 token）：add={:?}",
            out.add_attachment_rect
        );
        assert!(
            add_width < send_width,
            "添加附件应小于发送：add={add_width} send={send_width}"
        );
        assert!(
            (add_height - send_height).abs() < 0.5,
            "添加附件与发送同高：add={:?} send={:?}",
            out.add_attachment_rect,
            out.send_button_rect
        );
        assert!(
            (send_height - theme.sizes.control_button_height).abs() < 0.5,
            "发送高应为 32：{:?}",
            out.send_button_rect
        );
        assert!(
            (out.add_attachment_rect.center().y - out.send_button_rect.center().y).abs() < 1.0,
            "添加附件与发送应在同一工具栏中线：add={:?} send={:?}",
            out.add_attachment_rect,
            out.send_button_rect
        );
        assert!(
            (out.input_rect.width() - width).abs() < 2.0,
            "输入框应独占整行：input={:?} available={width}",
            out.input_rect
        );
        assert!(
            out.add_attachment_rect.top() >= out.input_rect.bottom(),
            "添加附件图标应在输入框下方：input={:?} add={:?}",
            out.input_rect,
            out.add_attachment_rect
        );
        assert!(
            out.send_button_rect.top() >= out.input_rect.bottom(),
            "发送按钮应在输入框下方：input={:?} send={:?}",
            out.input_rect,
            out.send_button_rect
        );
        assert!(
            out.add_attachment_rect.right() < out.send_button_rect.left(),
            "添加附件在左、发送在右：add={:?} send={:?}",
            out.add_attachment_rect,
            out.send_button_rect
        );
        assert!(out.add_attachment_rect.center().x < out.send_button_rect.center().x);
        assert!(
            (out.add_attachment_rect.left() - out.input_rect.left()).abs() < 2.0,
            "图标按钮应贴工具栏左缘：add={:?} input={:?}",
            out.add_attachment_rect,
            out.input_rect
        );
        assert!(
            (out.send_button_rect.right() - out.input_rect.right()).abs() < 2.0,
            "发送按钮应贴工具栏右缘：send={:?} input={:?}",
            out.send_button_rect,
            out.input_rect
        );
        assert!(
            !texts.iter().any(|text| text == "添加附件"),
            "不应再绘制文字入口：{texts:?}"
        );

        // task-57：hover 浅底应为 32×32 圆角方形（theme radius_m=6），无描边。
        let add_center = out.add_attachment_rect.center();
        let (_, moved_out) =
            test_support::run(&ctx, vec![egui::Event::PointerMoved(add_center)], |ui| {
                let _ = input_area(ui, &theme, "状态行", &mut draft, SendingFlags::default());
            });
        moved_out.drop_without_applying_deltas();
        let (_, hover_out) = test_support::run(&ctx, Vec::new(), |ui| {
            let _ = input_area(ui, &theme, "状态行", &mut draft, SendingFlags::default());
        });
        let hover_surfaces: Vec<(egui::Rect, egui::CornerRadius, egui::Color32, egui::Stroke)> =
            hover_out
                .shapes
                .iter()
                .filter_map(|clipped| match &clipped.shape {
                    egui::Shape::Rect(shape) if shape.fill == theme.colors.selected_bg => {
                        Some((shape.rect, shape.corner_radius, shape.fill, shape.stroke))
                    }
                    _ => None,
                })
                .collect();
        hover_out.drop_without_applying_deltas();
        let hover_surface = hover_surfaces
            .iter()
            .find(|(rect, ..)| rect.intersects(out.add_attachment_rect))
            .expect("hover 应出现 selected_bg 浅底");
        assert!(
            (hover_surface.0.width() - add_width).abs() < 0.5
                && (hover_surface.0.height() - add_height).abs() < 0.5,
            "hover 浅底应等于 32×32 命中区：hover={:?} add={:?}",
            hover_surface.0,
            out.add_attachment_rect
        );
        assert_eq!(
            hover_surface.1,
            egui::CornerRadius::same(theme.sizes.radius_m as u8),
            "hover 浅底应使用 theme radius_m 圆角"
        );
        assert_eq!(hover_surface.3.width, 0.0, "hover 浅底不得有描边");

        // 7 行内部滚动分支：输入区域变高，但工具栏仍在输入框下方且顺序不变。
        let mut many = "1\n2\n3\n4\n5\n6\n7".to_owned();
        let (multi, mfull) = test_support::run(&ctx, Vec::new(), |ui| {
            input_area(ui, &theme, "状态行", &mut many, SendingFlags::default())
        });
        mfull.drop_without_applying_deltas();
        assert!(multi.input_rect.height() > out.input_rect.height() + 1.0);
        assert!(multi.add_attachment_rect.top() >= multi.input_rect.bottom());
        assert!(multi.send_button_rect.top() >= multi.input_rect.bottom());
        assert!(multi.add_attachment_rect.right() < multi.send_button_rect.left());
        assert_eq!(multi.add_attachment_rect.width(), add_width);
        assert_eq!(
            multi.add_attachment_rect.height(),
            out.add_attachment_rect.height()
        );
    }

    /// 拖放路径筛选：绝对路径按序接受；相对/空路径仅用于提示（不静默上传 bytes）。
    #[test]
    fn dropped_paths_accept_only_absolute_and_keep_order() {
        let a = std::path::PathBuf::from(r"C:\tmp\a.txt");
        let b = std::path::PathBuf::from(r"C:\tmp\b.png");
        let (paths, pathless) = split_dropped_paths(vec![
            a.clone(),
            std::path::PathBuf::from("relative.txt"),
            b.clone(),
        ]);
        assert_eq!(paths, vec![a, b], "只接受绝对路径且保持拖入顺序");
        assert!(pathless, "相对/无路径来源需提示，不得静默上传");
        let (none, pathless) = split_dropped_paths(Vec::new());
        assert!(none.is_empty());
        assert!(!pathless);
    }
    fn chat_header_probe(
        ctx: &egui::Context,
        theme: &ThemeTokens,
        events: Vec<egui::Event>,
        is_pinned: bool,
        is_muted: bool,
        in_flight: bool,
        is_pod_system: bool,
    ) -> (Option<ChatHeaderAction>, egui::FullOutput) {
        crate::ui::dialog::test_support::run(ctx, events, |ui| {
            ui.allocate_ui_with_layout(
                egui::vec2(760.0, 48.0),
                egui::Layout::top_down(egui::Align::Min),
                |ui| {
                    chat_header(
                        ui,
                        theme,
                        "群聊标题",
                        "副标题",
                        0,
                        true,
                        true,
                        false,
                        is_pinned,
                        is_muted,
                        in_flight,
                        is_pod_system,
                    )
                },
            )
            .inner
        })
    }

    fn open_chat_more_menu(
        ctx: &egui::Context,
        theme: &ThemeTokens,
        is_pinned: bool,
        is_muted: bool,
        in_flight: bool,
        is_pod_system: bool,
    ) -> egui::FullOutput {
        let (_, first) = chat_header_probe(
            ctx,
            theme,
            Vec::new(),
            is_pinned,
            is_muted,
            in_flight,
            is_pod_system,
        );
        first.drop_without_applying_deltas();
        let (_, clicked) =
            crate::ui::dialog::test_support::click(ctx, egui::pos2(744.0, 24.0), |ui| {
                ui.allocate_ui_with_layout(
                    egui::vec2(760.0, 48.0),
                    egui::Layout::top_down(egui::Align::Min),
                    |ui| {
                        chat_header(
                            ui,
                            theme,
                            "群聊标题",
                            "副标题",
                            0,
                            true,
                            true,
                            false,
                            is_pinned,
                            is_muted,
                            in_flight,
                            is_pod_system,
                        )
                    },
                )
                .inner
            });
        clicked.drop_without_applying_deltas();
        chat_header_probe(
            ctx,
            theme,
            Vec::new(),
            is_pinned,
            is_muted,
            in_flight,
            is_pod_system,
        )
        .1
    }

    fn shape_texts(output: &egui::FullOutput) -> Vec<String> {
        output
            .shapes
            .iter()
            .filter_map(|clipped| match &clipped.shape {
                egui::Shape::Text(text) => Some(text.galley.text().to_owned()),
                _ => None,
            })
            .collect()
    }

    #[test]
    fn chat_more_menu_orders_pin_mute_and_inflight_disables_pod_system_hides() {
        let theme = ThemeTokens::dark();
        let ctx = egui::Context::default();
        theme.apply(&ctx);
        let menu = open_chat_more_menu(&ctx, &theme, false, false, false, false);
        let texts = shape_texts(&menu);
        assert!(texts.iter().any(|text| text == "置顶"), "{texts:?}");
        assert!(texts.iter().any(|text| text == "消息免打扰"), "{texts:?}");
        let group =
            crate::ui::dialog::test_support::text_center(&menu, "群聊信息").expect("群聊信息");
        let pin = crate::ui::dialog::test_support::text_center(&menu, "置顶").expect("置顶");
        let mute =
            crate::ui::dialog::test_support::text_center(&menu, "消息免打扰").expect("免打扰");
        let hide = crate::ui::dialog::test_support::text_center(&menu, "隐藏会话").expect("隐藏");
        assert!(
            group.y < pin.y && pin.y < mute.y && mute.y < hide.y,
            "菜单顺序：群聊信息→置顶→免打扰→隐藏"
        );

        // 点击「置顶」→ ChatHeaderAction::Pin。
        let (action, clicked) = crate::ui::dialog::test_support::click(&ctx, pin, |ui| {
            ui.allocate_ui_with_layout(
                egui::vec2(760.0, 48.0),
                egui::Layout::top_down(egui::Align::Min),
                |ui| {
                    chat_header(
                        ui,
                        &theme,
                        "群聊标题",
                        "副标题",
                        0,
                        true,
                        true,
                        false,
                        false,
                        false,
                        false,
                        false,
                    )
                },
            )
            .inner
        });
        clicked.drop_without_applying_deltas();
        assert_eq!(action, Some(ChatHeaderAction::Pin));
        menu.drop_without_applying_deltas();

        // 已置顶/已免打扰 → 菜单标签反转。
        let ctx = egui::Context::default();
        theme.apply(&ctx);
        let menu = open_chat_more_menu(&ctx, &theme, true, true, false, false);
        let texts = shape_texts(&menu);
        assert!(texts.iter().any(|text| text == "取消置顶"), "{texts:?}");
        assert!(
            texts.iter().any(|text| text == "取消消息免打扰"),
            "{texts:?}"
        );
        assert!(!texts.iter().any(|text| text == "置顶"));
        menu.drop_without_applying_deltas();

        // 在途：菜单项禁用，点击不产生动作。
        let ctx = egui::Context::default();
        theme.apply(&ctx);
        let menu = open_chat_more_menu(&ctx, &theme, false, false, true, false);
        let pin = crate::ui::dialog::test_support::text_center(&menu, "置顶").expect("置顶");
        let (action, clicked) = crate::ui::dialog::test_support::click(&ctx, pin, |ui| {
            ui.allocate_ui_with_layout(
                egui::vec2(760.0, 48.0),
                egui::Layout::top_down(egui::Align::Min),
                |ui| {
                    chat_header(
                        ui,
                        &theme,
                        "群聊标题",
                        "副标题",
                        0,
                        true,
                        true,
                        false,
                        false,
                        false,
                        true,
                        false,
                    )
                },
            )
            .inner
        });
        clicked.drop_without_applying_deltas();
        assert_eq!(action, None, "preference_in_flight 时置顶菜单项必须禁用");
        menu.drop_without_applying_deltas();

        // PodSystem：两项完全隐藏。
        let ctx = egui::Context::default();
        theme.apply(&ctx);
        let menu = open_chat_more_menu(&ctx, &theme, false, false, false, true);
        let texts = shape_texts(&menu);
        assert!(
            !texts.iter().any(|text| matches!(
                text.as_str(),
                "置顶" | "取消置顶" | "消息免打扰" | "取消消息免打扰"
            )),
            "{texts:?}"
        );
        menu.drop_without_applying_deltas();
    }

    /// H5：输入区引用预览显示 sender · time · 摘要 + 「取消引用」；不可用只显示原文不可用；
    /// 点击取消返回 true（由 app.cancel_quote 清 quote_target，不发送）。
    #[test]
    fn quote_preview_strip_shows_preview_and_cancel_click() {
        let theme = ThemeTokens::dark();
        let ctx = egui::Context::default();
        theme.apply(&ctx);
        let preview = crate::quote::QuotePreview {
            sender: "小助手".to_owned(),
            time: "10:05".to_owned(),
            summary: "被引用的原文摘要".to_owned(),
            available: true,
            can_jump: true,
        };
        let (cancel, output) = crate::ui::dialog::test_support::run(&ctx, Vec::new(), |ui| {
            quote_preview_strip(ui, &theme, Some(&preview))
        });
        assert!(!cancel);
        let texts = shape_texts(&output);
        assert!(
            texts
                .iter()
                .any(|text| text.contains("小助手") && text.contains("10:05")),
            "预览应显示发送者/时间：{texts:?}"
        );
        assert!(
            texts.iter().any(|text| text == "被引用的原文摘要"),
            "{texts:?}"
        );
        assert!(texts.iter().any(|text| text == "取消引用"), "{texts:?}");
        let cancel_center =
            crate::ui::dialog::test_support::text_center(&output, "取消引用").expect("取消引用");
        output.drop_without_applying_deltas();
        let (cancel, clicked) = crate::ui::dialog::test_support::click(&ctx, cancel_center, |ui| {
            quote_preview_strip(ui, &theme, Some(&preview))
        });
        clicked.drop_without_applying_deltas();
        assert!(cancel, "点击取消引用应返回 cancel=true");

        let (_, output) = crate::ui::dialog::test_support::run(&ctx, Vec::new(), |ui| {
            quote_preview_strip(ui, &theme, None)
        });
        let texts = shape_texts(&output);
        assert!(
            texts.iter().any(|text| text == "引用原文不可用"),
            "{texts:?}"
        );
        assert!(
            texts.iter().any(|text| text == "取消引用"),
            "不可用预览仍应可取消：{texts:?}"
        );
        assert!(!texts.iter().any(|text| text == "被引用的原文摘要"));
        output.drop_without_applying_deltas();
    }
    /// task-115：只读 DM 的 quote 入口只禁「引用」选择，不禁止已有 quote block 的 jump。
    #[test]
    fn readonly_dm_keeps_quote_jump_and_only_disables_quote_selection() {
        assert_eq!(quote_list_actions(true), (false, true));
        assert_eq!(quote_list_actions(false), (true, true));
    }
}
