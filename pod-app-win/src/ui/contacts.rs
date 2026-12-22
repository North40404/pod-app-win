//! 联系人页（R1 · 单账号：只显示**自己的 agent** 列表 + 接入状态；`desktop/01` §3.2/§10.1）。
//!
//! 范围（1.0.0-rc3 · `desktop/01` §3.2/§10.1 + `protocol/05` §3/§4 的 R1 最小裁剪）：
//! - 数据：`GET /agents` 只读快照（[`AgentSummary`]，经 worker 命令/事件异步到达）；
//! - 行：头像 / 名字 / 可见性（副标题）/ 右侧完整接入状态（U-06：只在右侧出现一次，
//!   不单靠颜色 `desktop/01` §9 ④）+ 行尾 ⚙「编辑」；
//! - 点击：打开该 agent 的 `dm_agent` 会话（本地已有 → 直接选中；没有 → 服务端创建后打开）；
//! - **新建 Agent（1.0.0-rc2）**：标题栏/空态「＋ 新建 Agent」→ 弹窗（名字 1–32 字符，默认
//!   「我的助手」；可见性 R1 只允许 `private`，控件置灰说明）→ `UiCommand::CreateAgent` →
//!   `WorkerEvent::AgentCreated`/`AgentCreateFailed`；创建后列表刷新并提示
//!   「已创建，等待桥接接入后收发消息」（agent 需要桥接 `POST /agents/{id}/attach` 才接入，
//!   `protocol/05` §4.2）；
//! - **编辑 Agent（1.0.0-rc3 · task-94）**：行尾 ⚙ → 弹窗改名字（1–32）+ 可见性（R1 只有
//!   `private` 有实际意义，`friends/group` 展示但置灰并注明 R2）→ `UiCommand::UpdateAgent` →
//!   `WorkerEvent::AgentUpdated`/`AgentUpdateFailed`（`PATCH /agents/{id}`，协议 05 §3.3）；
//! - 空态：「还没有 agent：点「＋ 新建 Agent」创建」；标题栏「刷新」与错误条「重试」
//!   由设置→诊断「启用手动刷新功能」控制（默认隐藏）；**文案显式 `Label::wrap()`**，
//!   且标题栏不再横向撑宽页面（rc2 在 306px 窄窗空态右侧被裁的根因）；
//! - **task-23 可折叠分区**：标题栏「联系人」与「＋ 新建 Agent」原位保留、「我」置顶行保留；
//!   下方两个一级分区「我的 agent (N)」「群聊 (N)」默认展开、整行可折叠（稳定 id + egui 内存状态，
//!   后续可嵌套 depth 预留）。群聊栏含**本机隐藏但仍活跃**的 group（「已隐藏」标）；点行恢复
//!   显示并进入会话（隐藏群走 `OpenGroupConversation`，同联系人打开隐藏 DM），每行常驻 ⚙ 直接
//!   打开群聊信息页（导航留在联系人，返回即回本页）；无群聊时有空态；成员 n/max 只读
//!   `Conversation.members/settings`；不做群名筛选/群号搜索；
//! - **不做好友/群邀请/好友申请/资料页**（P3 · 阶段 R2；`desktop/01` §3.2/§10.1）。
//!
//! # 模块布局（task-109 纯结构拆分：交互/视觉/文案/尺寸 token/Esc 与遮罩语义零变化）
//!
//! ```text
//! src/ui/contacts/
//! ├── contacts.rs # 页面入口 contacts_page + 绘制 contacts_view / contact_row + ContactsAction
//! │             # + 对外 re-export（保持拆分前 `crate::ui::contacts::*` 路径不变）
//! ├── types.rs  # 行视图/接入状态/可见性文案/空态文案与列宽/名字校验/未接入提示（纯函数）
//! ├── dialog.rs # 新建/编辑 Agent 弹窗（状态/动作/ModalFrame 复用；Esc 与遮罩语义不变）
//! └── tests/    # 现有测试按主题拆出（types/dialog/page），测试数量不减少
//! ```
//!
//! 分层约束（`desktop/01` §1.3）：本模块不出现 HTTP/磁盘路径/SQL；网络动作全部经
//! [`PodApp::refresh_agents`] / [`PodApp::open_agent_conversation`] /
//! [`PodApp::submit_agent_create`] / [`PodApp::submit_agent_edit`] 转成 worker 命令。

