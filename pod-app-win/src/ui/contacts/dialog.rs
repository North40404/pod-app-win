//! 新建 / 编辑 Agent 弹窗（`ui/contacts` 结构拆分 · task-109）。
//!
//! - [`AgentCreateDialog`] / [`AgentCreateAction`] / [`agent_create_dialog`]（1.0.0-rc2 新建）；
//! - [`AgentEditDialog`] / [`AgentEditAction`] / [`agent_edit_dialog`] / [`agent_edit_payload`]
//!   （1.0.0-rc3 编辑：改名 + R1 可见性收紧）；
//! - 内容件 `agent_name_field`（名字输入 + 字符计数）/ `visibility_selector`（R1 只有
//!   `private` 有实际意义，`friends/group` 展示但置灰并注明 R2）。
//!
//! 模态框/动作按钮/错误条统一走 [`crate::ui::dialog`]（1.0.0-rc4 · task-105）：[`ModalFrame`]
//! 负责居中/背景遮罩/点击遮罩与 Esc 关闭语义（可关闭弹窗 = 取消），宽度/按钮尺寸/间距全部取
//! theme token；名字校验走 [`super::types::validate_agent_name_input`]（与创建同一口径）。
//!
//! 纯绘制 + 本地纯逻辑：不访问 [`crate::app::PodApp`]、不出现 HTTP/磁盘路径/SQL/密钥类型；
//! 本帧动作由调用方（[`super::contacts_page`]）在绘制结束后应用到 app，提交结果由 worker 事件回填。

use eframe::egui::{self, RichText};
use pod_core::runtime::{
    AGENT_NAME_MAX_CHARS, AgentSummary, DEFAULT_AGENT_NAME, DEFAULT_AGENT_VISIBILITY,
    R1_AGENT_VISIBILITIES,
};

use crate::theme::ThemeTokens;
use crate::ui::buttons::{self, ButtonKind, ButtonSize};
use crate::ui::dialog::{ActionStyle, ModalFrame, error_label};

use super::types::{validate_agent_name_input, visibility_label};

/// 「＋ 新建 Agent」弹窗状态（1.0.0-rc2；`None` = 弹窗关闭）。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AgentCreateDialog {
    /// 名字输入（默认 [`DEFAULT_AGENT_NAME`]；提交前 trim）。
    pub name: String,
    /// 可见性（R1 只允许 `private`；保留字段便于后续 04 分册扩展）。
    pub visibility: String,
    /// 提交中（按钮显示「创建中…」并置灰，等待 `AgentCreated`/`AgentCreateFailed`）。
    pub submitting: bool,
    /// 弹窗内错误条（本地校验失败或服务端错误码/文案）。
    pub error: Option<String>,
}

impl AgentCreateDialog {
    /// 新建弹窗默认状态：名字预填「我的助手」，可见性 `private`。
    #[must_use]
    pub fn new() -> Self {
        Self {
            name: DEFAULT_AGENT_NAME.to_owned(),
            visibility: DEFAULT_AGENT_VISIBILITY.to_owned(),
            submitting: false,
            error: None,
        }
    }
}

impl Default for AgentCreateDialog {
    fn default() -> Self {
        Self::new()
    }
}

// ======================================================================
// 弹窗内容件（1.0.0-rc3 · task-94：宽度/按钮尺寸/间距全部 token 化；
// 1.0.0-rc4 · task-105：模态框/动作按钮/错误条统一走 `crate::ui::dialog`）
// ======================================================================

/// 名字输入行：标签 + 单行输入 + 字符计数（1–32）；提交中禁用，改动即清错误条。
fn agent_name_field(
    ui: &mut egui::Ui,
    theme: &ThemeTokens,
    name: &mut String,
    submitting: bool,
    hint: &'static str,
    error: &mut Option<String>,
) -> egui::Response {
    let colors = theme.colors;
    ui.label(
        RichText::new("名字")
            .size(theme.font_small())
            .color(colors.text),
    );
    let response = ui.add_enabled(
        !submitting,
        egui::TextEdit::singleline(name)
            .hint_text(hint)
            .char_limit(AGENT_NAME_MAX_CHARS)
            .desired_width(f32::INFINITY),
    );
    let response = crate::a11y::name_text_input(response, "名字");
    if response.changed() {
        *error = None;
    }
    let count = name.chars().count();
    ui.label(
        RichText::new(format!(
            "{count}/{AGENT_NAME_MAX_CHARS} 个字符（1–{AGENT_NAME_MAX_CHARS}）"
        ))
        .size(theme.font_small())
        .color(if count > AGENT_NAME_MAX_CHARS || count == 0 {
            colors.warning
        } else {
            colors.muted
        }),
    );
    response
}

