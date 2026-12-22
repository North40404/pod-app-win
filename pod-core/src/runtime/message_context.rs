//! 历史引用只读上下文窗口（task-111）：两阶段、锁外网络、transient 无 DB 写。
//!
//! `begin_message_context`（短锁）捕获 ApiClient + auth generation/account/args；
//! `MessageContextHandle::fetch` 在 Core 锁外最多 2 次 GET；`finish_message_context`（短锁）
//! 做 generation/AuthRequired/partial 判定并组装 transient 窗口。

use crate::error::{CoreError, TransportKind};
use crate::net::{ApiClient, MessageAnchor};
use crate::protocol::errors::codes;
use crate::protocol::types::{MemberRef, Message, MessageAttachment, Sender, SenderKind};

use super::event::Event;

/// 只读 target window 结果（transient；不落 DB）。
#[derive(Debug, Clone, PartialEq)]
pub struct MessageContextWindow {
    pub messages: Vec<ContextMessage>,
    pub target_found: bool,
    pub after_loaded: bool,
    pub after_error_code: Option<String>,
}

/// 只读上下文消息（无 row_id/client_msg_id/state，不得当本地行 send/retry/markRead）。
#[derive(Debug, Clone, PartialEq)]
pub struct ContextMessage {
    pub message_id: String,
    pub conversation_id: String,
    pub seq: i64,
    pub at_ms: i64,
    pub sender: Sender,
    pub text: String,
    pub attachments: Vec<MessageAttachment>,
    pub mentions: Vec<MemberRef>,
    pub is_mine: bool,
    pub reply_to_id: Option<String>,
    pub reply_to_seq: Option<i64>,
}

/// 两阶段句柄：拥有 ApiClient/代次/账号/参数，不持 Core 锁；可 Clone 给独立 fetch task。
#[derive(Clone)]
pub struct MessageContextHandle {
    pub(crate) client: ApiClient,
    pub(crate) auth_generation: u64,
    pub(crate) account_id: String,
    pub(crate) conversation_id: String,
    pub(crate) target_message_id: String,
    pub(crate) target_seq: i64,
    pub(crate) limit: u32,
}

impl MessageContextHandle {
    #[must_use]
    pub fn generation(&self) -> u64 {
        self.auth_generation
    }

    #[must_use]
    pub fn account_id(&self) -> &str {
        &self.account_id
    }

    #[must_use]
    pub fn conversation_id(&self) -> &str {
        &self.conversation_id
    }

    #[must_use]
    pub fn target_message_id(&self) -> &str {
        &self.target_message_id
    }

    #[must_use]
    pub fn target_seq(&self) -> i64 {
        self.target_seq
    }

    #[must_use]
    pub const fn limit(&self) -> u32 {
        self.limit
    }