mod dialog;
mod types;

#[cfg(test)]
mod tests;

// 对外导出：保持拆分前 `crate::ui::contacts::*` 的公开项路径不变（调用方无需改动）。
pub use dialog::*;
pub use types::*;

use eframe::egui::{self, RichText};
use pod_core::runtime::AgentSummary;

use crate::app::PodApp;
use crate::demo::ConversationId;
use crate::theme::ThemeTokens;
use crate::ui::avatar;
use crate::ui::buttons::{self, ButtonKind, ButtonSize};

/// 联系人页动作（绘制时收集，绘制结束后由 [`contacts_page`] 应用到 app）。
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ContactsAction {
    /// 打开某 agent 的 `dm_agent` 会话。
    Open(String),
    /// 手动刷新 agent 列表。
    Refresh,
    /// 打开「＋ 新建 Agent」弹窗。
    Create,
    /// 打开某 agent 的「编辑」弹窗（行尾 ⚙；1.0.0-rc3）。
    Edit(String),
    /// 打开本人资料页（置顶「昵称（我）」整行点击 / 无齿轮）。
    OpenProfile,
    /// 从群聊行进入群聊（隐藏群会先恢复显示，与联系人打开隐藏 DM 一致）。
    OpenGroup(String),
    /// 从群聊行常驻齿轮直达群聊信息页（不改变当前联系人页导航）。
    GroupInfo(ConversationId),
}

/// 联系人页（整页型；一级导航「联系人」根页）。
pub fn contacts_page(ui: &mut egui::Ui, app: &mut PodApp) {
    let now = ui.input(|input| input.time);
    // 首次进页面/登录后自动拉一次（失败 3s 内不重复）。
    app.ensure_agents_loaded(now);
    let theme = app.theme.clone();
    let can_create = app.authenticated() && !app.demo_mode;
    let self_row = app
        .auth
        .as_ref()
        .map(|auth| self_contact_row(&auth.nickname, &auth.avatar));
    let group_rows = group_contact_rows(&app.contact_groups);
    let action = contacts_view(
        ui,
        &theme,
        &app.agents,
        self_row.as_ref(),
        app.agents_loading,
        app.agents_error.as_deref(),
        app.demo_mode,
        app.authenticated(),
        can_create,
        app.ui_settings.manual_refresh_enabled,
        &group_rows,
    );
    match action {
        Some(ContactsAction::Open(agent_id)) => app.open_agent_conversation(&agent_id),
        Some(ContactsAction::Refresh) => app.refresh_agents(now),
        Some(ContactsAction::Create) => app.open_agent_create(),
        Some(ContactsAction::Edit(agent_id)) => app.open_agent_edit(&agent_id),
        Some(ContactsAction::OpenProfile) => app.open_profile_page(),
        Some(ContactsAction::OpenGroup(protocol_id)) => app.open_group_conversation(&protocol_id),
        Some(ContactsAction::GroupInfo(view_id)) => app.open_group_info(view_id),
        None => {}
    }
    // 弹窗（动作在绘制结束后应用到 app，避免闭包内可变借用）。
    run_agent_create_dialog(ui.ctx(), app, &theme);
    run_agent_edit_dialog(ui.ctx(), app, &theme);
}

/// 绘制弹窗并把本帧动作应用到 app（提交成功/失败由 worker 事件回填）。
fn run_agent_create_dialog(ctx: &egui::Context, app: &mut PodApp, theme: &ThemeTokens) {
    let Some(mut dialog) = app.agent_create.take() else {
        return;
    };
    let outcome = agent_create_dialog(ctx, theme, &mut dialog);
    match outcome {
        Some(AgentCreateAction::Cancel) => app.close_agent_create(),
        Some(AgentCreateAction::Submit) => match validate_agent_name_input(&dialog.name) {
            Ok(name) => {
                dialog.name = name;
                dialog.error = None;
                app.agent_create = Some(dialog);
                // 入队/在途状态/错误条由 app 统一处理（worker 事件回填）。
                app.submit_agent_create();
            }
            Err(error) => {
                dialog.error = Some(error);
                app.agent_create = Some(dialog);
            }
        },
        None => app.agent_create = Some(dialog),
    }
}