/// 可见性控件（R1：只有 `private` 有实际意义；`friends/group` 展示但置灰并注明 R2）。
///
/// - `current`：弹窗当前选择（点「私有」会写回）；
/// - `original`：打开弹窗时 agent 的可见性（说明「当前值」；编辑弹窗据此决定 PATCH 是否带
///   visibility）；
/// - `allow_private_switch`：是否允许点选「私有」（编辑弹窗对非 private 旧数据开放；创建
///   弹窗恒为置灰展示）。
///
/// 返回本帧是否把可见性改成了 `private`。
fn visibility_selector(
    ui: &mut egui::Ui,
    theme: &ThemeTokens,
    current: &mut String,
    original: &str,
    allow_private_switch: bool,
    submitting: bool,
) -> bool {
    let colors = theme.colors;
    let mut changed = false;
    ui.label(
        RichText::new("可见性")
            .size(theme.font_small())
            .color(colors.text),
    );
    ui.horizontal_wrapped(|ui| {
        ui.spacing_mut().item_spacing.x = theme.sizes.space_s;
        let private_enabled =
            allow_private_switch && !submitting && current != DEFAULT_AGENT_VISIBILITY;
        let private = ui.add_enabled(
            private_enabled,
            egui::Button::selectable(
                current == DEFAULT_AGENT_VISIBILITY,
                RichText::new("私有").size(theme.font_small()),
            ),
        );
        if private.clicked() {
            *current = DEFAULT_AGENT_VISIBILITY.to_owned();
            changed = true;
        }
        if current == DEFAULT_AGENT_VISIBILITY {
            private.on_disabled_hover_text("当前可见性：私有");
        } else {
            private.on_disabled_hover_text("改为「私有」");
        }
    });
    let note = if original == DEFAULT_AGENT_VISIBILITY {
        "仅自己可见。".to_owned()
    } else {
        format!("当前为「{}」：可改为「私有」。", visibility_label(original))
    };
    ui.label(
        RichText::new(note)
            .size(theme.font_small())
            .color(colors.muted),
    );
    changed
}

/// 弹窗本帧动作（由 [`agent_create_dialog`] 返回，绘制结束后应用到 app）。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AgentCreateAction {
    /// 提交创建（先本地校验，再入队 `UiCommand::CreateAgent`）。
    Submit,
    /// 取消/关闭弹窗。
    Cancel,
}

/// 绘制「新建 Agent」弹窗（[`ModalFrame`]：居中、背景遮罩、点击遮罩/Esc 关闭）。
///
/// 返回本帧动作；文本编辑直接写回 `dialog.name`。提交中「创建」「取消」**两个按钮都禁用**
/// （防重复提交 + 防在途时关掉弹窗导致结果无处回填）；宽度/按钮尺寸/间距全部取 theme token
/// （[`ModalFrame`] / [`ThemeTokens::modal_width`] / [`ThemeTokens::dialog_button_size`] /
/// `dialog_action_gap`）。
pub fn agent_create_dialog(
    ctx: &egui::Context,
    theme: &ThemeTokens,
    dialog: &mut AgentCreateDialog,
) -> Option<AgentCreateAction> {
    let colors = theme.colors;
    let sizes = theme.sizes;
    let mut action = None;
    let name_valid = validate_agent_name_input(&dialog.name).is_ok();
    let submitting = dialog.submitting;
    let outcome = ModalFrame::new("pod_agent_create_modal", "＋ 新建 Agent")
        .confirm_label(if submitting { "创建中…" } else { "创建" })
        .confirm_enabled(!submitting && name_valid)
        .cancel_enabled(!submitting)
        .show(ctx, theme, |ui, _controls| {
            ui.label(
                RichText::new("创建后归当前账号所有；接入桥接后即可收发消息。")
                    .size(theme.font_small())
                    .color(colors.muted),
            );
            ui.add_space(sizes.space_m);

            let name_response = agent_name_field(
                ui,
                theme,
                &mut dialog.name,
                submitting,
                DEFAULT_AGENT_NAME,
                &mut dialog.error,
            );

            ui.add_space(sizes.space_s);
            // 创建时可见性固定 private：控件置灰展示，不允许切到 friends/group（R1 未实现 04 分册）。
            visibility_selector(
                ui,
                theme,
                &mut dialog.visibility,
                DEFAULT_AGENT_VISIBILITY,
                false,
                submitting,
            );

            if let Some(error) = &dialog.error {
                error_label(ui, theme, error.as_str());
            }
            name_response
        });
    if outcome.buttons.confirm_clicked() {
        action = Some(AgentCreateAction::Submit);
    }
    if outcome.buttons.cancel_clicked() {
        action = Some(AgentCreateAction::Cancel);
    }
    // Enter 提交（输入框聚焦时），Esc 由 ModalFrame 统一处理（关闭 = 取消）。
    if !submitting
        && outcome.content.lost_focus()
        && ctx.input(|input| input.key_pressed(egui::Key::Enter))
    {
        action = Some(AgentCreateAction::Submit);
    }
    if action.is_none() && outcome.closed {
        action = Some(AgentCreateAction::Cancel);
    }
    action
}

