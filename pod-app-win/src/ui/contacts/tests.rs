//! 联系人页测试（`ui/contacts` 结构拆分 · task-109：现有内联测试按主题拆出，数量不减少）。
//!
//! - [`types`]：行投影/接入状态/可见性文案/空态文案与列宽/名字校验/未接入提示；
//! - [`dialog`]：新建/编辑 Agent 弹窗（默认态/Esc/按钮流程/提交中/无头绘制）+ 通用弹窗按钮；
//! - [`page`]：联系人页绘制（空态/列表/错误条/窄窗不截断与换行回归）。

use pod_core::runtime::{AgentAttachState, AgentSummary};

mod dialog;
mod page;
mod types;

/// 测试用 agent 摘要（`conversation_id` 缺省为 `None`；需要时调用方改写）。
fn agent(id: &str, name: &str, avatar: &str, attach: AgentAttachState) -> AgentSummary {
    AgentSummary {
        agent_id: id.to_owned(),
        name: name.to_owned(),
        avatar: avatar.to_owned(),
        visibility: "private".to_owned(),
        attach,
        harness_id: Some("h1".to_owned()),
        conversation_id: None,
    }
}