/// 绘制「编辑 Agent」弹窗并把本帧动作应用到 app（提交成功/失败由 worker 事件回填）。
fn run_agent_edit_dialog(ctx: &egui::Context, app: &mut PodApp, theme: &ThemeTokens) {
    let Some(mut dialog) = app.agent_edit.take() else {
        return;
    };
    let outcome = agent_edit_dialog(ctx, theme, &mut dialog);
    match outcome {
        Some(AgentEditAction::Cancel) => app.close_agent_edit(),
        Some(AgentEditAction::RequestDelete) => {
            // 进入普通二次确认步骤（危险色确认，非数字确认；不直接发命令）。
            dialog.confirm_delete = true;
            dialog.error = None;
            app.agent_edit = Some(dialog);
        }
        Some(AgentEditAction::CancelDelete) => {
            // 取消删除 → 返回编辑步骤（不删除任何数据）。
            dialog.confirm_delete = false;
            dialog.error = None;
            app.agent_edit = Some(dialog);
        }
        Some(AgentEditAction::ConfirmDelete) => {
            app.agent_edit = Some(dialog);
            app.submit_agent_delete();
        }
        Some(AgentEditAction::PickAvatar) => {
            let agent_id = dialog.agent_id.clone();
            app.agent_edit = Some(dialog);
            app.pick_agent_avatar(&agent_id);
        }
        Some(AgentEditAction::Submit) => match agent_edit_payload(&dialog) {
            Ok((name, _avatar, _visibility)) => {
                dialog.name = name;
                dialog.error = None;
                app.agent_edit = Some(dialog);
                // 入队/在途状态/错误条由 app 统一处理（worker 事件回填）。
                app.submit_agent_edit();
            }
            Err(error) => {
                dialog.error = Some(error);
                app.agent_edit = Some(dialog);
            }
        },
        None => app.agent_edit = Some(dialog),
    }
}

/// 纯绘制入口（返回本帧动作；不访问 [`PodApp`]，便于无头单测）。
/// U-11：整页内容统一包在 contacts 840 居中内容列里（页头/错误/置顶我/滚动区同列）；
/// 会话列表/聊天消息区不调用本 helper。
#[allow(clippy::too_many_arguments)]
pub fn contacts_view(
    ui: &mut egui::Ui,
    theme: &ThemeTokens,
    agents: &[AgentSummary],
    self_row: Option<&ContactRow>,
    loading: bool,
    error: Option<&str>,
    demo_mode: bool,
    authenticated: bool,
    can_create: bool,
    manual_refresh_enabled: bool,
    group_rows: &[GroupContactRow],
) -> Option<ContactsAction> {
    crate::ui::centered_content_column(ui, theme.sizes.contacts_content_max_width, |ui| {
        contacts_view_column(
            ui,
            theme,
            agents,
            self_row,
            loading,
            error,
            demo_mode,
            authenticated,
            can_create,
            manual_refresh_enabled,
            group_rows,
        )
    })
}