/// 「编辑 Agent」弹窗状态（1.0.0-rc3 · task-94；`None` = 弹窗关闭）。
///
/// 打开时从列表行快照初始化名字/可见性；提交走 `UiCommand::UpdateAgent`（`PATCH /agents/{id}`，
/// 协议 05 §3.3），成功/失败由 `WorkerEvent::AgentUpdated` / `AgentUpdateFailed` 回填。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AgentEditDialog {
    /// 被编辑的 `a{n}`（PATCH 路径）。
    pub agent_id: String,
    /// 打开弹窗时的名字（原地保存，供删除确认文案展示；不随输入框编辑变化）。
    pub original_name: String,
    /// 名字输入（1–32；提交前 trim）。
    pub name: String,
    /// 可见性（R1 只有 `private` 有实际意义；非 private 旧数据可改为 private）。
    pub visibility: String,
    /// 打开弹窗时的可见性（决定 PATCH 是否携带 `visibility`：未改动则不改）。
    pub original_visibility: String,
    /// 提交中（「保存」「取消」两个按钮都禁用，等 worker 事件回填）。
    pub submitting: bool,
    /// 弹窗内错误条（本地校验失败或服务端错误码/文案）。
    pub error: Option<String>,
    /// 是否处于「删除联系人」普通二次确认步骤（M4 §3.2；危险色确认，非数字确认）。
    pub confirm_delete: bool,
    /// 删除请求在途（确认/取消按钮置灰，等待 `AgentDeleted`/`AgentDeleteFailed`）。
    pub deleting: bool,
}

impl AgentEditDialog {
    /// 由列表行（agent 摘要）构造：名字/可见性预填当前值。
    #[must_use]
    pub fn from_agent(agent: &AgentSummary) -> Self {
        Self {
            agent_id: agent.agent_id.clone(),
            original_name: agent.name.clone(),
            name: agent.name.clone(),
            visibility: agent.visibility.clone(),
            original_visibility: agent.visibility.clone(),
            submitting: false,
            error: None,
            confirm_delete: false,
            deleting: false,
        }
    }
}

/// 编辑弹窗提交内容（纯函数，便于单测）：返回 `(name, visibility)`。
///
/// - 名字走与创建一致的本地校验（trim 后 1–32 码点、无控制字符）；
/// - `visibility` **只在用户改动过时上送**（`Some` 必须是 R1 唯一取值 `private`）：
///   未改动 → `None`（PATCH 不带该字段，不误改旧数据；旧数据当前值可以是 friends/group）。
pub fn agent_edit_payload(dialog: &AgentEditDialog) -> Result<(String, Option<String>), String> {
    let name = validate_agent_name_input(&dialog.name)?;
    if dialog.visibility == dialog.original_visibility {
        return Ok((name, None));
    }
    if !R1_AGENT_VISIBILITIES.contains(&dialog.visibility.as_str()) {
        return Err(format!("当前版本仅支持私有可见性：{}", dialog.visibility));
    }
    Ok((name, Some(dialog.visibility.clone())))
}

/// 编辑弹窗本帧动作（由 [`agent_edit_dialog`] 返回，绘制结束后应用到 app）。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AgentEditAction {
    /// 提交保存（先本地校验，再入队 `UiCommand::UpdateAgent`）。
    Submit,
    /// 点「删除联系人…」→ 进入普通二次确认步骤（不直接发命令）。
    RequestDelete,
    /// 在删除确认步骤点「删除联系人」→ 入队 `UiCommand::DeleteAgent`。
    ConfirmDelete,
    /// 在删除确认步骤点「取消」/ Esc → 返回编辑步骤（不删除）。
    CancelDelete,
    /// 取消/关闭弹窗。
    Cancel,
}

