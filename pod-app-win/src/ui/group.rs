//! 群聊一期 UI：发起群聊对话框、群聊信息页、成员移除确认、解散确认。
//!
//! 单一事实源：群成员/角色/设置全部来自 `Conversation.members` / `Conversation.settings`
//! （`demo::Conversation` 是 `view::conversation` 的只读投影）；本模块不保存第二份成员/设置，
//! 不按 agent visibility 过滤或做权限判定（服务端才是权威）。

use std::collections::HashSet;

use eframe::egui::{self, RichText, Sense};
use pod_core::protocol::types::{ConversationMember, MemberKind, MemberRole};
use pod_core::runtime::AgentSummary;

use crate::app::PodApp;
use crate::demo::{Conversation, ConversationId};
use crate::theme::ThemeTokens;
use crate::ui::avatar;
use crate::ui::buttons::{self, ButtonKind, ButtonSize};
use crate::ui::dialog::{ActionStyle, ModalFrame, error_label};

/// 群名提示上限（契约 v1 1–40 码点）；只作为轻量输入提示，最终由服务端校验。
pub const GROUP_NAME_MAX_CHARS: usize = 40;

/// QR：发起群聊弹窗状态（`None` = 未打开）。
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct GroupCreateDialog {
    /// 群名草稿。
    pub name: String,
    /// 已勾选的自有 agent id（按勾选顺序，提交前去重）。
    pub selected_agents: Vec<String>,
    /// 创建请求在途（关闭/取消禁用，等 `GroupActionDone/Failed` 回填）。
    pub submitting: bool,
    /// 弹窗错误（本地非空提示或服务端错误码/文案）。
    pub error: Option<String>,
}

impl GroupCreateDialog {
    /// 新建空白弹窗。
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// 是否已勾选该 agent。
    #[must_use]
    pub fn is_selected(&self, agent_id: &str) -> bool {
        self.selected_agents.iter().any(|id| id == agent_id)
    }

    /// 勾选/取消一个自有 agent。
    pub fn toggle_agent(&mut self, agent_id: &str) {
        if let Some(index) = self.selected_agents.iter().position(|id| id == agent_id) {
            self.selected_agents.remove(index);
        } else {
            self.selected_agents.push(agent_id.to_owned());
        }
        self.error = None;
    }
}

/// 发起群聊提交内容（轻量：仅 trim 非空、去重；长度/归属/人数/开关都交服务端权威校验）。
pub fn group_create_payload(dialog: &GroupCreateDialog) -> Result<(String, Vec<String>), String> {
    let name = dialog.name.trim();
    if name.is_empty() {
        return Err("请输入群名".to_owned());
    }
    let mut agent_ids: Vec<String> = Vec::new();
    for id in &dialog.selected_agents {
        if !id.trim().is_empty() && !agent_ids.iter().any(|existing| existing == id) {
            agent_ids.push(id.clone());
        }
    }
    Ok((name.to_owned(), agent_ids))
}

/// 自有 agent 视图输入（群聊创建/群聊信息页共用）。
#[derive(Clone, Copy, Debug, Default)]
pub struct GroupAgentsView<'a> {
    /// 当前已加载的自有 agent 列表。
    pub agents: &'a [AgentSummary],
    /// 自有 agent 列表加载中。
    pub loading: bool,
    /// 自有 agent 列表错误。
    pub error: Option<&'a str>,
}

/// 发起群聊弹窗本帧动作。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum GroupCreateAction {
    Submit,
    Cancel,
    /// 重试加载自有 agent 列表。
    RetryAgents,
}

/// 绘制「发起群聊」弹窗（群名 + 自己 agents 多选）。
pub fn group_create_dialog(
    ctx: &egui::Context,
    theme: &ThemeTokens,
    dialog: &mut GroupCreateDialog,
    agents_view: GroupAgentsView<'_>,
) -> Option<GroupCreateAction> {
    let colors = theme.colors;
    let sizes = theme.sizes;
    let mut action = None;
    let submitting = dialog.submitting;
    let name_ready = !dialog.name.trim().is_empty();
    let outcome = ModalFrame::new("pod_group_create_modal", "发起群聊")
        .confirm_label(if submitting {
            "创建中…"
        } else {
            "创建群聊"
        })
        .confirm_style(ActionStyle::Accent)
        .confirm_enabled(!submitting && name_ready)
        .cancel_enabled(!submitting)
        .show(ctx, theme, |ui, _controls| {
            ui.label(
                RichText::new("群主是你本人；可邀请自己的 agent 入群（可多选）。")
                    .size(theme.font_small())
                    .color(colors.muted),
            );
            ui.add_space(sizes.space_m);
            ui.label(
                RichText::new("群名")
                    .size(theme.font_small())
                    .color(colors.text),
            );
            let name_response = ui.add_enabled(
                !submitting,
                egui::TextEdit::singleline(&mut dialog.name)
                    .hint_text("输入群名（1–40 个字符）")
                    .desired_width(f32::INFINITY),
            );
            let _ = crate::a11y::name_text_input(name_response, "群名");
            if let Some(error) = &dialog.error {
                error_label(ui, theme, error.as_str());
            }
            let count = dialog.name.trim().chars().count();
            // U-16：0/40 只是「尚未输入」，用 muted；仅超上限才 warning（警示不再误报）。
            let count_color = if count > GROUP_NAME_MAX_CHARS {
                colors.warning
            } else {
                colors.muted
            };
            ui.label(
                RichText::new(format!(
                    "{count}/{GROUP_NAME_MAX_CHARS} 个字符（由服务端最终校验）"
                ))
                .size(theme.font_small())
                .color(count_color),
            );
            ui.add_space(sizes.space_m);
            ui.label(
                RichText::new("选择自己的 agent（可多选）")
                    .size(theme.font_small())
                    .color(colors.text),
            );
            if agents_view.loading && agents_view.agents.is_empty() {
                ui.label(
                    RichText::new("正在加载自己的 agent…")
                        .size(theme.font_small())
                        .color(colors.muted),
                );
            }
            if let Some(error) = agents_view.error {
                error_label(ui, theme, error);
                if ui
                    .add_enabled(
                        !submitting,
                        buttons::button(theme, ButtonKind::Secondary, ButtonSize::Compact, "重试"),
                    )
                    .clicked()
                {
                    action = Some(GroupCreateAction::RetryAgents);
                }
            }
            if agents_view.agents.is_empty() && !agents_view.loading && agents_view.error.is_none()
            {
                ui.label(
                    RichText::new("还没有自己的 agent；仍可创建只有自己的群聊。")
                        .size(theme.font_small())
                        .color(colors.muted),
                );
            }
            if !agents_view.agents.is_empty() {
                egui::ScrollArea::vertical()
                    .id_salt("pod_group_create_agents_scroll")
                    .max_height(sizes.space_xl * 7.0)
                    .show(ui, |ui| {
                        for agent in agents_view.agents {
                            let mut checked = dialog.is_selected(&agent.agent_id);
                            let checkbox = ui.add_enabled(
                                !submitting,
                                egui::Checkbox::new(&mut checked, agent.name.as_str()),
                            );
                            if checkbox.changed() {
                                dialog.toggle_agent(&agent.agent_id);
                            }
                        }
                    });
            }
            if submitting {
                ui.spinner();
            }
        });
    if outcome.buttons.confirm_clicked() {
        action = Some(GroupCreateAction::Submit);
    }
    if outcome.buttons.cancel_clicked() || (outcome.closed && !submitting) {
        action = Some(GroupCreateAction::Cancel);
    }
    action
}

/// 「发起群聊」弹窗的 PodApp 包装（绘制后把本帧动作应用到 app）。
pub fn group_create_modal(ctx: &egui::Context, app: &mut PodApp) {
    let Some(mut dialog) = app.group_create.take() else {
        return;
    };
    let theme = app.theme.clone();
    let action = group_create_dialog(
        ctx,
        &theme,
        &mut dialog,
        GroupAgentsView {
            agents: &app.agents,
            loading: app.agents_loading,
            error: app.agents_error.as_deref(),
        },
    );
    app.group_create = Some(dialog);
    match action {
        Some(GroupCreateAction::Submit) => app.submit_group_create(),
        Some(GroupCreateAction::Cancel) => app.close_group_create(),
        Some(GroupCreateAction::RetryAgents) => app.refresh_agents(app.frame_time),
        None => {}
    }
}

/// 群聊信息页状态（独立子页；`None` = 不在页内）。
///
/// 只保存输入草稿 + 在途/错误；群名、成员、设置始终从 `Conversation` 的单一事实源读取。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct GroupInfoPage {
    /// 群聊视图 id。
    pub view_id: ConversationId,
    /// 群名草稿。
    pub name_draft: String,
    /// 打开时/最近同步的群名（判断草稿是否已改 / 同步本机改名）。
    pub base_title: String,
    /// 任一管理操作在途（操作期间禁用本页动作，等 worker 回执）。
    pub submitting: bool,
    /// 页内错误条（服务端错误码/文案）。
    pub error: Option<String>,
}

impl GroupInfoPage {
    /// 打开群聊信息页。
    #[must_use]
    pub fn new(view_id: ConversationId, title: &str) -> Self {
        Self {
            view_id,
            name_draft: title.to_owned(),
            base_title: title.to_owned(),
            submitting: false,
            error: None,
        }
    }

    /// 用最新快照群名同步草稿（未编辑时跟随；已编辑则保留草稿）。
    pub fn sync_title(&mut self, title: &str) {
        if self.name_draft == self.base_title || self.name_draft.trim() == title.trim() {
            self.name_draft = title.to_owned();
        }
        self.base_title = title.to_owned();
    }
}

