//! 联系人页（R1 · 单账号：只显示**自己的 agent** 列表 + 接入状态；`desktop/01` §3.2/§10.1）。
//!
//! 范围（1.0.0-rc3 · `desktop/01` §3.2/§10.1 + `protocol/05` §3/§4 的 R1 最小裁剪）：
//! - 数据：`GET /agents` 只读快照（[`AgentSummary`]，经 worker 命令/事件异步到达）；
//! - 行：头像 / 名字 / `a{n}` / 可见性 / 接入状态（在线·已接入·未接入；状态不单靠颜色，
//!   `desktop/01` §9 ④）+ 行尾 ⚙「编辑」；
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
//! - **不做好友/群/好友申请/资料页**（P3 · 阶段 R2；`desktop/01` §3.2/§10.1）。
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
use pod_core::runtime::{AGENT_NAME_MAX_CHARS, AgentSummary};

use crate::app::PodApp;
use crate::theme::ThemeTokens;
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
}

/// 联系人页（整页型；一级导航「联系人」根页）。
pub fn contacts_page(ui: &mut egui::Ui, app: &mut PodApp) {
    let now = ui.input(|input| input.time);
    // 首次进页面/登录后自动拉一次（失败 3s 内不重复）。
    app.ensure_agents_loaded(now);
    let theme = app.theme.clone();
    let can_create = app.authenticated() && !app.demo_mode;
    let action = contacts_view(
        ui,
        &theme,
        &app.agents,
        app.agents_loading,
        app.agents_error.as_deref(),
        app.demo_mode,
        app.authenticated(),
        can_create,
        app.ui_settings.manual_refresh_enabled,
    );
    match action {
        Some(ContactsAction::Open(agent_id)) => app.open_agent_conversation(&agent_id),
        Some(ContactsAction::Refresh) => app.refresh_agents(now),
        Some(ContactsAction::Create) => app.open_agent_create(),
        Some(ContactsAction::Edit(agent_id)) => app.open_agent_edit(&agent_id),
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
        Some(AgentEditAction::Submit) => match agent_edit_payload(&dialog) {
            Ok((name, _)) => {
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
#[allow(clippy::too_many_arguments)]
pub fn contacts_view(
    ui: &mut egui::Ui,
    theme: &ThemeTokens,
    agents: &[AgentSummary],
    loading: bool,
    error: Option<&str>,
    demo_mode: bool,
    authenticated: bool,
    can_create: bool,
    manual_refresh_enabled: bool,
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
                        RichText::new("管理自己的 agent")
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

    let rows = contact_rows(agents);
    if rows.is_empty() {
        ui.add_space(sizes.space_xl);
        // rc3：空态文案必须完整换行、不能被右侧裁掉：
        // - 文案列宽显式限制在页面可见宽度内（`empty_state_wrap_width`：两侧留 `space.l`）；
        // - 主提示/补充说明都用 `Label::wrap()` 显式换行（不依赖外层布局默认语义）；
        // - 标题栏已改为不撑宽页面（见页头），因此这里的可用宽度就是面板可见宽度。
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
        return action;
    }

    egui::ScrollArea::vertical()
        .id_salt("pod_contacts_scroll")
        .auto_shrink([false, false])
        .show(ui, |ui| {
            ui.add_space(sizes.space_s);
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
            ui.add_space(sizes.space_l);
        });
    action
}

/// 单行联系人（`desktop/01` §4.4 行组件：头像 + 主标题 + 副标题 + 右侧状态 + 悬停高亮）。
///
/// 返回 `(行响应, 是否点了行尾 ⚙「编辑」)`：编辑按钮优先于「打开会话」（1.0.0-rc3）。
fn contact_row(ui: &mut egui::Ui, theme: &ThemeTokens, row: &ContactRow) -> (egui::Response, bool) {
    let colors = theme.colors;
    let sizes = theme.sizes;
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
    let fill = if response.hovered() {
        colors.panel_alt
    } else {
        egui::Color32::TRANSPARENT
    };
    ui.painter().rect_filled(
        rect.shrink(sizes.space_xs / 2.0),
        sizes.radius_m as u8,
        fill,
    );

    let inner = rect.shrink2(egui::vec2(sizes.space_s, sizes.space_xs / 2.0));
    let mut row_ui = ui.new_child(
        egui::UiBuilder::new()
            .max_rect(inner)
            .layout(egui::Layout::left_to_right(egui::Align::Center)),
    );

    // 头像（`avatar.size` token；文字用 emoji/名字首字）。
    let (avatar_rect, _) =
        row_ui.allocate_exact_size(egui::Vec2::splat(sizes.avatar_size), egui::Sense::hover());
    row_ui.painter().circle_filled(
        avatar_rect.center(),
        sizes.avatar_size / 2.0,
        colors.avatar_bg,
    );
    row_ui.painter().text(
        avatar_rect.center(),
        egui::Align2::CENTER_CENTER,
        row.avatar.as_str(),
        egui::FontId::proportional(theme.font_body()),
        colors.avatar_text,
    );
    row_ui.add_space(sizes.space_s);

    // 名字 + 副标题（超长省略，悬停全文）。右侧预留：状态文案 + ⚙ 编辑按钮。
    let status_width = theme.font_small() * 9.0;
    let edit_width = theme.font_small() * 2.0 + sizes.space_s;
    let text_width =
        (inner.width() - sizes.avatar_size - sizes.space_s * 2.0 - status_width - edit_width)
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
    let mut edit_clicked = false;
    row_ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
        // 行尾 ⚙「编辑」（1.0.0-rc3：改名/可见性入口；点击优先于打开会话）。
        let edit = ui
            .add(buttons::icon_only(
                theme,
                ButtonKind::Secondary,
                ButtonSize::Compact,
                "⚙",
            ))
            .on_hover_text(format!(
                "编辑「{}」：改名字（1–{} 字符）",
                row.name, AGENT_NAME_MAX_CHARS
            ))
            .accessible_name(format!("编辑「{}」", row.name));
        if edit.clicked() {
            edit_clicked = true;
        }
        let status_color = if row.status.is_online() {
            colors.success
        } else if row.status == ContactStatus::Detached {
            colors.danger
        } else {
            colors.warning
        };
        ui.label(
            RichText::new(status_short(row.status))
                .size(theme.font_small())
                .color(colors.muted),
        );
        ui.label(
            RichText::new("●")
                .size(theme.font_small())
                .color(status_color),
        );
    });

    (response, edit_clicked)
}

/// 右侧状态短文案（行内空间有限；完整文案见 [`ContactStatus::label`] 的副标题）。
fn status_short(status: ContactStatus) -> &'static str {
    match status {
        ContactStatus::AttachedOnline => "在线",
        ContactStatus::AttachedOffline => "离线",
        ContactStatus::Detached => "未接入",
    }
}
