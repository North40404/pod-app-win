//! 联系人页纯数据类型与纯函数（`ui/contacts` 结构拆分 · task-109）。
//!
//! - 行视图 [`ContactRow`] / 接入状态 [`ContactStatus`]：`AgentSummary` → 列表行的只读投影；
//! - 可见性文案 [`visibility_label`]、空态文案 [`empty_hint`] / [`EMPTY_HINT_DETAIL`]、
//!   空态列宽 [`empty_state_wrap_width`]；
//! - 名字输入校验 [`validate_agent_name_input`]（与 `pod_core::runtime::validate_agent_name`
//!   同口径：UI 弹窗本地快速失败，core/服务端仍会权威校验）；
//! - 聊天页「未接入」提示 [`detached_agent_hint`]。
//!
//! 本模块不访问 [`crate::app::PodApp`]、不绘制 UI：只做行投影/文案/校验（纯函数便于单测）；
//! 弹窗状态与绘制见 [`super::dialog`]，页面绘制见 [`super::contacts_view`]。
//!
//! 分层约束（`desktop/01` §1.3）：不出现 HTTP/磁盘路径/SQL/密钥类型。

use pod_core::runtime::{AGENT_NAME_MAX_CHARS, AgentAttachState, AgentSummary};

use crate::theme::ThemeTokens;

/// 联系人行状态（接入 + 在线；`AgentAttachState` 的展示投影）。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ContactStatus {
    /// 已接入且桥接在线（可即时回复）。
    AttachedOnline,
    /// 已接入但桥接离线（消息排队等桥接恢复）。
    AttachedOffline,
    /// 未接入（消息不会被消费）。
    Detached,
}

impl ContactStatus {
    /// 由 agent 承载状态投影。
    #[must_use]
    pub const fn from_attach(state: AgentAttachState) -> Self {
        match state {
            AgentAttachState::AttachedOnline => Self::AttachedOnline,
            AgentAttachState::AttachedOffline => Self::AttachedOffline,
            AgentAttachState::Detached => Self::Detached,
        }
    }

    /// 状态文案（不单靠颜色：行内文字 + 右侧圆点）。
    #[must_use]
    pub const fn label(self) -> &'static str {
        match self {
            Self::AttachedOnline => "在线",
            Self::AttachedOffline => "已接入 · 桥接离线",
            Self::Detached => "未接入 · 桥接未接入",
        }
    }

    /// 是否在线（右侧圆点用 `success`，否则 `muted`）。
    #[must_use]
    pub const fn is_online(self) -> bool {
        matches!(self, Self::AttachedOnline)
    }
}

/// 联系人行视图（纯数据，便于单测空态/列表；绘制在 [`contacts_view`]）。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ContactRow {
    /// `a{n}`（仅内部定位/操作使用，**不在 UI 展示**；S4 §2.3）。
    pub agent_id: String,
    /// 展示名（缺省用「Agent」；不展示原始 id）。
    pub name: String,
    /// 头像字符（emoji 或名字首字）。
    pub avatar: String,
    /// 副标题：`可见性 · 状态`（账号 v2：联系人行不显示 `a{n}`）。
    pub subtitle: String,
    /// 接入状态。
    pub status: ContactStatus,
}

/// agent 列表 → 行视图（空列表返回空 Vec，由调用方显示空态）。
#[must_use]
pub fn contact_rows(agents: &[AgentSummary]) -> Vec<ContactRow> {
    agents
        .iter()
        .map(|agent| {
            let status = ContactStatus::from_attach(agent.attach);
            let name = if agent.name.trim().is_empty() {
                "Agent".to_owned()
            } else {
                agent.name.clone()
            };
            let avatar = if agent.avatar.trim().is_empty() {
                // 头像为空：优先后退到名字首字（不再兜底 agent_id 首字，避免把 a{n} 带进 UI）。
                name.chars()
                    .next()
                    .map_or_else(|| "🤖".to_owned(), |value| value.to_string())
            } else {
                agent.avatar.clone()
            };
            ContactRow {
                agent_id: agent.agent_id.clone(),
                name,
                // 账号 v2（S4 §2.3）：联系人行只显示名字/可见性/接入状态，不显示 `a{n}`。
                subtitle: format!(
                    "{} · {}",
                    visibility_label(&agent.visibility),
                    status.label()
                ),
                avatar,
                status,
            }
        })
        .collect()
}