/// 解散确认弹窗的待确认群聊快照。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct GroupDissolveConfirm {
    /// 视图 id。
    pub view_id: ConversationId,
    /// 协议群聊 id（`g{n}`）。
    pub group_id: String,
    /// 确认文案中的群名（打开确认时的快照）。
    pub title: String,
}

/// 移除群成员的待确认快照（普通 DangerConfirm；确认前不 enqueue）。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct GroupRemoveMemberConfirm {
    /// 群聊信息页视图 id。
    pub view_id: ConversationId,
    /// 协议群聊 id（`g{n}`）。
    pub group_id: String,
    /// 要移除的自有 agent id。
    pub agent_id: String,
    /// 确认文案里的成员显示名（打开确认时的快照）。
    pub member_name: String,
    /// 确认文案里的群名（打开确认时的快照）。
    pub group_title: String,
}

/// 群聊信息页本帧动作。
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum GroupInfoAction {
    Back,
    SaveName,
    SetAgentInvite(bool),
    InviteAgent(String),
    /// 只请求确认；确认由 [group_remove_member_modal] → app.confirm_group_remove_agent 触发。
    RequestRemoveAgent(String),
    RequestDissolve,
    RetryAgents,
}

/// 从 `Conversation.members` 找 owner account 的 `accountId`（不依赖 createdBy/标题/id）。
#[must_use]
pub fn group_owner_account_id(conversation: &Conversation) -> Option<&str> {
    conversation
        .members
        .iter()
        .find(|member| member.kind == MemberKind::Account && member.role == MemberRole::Owner)
        .map(|member| member.id.as_str())
}

/// 当前账号在群成员中的角色（由 members 推导；None = 不在成员中）。
#[must_use]
pub fn group_my_role(conversation: &Conversation, account_id: &str) -> Option<MemberRole> {
    conversation
        .members
        .iter()
        .find(|member| member.kind == MemberKind::Account && member.id == account_id)
        .map(|member| member.role.clone())
}

/// 当前账号是否为 owner（仅 members 推导；权限最终仍由服务端判定）。
#[must_use]
pub fn group_is_owner(conversation: &Conversation, account_id: &str) -> bool {
    group_owner_account_id(conversation) == Some(account_id)
}

/// 群成员数（活跃 account + agent 全部在 Conversation.members）。
#[must_use]
pub fn group_member_count(conversation: &Conversation) -> usize {
    conversation.members.len()
}

/// 群级 maxMembers（来自 Conversation.settings；未配置时 None）。
#[must_use]
pub fn group_max_members(conversation: &Conversation) -> Option<i64> {
    conversation
        .settings
        .as_ref()
        .map(|settings| settings.max_members)
}

/// 群设置里的 agent 邀请开关（来自 Conversation.settings；缺失时 None）。
#[must_use]
pub fn group_agent_invite_enabled(conversation: &Conversation) -> Option<bool> {
    conversation
        .settings
        .as_ref()
        .map(|settings| settings.agent_invite_enabled)
}

/// 未入群的自有 agent（只按 Conversation.members 过滤；不用 visibility / 桥接状态）。
#[must_use]
pub fn group_invite_candidates<'a>(
    conversation: &Conversation,
    agents: &'a [AgentSummary],
) -> Vec<&'a AgentSummary> {
    let existing: HashSet<&str> = conversation
        .members
        .iter()
        .filter(|member| member.kind == MemberKind::Agent)
        .map(|member| member.id.as_str())
        .collect();
    agents
        .iter()
        .filter(|agent| !existing.contains(agent.agent_id.as_str()))
        .collect()
}

/// 群成员展示名：display_name 优先，空则 Account→「账号成员」/Agent→「Agent」。
/// 群聊信息页与移除确认 app 快照共用同一口径。
pub(crate) fn group_member_display_name(member: &ConversationMember) -> String {
    let name = member.display_name.trim();
    if !name.is_empty() {
        name.to_owned()
    } else if member.kind == MemberKind::Account {
        "账号成员".to_owned()
    } else {
        "Agent".to_owned()
    }
}

/// U-05：群聊信息页的 section 标题统一样式（font_title strong, text）。
fn group_info_section_title(ui: &mut egui::Ui, theme: &ThemeTokens, text: &str) {
    ui.label(
        RichText::new(text)
            .size(theme.font_title())
            .strong()
            .color(theme.colors.text),
    );
}

/// U-05：群聊信息页的字段标签统一样式（font_small muted）。
fn group_info_field_label(ui: &mut egui::Ui, theme: &ThemeTokens, text: &str) {
    ui.label(
        RichText::new(text)
            .size(theme.font_small())
            .color(theme.colors.muted),
    );
}

/// 群聊信息页无头可测的纯绘制入口（不访问 PodApp / worker）。
/// U-11 / task-106：ScrollArea 占满页面可用宽度（滚动条贴页面右缘，不贴 720 列）；
/// scroll content 内再 `centered_content_column(720)` 居中并限制内容列（>720 居中、窄窗用
/// available）。task-103/105 布局（返回/标题、成员刷新/管理成员、邀请 section、设置）不变。
pub fn group_info_view(
    ui: &mut egui::Ui,
    theme: &ThemeTokens,
    conversation: &Conversation,
    my_account_id: &str,
    agents_view: GroupAgentsView<'_>,
    page: &mut GroupInfoPage,
) -> Option<GroupInfoAction> {
    let mut action = None;
    egui::ScrollArea::vertical()
        .id_salt("pod_group_info_scroll")
        .auto_shrink([false, false])
        .show(ui, |ui| {
            action = crate::ui::centered_content_column(
                ui,
                theme.sizes.group_info_content_max_width,
                |ui| {
                    group_info_view_column(
                        ui,
                        theme,
                        conversation,
                        my_account_id,
                        agents_view,
                        page,
                    )
                },
            );
        });
    action
}

