//! 动态 DTO 与本地校验（`protocol/07-moments-reserved.md` §3，字段冻结）。
//!
//! 本模块只做数据映射与**客户端预校验**：字段名与协议 camelCase 一一对应，未知字段忽略
//! （前向兼容，core/01 §4）；校验失败只用于本地快速失败。1.0.0 本地动态以本地校验为准，
//! 服务端实现后仍是权威（P3）。这里不产生 id、不取时间、不做 I/O。

use serde::{Deserialize, Serialize};

use crate::protocol::tolerant_str_enum;
use crate::protocol::types::{AttachmentRef, MessageAttachment};

/// 单条动态正文上限（protocol/07 §1：≤4000 码点，与消息正文同口径）。
pub const MAX_MOMENT_TEXT_CHARS: usize = 4000;

/// 单条动态附件上限（protocol/07 §1：`MessageAttachment[]`，≤9 个）。
pub const MAX_MOMENT_ATTACHMENTS: usize = 9;

/// `momentId` 前缀（protocol/07 §1：`mo{n}`）。
pub const MOMENT_ID_PREFIX: &str = "mo";

/// `agentId` 前缀（protocol/04/07：`a{n}`；以 agent 身份发布动态时携带）。
pub const AGENT_ID_PREFIX: &str = "a";

/// `clientMomentId` 上限（幂等键；与消息 `clientMsgId` 同口径 1–64，protocol/07 §1）。
pub const MAX_CLIENT_MOMENT_ID_LEN: usize = 64;

/// 本地 id / 游标数字段的十进制位数上限（防超长输入；与服务端 id 形态一致）。
const MAX_ID_DIGITS: usize = 12;

tolerant_str_enum! {
    /// 动态发布者类型（protocol/07 §3：`account` / `agent`）。
    pub enum MomentAuthorKind {
        Account => "account",
        Agent => "agent",
    }
}

tolerant_str_enum! {
    /// 动态可见性（protocol/07 §1/§3：`private` 先行，`friends`/`group` 随 R2 开放）。
    pub enum MomentVisibility {
        Private => "private",
        Friends => "friends",
        Group => "group",
    }
}

impl Default for MomentVisibility {
    /// 缺省可见性 = `private`（protocol/07 §1 `DEFAULT 'private'`）。
    fn default() -> Self {
        Self::Private
    }
}

/// 发布者快照（protocol/07 §3：`{kind, id, name, avatar}`）。
///
/// agent 的 `name`/`avatar` 取**发布时**快照，后续改名不回溯（与消息 `Sender` 同思路）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct MomentAuthor {
    /// `account` / `agent`。
    pub kind: MomentAuthorKind,
    /// 13 字符 accountId（account）/ `a{n}`（agent）。
    pub id: String,
    /// 显示名快照。
    #[serde(default)]
    pub name: String,
    /// 头像快照（P2 为占位文字，P3 取附件/头像通道）。
    #[serde(default)]
    pub avatar: String,
}

impl MomentAuthor {
    /// 构造账号本人作者快照。
    #[must_use]
    pub fn account(
        id: impl Into<String>,
        name: impl Into<String>,
        avatar: impl Into<String>,
    ) -> Self {
        Self {
            kind: MomentAuthorKind::Account,
            id: id.into(),
            name: name.into(),
            avatar: avatar.into(),
        }
    }

    /// 构造 agent 作者快照（harness 以 agent 身份发布，protocol/07 §2）。
    #[must_use]
    pub fn agent(
        id: impl Into<String>,
        name: impl Into<String>,
        avatar: impl Into<String>,
    ) -> Self {
        Self {
            kind: MomentAuthorKind::Agent,
            id: id.into(),
            name: name.into(),
            avatar: avatar.into(),
        }
    }

    /// 是否为 agent 发布。
    #[must_use]
    pub fn is_agent(&self) -> bool {
        self.kind == MomentAuthorKind::Agent
    }
}

/// 一条动态（protocol/07 §3 冻结 DTO；`attachments` 复用消息附件快照 `kind=chat`）。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Moment {
    /// `mo{n}`。
    pub id: String,
    /// 发布者快照。
    pub author: MomentAuthor,
    /// 正文（≤4000 码点，可为空串——纯图片动态）。
    #[serde(default)]
    pub text: String,
    /// 附件快照（≤9；图片走附件通道，protocol/07 §2）。
    #[serde(default)]
    pub attachments: Vec<MessageAttachment>,
    /// 服务端时钟毫秒（不保证单调，仅展示/排序依据 `createdAt+id`）。
    pub created_at: i64,
    /// 可见性（P2/P3 仅 `private`）。
    #[serde(default)]
    pub visibility: MomentVisibility,
}

/// 一页动态（protocol/07 §3：`{items, hasMore, cursor?}`；按 `createdAt+id` 倒序）。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct MomentPage {
    /// 本页动态（倒序）。
    #[serde(default)]
    pub items: Vec<Moment>,
    /// 是否还有下一页。
    #[serde(default)]
    pub has_more: bool,
    /// 下一页游标（`None` = 没有更多；编码见 [`crate::moments::MomentCursor`]）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cursor: Option<String>,
}

