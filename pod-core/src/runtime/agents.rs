//! 自有 agent 只读快照与 `dm_agent` 会话解析（1.0.0 联系人页 · `desktop/01` §3.2）。
//!
//! # 职责（core/01 §6.2：小对象只读快照；UI 不保留权威副本）
//!
//! - [`AgentSummary`]：`GET /agents` 的 agent 摘要 + 本地已知的 `dm_agent` 会话 id；
//! - [`dm_agent_conversation`]：纯函数，在本地会话行里找「成员含该 agent」的 `dm_agent` 会话；
//! - 网络/落库由 [`Core::list_agents`][crate::runtime::Core::list_agents] 与
//!   [`Core::ensure_dm_agent_conversation`][crate::runtime::Core::ensure_dm_agent_conversation]
//!   负责（本模块只做数据映射，不做 I/O）。
//!
//! R1（单账号）只读：不提供好友/群/agent 管理动作（P3 · 阶段 R2）；资料字段（name/avatar）
//! 取服务端 `GET /agents` 快照，缺省退化到 `agentId`。
//!
//! 1.0.0-rc2 起补**新建 agent** 的纯校验（[`validate_agent_name`] /
//! [`validate_agent_visibility`]）：协议 05 §3.1 的本地快速失败（1–32 码点、无控制字符；
//! R1 可见性只允许 `private`）；真正的网络写入在
//! [`Core::create_agent`][crate::runtime::Core::create_agent]，本模块仍不做 I/O。

use crate::db;
use crate::error::CoreError;
use crate::net::dto::Agent;
use crate::protocol::errors::codes;
use crate::protocol::types::{ConversationType, MemberKind};

/// agent 承载状态（`GET /agents` 的 `attachment.status` + `online` 的稳定投影）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AgentAttachState {
    /// `attachment.status == "attached"` 且 `online == true`（桥接在线，可即时回复）。
    AttachedOnline,
    /// `attached` 但桥接离线（消息会排队，等桥接恢复）。
    AttachedOffline,
    /// 无承载（`attachment == null` 或 `status != "attached"`）：消息不会被消费。
    Detached,
}

impl AgentAttachState {
    /// 由 `Agent` DTO 判定承载状态（未知取值按 `Detached`，不 panic）。
    #[must_use]
    pub fn from_agent(agent: &Agent) -> Self {
        match &agent.attachment {
            Some(attachment) if attachment.status == "attached" => {
                if agent.online {
                    Self::AttachedOnline
                } else {
                    Self::AttachedOffline
                }
            }
            _ => Self::Detached,
        }
    }
}

/// agent 名字长度上限（码点；协议 05 §3.1 冻结 1–32 字符）。
pub const AGENT_NAME_MAX_CHARS: usize = 32;

/// 新建 agent 的默认名字（UI 弹窗预填；协议不规定默认值，仅本机体验约定）。
pub const DEFAULT_AGENT_NAME: &str = "我的助手";

/// R1 支持的可见性取值：只有 `private`（协议 05 §3.1 允许三值，但 friends/group 依赖
/// 04 分册的 grants/visibility 语义，R1 未实现，故本地拒绝）。
pub const R1_AGENT_VISIBILITIES: [&str; 1] = ["private"];

/// 默认可见性（协议 05 §3.1：缺省 `private`，隐私最严）。
pub const DEFAULT_AGENT_VISIBILITY: &str = R1_AGENT_VISIBILITIES[0];

/// 校验并规范化 agent 名字（`POST /agents` 的 `name`，协议 05 §3.1）。
///
/// 规则：`trim` 后 1–32 个码点、不含控制字符（换行/制表等会破坏列表与日志）；
/// 失败返回协议 400 `invalid_agent_name`（**本地快速失败**，服务端仍会权威校验）。
pub fn validate_agent_name(raw: &str) -> Result<String, CoreError> {
    let name = raw.trim();
    let count = name.chars().count();
    if count == 0 || count > AGENT_NAME_MAX_CHARS {
        return Err(CoreError::Protocol {
            status: 400,
            code: codes::INVALID_AGENT_NAME.to_owned(),
            message: format!("agent 名字应为 1–{AGENT_NAME_MAX_CHARS} 个字符（协议 05 §3.1）"),
            retryable: false,
            details: None,
        });
    }
    if name.chars().any(char::is_control) {
        return Err(CoreError::Protocol {
            status: 400,
            code: codes::INVALID_AGENT_NAME.to_owned(),
            message: "agent 名字不能包含换行/控制字符（协议 05 §3.1）".to_owned(),
            retryable: false,
            details: None,
        });
    }
    Ok(name.to_owned())
}

/// 校验并规范化 agent 可见性（`POST /agents` 的 `visibility`，协议 05 §3.1）。
///
/// 缺省 `private`；R1 只允许 `private`（friends/group 需 04 分册），其它取值本地返回
/// 400 `invalid_visibility`（不把明显越权的请求带到网络层）。
pub fn validate_agent_visibility(raw: Option<&str>) -> Result<String, CoreError> {
    let value = raw.map_or(DEFAULT_AGENT_VISIBILITY, str::trim);
    if R1_AGENT_VISIBILITIES.contains(&value) {
        return Ok(value.to_owned());
    }
    Err(CoreError::Protocol {
        status: 400,
        code: codes::INVALID_VISIBILITY.to_owned(),
        message: format!(
            "R1 仅支持 visibility=private（friends/group 需 04 分册可见性/grants）：{value}"
        ),
        retryable: false,
        details: None,
    })
}