/// group_info_view 的列内绘制体；外层已把 ScrollArea 提到全页宽，本函数在 scroll content 的
/// 720 内容列内绘制（`ui.available_width()` 即列宽，窄窗取 available），不持有滚动容器。
fn group_info_view_column(
    ui: &mut egui::Ui,
    theme: &ThemeTokens,
    conversation: &Conversation,
    my_account_id: &str,
    agents_view: GroupAgentsView<'_>,
    page: &mut GroupInfoPage,
) -> Option<GroupInfoAction> {
    let colors = theme.colors;
    let sizes = theme.sizes;
    page.sync_title(&conversation.title);
    let mut action = None;
    ui.add_space(sizes.space_s);

    // task-103：像用户资料页（profile.rs）——返回按钮单独一行，标题在下方。
    if ui
        .add(buttons::button(
            theme,
            ButtonKind::Secondary,
            ButtonSize::Compact,
            "← 返回",
        ))
        .clicked()
    {
        action = Some(GroupInfoAction::Back);
    }
    ui.add_space(sizes.space_s);
    ui.label(
        RichText::new("群聊信息")
            .size(theme.font_heading())
            .strong()
            .color(colors.text),
    );
    ui.add_space(sizes.space_m);

    let is_owner = group_is_owner(conversation, my_account_id);
    let my_role = group_my_role(conversation, my_account_id);
    let role_text = match my_role {
        Some(MemberRole::Owner) => "群主",
        Some(MemberRole::Admin) => "管理员",
        Some(MemberRole::Member) => "成员",
        _ => "未知",
    };
    ui.label(
        RichText::new(format!("我的角色：{role_text}"))
            .size(theme.font_small())
            .color(colors.muted),
    );

    // 群名：owner 可改；非 owner 纯展示。U-05：字段标签统一 font_small muted；
    // owner 输入框占满内容列宽，计数/保存放到输入框下方。
    ui.add_space(sizes.space_m);
    group_info_field_label(ui, theme, "群名");
    if is_owner {
        let response = ui.add_enabled(
            !page.submitting,
            egui::TextEdit::singleline(&mut page.name_draft)
                .hint_text("输入群名（1–40 个字符）")
                .desired_width(f32::INFINITY),
        );
        let response = crate::a11y::name_text_input(response, "群名");
        if response.changed() {
            page.error = None;
        }
        let count = page.name_draft.trim().chars().count();
        ui.horizontal(|ui| {
            ui.label(
                RichText::new(format!("{count}/{GROUP_NAME_MAX_CHARS}"))
                    .size(theme.font_small())
                    .color(if count > GROUP_NAME_MAX_CHARS {
                        colors.warning
                    } else {
                        colors.muted
                    }),
            );
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                // 保存群名只在提交中禁用；空名/未改由 submit_group_rename 的守卫给提示。
                if ui
                    .add_enabled(
                        !page.submitting,
                        buttons::button(
                            theme,
                            ButtonKind::Primary,
                            ButtonSize::Compact,
                            "保存群名",
                        ),
                    )
                    .clicked()
                {
                    action = Some(GroupInfoAction::SaveName);
                }
            });
        });
    } else {
        ui.label(
            RichText::new(conversation.title.as_str())
                .size(theme.font_body())
                .color(colors.text),
        );
    }
    if page.name_draft.trim().chars().count() > GROUP_NAME_MAX_CHARS {
        ui.label(
            RichText::new("群名超过 40 个字符时由服务端拒绝。")
                .size(theme.font_small())
                .color(colors.warning),
        );
    }
    if let Some(error) = &page.error {
        error_label(ui, theme, error.as_str());
    }
    if page.submitting {
        ui.spinner();
    }

    // task-103 成员区：成员 n/max 后紧邻「刷新」（仅 owner；RetryAgents 不变）；
    // 最右原刷新位改「管理成员」（原“邀请我的 agent”改名+移位，仍仅 owner 的标签）；
    // 设置区只留 agentInviteEnabled 开关。
    ui.add_space(sizes.space_m);
    let count = group_member_count(conversation);
    let count_line = match group_max_members(conversation) {
        Some(max) if max > 0 => format!("成员 {count}/{max}"),
        _ => format!("成员 {count}"),
    };
    let settings_present = conversation.settings.is_some();
    let mut invite_enabled = group_agent_invite_enabled(conversation).unwrap_or(false);
    ui.horizontal(|ui| {
        group_info_section_title(ui, theme, count_line.as_str());
        if is_owner {
            if ui
                .add_enabled(
                    !page.submitting,
                    buttons::button(theme, ButtonKind::Secondary, ButtonSize::Compact, "刷新"),
                )
                .clicked()
            {
                action = Some(GroupInfoAction::RetryAgents);
            }
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                ui.label(
                    RichText::new("管理成员")
                        .size(theme.font_body())
                        .color(colors.text),
                );
            });
        }
    });
    ui.add_space(sizes.space_s);

    if conversation.members.is_empty() {
        ui.label(
            RichText::new("暂无成员信息")
                .size(theme.font_small())
                .color(colors.muted),
        );
    }
    for member in &conversation.members {
        let name = group_member_display_name(member);
        ui.horizontal(|ui| {
            let (rect, _) =
                ui.allocate_exact_size(egui::Vec2::splat(sizes.avatar_size), Sense::hover());
            avatar::paint_avatar(
                ui,
                theme,
                rect,
                &avatar::initial(&name),
                member.avatar.as_str(),
            );
            ui.add_space(sizes.space_s);
            ui.label(
                RichText::new(name.as_str())
                    .size(theme.font_body())
                    .color(colors.text),
            );
            if member.role == MemberRole::Owner {
                ui.label(
                    RichText::new("群主")
                        .size(theme.font_small())
                        .color(colors.accent),
                );
            }
            if member.kind == MemberKind::Account && member.id == my_account_id {
                ui.label(
                    RichText::new("（我）")
                        .size(theme.font_small())
                        .color(colors.muted),
                );
            }
            if member.kind == MemberKind::Agent && is_owner {
                // U-04：操作列固定右对齐（名字/角色占余宽）；入口改 Danger，点击只打开确认。
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    let remove = ui.add_enabled(
                        !page.submitting,
                        buttons::button(theme, ButtonKind::Danger, ButtonSize::Compact, "移除"),
                    );
                    let remove = remove.accessible_name(format!("移除 {}", name));
                    if remove.clicked() {
                        action = Some(GroupInfoAction::RequestRemoveAgent(member.id.clone()));
                    }
                });
            }
        });
    }

    if is_owner {
        // task-105：按 Android 对齐——成员列表之后、群聊设置之前是独立的
        // 「邀请我的 agent」section（成员标题行右侧仍为「管理成员」标签）。
        // 候选/加载/错误/空态/邀请动作沿用原实现，仅重新分组。
        ui.add_space(sizes.space_m);
        group_info_section_title(ui, theme, "邀请我的 agent");
        ui.label(
            RichText::new("仅列出尚未入群的自己的 agent")
                .size(theme.font_small())
                .color(colors.muted),
        );
        ui.add_space(sizes.space_s);
        if let Some(error) = agents_view.error {
            error_label(ui, theme, error);
        }
        if agents_view.loading && agents_view.agents.is_empty() {
            ui.label(
                RichText::new("正在加载自己的 agent…")
                    .size(theme.font_small())
                    .color(colors.muted),
            );
        }
        let candidates = group_invite_candidates(conversation, agents_view.agents);
        if candidates.is_empty() {
            let text = if agents_view.agents.is_empty() {
                "还没有自己的 agent。"
            } else {
                "所有自己的 agent 都已在群聊中。"
            };
            ui.label(
                RichText::new(text)
                    .size(theme.font_small())
                    .color(colors.muted),
            );
        }
        for agent in candidates {
            ui.horizontal(|ui| {
                ui.label(
                    RichText::new(agent.name.as_str())
                        .size(theme.font_body())
                        .color(colors.text),
                );
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    let can_invite = invite_enabled && settings_present && !page.submitting;
                    let invite = ui.add_enabled(
                        can_invite,
                        buttons::button(theme, ButtonKind::Secondary, ButtonSize::Compact, "邀请"),
                    );
                    let invite = invite
                        .on_hover_text(if invite_enabled {
                            format!("邀请 {} 入群", agent.name)
                        } else {
                            "群主已关闭 agent 邀请".to_owned()
                        })
                        .accessible_name(format!("邀请 {}", agent.name));
                    if invite.clicked() {
                        action = Some(GroupInfoAction::InviteAgent(agent.agent_id.clone()));
                    }
                });
            });
        }

        ui.add_space(sizes.space_l);
        ui.separator();
        ui.add_space(sizes.space_m);
        group_info_section_title(ui, theme, "群聊设置");
        let checkbox = ui.add_enabled(
            !page.submitting && settings_present,
            egui::Checkbox::new(&mut invite_enabled, "允许邀请 agent 入群"),
        );
        if checkbox.changed() {
            action = Some(GroupInfoAction::SetAgentInvite(invite_enabled));
        }
        if !settings_present {
            ui.label(
                RichText::new("群设置暂不可用，无法修改 agent 邀请开关。")
                    .size(theme.font_small())
                    .color(colors.warning),
            );
        } else if invite_enabled {
            ui.label(
                RichText::new("已开启：群主可以邀请自己的 agent 入群。")
                    .size(theme.font_small())
                    .color(colors.muted),
            );
        } else {
            ui.label(
                RichText::new("已关闭：当前不能邀请 agent 入群。")
                    .size(theme.font_small())
                    .color(colors.muted),
            );
        }

        ui.add_space(sizes.space_l);
        ui.separator();
        ui.add_space(sizes.space_m);
        if ui
            .add_enabled(
                !page.submitting,
                buttons::button(theme, ButtonKind::Danger, ButtonSize::Regular, "解散群聊…"),
            )
            .clicked()
        {
            action = Some(GroupInfoAction::RequestDissolve);
        }
        ui.label(
            RichText::new("解散群聊不可恢复。")
                .size(theme.font_small())
                .color(colors.muted),
        );
    } else {
        ui.add_space(sizes.space_l);
        ui.label(
            RichText::new("只有群主可以修改群名、成员和设置。")
                .size(theme.font_small())
                .color(colors.muted),
        );
    }
    ui.add_space(sizes.space_l);
    action
}

/// 群聊信息页的 PodApp 包装：从 app 取页面状态，绘制后应用动作并写回。
pub fn group_info_page(ui: &mut egui::Ui, app: &mut PodApp) {
    let theme = app.theme.clone();
    let Some(mut page) = app.group_info_page.take() else {
        return;
    };
    let Some(conversation) = app
        .conversations
        .iter()
        .find(|conversation| conversation.id == page.view_id)
        .or_else(|| {
            app.contact_groups
                .iter()
                .find(|snapshot| snapshot.view_id == page.view_id)
                .map(|snapshot| &snapshot.view)
        })
        .cloned()
    else {
        app.group_info_page = None;
        return;
    };
    let my_account_id = app
        .auth
        .as_ref()
        .map_or_else(String::new, |auth| auth.account_id.clone());
    let action = group_info_view(
        ui,
        &theme,
        &conversation,
        &my_account_id,
        GroupAgentsView {
            agents: &app.agents,
            loading: app.agents_loading,
            error: app.agents_error.as_deref(),
        },
        &mut page,
    );
    let view_id = page.view_id;
    if action == Some(GroupInfoAction::Back) {
        app.group_info_page = None;
        return;
    }
    app.group_info_page = Some(page);
    match action {
        Some(GroupInfoAction::RetryAgents) => app.refresh_agents(app.frame_time),
        Some(GroupInfoAction::RequestDissolve) => app.request_group_dissolve(view_id),
        Some(GroupInfoAction::SaveName) => app.submit_group_rename(view_id),
        Some(GroupInfoAction::SetAgentInvite(enabled)) => {
            app.submit_group_agent_invite(view_id, enabled);
        }
        Some(GroupInfoAction::InviteAgent(agent_id)) => {
            app.submit_group_add_agent(view_id, &agent_id);
        }
        Some(GroupInfoAction::RequestRemoveAgent(agent_id)) => {
            app.request_group_remove_agent(view_id, &agent_id);
        }
        Some(GroupInfoAction::Back) | None => {}
    }
}
/// 「解散群聊？」普通二次确认弹窗。
pub fn group_dissolve_modal(ctx: &egui::Context, app: &mut PodApp) {
    let Some(confirm) = app.group_dissolve_confirm.clone() else {
        return;
    };
    let theme = app.theme.clone();
    let outcome = ModalFrame::new("pod_group_dissolve_modal", "解散群聊？")
        .danger_title()
        .confirm_label("解散群聊")
        .confirm_style(ActionStyle::Danger)
        .footer_note("解散后群聊将于所有设备消失，不可恢复；历史消息接口返回不存在。")
        .show(ctx, &theme, |ui, _controls| {
            ui.label(
                RichText::new(format!("确定解散群聊「{}」？", confirm.title))
                    .size(theme.font_body())
                    .color(theme.colors.text),
            );
        });
    if outcome.buttons.confirm_clicked() {
        app.confirm_group_dissolve();
    } else if outcome.buttons.cancel_clicked() || outcome.closed {
        app.group_dissolve_confirm = None;
    }
}

/// 移除成员普通 DangerConfirm 的纯结果（无 PodApp 依赖，供无头测试）。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum GroupRemoveChoice {
    Confirm,
    Cancel,
}