/// contacts_view 的列内绘制体；所有横向可用宽都已等于 840 内容列（窄窗取 available）。
#[allow(clippy::too_many_arguments)]
fn contacts_view_column(
    ui: &mut egui::Ui,
    theme: &ThemeTokens,
    agents: &[AgentSummary],
    self_row: Option<&ContactRow>,
    loading: bool,
    error: Option<&str>,
    demo_mode: bool,
    authenticated: bool,
    can_create: bool,
    manual_refresh_enabled: bool,
    group_rows: &[GroupContactRow],
) -> Option<ContactsAction> {
    let colors = theme.colors;
    let sizes = theme.sizes;
    let mut action = None;

    ui.add_space(sizes.space_s);
    // rc3：标题栏不允许横向撑宽页面（rc2 306px 窄窗空态右侧被裁的根因：横向 `Extend`
    // 布局的长文字会把页面 Ui 的 max_rect 撑大，随后居中的空态按被撑宽的宽度排版 →
    // 右缘被面板裁掉）。布局改为：右侧操作按钮先占位，标题/说明只占剩余宽度并 `truncate`
    // （标题栏允许省略；空态文案必须完整换行，见下方 `Label::wrap()`）。
    ui.horizontal(|ui| {
        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
            if manual_refresh_enabled {
                let can_refresh = authenticated && !demo_mode;
                let label = if loading { "刷新中…" } else { "刷新" };
                let response = ui.add_enabled(
                    can_refresh && !loading,
                    buttons::button(theme, ButtonKind::Secondary, ButtonSize::Compact, label),
                );
                if response.clicked() {
                    action = Some(ContactsAction::Refresh);
                }
            }
            // 「＋ 新建 Agent」：标题栏常驻入口（未登录/演示模式置灰）。
            let create = ui.add_enabled(
                can_create && !loading,
                buttons::icon_button(
                    theme,
                    ButtonKind::Secondary,
                    ButtonSize::Compact,
                    "＋",
                    "新建 Agent",
                ),
            );
            if create.clicked() {
                action = Some(ContactsAction::Create);
            }
            create.on_hover_text("创建一个归当前账号所有的 agent（名字 1–32 字符）");
            // 标题 + 说明占按钮组左侧的剩余宽度；`truncate` 保证不会把页面撑宽。
            ui.with_layout(egui::Layout::left_to_right(egui::Align::Center), |ui| {
                ui.add(
                    egui::Label::new(
                        RichText::new("联系人")
                            .size(theme.font_heading())
                            .strong()
                            .color(colors.text),
                    )
                    .truncate(),
                );
                ui.add(
                    egui::Label::new(
                        RichText::new("管理自己的 agent 与群聊")
                            .size(theme.font_small())
                            .color(colors.muted),
                    )
                    .truncate(),
                );
            });
        });
    });
    ui.add_space(sizes.space_s);
    ui.separator();

    if let Some(error) = error {
        ui.add_space(sizes.space_m);
        egui::Frame::new()
            .fill(colors.panel)
            .corner_radius(sizes.radius_m as u8)
            .inner_margin(theme.margin(sizes.space_m, sizes.space_s))
            .show(ui, |ui| {
                ui.horizontal(|ui| {
                    ui.label(
                        RichText::new(error)
                            .size(theme.font_small())
                            .color(colors.danger),
                    );
                    if manual_refresh_enabled
                        && ui
                            .add(buttons::button(
                                theme,
                                ButtonKind::Secondary,
                                ButtonSize::Compact,
                                "重试",
                            ))
                            .clicked()
                    {
                        action = Some(ContactsAction::Refresh);
                    }
                });
            });
    }

    // 置顶「昵称（我）」：与联系人行同款 UI，无齿轮、无在线状态，整行打开资料页。
    if let Some(row) = self_row {
        let (row_response, _edit_clicked) = contact_row(ui, theme, row);
        if row_response.clicked() {
            action = Some(ContactsAction::OpenProfile);
        }
        // U-09：在我行下方原有间距中补 1px `colors.line` 细线（列内）、只画不改布局：
        // 线条位于原 8px+ScrollArea 内 8px 的 16px 间距中部，不新增高度/不抖动。
        paint_self_row_separator(ui, theme);
        ui.add_space(sizes.space_s);
    }

    let rows = contact_rows(agents);
    let my_agent_count = rows.len();
    let group_count = group_rows.len();
    let hidden_group_count = group_rows.iter().filter(|row| row.hidden).count();
    egui::ScrollArea::vertical()
        .id_salt("pod_contacts_scroll")
        .auto_shrink([false, false])
        .show(ui, |ui| {
            ui.add_space(sizes.space_s);
            // 一级分区 1：我的 agent（默认展开；标题+数量，整行 toggle；状态由 egui 内存保持）。
            let _ = crate::ui::collapsible::CollapsibleSection::new(
                "contacts_my_agents",
                "我的 agent",
                my_agent_count,
            )
            .default_open(true)
            .depth(0)
            .show(ui, theme, |ui| {
                ui.add_space(sizes.space_s);
                if rows.is_empty() {
                    // rc3：空态文案必须完整换行、不能被右侧裁掉（列宽 + Label::wrap 双保险）。
                    let wrap_width = empty_state_wrap_width(theme, ui.available_width());
                    ui.vertical_centered(|ui| {
                        ui.allocate_ui_with_layout(
                            egui::vec2(wrap_width, 0.0),
                            egui::Layout::top_down(egui::Align::Center),
                            |ui| {
                                ui.label(
                                    RichText::new("👤")
                                        .size(theme.icon_size())
                                        .color(colors.muted),
                                );
                                ui.add_space(sizes.space_m);
                                ui.add(
                                    egui::Label::new(
                                        RichText::new(empty_hint(demo_mode, authenticated))
                                            .size(theme.font_title())
                                            .color(colors.text),
                                    )
                                    .wrap(),
                                );
                                ui.add_space(sizes.space_xs);
                                ui.add(
                                    egui::Label::new(
                                        RichText::new(EMPTY_HINT_DETAIL)
                                            .size(theme.font_small())
                                            .color(colors.muted),
                                    )
                                    .wrap(),
                                );
                                // 空态主操作：直接开「新建 Agent」弹窗（demo/未登录置灰并说明原因）。
                                ui.add_space(sizes.space_m);
                                let create = ui.add_enabled(
                                    can_create,
                                    buttons::icon_button(
                                        theme,
                                        ButtonKind::Primary,
                                        ButtonSize::Regular,
                                        "＋",
                                        "新建 Agent",
                                    ),
                                );
                                if create.clicked() {
                                    action = Some(ContactsAction::Create);
                                }
                                if !can_create {
                                    ui.label(
                                        RichText::new(if demo_mode {
                                            "演示模式不能创建 agent（登录真实服务器后可用）"
                                        } else {
                                            "登录后才能创建 agent"
                                        })
                                        .size(theme.font_small())
                                        .color(colors.muted),
                                    );
                                }
                                if loading {
                                    ui.add_space(sizes.space_s);
                                    ui.label(
                                        RichText::new("正在加载 agent 列表…")
                                            .size(theme.font_small())
                                            .color(colors.accent),
                                    );
                                }
                            },
                        );
                    });
                } else {
                    for row in &rows {
                        let (row_response, edit_clicked) = contact_row(ui, theme, row);
                        if edit_clicked {
                            // 行尾 ⚙ 优先于「打开会话」（egui 顶层控件优先，这里再显式兜底）。
                            action = Some(ContactsAction::Edit(row.agent_id.clone()));
                        } else if row_response.clicked() {
                            action = Some(ContactsAction::Open(row.agent_id.clone()));
                        }
                    }
                    if loading {
                        ui.add_space(sizes.space_s);
                        ui.label(
                            RichText::new("正在刷新…")
                                .size(theme.font_small())
                                .color(colors.muted),
                        );
                    }
                }
            });

            ui.add_space(sizes.space_m);
            // 一级分区 2：群聊（含本机隐藏但活跃的群；点行=恢复显示并进入；齿轮=群聊信息）。
            let _ = crate::ui::collapsible::CollapsibleSection::new(
                "contacts_groups",
                "群聊",
                group_count,
            )
            .hidden_count(hidden_group_count)
            .default_open(true)
            .depth(0)
            .show(ui, theme, |ui| {
                ui.add_space(sizes.space_s);
                if group_rows.is_empty() {
                    ui.label(
                        RichText::new(EMPTY_GROUPS_HINT)
                            .size(theme.font_small())
                            .color(colors.muted),
                    );
                } else {
                    for group in group_rows {
                        let (row_response, gear_clicked) = group_contact_row(ui, theme, group);
                        if gear_clicked {
                            action = Some(ContactsAction::GroupInfo(group.view_id));
                        } else if row_response.clicked() {
                            action = Some(ContactsAction::OpenGroup(group.protocol_id.clone()));
                        }
                    }
                }
            });
            ui.add_space(sizes.space_l);
        });

    action
}