/// 自有 agent 的只读摘要（UI 联系人页/资料页只读消费）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AgentSummary {
    /// `a{n}`。
    pub agent_id: String,
    /// 展示名（1–32；缺省退化到 `agent_id`）。
    pub name: String,
    /// 头像（可为空串）。
    pub avatar: String,
    /// 可见性（`private` / `friends` / `group`；只读展示）。
    pub visibility: String,
    /// 承载状态（attached / detached + 在线）。
    pub attach: AgentAttachState,
    /// 承载 harness `h{n}`（`None` = 未承载）。
    pub harness_id: Option<String>,
    /// 本地已知的 `dm_agent` 会话（`c{n}`；`None` = 尚未创建/未同步，点开时再建）。
    pub conversation_id: Option<String>,
}

impl AgentSummary {
    /// agent DTO → 摘要（`conversation_id` 由调用方按本地会话解析结果注入）。
    #[must_use]
    pub fn from_dto(agent: &Agent, conversation_id: Option<String>) -> Self {
        let name = if agent.name.trim().is_empty() {
            agent.agent_id.clone()
        } else {
            agent.name.clone()
        };
        Self {
            agent_id: agent.agent_id.clone(),
            name,
            avatar: agent.avatar.clone(),
            visibility: agent.visibility.clone(),
            attach: AgentAttachState::from_agent(agent),
            harness_id: agent
                .attachment
                .as_ref()
                .map(|attachment| attachment.harness_id.clone())
                .filter(|harness_id| !harness_id.is_empty()),
            conversation_id,
        }
    }

    /// 是否已接入（attached；在线与否看 [`Self::attach`]）。
    #[must_use]
    pub fn is_attached(&self) -> bool {
        matches!(
            self.attach,
            AgentAttachState::AttachedOnline | AgentAttachState::AttachedOffline
        )
    }
}