/// 绘制「编辑 Agent」弹窗（与创建弹窗同一套组件/token：宽度/按钮尺寸/间距）。
///
/// 可改名字（1–32）；可见性 R1 只有 `private` 有实际意义，friends/group 展示但置灰并注明 R2。
///
/// M4 §3.2：新增「删除联系人…」→ **同一弹窗内**的普通二次确认（危险色确认按钮，非数字确认）：
/// 文案明确「仅删除此联系人、保留历史消息、不影响桥接与其它联系人」，不出现「解绑」；
/// 不默认聚焦危险按钮、不把 Enter 绑定为确认。Esc/取消在确认步骤返回编辑步骤（不删除）。
pub fn agent_edit_dialog(
    ctx: &egui::Context,
    theme: &ThemeTokens,
    dialog: &mut AgentEditDialog,
) -> Option<AgentEditAction> {
    let colors = theme.colors;
    let sizes = theme.sizes;
    let mut action = None;
    let name_valid = validate_agent_name_input(&dialog.name).is_ok();
    let submitting = dialog.submitting;
    let deleting = dialog.deleting;
    let busy = submitting || deleting;
    let confirm_delete = dialog.confirm_delete;
    let mut requested_delete = false;

    // 两个步骤共用 `ModalOutcome<bool>`：`content` = 编辑步骤名字输入框是否刚失焦（供 Enter 提交）。
    let outcome = if confirm_delete {
        ModalFrame::new("pod_agent_delete_modal", "删除联系人？")
            .danger_title()
            .confirm_label(if deleting {
                "删除中…"
            } else {
                "删除联系人"
            })
            .confirm_style(ActionStyle::Danger)
            .confirm_enabled(!busy)
            .cancel_enabled(!busy)
            .show(ctx, theme, |ui, _controls| {
                ui.label(
                    RichText::new(format!(
                        "将删除联系人「{}」（{}）。",
                        dialog.original_name, dialog.agent_id
                    ))
                    .size(theme.font_body())
                    .color(colors.text),
                );
                ui.add_space(sizes.space_s);
                ui.label(
                    RichText::new(
                        "仅删除此联系人：历史消息保留；不影响桥接及其它联系人，\
                         也不改动设备与凭证。删除后该联系人不可恢复，旧会话保留但无法继续发送。",
                    )
                    .size(theme.font_small())
                    .color(colors.muted),
                );
                if let Some(error) = &dialog.error {
                    error_label(ui, theme, error.as_str());
                }
                false
            })
    } else {
        ModalFrame::new("pod_agent_edit_modal", "编辑 Agent")
            .confirm_label(if submitting { "保存中…" } else { "保存" })
            .confirm_enabled(!busy && name_valid)
            .cancel_enabled(!busy)
            .show(ctx, theme, |ui, _controls| {
                ui.label(
                    RichText::new(format!(
                        "改名随时可用（1–{} 字符）；保存后立刻生效。",
                        AGENT_NAME_MAX_CHARS
                    ))
                    .size(theme.font_small())
                    .color(colors.muted),
                );
                ui.add_space(sizes.space_m);

                let name_response = agent_name_field(
                    ui,
                    theme,
                    &mut dialog.name,
                    busy,
                    DEFAULT_AGENT_NAME,
                    &mut dialog.error,
                );

                ui.add_space(sizes.space_s);
                visibility_selector(
                    ui,
                    theme,
                    &mut dialog.visibility,
                    &dialog.original_visibility,
                    true,
                    busy,
                );

                if let Some(error) = &dialog.error {
                    error_label(ui, theme, error.as_str());
                }

                // M4 §3.2：删除入口（普通二次确认步骤；只删除当前这一个联系人，不解绑桥接）。
                ui.add_space(sizes.space_m);
                ui.separator();
                let delete_button = buttons::button(
                    theme,
                    ButtonKind::Danger,
                    ButtonSize::Regular,
                    "删除联系人…",
                );
                if ui
                    .add_enabled(!busy, delete_button)
                    .on_hover_text("仅删除此联系人；历史消息保留，不影响桥接或其它联系人")
                    .clicked()
                {
                    requested_delete = true;
                }
                name_response.lost_focus()
            })
    };

    if confirm_delete {
        // 普通二次确认：危险按钮不是默认焦点；不把 Enter 绑定为「确认删除」。
        if outcome.buttons.confirm_clicked() {
            action = Some(AgentEditAction::ConfirmDelete);
        }
        if outcome.buttons.cancel_clicked() {
            action = Some(AgentEditAction::CancelDelete);
        }
        if action.is_none() && outcome.closed {
            action = Some(AgentEditAction::CancelDelete);
        }
    } else {
        if outcome.buttons.confirm_clicked() {
            action = Some(AgentEditAction::Submit);
        }
        if outcome.buttons.cancel_clicked() {
            action = Some(AgentEditAction::Cancel);
        }
        if !busy && outcome.content && ctx.input(|input| input.key_pressed(egui::Key::Enter)) {
            action = Some(AgentEditAction::Submit);
        }
        if requested_delete {
            action = Some(AgentEditAction::RequestDelete);
        }
        if action.is_none() && outcome.closed {
            action = Some(AgentEditAction::Cancel);
        }
    }
    action
}