/// task-103：两处齿轮 hover tooltip 与 Accessibility 共用文案（去冒号后说明）。
fn agent_gear_hint(name: &str) -> String {
    format!("编辑「{name}」")
}

fn group_gear_hint(name: &str) -> String {
    format!("编辑群聊信息「{name}」")
}

/// 单行联系人（`desktop/01` §4.4 行组件：头像 + 主标题 + 副标题 + 右侧状态 + 悬停高亮）。
///
/// 返回 `(行响应, 是否点了行尾 ⚙「编辑」)`：编辑按钮优先于「打开会话」（1.0.0-rc3）。
fn contact_row(ui: &mut egui::Ui, theme: &ThemeTokens, row: &ContactRow) -> (egui::Response, bool) {
    let colors = theme.colors;
    let sizes = theme.sizes;
    // 整行是点击区（与 conversation_row 同口径）：标题/副标题文字不作为可选文本抢走点击。
    ui.style_mut().interaction.selectable_labels = false;
    let (rect, response) = ui.allocate_exact_size(
        egui::vec2(ui.available_width(), sizes.row_height_list),
        egui::Sense::click(),
    );
    if !ui.is_rect_visible(rect) {
        return (response, false);
    }
    // CUA/AccessKit：整行是打开该 agent 会话的按钮，用名字作为可访问名称。
    let info = egui::WidgetInfo::labeled(egui::Role::Button, ui.is_enabled(), row.name.as_str());
    response.widget_info(|| info.clone());
    if response.hovered() {
        ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
    }
    let focused = crate::ui::keyboard_focus_visible(&response);
    let surface = rect.shrink(sizes.space_xs / 2.0);
    let fill = if focused {
        colors.selected_bg
    } else if response.hovered() {
        colors.panel_alt
    } else {
        egui::Color32::TRANSPARENT
    };
    ui.painter()
        .rect_filled(surface, sizes.radius_m as u8, fill);
    if focused {
        crate::ui::paint_row_focus_ring(ui, surface, sizes.radius_m as u8, theme);
    }

    let inner = rect.shrink2(egui::vec2(sizes.space_s, sizes.space_xs / 2.0));
    let mut row_ui = ui.new_child(
        egui::UiBuilder::new()
            .max_rect(inner)
            .layout(egui::Layout::left_to_right(egui::Align::Center)),
    );

    // 头像：data URL 图片（圆形裁剪）优先；空/非 image/解码失败回退名字首字。
    let (avatar_rect, _) =
        row_ui.allocate_exact_size(egui::Vec2::splat(sizes.avatar_size), egui::Sense::hover());
    avatar::paint_avatar(
        &mut row_ui,
        theme,
        avatar_rect,
        &row.avatar,
        row.avatar_image.as_deref().unwrap_or(""),
    );
    row_ui.add_space(sizes.space_s);

    // 名字 + 副标题（超长省略，悬停全文）。U-06：副标题只留可见性；状态只在右侧出现一次。
    // 右侧预留按该行实际状态 label 量宽（含 ● 与 item spacing + ⚙），不截断。
    let status_width = row
        .status
        .map_or(0.0, |status| status_block_width(&row_ui, theme, status));
    let edit_width = sizes.control_button_height_compact + sizes.space_s;
    let reserved = if row.is_self {
        0.0
    } else {
        status_width + edit_width
    };
    let text_width = (inner.width() - sizes.avatar_size - sizes.space_s * 2.0 - reserved)
        .max(sizes.space_xl * 3.0);
    // 两行文本块按实际字体行高占位，交外层 Align::Center 做真正的垂直居中。
    let text_height = row_ui.ctx().fonts_mut(|fonts| {
        fonts.row_height(&egui::FontId::proportional(theme.font_body()))
            + fonts.row_height(&egui::FontId::proportional(theme.font_small()))
    });
    row_ui.allocate_ui_with_layout(
        egui::vec2(text_width, text_height),
        egui::Layout::top_down(egui::Align::Min),
        |ui| {
            ui.spacing_mut().item_spacing.y = 0.0;
            ui.add(
                egui::Label::new(
                    RichText::new(row.name.as_str())
                        .size(theme.font_body())
                        .color(colors.text),
                )
                .truncate(),
            );
            ui.add(
                egui::Label::new(
                    RichText::new(row.subtitle.as_str())
                        .size(theme.font_small())
                        .color(colors.muted),
                )
                .truncate(),
            );
        },
    );

    // 右侧：⚙ 编辑（行尾）+ 状态圆点 + 状态文字（状态不单靠颜色，`desktop/01` §9 ④）。
    // 仅自有 agent 行显示右侧控件；置顶的本人资料行无齿轮、无在线状态。
    let mut edit_clicked = false;
    if !row.is_self {
        row_ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
            // 行尾 ⚙「编辑」（1.0.0-rc3：改名/头像/可见性入口；点击优先于打开会话）。
            // task-103：hover/accessible 统一短文案「编辑「名字」」（删冒号后说明）。
            let edit_hint = agent_gear_hint(&row.name);
            let edit = ui
                .add(buttons::icon_only(
                    theme,
                    ButtonKind::Secondary,
                    ButtonSize::Compact,
                    "⚙",
                ))
                .on_hover_text(edit_hint.clone())
                .accessible_name(edit_hint);
            if edit.clicked() {
                edit_clicked = true;
            }
            if let Some(status) = row.status {
                let status_color = if status.is_online() {
                    colors.success
                } else if status == ContactStatus::Detached {
                    colors.danger
                } else {
                    colors.warning
                };
                ui.label(
                    RichText::new(status.label())
                        .size(theme.font_small())
                        .color(colors.muted),
                );
                ui.label(
                    RichText::new("●")
                        .size(theme.font_small())
                        .color(status_color),
                );
            }
        });
    }

    (response, edit_clicked)
}