    /// 锁外执行 before（T+1）/ after（T）至多两次 GET；不接触 Core/DB/事件队列。
    pub async fn fetch(&self) -> MessageContextFetchOutcome {
        if self.target_message_id.trim().is_empty() || self.target_seq <= 0 {
            return MessageContextFetchOutcome::TargetMissing;
        }
        let Some(before_seq) = self.target_seq.checked_add(1) else {
            return MessageContextFetchOutcome::BeforeError(invalid_request(
                "target_seq 过大（beforeSeq 溢出）",
            ));
        };
        let before_page = match self
            .client
            .list_messages(
                &self.conversation_id,
                MessageAnchor::Before(before_seq),
                self.limit,
            )
            .await
        {
            Ok(page) => page,
            Err(error) if is_auth_error(&error) => {
                return MessageContextFetchOutcome::AuthFailure {
                    phase: MessageContextPhase::Before,
                    error,
                };
            }
            Err(error) => return MessageContextFetchOutcome::BeforeError(error),
        };
        let has_target = before_page.messages.iter().any(|message| {
            message.message_id == self.target_message_id && message.seq == self.target_seq
        });
        if !has_target {
            return MessageContextFetchOutcome::TargetMissing;
        }
        let after_page = match self
            .client
            .list_messages(
                &self.conversation_id,
                MessageAnchor::After(self.target_seq),
                self.limit,
            )
            .await
        {
            Ok(page) => page,
            Err(error) if is_auth_error(&error) => {
                return MessageContextFetchOutcome::AuthFailure {
                    phase: MessageContextPhase::After,
                    error,
                };
            }
            Err(error) => {
                return MessageContextFetchOutcome::AfterError {
                    before: before_page.messages,
                    error,
                };
            }
        };
        MessageContextFetchOutcome::Complete {
            before: before_page.messages,
            after: after_page.messages,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MessageContextPhase {
    Before,
    After,
}

#[derive(Debug)]
pub enum MessageContextFetchOutcome {
    TargetMissing,
    Complete {
        before: Vec<Message>,
        after: Vec<Message>,
    },
    AfterError {
        before: Vec<Message>,
        error: CoreError,
    },
    BeforeError(CoreError),
    AuthFailure {
        phase: MessageContextPhase,
        error: CoreError,
    },
}

/// AuthRequired 是唯一可触发 note_net_error 的 context 错误；其它一律不发事件。
#[must_use]
pub fn is_auth_error(error: &CoreError) -> bool {
    matches!(error, CoreError::AuthRequired { .. })
}

/// after 非 auth 失败的稳定、无机密码（不含正文/详情）。
#[must_use]
pub fn context_error_code(error: &CoreError) -> String {
    match error {
        CoreError::Protocol { code, .. } => code.clone(),
        CoreError::Transport { kind, .. } => match kind {
            TransportKind::Connect => "transport_connect".to_owned(),
            TransportKind::Timeout => "transport_timeout".to_owned(),
            TransportKind::Http => "transport_http".to_owned(),
            TransportKind::Sse => "transport_sse".to_owned(),
            TransportKind::Decode => "transport_decode".to_owned(),
            TransportKind::Cancelled => "transport_cancelled".to_owned(),
        },
        CoreError::Cancelled => "cancelled".to_owned(),
        CoreError::Backpressure(_) => "backpressure".to_owned(),
        CoreError::NotReady { .. } => "not_ready".to_owned(),
        CoreError::AuthRequired { .. } => "auth_required".to_owned(),
        CoreError::VersionMismatch { .. } => "version_mismatch".to_owned(),
        CoreError::Config(_) => "config".to_owned(),
        CoreError::Storage(_) => "storage".to_owned(),
        CoreError::Crypto(_) => "crypto".to_owned(),
        CoreError::Internal { .. } => "internal".to_owned(),
    }
}

fn invalid_request(message: impl Into<String>) -> CoreError {
    CoreError::Protocol {
        status: 400,
        code: codes::INVALID_REQUEST.to_owned(),
        message: message.into(),
        retryable: false,
        details: None,
    }
}

/// 将 before/after 页（协议升序）合并去重为 seq 升序的 ContextMessage 列表。
pub(crate) fn build_context_messages(
    before: Vec<Message>,
    after: Vec<Message>,
    account_id: &str,
) -> Vec<ContextMessage> {
    use std::collections::BTreeMap;
    let mut by_seq: BTreeMap<i64, Message> = BTreeMap::new();
    for message in before.into_iter().chain(after) {
        by_seq.entry(message.seq).or_insert(message);
    }
    by_seq
        .into_values()
        .map(|message| {
            let is_mine = message.sender.kind == SenderKind::Account
                && message.sender.id.as_deref() == Some(account_id);
            let (reply_to_id, reply_to_seq) = match message.reply_to {
                Some(reply) if reply.seq > 0 && !reply.message_id.is_empty() => {
                    (Some(reply.message_id), Some(reply.seq))
                }
                Some(reply) => (Some(reply.message_id), None),
                None => (None, None),
            };
            ContextMessage {
                message_id: message.message_id,
                conversation_id: message.conversation_id,
                seq: message.seq,
                at_ms: message.at,
                sender: message.sender,
                text: message.text,
                attachments: message.attachments,
                mentions: message.mentions,
                is_mine,
                reply_to_id,
                reply_to_seq,
            }
        })
        .collect()
}

/// 仅供 core 组装恢复后的空窗口。
pub(crate) fn empty_context_window() -> MessageContextWindow {
    MessageContextWindow {
        messages: Vec::new(),
        target_found: false,
        after_loaded: false,
        after_error_code: None,
    }
}

#[allow(dead_code)]
fn _keep_event_import_used(_: &Event) {}