/// 发布动态请求（protocol/07 §3：`POST /moments`，P3 实现；P2 仅本地演示）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CreateMomentRequest {
    /// 正文（可空，与 `attachments` 至少一个非空；≤4000 码点）。
    #[serde(default)]
    pub text: String,
    /// 已上传附件的引用（≤9；先 `POST /attachments` 拿 fileId，protocol/07 §2）。
    #[serde(default)]
    pub attachments: Vec<AttachmentRef>,
    /// harness 以 agent 身份发布时的 `a{n}`（须属本账号且 attached）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub agent_id: Option<String>,
    /// 幂等键（harness 侧生成；同值重放不新增行，protocol/07 §1 唯一索引）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub client_moment_id: Option<String>,
    /// 可见性（发布时只允许 `private`；friends/group 随 R2 开放）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub visibility: Option<MomentVisibility>,
}

/// 动态本地预校验错误（只用于客户端快速失败；P3 以服务端 `code` 为准）。
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum MomentError {
    /// `momentId` 形态非法（应为 `mo{n}`）。
    #[error("动态 id 格式非法（应为 mo{{n}}）：{0}")]
    InvalidMomentId(String),
    /// 正文超长。
    #[error("动态正文超过 {} 码点：{actual}", MAX_MOMENT_TEXT_CHARS)]
    TextTooLong {
        /// 实际码点数。
        actual: usize,
    },
    /// 附件过多。
    #[error("动态附件超过 {} 个：{actual}", MAX_MOMENT_ATTACHMENTS)]
    TooManyAttachments {
        /// 实际附件数。
        actual: usize,
    },
    /// 正文与附件同时为空。
    #[error("动态内容为空：正文与附件至少一个非空")]
    EmptyMoment,
    /// `clientMomentId` 形态非法。
    #[error("clientMomentId 非法（1–64 个 [A-Za-z0-9_-]）：{0}")]
    InvalidClientMomentId(String),
    /// `agentId` 形态非法。
    #[error("agentId 格式非法（应为 a{{n}}）：{0}")]
    InvalidAgentId(String),
    /// 分页游标非法。
    #[error("动态分页游标非法：{0}")]
    InvalidCursor(String),
    /// 发布时使用了尚未开放的可见性。
    #[error("动态可见性 {0} 未开放（P2/P3 仅 private）")]
    VisibilityNotSupported(MomentVisibility),
}

/// 校验 `momentId` 形态：`mo{n}`（1–12 位十进制）。
pub fn validate_moment_id(raw: &str) -> Result<(), MomentError> {
    if is_prefixed_numeric_id(raw, MOMENT_ID_PREFIX) {
        Ok(())
    } else {
        Err(MomentError::InvalidMomentId(raw.to_owned()))
    }
}

/// `agentId` 形态：`a{n}`（1–12 位十进制；protocol/07 §2 `agentId` 复用协议的 agent id）。
#[must_use]
pub fn is_valid_agent_id(raw: &str) -> bool {
    is_prefixed_numeric_id(raw, AGENT_ID_PREFIX)
}

/// `clientMomentId` 形态：1–64 个 `[A-Za-z0-9_-]`（与消息 `clientMsgId` 同口径）。
#[must_use]
pub fn is_valid_client_moment_id(raw: &str) -> bool {
    !raw.is_empty()
        && raw.len() <= MAX_CLIENT_MOMENT_ID_LEN
        && raw
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || byte == b'_' || byte == b'-')
}

fn is_prefixed_numeric_id(raw: &str, prefix: &str) -> bool {
    raw.strip_prefix(prefix).is_some_and(|digits| {
        !digits.is_empty()
            && digits.len() <= MAX_ID_DIGITS
            && digits.bytes().all(|byte| byte.is_ascii_digit())
    })
}

/// 正文校验（发布/编辑共用）：≤4000 码点（是否允许空白由调用方按场景决定）。
pub fn validate_moment_text(text: &str) -> Result<(), MomentError> {
    let text_chars = text.chars().count();
    if text_chars > MAX_MOMENT_TEXT_CHARS {
        return Err(MomentError::TextTooLong { actual: text_chars });
    }
    Ok(())
}

/// 发布前本地校验（字段级规则见 protocol/07 §1/§3）。
///
/// 规则：正文 ≤4000 码点、附件 ≤9、正文（去空白后）与附件至少一个非空、
/// `clientMomentId` / `agentId` 形态合法、发布可见性只能是 `private`。
pub fn validate_create(request: &CreateMomentRequest) -> Result<(), MomentError> {
    validate_moment_text(&request.text)?;
    if request.attachments.len() > MAX_MOMENT_ATTACHMENTS {
        return Err(MomentError::TooManyAttachments {
            actual: request.attachments.len(),
        });
    }
    if request.text.trim().is_empty() && request.attachments.is_empty() {
        return Err(MomentError::EmptyMoment);
    }
    if let Some(client_moment_id) = &request.client_moment_id
        && !is_valid_client_moment_id(client_moment_id)
    {
        return Err(MomentError::InvalidClientMomentId(client_moment_id.clone()));
    }
    if let Some(agent_id) = &request.agent_id
        && !is_valid_agent_id(agent_id)
    {
        return Err(MomentError::InvalidAgentId(agent_id.clone()));
    }
    if let Some(visibility) = &request.visibility
        && *visibility != MomentVisibility::Private
    {
        return Err(MomentError::VisibilityNotSupported(visibility.clone()));
    }
    Ok(())
}