/// U-07：群聊行可访问名称 = 群名 + 副标题；隐藏副标题里含操作提示，AccessKit/CUA 同步。
/// U-09：在我行下方原 16px 间距中部画 1px colors.line 细线；仅用 painter，不推进 cursor，
/// 因此不新增布局高度/间距（横向范围 = 当前 840 内容列全宽）。
fn paint_self_row_separator(ui: &egui::Ui, theme: &ThemeTokens) {
    let area = ui.available_rect_before_wrap();
    let line_y = area.top() + theme.sizes.space_s / 2.0;
    ui.painter().line_segment(
        [
            egui::pos2(area.left(), line_y),
            egui::pos2(area.right(), line_y),
        ],
        egui::Stroke::new(theme.sizes.line_width, theme.colors.line),
    );
}

fn group_contact_accessible_name(row: &GroupContactRow) -> String {
    format!("{}，{}", row.name, row.subtitle)
}

/// 群聊栏单行（群名 + 成员 n/maxMembers + 「已隐藏」标记 + 常驻齿轮）。
///
/// 与 [`contact_row`] 同款整行点击/悬停底：点击 → 打开群聊（隐藏群由 app 恢复显示）；
/// 齿轮优先 → 直达群聊信息页（导航留在联系人，返回即回本页）。
fn group_contact_row(
    ui: &mut egui::Ui,
    theme: &ThemeTokens,
    row: &GroupContactRow,
) -> (egui::Response, bool) {
    let colors = theme.colors;
    let sizes = theme.sizes;
    ui.style_mut().interaction.selectable_labels = false;
    let (rect, response) = ui.allocate_exact_size(
        egui::vec2(ui.available_width(), sizes.row_height_list),
        egui::Sense::click(),
    );
    if !ui.is_rect_visible(rect) {
        return (response, false);
    }
    // 行可访问名称含群名 + 副标题（隐藏时含「已隐藏，点击恢复并打开」），CUA 不只看可见标题。
    let accessible = group_contact_accessible_name(row);
    let info = egui::WidgetInfo::labeled(egui::Role::Button, ui.is_enabled(), accessible.as_str());
    response.widget_info(|| info.clone());
    if response.hovered() {
        ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
    }
    let focused = crate::ui::keyboard_focus_visible(&response);
    let surface = rect.shrink(sizes.space_xs / 2.0);
    let fill = if focused {
        colors.selected_bg
    } else if response.hovered() {
        colors.panel_alt
    } else {
        egui::Color32::TRANSPARENT
    };
    ui.painter()
        .rect_filled(surface, sizes.radius_m as u8, fill);
    if focused {
        crate::ui::paint_row_focus_ring(ui, surface, sizes.radius_m as u8, theme);
    }

    let inner = rect.shrink2(egui::vec2(sizes.space_s, sizes.space_xs / 2.0));
    let mut row_ui = ui.new_child(
        egui::UiBuilder::new()
            .max_rect(inner)
            .layout(egui::Layout::left_to_right(egui::Align::Center)),
    );
    let (avatar_rect, _) =
        row_ui.allocate_exact_size(egui::Vec2::splat(sizes.avatar_size), egui::Sense::hover());
    avatar::paint_avatar(&mut row_ui, theme, avatar_rect, &row.avatar, "");
    row_ui.add_space(sizes.space_s);

    // 右侧固定预留齿轮宽（无在线状态文案；齿轮常驻）。
    let gear_width = theme.font_small() * 2.0 + sizes.space_s;
    let text_width = (inner.width() - sizes.avatar_size - sizes.space_s * 2.0 - gear_width)
        .max(sizes.space_xl * 3.0);
    let text_height = row_ui.ctx().fonts_mut(|fonts| {
        fonts.row_height(&egui::FontId::proportional(theme.font_body()))
            + fonts.row_height(&egui::FontId::proportional(theme.font_small()))
    });
    row_ui.allocate_ui_with_layout(
        egui::vec2(text_width, text_height),
        egui::Layout::top_down(egui::Align::Min),
        |ui| {
            ui.spacing_mut().item_spacing.y = 0.0;
            ui.add(
                egui::Label::new(
                    RichText::new(row.name.as_str())
                        .size(theme.font_body())
                        .color(if row.hidden {
                            colors.muted
                        } else {
                            colors.text
                        }),
                )
                .truncate(),
            );
            ui.add(
                egui::Label::new(
                    RichText::new(row.subtitle.as_str())
                        .size(theme.font_small())
                        .color(colors.muted),
                )
                .truncate(),
            );
        },
    );

    let mut gear_clicked = false;
    row_ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
        // task-103：hover/accessible 统一「编辑群聊信息「名字」」。
        let gear_hint = group_gear_hint(&row.name);
        let gear = ui
            .add(buttons::icon_only(
                theme,
                ButtonKind::Secondary,
                ButtonSize::Compact,
                "⚙",
            ))
            .on_hover_text(gear_hint.clone())
            .accessible_name(gear_hint);
        if gear.clicked() {
            gear_clicked = true;
        }
    });

    (response, gear_clicked)
}

/// U-06：右侧状态块的实际宽度 = `ContactStatus::label()` 全文宽 + item spacing + `●` 宽。
/// 不用固定 9em 预留；最长“已接入 · 桥接离线”/“未接入桥接”都完整显示、不省略。
fn status_block_width(ui: &egui::Ui, theme: &ThemeTokens, status: ContactStatus) -> f32 {
    let font = egui::FontId::proportional(theme.font_small());
    let label_width = ui
        .painter()
        .layout_no_wrap(status.label().to_owned(), font.clone(), theme.colors.muted)
        .size()
        .x;
    let dot_width = ui
        .painter()
        .layout_no_wrap("●".to_owned(), font, theme.colors.muted)
        .size()
        .x;
    label_width + ui.spacing().item_spacing.x + dot_width
}