/// 移除成员普通 DangerConfirm 的绘制件：确认/取消/关闭 = 纯结果，由 wrapper 应用。
fn group_remove_member_confirm_dialog(
    ctx: &egui::Context,
    theme: &ThemeTokens,
    confirm: &GroupRemoveMemberConfirm,
) -> Option<GroupRemoveChoice> {
    let outcome = ModalFrame::new("pod_group_remove_member_modal", "移除成员？")
        .danger_title()
        .confirm_label("移除成员")
        .confirm_style(ActionStyle::Danger)
        .footer_note("移除后不会删除其历史消息；之后可以再次邀请该 agent 入群。")
        .show(ctx, theme, |ui, _controls| {
            ui.label(
                RichText::new(format!(
                    "确定将「{}」从群聊「{}」中移除？",
                    confirm.member_name, confirm.group_title
                ))
                .size(theme.font_body())
                .color(theme.colors.text),
            );
        });
    if outcome.buttons.confirm_clicked() {
        Some(GroupRemoveChoice::Confirm)
    } else if outcome.buttons.cancel_clicked() || outcome.closed {
        Some(GroupRemoveChoice::Cancel)
    } else {
        None
    }
}

/// 「移除成员？」普通二次确认弹窗（DangerConfirm；确认前不入队 RemoveGroupMember）。
pub fn group_remove_member_modal(ctx: &egui::Context, app: &mut PodApp) {
    let Some(confirm) = app.group_remove_confirm.clone() else {
        return;
    };
    let theme = app.theme.clone();
    match group_remove_member_confirm_dialog(ctx, &theme, &confirm) {
        Some(GroupRemoveChoice::Confirm) => app.confirm_group_remove_agent(),
        Some(GroupRemoveChoice::Cancel) => app.group_remove_confirm = None,
        None => {}
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn member(
        kind: MemberKind,
        id: &str,
        role: MemberRole,
        name: &str,
        joined_at: i64,
    ) -> ConversationMember {
        ConversationMember {
            kind,
            id: id.to_owned(),
            role,
            display_name: name.to_owned(),
            avatar: String::new(),
            joined_at,
        }
    }

    fn group() -> Conversation {
        Conversation {
            id: crate::view::view_id("g1"),
            title: "三人小组".to_owned(),
            last_message: String::new(),
            unread: 0,
            updated_at: String::new(),
            avatar: "三".to_owned(),
            messages: Vec::new(),
            kind: crate::demo::ConversationKind::Group,
            members: vec![
                member(
                    MemberKind::Account,
                    "acc0000000001",
                    MemberRole::Owner,
                    "阿岚",
                    1,
                ),
                member(MemberKind::Agent, "a1", MemberRole::Member, "助手一", 2),
            ],
            settings: Some(pod_core::net::GroupSettings {
                user_invite_policy: "owner_only".to_owned(),
                agent_invite_enabled: false,
                max_members: 50,
            }),
            sort_at_ms: 0,
            pinned_at: None,
            muted: false,
        }
    }

    #[test]
    fn owner_and_my_role_are_derived_only_from_members() {
        let mut group = group();
        assert_eq!(group_owner_account_id(&group), Some("acc0000000001"));
        assert_eq!(
            group_my_role(&group, "acc0000000001"),
            Some(MemberRole::Owner)
        );
        assert!(group_is_owner(&group, "acc0000000001"));
        assert_eq!(group_member_count(&group), 2);
        assert_eq!(group_max_members(&group), Some(50));
        assert_eq!(group_agent_invite_enabled(&group), Some(false));
        // 标题 / id 前缀不改 owner：owner role 改成 member 后非 owner。
        group.members[0].role = MemberRole::Member;
        assert_eq!(group_owner_account_id(&group), None);
        assert!(!group_is_owner(&group, "acc0000000001"));
        assert_eq!(
            group_my_role(&group, "acc0000000001"),
            Some(MemberRole::Member)
        );
    }

    #[test]
    fn invite_candidates_are_own_agents_not_already_members() {
        fn agent(id: &str, name: &str, visibility: &str) -> AgentSummary {
            AgentSummary {
                agent_id: id.to_owned(),
                name: name.to_owned(),
                avatar: String::new(),
                visibility: visibility.to_owned(),
                attach: pod_core::runtime::AgentAttachState::Detached,
                harness_id: None,
                conversation_id: None,
            }
        }
        let group = group();
        let agents = vec![
            agent("a1", "已入群", "private"),
            agent("a2", "待邀请", "private"),
            agent("a3", "另一可见性", "friends"),
        ];
        let candidates: Vec<_> = group_invite_candidates(&group, &agents)
            .into_iter()
            .map(|agent| agent.agent_id.as_str())
            .collect();
        assert_eq!(candidates, vec!["a2", "a3"], "仅未入群；不读 visibility");
    }

    #[test]
    fn create_payload_trims_name_and_dedupes_agents_without_length_rule() {
        let mut dialog = GroupCreateDialog::new();
        assert!(group_create_payload(&dialog).is_err());
        dialog.name = "  三人小组  ".to_owned();
        dialog.selected_agents = vec!["a1".to_owned(), "a1".to_owned(), " ".to_owned()];
        assert_eq!(
            group_create_payload(&dialog).unwrap(),
            ("三人小组".to_owned(), vec!["a1".to_owned()])
        );
        dialog.name = "字".repeat(41);
        assert!(
            group_create_payload(&dialog).is_ok(),
            "长度由服务端校验，不在客户端复制规则"
        );
        dialog.toggle_agent("a2");
        assert!(dialog.is_selected("a2"));
        dialog.toggle_agent("a2");
        assert!(!dialog.is_selected("a2"));
    }

    #[test]
    fn group_info_save_name_is_clickable_for_unchanged_and_empty_draft() {
        // task-66：保存群名不再用 disabled 隐藏校验；只在 submitting 时禁用。
        // 未改/空名都可点，交给 submit_group_rename 的既有守卫（「群名未修改」/「请输入群名」）。
        use crate::ui::dialog::test_support;
        let ctx = egui::Context::default();
        let theme = ThemeTokens::dark();
        theme.apply(&ctx);
        let group = group();
        let owner = "acc0000000001";

        for empty in [false, true] {
            let mut page = GroupInfoPage::new(group.id, &group.title);
            if empty {
                page.name_draft.clear();
            }
            let (_, output) = test_support::run(&ctx, Vec::new(), |ui| {
                let _ = group_info_view(
                    ui,
                    &theme,
                    &group,
                    owner,
                    GroupAgentsView::default(),
                    &mut page,
                );
            });
            let pos = test_support::text_center(&output, "保存群名")
                .expect("空名/未改时「保存群名」也应绘制");
            output.drop_without_applying_deltas();
            let (action, output) = test_support::click(&ctx, pos, |ui| {
                group_info_view(
                    ui,
                    &theme,
                    &group,
                    owner,
                    GroupAgentsView::default(),
                    &mut page,
                )
            });
            output.drop_without_applying_deltas();
            assert_eq!(
                action,
                Some(GroupInfoAction::SaveName),
                "empty={empty}：保存群名应可点并交给 app 层守卫，而非 disabled"
            );
        }
    }
    #[test]
    fn group_info_headless_shows_owner_controls_and_count_but_not_user_invite_policy() {
        let ctx = egui::Context::default();
        let theme = ThemeTokens::dark();
        let mut group = group();
        group.settings.as_mut().unwrap().agent_invite_enabled = true;
        let agents = vec![AgentSummary {
            agent_id: "a2".to_owned(),
            name: "助手二".to_owned(),
            avatar: String::new(),
            visibility: "private".to_owned(),
            attach: pod_core::runtime::AgentAttachState::Detached,
            harness_id: None,
            conversation_id: None,
        }];
        let mut page = GroupInfoPage::new(group.id, &group.title);
        let mut action = None;
        let output = ctx.run_ui(
            egui::RawInput {
                screen_rect: Some(egui::Rect::from_min_size(
                    egui::pos2(0.0, 0.0),
                    egui::vec2(1024.0, 768.0),
                )),
                ..egui::RawInput::default()
            },
            |ui| {
                action = group_info_view(
                    ui,
                    &theme,
                    &group,
                    "acc0000000001",
                    GroupAgentsView {
                        agents: &agents,
                        loading: false,
                        error: None,
                    },
                    &mut page,
                );
            },
        );
        let texts: Vec<String> = output
            .shapes
            .iter()
            .filter_map(|clipped| match &clipped.shape {
                egui::Shape::Text(text) => Some(text.galley.text().to_owned()),
                _ => None,
            })
            .collect();
        output.drop_without_applying_deltas();
        assert_eq!(action, None);
        assert!(texts.iter().any(|text| text == "群聊信息"));
        assert!(
            texts.iter().any(|text| text.contains("成员 2/50")),
            "{texts:?}"
        );
        assert!(texts.iter().any(|text| text == "群主"));
        assert!(texts.iter().any(|text| text == "保存群名"));
        assert!(texts.iter().any(|text| text == "允许邀请 agent 入群"));
        assert!(texts.iter().any(|text| text == "管理成员"));
        assert!(texts.iter().any(|text| text == "刷新"));
        assert!(texts.iter().any(|text| text == "邀请我的 agent"));
        assert!(
            texts
                .iter()
                .any(|text| text == "仅列出尚未入群的自己的 agent")
        );
        assert!(texts.iter().any(|text| text == "助手二"));
        assert!(
            !texts
                .iter()
                .any(|text| text.contains("userInvitePolicy") || text.contains("用户邀请")),
            "userInvitePolicy 不展示"
        );
    }

    #[test]
    fn group_info_non_owner_has_no_management_controls() {
        let ctx = egui::Context::default();
        let theme = ThemeTokens::dark();
        let group = group();
        let agents = vec![AgentSummary {
            agent_id: "a2".to_owned(),
            name: "助手二".to_owned(),
            avatar: String::new(),
            visibility: "private".to_owned(),
            attach: pod_core::runtime::AgentAttachState::Detached,
            harness_id: None,
            conversation_id: None,
        }];
        let mut page = GroupInfoPage::new(group.id, &group.title);
        let output = ctx.run_ui(egui::RawInput::default(), |ui| {
            let _ = group_info_view(
                ui,
                &theme,
                &group,
                "acc0000000002",
                GroupAgentsView {
                    agents: &agents,
                    loading: false,
                    error: None,
                },
                &mut page,
            );
        });
        let texts: Vec<String> = output
            .shapes
            .iter()
            .filter_map(|clipped| match &clipped.shape {
                egui::Shape::Text(text) => Some(text.galley.text().to_owned()),
                _ => None,
            })
            .collect();
        output.drop_without_applying_deltas();
        assert!(!group_is_owner(&group, "acc0000000002"));
        assert!(
            texts
                .iter()
                .any(|text| text == "只有群主可以修改群名、成员和设置。")
        );
        for forbidden in [
            "保存群名",
            "允许邀请 agent 入群",
            "管理成员",
            "刷新",
            "邀请我的 agent",
            "仅列出尚未入群的自己的 agent",
            "邀请",
            "助手二",
            "解散群聊…",
            "移除",
        ] {
            assert!(
                !texts.iter().any(|text| text == forbidden),
                "非 owner 不显示 {forbidden}"
            );
        }
    }

    #[test]
    fn group_info_page_sync_title_keeps_unsaved_draft_and_follows_unchanged() {
        let mut page = GroupInfoPage::new(7, "旧群名");
        page.sync_title("别的设备改的名");
        assert_eq!(
            page.name_draft, "别的设备改的名",
            "未编辑草稿应跟随服务端新标题"
        );
        page.name_draft = "我的草稿".to_owned();
        page.sync_title("又一次服务端标题");
        assert_eq!(page.name_draft, "我的草稿", "未提交草稿不能被快照覆盖");
        assert_eq!(page.base_title, "又一次服务端标题");
    }

    #[test]
    fn group_create_dialog_headless_checks_agent_and_submits_with_name() {
        use crate::ui::dialog::test_support;

        let ctx = egui::Context::default();
        let theme = ThemeTokens::dark();
        theme.apply(&ctx);
        let agents = vec![AgentSummary {
            agent_id: "a1".to_owned(),
            name: "助手一".to_owned(),
            avatar: String::new(),
            visibility: "private".to_owned(),
            attach: pod_core::runtime::AgentAttachState::Detached,
            harness_id: None,
            conversation_id: None,
        }];
        let view = GroupAgentsView {
            agents: &agents,
            loading: false,
            error: None,
        };
        let mut dialog = GroupCreateDialog::new();
        dialog.name = "三人小组".to_owned();
        let (_, output) = test_support::run(&ctx, Vec::new(), |_ui| {
            group_create_dialog(&ctx, &theme, &mut dialog, view)
        });
        output.drop_without_applying_deltas();
        let (_, output) = test_support::run(&ctx, Vec::new(), |_ui| {
            group_create_dialog(&ctx, &theme, &mut dialog, view)
        });
        let agent_pos = test_support::text_center(&output, "助手一");
        let submit_pos = test_support::text_center(&output, "创建群聊");
        output.drop_without_applying_deltas();
        let agent_pos = agent_pos.expect("agent 勾选项应可定位");
        let submit_pos = submit_pos.expect("创建群聊按钮应可定位");
        let (action, output) = test_support::click(&ctx, agent_pos, |_ui| {
            group_create_dialog(&ctx, &theme, &mut dialog, view)
        });
        output.drop_without_applying_deltas();
        assert_eq!(action, None);
        assert!(dialog.is_selected("a1"), "点击自己的 agent 名称应勾选");
        let (action, output) = test_support::click(&ctx, submit_pos, |_ui| {
            group_create_dialog(&ctx, &theme, &mut dialog, view)
        });
        output.drop_without_applying_deltas();
        assert_eq!(action, Some(GroupCreateAction::Submit));
    }
    #[test]
    fn group_info_agent_invite_disabled_renders_disabled_hint() {
        let ctx = egui::Context::default();
        let theme = ThemeTokens::dark();
        let group = group(); // settings.agent_invite_enabled = false
        let agents = vec![AgentSummary {
            agent_id: "a2".to_owned(),
            name: "助手二".to_owned(),
            avatar: String::new(),
            visibility: "private".to_owned(),
            attach: pod_core::runtime::AgentAttachState::Detached,
            harness_id: None,
            conversation_id: None,
        }];
        let mut page = GroupInfoPage::new(group.id, &group.title);
        let output = ctx.run_ui(egui::RawInput::default(), |ui| {
            let _ = group_info_view(
                ui,
                &theme,
                &group,
                "acc0000000001",
                GroupAgentsView {
                    agents: &agents,
                    loading: false,
                    error: None,
                },
                &mut page,
            );
        });
        let texts: Vec<String> = output
            .shapes
            .iter()
            .filter_map(|clipped| match &clipped.shape {
                egui::Shape::Text(text) => Some(text.galley.text().to_owned()),
                _ => None,
            })
            .collect();
        output.drop_without_applying_deltas();
        assert!(
            texts
                .iter()
                .any(|text| text == "已关闭：当前不能邀请 agent 入群。")
        );
        assert!(texts.iter().any(|text| text == "允许邀请 agent 入群"));
        assert!(texts.iter().any(|text| text == "邀请我的 agent"));
        assert!(
            texts
                .iter()
                .any(|text| text == "仅列出尚未入群的自己的 agent")
        );
    }
    /// task-105：独立「邀请我的 agent」section 的候选行沿用原动作：仅列未入群自有 agent，
    /// 点击「邀请」→ InviteAgent(agent_id)；候选位于成员列表后、群聊设置前。
    #[test]
    fn group_info_task105_invite_section_lists_candidates_and_keeps_invite_action() {
        use crate::ui::dialog::test_support::{click, run, text_center};
        let ctx = egui::Context::default();
        let theme = ThemeTokens::dark();
        theme.apply(&ctx);
        let mut group = group();
        group.settings.as_mut().unwrap().agent_invite_enabled = true;
        let agents = vec![
            AgentSummary {
                agent_id: "a1".to_owned(),
                name: "助手一".to_owned(),
                avatar: String::new(),
                visibility: "private".to_owned(),
                attach: pod_core::runtime::AgentAttachState::Detached,
                harness_id: None,
                conversation_id: None,
            },
            AgentSummary {
                agent_id: "a2".to_owned(),
                name: "助手二".to_owned(),
                avatar: String::new(),
                visibility: "private".to_owned(),
                attach: pod_core::runtime::AgentAttachState::Detached,
                harness_id: None,
                conversation_id: None,
            },
        ];
        let mut page = GroupInfoPage::new(group.id, &group.title);
        let view = GroupAgentsView {
            agents: &agents,
            loading: false,
            error: None,
        };
        let (_, warmup) = run(&ctx, Vec::new(), |ui| {
            group_info_view(ui, &theme, &group, "acc0000000001", view, &mut page)
        });
        warmup.drop_without_applying_deltas();
        let (_, output) = run(&ctx, Vec::new(), |ui| {
            group_info_view(ui, &theme, &group, "acc0000000001", view, &mut page)
        });
        let texts: Vec<String> = output
            .shapes
            .iter()
            .filter_map(|clipped| match &clipped.shape {
                egui::Shape::Text(text) => Some(text.galley.text().to_owned()),
                _ => None,
            })
            .collect();
        assert!(texts.iter().any(|text| text == "邀请我的 agent"));
        assert!(
            texts
                .iter()
                .any(|text| text == "仅列出尚未入群的自己的 agent")
        );
        assert_eq!(
            texts.iter().filter(|text| *text == "助手一").count(),
            1,
            "已入群 a1 只在成员行，不在邀请候选（仅未入群自己的 agent）"
        );
        assert_eq!(
            texts.iter().filter(|text| *text == "助手二").count(),
            1,
            "未入群 a2 是唯一邀请候选"
        );
        let invite_pos = text_center(&output, "邀请").expect("候选行邀请按钮");
        output.drop_without_applying_deltas();

        let (action, clicked) = click(&ctx, invite_pos, |ui| {
            group_info_view(ui, &theme, &group, "acc0000000001", view, &mut page)
        });
        clicked.drop_without_applying_deltas();
        assert_eq!(
            action,
            Some(GroupInfoAction::InviteAgent("a2".to_owned())),
            "独立 section 中「邀请」仍返回原 InviteAgent(a2) 动作"
        );
    }

    /// U-03：发起群聊的「创建群聊」主操作应为 Primary 实底（accent_strong）。
    #[test]
    fn group_create_confirm_button_uses_primary_accent_style() {
        let ctx = egui::Context::default();
        let theme = ThemeTokens::dark();
        theme.apply(&ctx);
        let agents: Vec<AgentSummary> = Vec::new();
        let view = GroupAgentsView {
            agents: &agents,
            loading: false,
            error: None,
        };
        let mut dialog = GroupCreateDialog::new();
        dialog.name = "三人小组".to_owned();
        // egui 弹窗/样式过渡有逐帧动画；循环到 opacity 完成再确认满 alpha 的 Primary 实底。
        let mut primary = false;
        for _ in 0..60 {
            let (_, output) = crate::ui::dialog::test_support::run(&ctx, Vec::new(), |_ui| {
                group_create_dialog(&ctx, &theme, &mut dialog, view)
            });
            primary = output.shapes.iter().any(|clipped| {
                matches!(
                    &clipped.shape,
                    egui::Shape::Rect(shape) if shape.fill == theme.colors.accent_strong
                )
            });
            output.drop_without_applying_deltas();
            if primary {
                break;
            }
        }
        assert!(primary, "发起群聊的「创建群聊」确认应为 Primary 实底");
    }
    /// U-04：成员行「移除」操作列右对齐（名字宽度变化不漂移）；点击只返回 RequestRemoveAgent。
    #[test]
    fn group_info_remove_actions_share_fixed_right_column_and_request_only_confirmation() {
        let ctx = egui::Context::default();
        let theme = ThemeTokens::dark();
        theme.apply(&ctx);
        let mut group = group();
        group.members.push(member(
            MemberKind::Agent,
            "a2",
            MemberRole::Member,
            "名字特别长的第二助手",
            3,
        ));
        let mut page = GroupInfoPage::new(group.id, &group.title);
        let view = GroupAgentsView::default();
        let run = |page: &mut GroupInfoPage| {
            crate::ui::dialog::test_support::run(&ctx, Vec::new(), |ui| {
                group_info_view(ui, &theme, &group, "acc0000000001", view, page)
            })
        };
        for _ in 0..2 {
            let (_, output) = run(&mut page);
            output.drop_without_applying_deltas();
        }
        let (action, output) = run(&mut page);
        assert_eq!(action, None, "无点击不应产生动作");
        let remove_centers: Vec<egui::Pos2> = output
            .shapes
            .iter()
            .filter_map(|clipped| match &clipped.shape {
                egui::Shape::Text(text) if text.galley.text() == "移除" => {
                    Some(text.pos + text.galley.size() / 2.0)
                }
                _ => None,
            })
            .collect();
        assert_eq!(remove_centers.len(), 2, "两个 agent 行各有一个移除入口");
        assert!(
            (remove_centers[0].x - remove_centers[1].x).abs() < 0.5,
            "两个移除按钮必须处于同一右侧固定列：{remove_centers:?}"
        );
        let first = *remove_centers
            .iter()
            .min_by(|a, b| a.y.total_cmp(&b.y))
            .expect("第一行移除按钮");
        output.drop_without_applying_deltas();

        let (action, clicked) = crate::ui::dialog::test_support::click(&ctx, first, |ui| {
            group_info_view(ui, &theme, &group, "acc0000000001", view, &mut page)
        });
        clicked.drop_without_applying_deltas();
        assert_eq!(
            action,
            Some(GroupInfoAction::RequestRemoveAgent("a1".to_owned())),
            "点击移除只能请求确认，不能直接进入 RemoveAgent/submit 路径"
        );

        // 在途：page.submitting=true 时移除入口 disabled，点击不再产生请求。
        page.submitting = true;
        let (_, busy) = run(&mut page);
        let busy_pos = crate::ui::dialog::test_support::text_center(&busy, "移除")
            .expect("在途时移除按钮仍绘制但禁用");
        busy.drop_without_applying_deltas();
        let (action, clicked) = crate::ui::dialog::test_support::click(&ctx, busy_pos, |ui| {
            group_info_view(ui, &theme, &group, "acc0000000001", view, &mut page)
        });
        clicked.drop_without_applying_deltas();
        assert_eq!(action, None, "在途时移除入口必须 disabled，不重复请求确认");
    }

    /// U-04：DangerConfirm 文案含成员名/群名 + 保留历史/可再次邀请；确认/取消返回纯选择。
    #[test]
    fn group_remove_member_confirm_dialog_copy_and_choices() {
        let theme = ThemeTokens::dark();
        let confirm = GroupRemoveMemberConfirm {
            view_id: crate::view::view_id("g1"),
            group_id: "g1".to_owned(),
            agent_id: "a1".to_owned(),
            member_name: "助手一".to_owned(),
            group_title: "三人小组".to_owned(),
        };
        let ctx = egui::Context::default();
        theme.apply(&ctx);
        for _ in 0..4 {
            let (_, output) = crate::ui::dialog::test_support::run(&ctx, Vec::new(), |ui| {
                let _ = group_remove_member_confirm_dialog(ui.ctx(), &theme, &confirm);
            });
            output.drop_without_applying_deltas();
        }
        let (_, output) = crate::ui::dialog::test_support::run(&ctx, Vec::new(), |ui| {
            group_remove_member_confirm_dialog(ui.ctx(), &theme, &confirm)
        });
        let texts: Vec<String> = output
            .shapes
            .iter()
            .filter_map(|clipped| match &clipped.shape {
                egui::Shape::Text(text) => Some(text.galley.text().to_owned()),
                _ => None,
            })
            .collect();
        let joined = texts.join("\n");
        assert!(
            joined.contains("确定将「助手一」从群聊「三人小组」中移除？"),
            "{joined}"
        );
        assert!(joined.contains("历史消息"), "须说明保留历史：{joined}");
        assert!(joined.contains("再次邀请"), "须说明可再次邀请：{joined}");
        let confirm_pos = crate::ui::dialog::test_support::text_center(&output, "移除成员")
            .expect("移除成员确认按钮");
        output.drop_without_applying_deltas();

        let (choice, confirmed) = crate::ui::dialog::test_support::click(&ctx, confirm_pos, |ui| {
            group_remove_member_confirm_dialog(ui.ctx(), &theme, &confirm)
        });
        confirmed.drop_without_applying_deltas();
        assert_eq!(choice, Some(GroupRemoveChoice::Confirm));

        let ctx = egui::Context::default();
        theme.apply(&ctx);
        for _ in 0..4 {
            let (_, output) = crate::ui::dialog::test_support::run(&ctx, Vec::new(), |ui| {
                let _ = group_remove_member_confirm_dialog(ui.ctx(), &theme, &confirm);
            });
            output.drop_without_applying_deltas();
        }
        let (_, output) = crate::ui::dialog::test_support::run(&ctx, Vec::new(), |ui| {
            group_remove_member_confirm_dialog(ui.ctx(), &theme, &confirm)
        });
        let cancel_pos =
            crate::ui::dialog::test_support::text_center(&output, "取消").expect("取消按钮");
        output.drop_without_applying_deltas();
        let (choice, cancelled) = crate::ui::dialog::test_support::click(&ctx, cancel_pos, |ui| {
            group_remove_member_confirm_dialog(ui.ctx(), &theme, &confirm)
        });
        cancelled.drop_without_applying_deltas();
        assert_eq!(choice, Some(GroupRemoveChoice::Cancel));
    }
    /// task-103：返回单独一行→标题下方（profile.rs 同款）；角色→群名→成员标题行（成员 n/max 后紧邻刷新、最右管理成员）→成员列表→独立 `邀请我的 agent` section（提示）→群聊设置→解散；
    /// 字段标签 small muted；群名输入框占内容列宽且计数在输入框下；section 标题 font_title。
    #[test]
    fn group_info_phase_b_reorders_sections_and_widens_name_editor() {
        fn text_items(output: &egui::FullOutput) -> Vec<(String, egui::Rect, f32, egui::Color32)> {
            output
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
                .collect()
        }
        fn rect_of(items: &[(String, egui::Rect, f32, egui::Color32)], label: &str) -> egui::Rect {
            items
                .iter()
                .find(|(text, ..)| text == label)
                .map(|(_, rect, ..)| *rect)
                .unwrap_or_else(|| panic!("缺少文本 {label:?}"))
        }
        fn style_of(
            items: &[(String, egui::Rect, f32, egui::Color32)],
            label: &str,
        ) -> (f32, egui::Color32) {
            items
                .iter()
                .find(|(text, ..)| text == label)
                .map(|(_, _, size, color)| (*size, *color))
                .unwrap_or_else(|| panic!("缺少文本 {label:?}"))
        }

        let theme = ThemeTokens::dark();
        for page_width in [600.0_f32, 900.0, 1102.0, 1536.0, 1920.0, 1024.0] {
            let ctx = egui::Context::default();
            theme.apply(&ctx);
            let mut group = group();
            group.settings.as_mut().unwrap().agent_invite_enabled = true;
            let agents = vec![AgentSummary {
                agent_id: "a2".to_owned(),
                name: "助手二".to_owned(),
                avatar: String::new(),
                visibility: "private".to_owned(),
                attach: pod_core::runtime::AgentAttachState::Detached,
                harness_id: None,
                conversation_id: None,
            }];
            let mut page = GroupInfoPage::new(group.id, &group.title);
            let count_label = format!(
                "{}/{}",
                page.name_draft.trim().chars().count(),
                GROUP_NAME_MAX_CHARS
            );
            let output = ctx.run_ui(
                egui::RawInput {
                    screen_rect: Some(egui::Rect::from_min_size(
                        egui::pos2(0.0, 0.0),
                        egui::vec2(page_width, 900.0),
                    )),
                    ..egui::RawInput::default()
                },
                |ui| {
                    let _ = group_info_view(
                        ui,
                        &theme,
                        &group,
                        "acc0000000001",
                        GroupAgentsView {
                            agents: &agents,
                            loading: false,
                            error: None,
                        },
                        &mut page,
                    );
                },
            );
            // U-11：720 内容列在可用宽度内居中（page_width<720 时用可用宽）。
            let expected_column = crate::ui::content_column_rect(
                egui::Rect::from_min_size(egui::pos2(0.0, 0.0), egui::vec2(page_width, 900.0)),
                theme.sizes.group_info_content_max_width,
            );
            let column_width = expected_column.width();
            let column_left = expected_column.left();
            let column_right = expected_column.right();
            let expected_width = page_width.min(theme.sizes.group_info_content_max_width);
            assert!(
                (column_width - expected_width).abs() < 0.01,
                "group width={page_width}: 内容列宽应为 min(available, 720)={expected_width}，实际 {column_width}"
            );
            assert!(
                (expected_column.center().x - page_width * 0.5).abs() < 0.01,
                "group width={page_width}: 内容列必须水平居中：{:?}",
                expected_column
            );
            let items = text_items(&output);
            for (text, rect, ..) in &items {
                assert!(
                    rect.left() >= column_left - 0.5 && rect.right() <= column_right + 0.5,
                    "width={page_width}: 文本 {text:?} 超出 720 内容列：{rect:?} col={expected_column:?}"
                );
            }
            let back = rect_of(&items, "← 返回");
            let title = rect_of(&items, "群聊信息");
            assert!(
                back.bottom() < title.top(),
                "width={page_width}: 返回按钮单独一行，标题必须在其下方（profile.rs 同款）：back={back:?} title={title:?}"
            );
            assert_eq!(style_of(&items, "群聊信息").0, theme.font_heading());
            assert_eq!(
                style_of(&items, "群名"),
                (theme.font_small(), theme.colors.muted)
            );
            assert_eq!(
                style_of(&items, "我的角色：群主"),
                (theme.font_small(), theme.colors.muted)
            );
            let role = rect_of(&items, "我的角色：群主");
            let name_label = rect_of(&items, "群名");
            let name_value = rect_of(&items, "三人小组");
            let member_heading = rect_of(&items, "成员 2/50");
            let refresh = rect_of(&items, "刷新");
            let manage_label = rect_of(&items, "管理成员");
            let member_a1 = rect_of(&items, "助手一");
            let invite_heading = rect_of(&items, "邀请我的 agent");
            let invite_hint = rect_of(&items, "仅列出尚未入群的自己的 agent");
            let invite_candidate = rect_of(&items, "助手二");
            let invite_button = rect_of(&items, "邀请");
            let settings = rect_of(&items, "群聊设置");
            let toggle = rect_of(&items, "允许邀请 agent 入群");
            let dissolve = rect_of(&items, "解散群聊…");
            assert_eq!(style_of(&items, "成员 2/50").0, theme.font_title());
            assert_eq!(style_of(&items, "邀请我的 agent").0, theme.font_title());
            assert_eq!(
                style_of(&items, "仅列出尚未入群的自己的 agent"),
                (theme.font_small(), theme.colors.muted)
            );
            assert_eq!(style_of(&items, "群聊设置").0, theme.font_title());
            assert!(role.top() < name_label.top(), "角色在群名之前");
            assert!(name_label.top() < name_value.top());
            assert!(name_value.bottom() < member_heading.top());
            assert!(member_heading.bottom() < member_a1.top());
            assert!(
                member_a1.bottom() < invite_heading.top(),
                "width={page_width}: 独立 邀请我的 agent section 必须位于成员列表之后：member={member_a1:?} invite={invite_heading:?}"
            );
            assert!(
                invite_heading.bottom() < invite_hint.top()
                    && invite_hint.bottom() < invite_candidate.top(),
                "width={page_width}: 邀请标题→提示→候选顺序：heading={invite_heading:?} hint={invite_hint:?} candidate={invite_candidate:?}"
            );
            assert!(
                (invite_candidate.center().y - invite_button.center().y).abs() < 3.0
                    && invite_button.left() > invite_candidate.right()
                    && invite_button.right() <= column_right + 0.5
                    && invite_button.right() > column_right - 40.0,
                "width={page_width}: 候选行名称左、邀请按钮右对齐：candidate={invite_candidate:?} invite_btn={invite_button:?} column={expected_column:?}"
            );
            assert!(
                invite_candidate.bottom() < settings.top(),
                "width={page_width}: 邀请 section 必须在 群聊设置 之前：candidate={invite_candidate:?} settings={settings:?}"
            );
            assert!(member_heading.bottom() < settings.top());
            assert!(settings.bottom() < toggle.top());
            assert!(toggle.bottom() < dissolve.top());
            assert!(
                manage_label.top() < settings.top(),
                "管理成员在成员区标题行（不在设置区之后）：{manage_label:?} vs {settings:?}"
            );
            assert!(
                (refresh.center().y - member_heading.center().y).abs() < 3.0
                    && (manage_label.center().y - member_heading.center().y).abs() < 3.0,
                "width={page_width}: 刷新/管理成员应与成员标题同一行：heading={member_heading:?} refresh={refresh:?} manage={manage_label:?}"
            );
            assert!(
                refresh.left() >= member_heading.right() - 0.5
                    && refresh.left() - member_heading.right() <= 32.0,
                "width={page_width}: 刷新必须紧邻 成员 n/max 之后：heading={member_heading:?} refresh={refresh:?}"
            );
            assert!(
                manage_label.left() > refresh.right(),
                "管理成员必须在刷新之后（标题行最右）：refresh={refresh:?} manage={manage_label:?}"
            );
            assert!(
                manage_label.right() <= column_right + 0.5
                    && manage_label.right() > column_right - 40.0,
                "width={page_width}: 管理成员应占最右原刷新位置：manage={manage_label:?} column={expected_column:?}"
            );
            assert_eq!(
                items.iter().filter(|(text, ..)| text == "管理成员").count(),
                1,
                "管理成员只出现一次"
            );
            assert_eq!(
                items
                    .iter()
                    .filter(|(text, ..)| text == "邀请我的 agent")
                    .count(),
                1,
                "独立 邀请我的 agent section 标题只出现一次（成员标题行右侧是 管理成员）"
            );
            // 群名输入框实际占满内容列宽，计数/保存按钮在其下方。
            let input_rect = output
                .shapes
                .iter()
                .filter_map(|clipped| match &clipped.shape {
                    egui::Shape::Rect(shape)
                        if (shape.rect.width() - column_width).abs() < 0.5
                            && shape.rect.left() >= column_left - 0.5
                            && shape.rect.right() <= column_right + 0.5
                            && shape.rect.height() <= 40.0 =>
                    {
                        Some(shape.rect)
                    }
                    _ => None,
                })
                .next()
                .expect("群名 TextEdit 背景 rect");
            let count_rect = rect_of(&items, count_label.as_str());
            let save_rect = rect_of(&items, "保存群名");
            assert!(
                count_rect.top() >= input_rect.bottom() - 0.5,
                "计数必须在输入框下方：input={input_rect:?} count={count_rect:?}"
            );
            assert!(save_rect.top() >= input_rect.bottom() - 0.5);
            assert!(count_rect.left() < column_left + column_width * 0.25);
            assert!(save_rect.left() > column_left + column_width * 0.7);
            // 设置区只留 agentInviteEnabled 开关（标题与解散之间）：只有开关 + 说明，无成员标题行的刷新/管理成员。
            let settings_only: Vec<&str> = items
                .iter()
                .filter(|(_, rect, ..)| {
                    rect.top() > settings.bottom() && rect.bottom() < dissolve.top()
                })
                .map(|(text, ..)| text.as_str())
                .collect();
            assert!(
                settings_only.contains(&"允许邀请 agent 入群"),
                "width={page_width}: 设置开关仍在：{settings_only:?}"
            );
            assert!(
                settings_only
                    .iter()
                    .all(|text| *text == "允许邀请 agent 入群"
                        || text.starts_with("已开启：")
                        || text.starts_with("已关闭：")),
                "设置区不应再含成员标题行的刷新/管理成员：{settings_only:?}"
            );
            output.drop_without_applying_deltas();
        }
    }
    /// task-103：标题移到返回键下方后返回仍可点；成员标题行「刷新」仍发 RetryAgents（仅 owner），
    /// 最右「管理成员」是展示标签（不产生动作）。
    #[test]
    fn group_info_task103_header_controls_keep_back_and_retry_actions() {
        use crate::ui::dialog::test_support::{click, run, text_center};
        let ctx = egui::Context::default();
        let theme = ThemeTokens::dark();
        theme.apply(&ctx);
        let group = group();
        let mut page = GroupInfoPage::new(group.id, &group.title);
        let render = |ctx: &egui::Context, page: &mut GroupInfoPage| {
            run(ctx, Vec::new(), |ui| {
                group_info_view(
                    ui,
                    &theme,
                    &group,
                    "acc0000000001",
                    GroupAgentsView::default(),
                    page,
                )
            })
        };
        let (_, warmup) = render(&ctx, &mut page);
        warmup.drop_without_applying_deltas();
        let (_, output) = render(&ctx, &mut page);
        let back_pos = text_center(&output, "← 返回").expect("返回按钮仍绘制");
        let refresh_pos = text_center(&output, "刷新").expect("成员标题旁刷新按钮仍绘制");
        let manage_pos = text_center(&output, "管理成员").expect("最右管理成员标签仍绘制");
        output.drop_without_applying_deltas();

        let (action, clicked) = click(&ctx, back_pos, |ui| {
            group_info_view(
                ui,
                &theme,
                &group,
                "acc0000000001",
                GroupAgentsView::default(),
                &mut page,
            )
        });
        clicked.drop_without_applying_deltas();
        assert_eq!(action, Some(GroupInfoAction::Back), "返回键仍回退");

        let (action, clicked) = click(&ctx, refresh_pos, |ui| {
            group_info_view(
                ui,
                &theme,
                &group,
                "acc0000000001",
                GroupAgentsView::default(),
                &mut page,
            )
        });
        clicked.drop_without_applying_deltas();
        assert_eq!(
            action,
            Some(GroupInfoAction::RetryAgents),
            "刷新移到成员数旁后仍保持原 RetryAgents 动作"
        );

        let (action, clicked) = click(&ctx, manage_pos, |ui| {
            group_info_view(
                ui,
                &theme,
                &group,
                "acc0000000001",
                GroupAgentsView::default(),
                &mut page,
            )
        });
        clicked.drop_without_applying_deltas();
        assert_eq!(action, None, "管理成员是标签（无动作），不是按钮");
    }

    /// task-106：ScrollArea 提到全页宽后，滚动条贴页面右缘（不在 720 列右缘）；内容仍 720 居中，
    /// 内容高于视口时仍有滚动能力（滚轮把标题向上滚）。
    #[test]
    fn group_info_task106_scrollbar_at_page_right_edge_and_content_scrolls() {
        let ctx = egui::Context::default();
        ctx.enable_accesskit();
        let theme = ThemeTokens::dark();
        theme.apply(&ctx);
        let group = group();
        let mut page = GroupInfoPage::new(group.id, &group.title);
        let screen = egui::Rect::from_min_size(egui::pos2(0.0, 0.0), egui::vec2(1024.0, 320.0));
        let title_top = |output: &egui::FullOutput| -> Option<f32> {
            output
                .shapes
                .iter()
                .find_map(|clipped| match &clipped.shape {
                    egui::Shape::Text(text) if text.galley.text() == "群聊信息" => {
                        Some(text.galley.rect.translate(text.pos.to_vec2()).top())
                    }
                    _ => None,
                })
        };
        let mut scrollbar = None;
        let mut before_top = None;
        for frame in 0..8 {
            let output = ctx.run_ui(
                egui::RawInput {
                    screen_rect: Some(screen),
                    ..egui::RawInput::default()
                },
                |ui| {
                    let _ = group_info_view(
                        ui,
                        &theme,
                        &group,
                        "acc0000000001",
                        GroupAgentsView::default(),
                        &mut page,
                    );
                },
            );
            if let Some(update) = output.platform_output.accesskit_update.as_ref() {
                for (_, node) in &update.nodes {
                    if node.role() == egui::Role::ScrollBar {
                        scrollbar = node.bounds();
                    }
                }
            }
            if frame == 7 {
                before_top = title_top(&output);
            }
            output.drop_without_applying_deltas();
        }
        let bar = scrollbar.expect("内容高于 320 视口：AccessKit 应有 ScrollBar 节点");
        let bar_x0 = bar.x0 as f32;
        let bar_x1 = bar.x1 as f32;
        let column =
            crate::ui::content_column_rect(screen, theme.sizes.group_info_content_max_width);
        assert!(
            bar_x1 <= screen.right() + 0.5 && bar_x1 > screen.right() - 16.0,
            "滚动条应贴页面右缘（不是 720 列右缘）：bar={bar:?} screen={screen:?}"
        );
        assert!(
            bar_x0 > column.right() + 0.5,
            "滚动条必须在 720 内容列之外：bar_x0={bar_x0} column_right={}",
            column.right()
        );
        assert!(
            (column.center().x - screen.center().x).abs() < 0.01
                && (column.width() - 720.0).abs() < 0.01,
            "task-106 后 720 内容列仍应相对页面居中：{column:?} screen={screen:?}"
        );
        let before = before_top.expect("初始帧应绘制 群聊信息 标题");

        let events = vec![
            egui::Event::PointerMoved(egui::pos2(screen.center().x, 160.0)),
            egui::Event::MouseWheel {
                unit: egui::MouseWheelUnit::Line,
                delta: egui::vec2(0.0, -5.0),
                phase: egui::TouchPhase::Move,
                source: egui::MouseWheelSource::Wheel,
                modifiers: egui::Modifiers::NONE,
            },
        ];
        let mut after = None;
        for frame in 0..6 {
            let output = ctx.run_ui(
                egui::RawInput {
                    screen_rect: Some(screen),
                    events: if frame == 0 {
                        events.clone()
                    } else {
                        Vec::new()
                    },
                    ..egui::RawInput::default()
                },
                |ui| {
                    let _ = group_info_view(
                        ui,
                        &theme,
                        &group,
                        "acc0000000001",
                        GroupAgentsView::default(),
                        &mut page,
                    );
                },
            );
            if let Some(top) = title_top(&output) {
                after = Some(top);
            }
            output.drop_without_applying_deltas();
        }
        let after = after.expect("滚轮后标题仍绘制（可能已滚出视口，则需调整）");
        assert!(
            after < before - 5.0,
            "滚轮应仍可滚动 scroll content：before={before} after={after}"
        );
    }

    /// U-11：字号缩放 1.0/1.25/1.5 时 group info 仍是 720 居中列，所有可见文本不出列、
    /// 标题/字段/成员/设置/解散等关键 text 仍存在（不破版）。
    #[test]
    fn u11_group_info_column_holds_at_font_scales() {
        for scale in [1.0_f32, 1.25, 1.5] {
            let theme = ThemeTokens::with_font_scale(scale);
            let ctx = egui::Context::default();
            theme.apply(&ctx);
            let mut group = group();
            group.settings.as_mut().unwrap().agent_invite_enabled = true;
            let mut page = GroupInfoPage::new(group.id, &group.title);
            let screen =
                egui::Rect::from_min_size(egui::pos2(0.0, 0.0), egui::vec2(1024.0, 1600.0));
            let output = ctx.run_ui(
                egui::RawInput {
                    screen_rect: Some(screen),
                    ..egui::RawInput::default()
                },
                |ui| {
                    let _ = group_info_view(
                        ui,
                        &theme,
                        &group,
                        "acc0000000001",
                        GroupAgentsView::default(),
                        &mut page,
                    );
                },
            );
            let column =
                crate::ui::content_column_rect(screen, theme.sizes.group_info_content_max_width);
            assert!(
                (column.width() - 720.0).abs() < 0.01
                    && (column.center().x - screen.center().x).abs() < 0.01,
                "font_scale={scale}: 720 列应保持居中：{column:?}"
            );
            let mut texts = Vec::new();
            for clipped in &output.shapes {
                if let egui::Shape::Text(text) = &clipped.shape {
                    let rect = text.galley.rect.translate(text.pos.to_vec2());
                    texts.push(text.galley.text().to_owned());
                    assert!(
                        rect.left() >= column.left() - 0.5 && rect.right() <= column.right() + 0.5,
                        "font_scale={scale}: 文本 {:?} 超出 720 列：{rect:?} col={column:?}",
                        text.galley.text()
                    );
                }
            }
            for expected in [
                "← 返回",
                "群聊信息",
                "群名",
                "成员 2/50",
                "刷新",
                "管理成员",
                "邀请我的 agent",
                "仅列出尚未入群的自己的 agent",
                "群聊设置",
                "解散群聊…",
            ] {
                assert!(
                    texts.iter().any(|text| text == expected),
                    "font_scale={scale}: 缺少 {expected:?}"
                );
            }
            output.drop_without_applying_deltas();
        }
    }
    /// U-16：群名 0/40 与合法 40/40 是 muted（不再 0 即黄），仅 >40 warning；
    /// 发起群聊弹窗与群聊信息页使用同一口径。
    #[test]
    fn u16_group_name_count_zero_is_muted_only_overlimit_is_warning() {
        let theme = ThemeTokens::dark();
        for (name, prefix, expected_color) in [
            (String::new(), "0/40", theme.colors.muted),
            (
                "群".repeat(GROUP_NAME_MAX_CHARS),
                "40/40",
                theme.colors.muted,
            ),
            (
                "群".repeat(GROUP_NAME_MAX_CHARS + 1),
                "41/40",
                theme.colors.warning,
            ),
        ] {
            let ctx = egui::Context::default();
            theme.apply(&ctx);
            let mut dialog = GroupCreateDialog::new();
            dialog.name = name.clone();
            for _ in 0..4 {
                let (_, output) = crate::ui::dialog::test_support::run(&ctx, Vec::new(), |_ui| {
                    group_create_dialog(&ctx, &theme, &mut dialog, GroupAgentsView::default())
                });
                output.drop_without_applying_deltas();
            }
            let (_, output) = crate::ui::dialog::test_support::run(&ctx, Vec::new(), |_ui| {
                group_create_dialog(&ctx, &theme, &mut dialog, GroupAgentsView::default())
            });
            let found = output
                .shapes
                .iter()
                .find_map(|clipped| match &clipped.shape {
                    egui::Shape::Text(text) if text.galley.text().starts_with(prefix) => text
                        .galley
                        .job
                        .sections
                        .first()
                        .map(|section| (text.galley.text().to_owned(), section.format.color)),
                    _ => None,
                });
            output.drop_without_applying_deltas();
            let (text, color) = found.unwrap_or_else(|| panic!("group create 缺少计数 {prefix}"));
            assert_eq!(color, expected_color, "group create count={text:?}");

            // 群聊信息（owner 可编辑名字，同样 0/40 计数口径）。
            let ctx = egui::Context::default();
            theme.apply(&ctx);
            let group = group();
            let mut page = GroupInfoPage::new(group.id, &group.title);
            page.name_draft = name.clone();
            let mut found = None;
            for _ in 0..4 {
                let (_, output) = crate::ui::dialog::test_support::run(&ctx, Vec::new(), |ui| {
                    let _ = group_info_view(
                        ui,
                        &theme,
                        &group,
                        "acc0000000001",
                        GroupAgentsView::default(),
                        &mut page,
                    );
                });
                found = output
                    .shapes
                    .iter()
                    .find_map(|clipped| match &clipped.shape {
                        egui::Shape::Text(text) if text.galley.text() == prefix => text
                            .galley
                            .job
                            .sections
                            .first()
                            .map(|section| section.format.color),
                        _ => None,
                    });
                output.drop_without_applying_deltas();
                if found.is_some() {
                    break;
                }
            }
            assert_eq!(
                found,
                Some(expected_color),
                "group info count={prefix:?} 颜色应与 create 同口径"
            );
        }
    }
}