/// 可见性文案（`private` / `friends` / `group`；未知取值原样展示）。
#[must_use]
pub fn visibility_label(visibility: &str) -> &str {
    match visibility {
        "private" => "私有",
        "friends" => "好友可见",
        "group" => "群可见",
        "" => "未知可见性",
        other => other,
    }
}

/// 空态文案（演示模式 / 未登录 / 已登录但无 agent）。
#[must_use]
pub const fn empty_hint(demo_mode: bool, authenticated: bool) -> &'static str {
    if demo_mode {
        "演示模式没有真实 agent 列表：登录真实服务器后查看"
    } else if !authenticated {
        "未登录：登录后自动加载自己的 agent"
    } else {
        "还没有 agent：点「＋ 新建 Agent」创建"
    }
}

/// 空态补充说明（创建/接入语义）。
pub const EMPTY_HINT_DETAIL: &str =
    "agent 创建后需要接入桥接才会显示「在线」；在此之前状态为「未接入」。";

/// 空态文案列宽（两侧各留 `space.l` 呼吸位；下限 `font_body × 8`，避免极窄窗口 1 字/行）。
///
/// 与 `egui::Label::wrap` 双保险：1.0.0-rc3 修复 rc2 在 306px 窄窗空态右侧被裁的问题
/// （根因是标题栏横向溢出把页面 Ui 撑宽，空态按被撑宽的宽度居中排版）。
#[must_use]
pub fn empty_state_wrap_width(theme: &ThemeTokens, available_width: f32) -> f32 {
    let min_width = theme.font_body() * 8.0;
    let available = available_width.max(min_width);
    (available - theme.sizes.space_l * 2.0).max(min_width)
}

/// 名字输入校验结果（纯函数；UI 弹窗本地快速失败，core/服务端仍会权威校验）。
///
/// 规则与 [`pod_core::runtime::validate_agent_name`] 一致：`trim` 后 1–32 个码点、
/// 不含换行/控制字符；返回规范化后的名字或可直接展示的中文错误。
pub fn validate_agent_name_input(raw: &str) -> Result<String, String> {
    let name = raw.trim();
    let count = name.chars().count();
    if count == 0 {
        return Err("名字不能为空".to_owned());
    }
    if count > AGENT_NAME_MAX_CHARS {
        return Err(format!(
            "名字最多 {AGENT_NAME_MAX_CHARS} 个字符（当前 {count}）"
        ));
    }
    if name.chars().any(char::is_control) {
        return Err("名字不能包含换行或控制字符".to_owned());
    }
    Ok(name.to_owned())
}

/// 聊天页「未接入」提示：选中会话是某 agent 的 `dm_agent` 且该 agent 未 attach 时返回文案。
///
/// 用于在发送前就把「等待桥接接入」讲清楚；真正发送仍由服务端返回 409
/// `agent_not_attached`（协议 05 §4.3：未接入不可发，但会话本身照常可打开）。
#[must_use]
pub fn detached_agent_hint(agents: &[AgentSummary], protocol_id: Option<&str>) -> Option<String> {
    let protocol_id = protocol_id?;
    let agent = agents
        .iter()
        .find(|agent| agent.conversation_id.as_deref() == Some(protocol_id))?;
    if agent.is_attached() {
        return None;
    }
    Some(format!(
        "{} 还未接入：等待桥接接入后才能收发消息。",
        agent.name
    ))
}