/// 在本地会话行里找该 agent 的 `dm_agent` 会话（成员含 `kind=agent, id=a{n}`）。
///
/// 只认协议 `type` 字段 + 成员快照（**禁止**按标题/前缀猜，草案 §4.1）；多个命中时取
/// `updated_at` 最新的一个（防御历史重复会话）。
#[must_use]
pub fn dm_agent_conversation<'a>(
    conversations: &'a [db::Conversation],
    agent_id: &str,
) -> Option<&'a db::Conversation> {
    conversations
        .iter()
        .filter(|conversation| {
            conversation.conversation_type == ConversationType::DmAgent
                && conversation
                    .members
                    .iter()
                    .any(|member| member.kind == MemberKind::Agent && member.id == agent_id)
        })
        .max_by_key(|conversation| conversation.updated_at)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::net::dto::AgentAttachment;
    use crate::protocol::types::{ConversationMember, ConversationType, MemberKind, MemberRole};

    fn agent(id: &str, online: bool, attachment: Option<AgentAttachment>) -> Agent {
        Agent {
            agent_id: id.to_owned(),
            owner_account_id: "acc0000000001".to_owned(),
            name: format!("助手 {id}"),
            avatar: "🤖".to_owned(),
            visibility: "private".to_owned(),
            created_at: 0,
            deleted_at: None,
            online,
            attachment,
        }
    }

    fn attached(harness: &str) -> AgentAttachment {
        AgentAttachment {
            harness_id: harness.to_owned(),
            status: "attached".to_owned(),
            attached_at: 0,
            detached_at: None,
            slot: None,
        }
    }

    fn conversation(
        id: &str,
        conversation_type: ConversationType,
        members: &[(&str, &str)],
        updated_at: i64,
    ) -> db::Conversation {
        db::Conversation {
            conversation_id: id.to_owned(),
            conversation_type,
            title: id.to_owned(),
            avatar: None,
            last_seq: 0,
            local_floor_seq: 0,
            unread_count: 0,
            last_message_at: 0,
            last_preview: None,
            draft_text: String::new(),
            muted: false,
            pinned_at: None,
            hidden_at: None,
            members: members
                .iter()
                .map(|(kind, id)| ConversationMember {
                    kind: if *kind == "agent" {
                        MemberKind::Agent
                    } else {
                        MemberKind::Account
                    },
                    id: (*id).to_owned(),
                    role: MemberRole::Member,
                    display_name: String::new(),
                    avatar: String::new(),
                    joined_at: 0,
                })
                .collect(),
            settings: serde_json::Value::Null,
            updated_at,
        }
    }

    #[test]
    fn attach_state_projects_status_and_online() {
        assert_eq!(
            AgentAttachState::from_agent(&agent("a1", true, Some(attached("h1")))),
            AgentAttachState::AttachedOnline
        );
        assert_eq!(
            AgentAttachState::from_agent(&agent("a1", false, Some(attached("h1")))),
            AgentAttachState::AttachedOffline
        );
        assert_eq!(
            AgentAttachState::from_agent(&agent("a1", true, None)),
            AgentAttachState::Detached,
            "无承载即便 online 标记为真也算未接入（防御服务端不一致）"
        );
    }

    #[test]
    fn summary_falls_back_to_agent_id_name() {
        let mut dto = agent("a7", false, None);
        dto.name.clear();
        let summary = AgentSummary::from_dto(&dto, None);
        assert_eq!(summary.name, "a7");
        assert!(!summary.is_attached());
        assert_eq!(summary.harness_id, None);
        // attached 摘要带 harness id。
        let summary =
            AgentSummary::from_dto(&agent("a1", true, Some(attached("h9"))), Some("c3".into()));
        assert!(summary.is_attached());
        assert_eq!(summary.harness_id.as_deref(), Some("h9"));
        assert_eq!(summary.conversation_id.as_deref(), Some("c3"));
    }

    #[test]
    fn dm_agent_conversation_matches_by_members_and_type() {
        let conversations = vec![
            conversation(
                "c1",
                ConversationType::DmUser,
                &[("account", "acc0000000001"), ("account", "acc0000000002")],
                10,
            ),
            conversation(
                "c2",
                ConversationType::DmAgent,
                &[("account", "acc0000000001"), ("agent", "a1")],
                20,
            ),
            conversation(
                "c3",
                ConversationType::DmAgent,
                &[("account", "acc0000000001"), ("agent", "a2")],
                30,
            ),
        ];
        let hit = dm_agent_conversation(&conversations, "a1").expect("命中 dm_agent");
        assert_eq!(hit.conversation_id, "c2");
        assert_eq!(dm_agent_conversation(&conversations, "a9"), None);
        // dm_user 里出现同 id 的 agent 成员也必须是 dm_agent 才算（按 type + 成员判定）。
        let mixed = vec![conversation(
            "c4",
            ConversationType::Group,
            &[("agent", "a1")],
            40,
        )];
        assert_eq!(dm_agent_conversation(&mixed, "a1"), None);
    }

    #[test]
    fn duplicate_dm_agent_conversations_take_latest_update() {
        let conversations = vec![
            conversation(
                "c1",
                ConversationType::DmAgent,
                &[("account", "acc0000000001"), ("agent", "a1")],
                10,
            ),
            conversation(
                "c2",
                ConversationType::DmAgent,
                &[("account", "acc0000000001"), ("agent", "a1")],
                50,
            ),
        ];
        assert_eq!(
            dm_agent_conversation(&conversations, "a1").map(|row| row.conversation_id.as_str()),
            Some("c2")
        );
    }

    // -----------------------------------------------------------------
    // 新建 agent 的本地校验（1.0.0-rc2；协议 05 §3.1）
    // -----------------------------------------------------------------

    /// 断言是协议 400 + 指定机读码（本地快速失败不产生网络请求）。
    fn assert_protocol_error(result: Result<String, CoreError>, code: &str) {
        let CoreError::Protocol {
            status,
            code: actual,
            ..
        } = result.expect_err("应返回协议错误")
        else {
            panic!("期望 CoreError::Protocol，实际其它变体");
        };
        assert_eq!(status, 400);
        assert_eq!(actual, code);
    }

    #[test]
    fn agent_name_validation_trims_and_limits_to_32_chars() {
        assert_eq!(
            validate_agent_name("  我的助手  ").expect("合法名字"),
            "我的助手",
            "名字必须 trim 后保存"
        );
        assert_eq!(DEFAULT_AGENT_NAME, "我的助手");
        assert_eq!(validate_agent_name(DEFAULT_AGENT_NAME).unwrap(), "我的助手");
        // 32 个码点合法（中文/emoji 都按码点计）。
        assert!(validate_agent_name(&"名".repeat(32)).is_ok());
        assert!(validate_agent_name(&"🤖".repeat(32)).is_ok());
        // 空/全空白/33 码点 → invalid_agent_name。
        for bad in [String::new(), "   ".to_owned(), "名".repeat(33)] {
            assert_protocol_error(validate_agent_name(&bad), codes::INVALID_AGENT_NAME);
        }
        // 控制字符（换行/制表/控制码）破坏列表与日志：一律拒绝。
        for bad in ["a\nb", "a\tb", "a\rb", "a\u{7}b"] {
            assert_protocol_error(validate_agent_name(bad), codes::INVALID_AGENT_NAME);
        }
    }

    #[test]
    fn agent_visibility_is_private_only_in_r1() {
        assert_eq!(
            validate_agent_visibility(None).expect("缺省 private"),
            DEFAULT_AGENT_VISIBILITY
        );
        assert_eq!(
            validate_agent_visibility(Some(" private ")).unwrap(),
            "private"
        );
        for unsupported in ["friends", "group", "public", ""] {
            assert_protocol_error(
                validate_agent_visibility(Some(unsupported)),
                codes::INVALID_VISIBILITY,
            );
        }
    }
}
