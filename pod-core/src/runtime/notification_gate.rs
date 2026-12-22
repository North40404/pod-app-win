//! H2: shared notification rules (pure state machine).
//!
//! The gate owns only an in-memory dedupe/throttle state and returns a
//! [NotificationAction]. It performs no I/O, never reads a clock (the host passes a monotonic
//! now_ms), and never persists state. Windows calls this module directly; Android reaches the
//! same state machine through the FFI18 notification_dispatch method in a per-FfiCore sidecar.
//!
//! Precedence and content rules follow notification-rules-design-v0.md (Q1-Q8 defaults).

use std::collections::{HashMap, HashSet, VecDeque};

use crate::db::{MessageRow, MessageState};
use crate::protocol::types::SenderKind;

/// Maximum notification body length, counted in Unicode scalar values (Rust chars).
pub const NOTIFICATION_BODY_MAX_CHARS: usize = 120;
/// Capacity of both seen sets (message keys and device request ids), FIFO eviction.
pub const NOTIFICATION_SEEN_CAPACITY: usize = 128;
/// Same-conversation message-notification throttle window, in milliseconds.
pub const NOTIFICATION_MESSAGE_MIN_INTERVAL_MS: u64 = 1_000;
/// Global message-notification cap per integer second bucket.
pub const NOTIFICATION_GLOBAL_MAX_PER_SECOND: u8 = 3;
/// Canonical conversation id used for PodSystem device-request notifications.
pub const POD_SYSTEM_CONVERSATION_ID: &str = "pod_system";

/// Canonical message-notification copy (shared by Windows and Android).
pub const NOTIFICATION_FALLBACK_TITLE: &str = "新消息";
/// Sender display fallback for an account-kind sender without a name.
pub const NOTIFICATION_SENDER_FALLBACK_ACCOUNT: &str = "对方";
/// Sender display fallback for an agent-kind sender without a name.
pub const NOTIFICATION_SENDER_FALLBACK_AGENT: &str = "Agent";
/// Sender display fallback for a system sender (system messages are not notified).
pub const NOTIFICATION_SENDER_FALLBACK_SYSTEM: &str = "系统";
/// Body fallback when both text and attachments are empty.
pub const NOTIFICATION_EMPTY_BODY: &str = "收到一条新消息";
/// Attachment-name fallback when the first attachment has a blank name.
pub const NOTIFICATION_ATTACHMENT_UNNAMED: &str = "未命名文件";
/// Canonical PodSystem notification title.
pub const POD_SYSTEM_TITLE: &str = "Pod系统";
/// Canonical PodSystem device-request notification body.
pub const POD_SYSTEM_DEVICE_REQUEST_BODY: &str = "有新设备请求待批准，请核对指纹";

/// Read-only projection of a message needed by the notification rules.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NotificationMessage {
    /// Conversation id (c{n} / g{n}).
    pub conversation_id: String,
    /// Server immutable message id; preferred for idempotent dedupe when non-blank.
    pub message_id: Option<String>,
    /// Conversation-local sequence; must be > 0 to be eligible.
    pub seq: i64,
    /// Server message time (display only; never used for throttle timing).
    pub at_ms: i64,
    /// Local state; only Synced is eligible.
    pub state: MessageState,
    /// Whether this account sent the message.
    pub is_mine: bool,
    /// Sender kind (System is excluded; Unknown stays eligible with a generic fallback).
    pub sender_kind: SenderKind,
    /// Sender display-name snapshot (optional).
    pub sender_name: Option<String>,
    /// Message text.
    pub text: String,
    /// Attachment file names only (length = attachment count, <= 10).
    pub attachment_names: Vec<String>,
}

impl From<&MessageRow> for NotificationMessage {
    fn from(row: &MessageRow) -> Self {
        Self {
            conversation_id: row.conversation_id.clone(),
            message_id: row.message_id.clone(),
            seq: row.seq,
            at_ms: row.at_ms,
            state: row.state,
            is_mine: row.is_mine,
            sender_kind: row.sender.kind.clone(),
            sender_name: row.sender.name.clone(),
            text: row.text.clone(),
            attachment_names: row
                .attachments
                .iter()
                .map(|attachment| attachment.name.clone())
                .collect(),
        }
    }
}

/// Conversation metadata supplied by the host (from its existing conversation cache/snapshot).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct NotificationConversation {
    /// Whether the conversation type is Group (group body gets a sender prefix).
    pub is_group: bool,
    /// Raw conversation title (blank allowed; sender fallback applies).
    pub title: String,
    /// Cached unread count (display hint; unread + 1).
    pub unread_count: i64,
    /// Local muted flag: suppress message notifications only.
    pub muted: bool,
}

/// Host flags only: OS permission, app switch, visibility/current conversation, authentication.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct NotificationHost {
    /// Authenticated session.
    pub authenticated: bool,
    /// App-level notifications preference.
    pub notifications_enabled: bool,
    /// OS-level notification availability (permission / global switch / channel).
    pub system_enabled: bool,
    /// App window visible (foreground).
    pub app_visible: bool,
    /// Currently viewed conversation id (None when not on a conversation screen).
    pub active_conversation_id: Option<String>,
}

/// One input to the notification gate.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum NotificationInput {
    /// A CoreEvent::MessageAppended candidate.
    MessageAppended {
        /// Normalized message.
        message: NotificationMessage,
        /// True for warm-start / backfill / replay frames.
        replay: bool,
        /// Conversation metadata snapshot.
        conversation: NotificationConversation,
    },
    /// A CoreEvent::DeviceRequest candidate (the gate accepts only created events).
    DeviceRequest {
        /// Raw wire event string (created / resolved / unknown).
        event: String,
        /// Device request id (dr{n}).
        request_id: String,
        /// Server time (used as when_ms).
        server_time_ms: i64,
    },
    /// A CoreEvent::ReadUpdated candidate.
    ReadUpdated {
        /// Conversation id.
        conversation_id: String,
        /// Local read cursor.
        read_seq: i64,
        /// Whether another device advanced the cursor.
        peer: bool,
    },
    /// Session lifecycle reset (authenticated/logout/auth end/shutdown).
    Reset,
}

/// The stable notification content produced by the shared rules.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NotificationContent {
    /// Conversation id to open on click (pod_system for device requests).
    pub conversation_id: String,
    /// Notification title.
    pub title: String,
    /// Notification body (already summarized/truncated).
    pub body: String,
    /// Approximate unread count for platforms that display it.
    pub unread_count: i64,
    /// Message time (server time for device requests).
    pub when_ms: i64,
}

/// Decision returned by the gate.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum NotificationAction {
    /// Do nothing (suppressed / ignored / reset).
    None,
    /// Show this content.
    Show(NotificationContent),
    /// Cancel the notification for the conversation (local ReadUpdated covered the last shown seq).
    Cancel {
        /// Conversation whose notification should be cancelled.
        conversation_id: String,
    },
}

/// Build the shared dedupe key. Prefer the immutable message id; fall back to a conversation-scoped
/// seq key (the conversation id avoids cross-conversation seq collisions in the global seen set).
#[must_use]
pub fn notification_key(message_id: Option<&str>, conversation_id: &str, seq: i64) -> String {
    match message_id.map(str::trim).filter(|id| !id.is_empty()) {
        Some(id) => format!("id:{id}"),
        None => format!("seq:{conversation_id}:{seq}"),
    }
}

/// In-memory notification gate: eligibility, content, identity dedupe, message throttle,
/// device-request dedupe and ReadUpdated cancellation.
///
/// Call [NotificationGate::dispatch] for every relevant host event; call [NotificationGate::reset]
/// (or dispatch [NotificationInput::Reset]) at session boundaries. No state is persisted.
#[derive(Debug, Clone, Default)]
pub struct NotificationGate {
    /// Last message seq actually shown, per conversation.
    last_notified_seq: HashMap<String, i64>,
    /// Seen message dedupe keys (FIFO bounded).
    seen_message_keys: HashSet<String>,
    seen_message_queue: VecDeque<String>,
    /// Seen device request ids (FIFO bounded).
    seen_device_requests: HashSet<String>,
    seen_device_request_queue: VecDeque<String>,
    /// Last message notification time, per conversation (monotonic host ms).
    message_last_at_ms: HashMap<String, u64>,
    /// Global message rate bucket: integer-scnd key and count.
    rate_second: u64,
    rate_count: u8,
}

impl NotificationGate {
    /// Construct an empty gate.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Consume one notification input and return the action for the host.
    pub fn dispatch(
        &mut self,
        input: NotificationInput,
        host: &NotificationHost,
        now_ms: u64,
    ) -> NotificationAction {
        match input {
            NotificationInput::MessageAppended {
                message,
                replay,
                conversation,
            } => self.dispatch_message(&message, replay, &conversation, host, now_ms),
            NotificationInput::DeviceRequest {
                event,
                request_id,
                server_time_ms,
            } => self.dispatch_device_request(&event, &request_id, server_time_ms, host),
            NotificationInput::ReadUpdated {
                conversation_id,
                read_seq,
                peer,
            } => self.dispatch_read_updated(&conversation_id, read_seq, peer),
            NotificationInput::Reset => {
                self.reset();
                NotificationAction::None
            }
        }
    }

    /// Clear all in-memory state (session boundary; also reachable via NotificationInput::Reset).
    pub fn reset(&mut self) {
        self.last_notified_seq.clear();
        self.seen_message_keys.clear();
        self.seen_message_queue.clear();
        self.seen_device_requests.clear();
        self.seen_device_request_queue.clear();
        self.message_last_at_ms.clear();
        self.rate_second = 0;
        self.rate_count = 0;
    }

    fn dispatch_message(
        &mut self,
        message: &NotificationMessage,
        replay: bool,
        conversation: &NotificationConversation,
        host: &NotificationHost,
        now_ms: u64,
    ) -> NotificationAction {
        // 1-6: event / message / conversation eligibility (no state mutation).
        if replay
            || message.is_mine
            || message.state != MessageState::Synced
            || message.seq <= 0
            || message.sender_kind == SenderKind::System
            || conversation.muted
        {
            return NotificationAction::None;
        }
        // 7-8: host gates and foreground suppression.
        if !host.authenticated || !host.notifications_enabled || !host.system_enabled {
            return NotificationAction::None;
        }
        if host.app_visible
            && host.active_conversation_id.as_deref() == Some(message.conversation_id.as_str())
        {
            return NotificationAction::None;
        }
        // 9: identity dedupe (per-conversation seq high-water + bounded seen keys).
        let last = self
            .last_notified_seq
            .get(&message.conversation_id)
            .copied()
            .unwrap_or(0);
        if message.seq <= last {
            return NotificationAction::None;
        }
        let key = notification_key(
            message.message_id.as_deref(),
            &message.conversation_id,
            message.seq,
        );
        if self.seen_message_keys.contains(&key) {
            return NotificationAction::None;
        }
        // 10: message throttle (same conversation 1s / global 3 per second bucket).
        if !self.message_throttle_allows(&message.conversation_id, now_ms) {
            return NotificationAction::None;
        }
        // 11: build content and commit state only for Show.
        let content = build_message_content(message, conversation);
        self.record_message_shown(&message.conversation_id, message.seq, key, now_ms);
        NotificationAction::Show(content)
    }

    fn message_throttle_allows(&mut self, conversation_id: &str, now_ms: u64) -> bool {
        if let Some(last) = self.message_last_at_ms.get(conversation_id)
            && now_ms.saturating_sub(*last) < NOTIFICATION_MESSAGE_MIN_INTERVAL_MS
        {
            return false;
        }
        let second = now_ms / 1_000;
        if self.rate_second != second {
            self.rate_second = second;
            self.rate_count = 0;
        }
        self.rate_count < NOTIFICATION_GLOBAL_MAX_PER_SECOND
    }

    fn record_message_shown(&mut self, conversation_id: &str, seq: i64, key: String, now_ms: u64) {
        let previous = self
            .last_notified_seq
            .get(conversation_id)
            .copied()
            .unwrap_or(0);
        if seq > previous {
            self.last_notified_seq
                .insert(conversation_id.to_owned(), seq);
        }
        push_bounded(
            &mut self.seen_message_keys,
            &mut self.seen_message_queue,
            key,
        );
        self.message_last_at_ms
            .insert(conversation_id.to_owned(), now_ms);
        // message_throttle_allows already reset the bucket when it changed.
        self.rate_count = self.rate_count.saturating_add(1);
    }

    fn dispatch_device_request(
        &mut self,
        event: &str,
        request_id: &str,
        server_time_ms: i64,
        host: &NotificationHost,
    ) -> NotificationAction {
        // Match Android current order: unauthenticated returns before record; a valid created id is
        // recorded before settings/foreground suppression so duplicate created never re-notifies.
        if !host.authenticated {
            return NotificationAction::None;
        }
        let request_id = request_id.trim();
        if !event.trim().eq_ignore_ascii_case("created") || request_id.is_empty() {
            return NotificationAction::None;
        }
        if self.seen_device_requests.contains(request_id) {
            return NotificationAction::None;
        }
        push_bounded(
            &mut self.seen_device_requests,
            &mut self.seen_device_request_queue,
            request_id.to_owned(),
        );
        if !host.notifications_enabled || !host.system_enabled {
            return NotificationAction::None;
        }
        if host.app_visible
            && host.active_conversation_id.as_deref() == Some(POD_SYSTEM_CONVERSATION_ID)
        {
            return NotificationAction::None;
        }
        NotificationAction::Show(NotificationContent {
            conversation_id: POD_SYSTEM_CONVERSATION_ID.to_owned(),
            title: POD_SYSTEM_TITLE.to_owned(),
            body: POD_SYSTEM_DEVICE_REQUEST_BODY.to_owned(),
            unread_count: 0,
            when_ms: server_time_ms.max(0),
        })
    }

    fn dispatch_read_updated(
        &self,
        conversation_id: &str,
        read_seq: i64,
        peer: bool,
    ) -> NotificationAction {
        if peer {
            return NotificationAction::None;
        }
        let last = self
            .last_notified_seq
            .get(conversation_id)
            .copied()
            .unwrap_or(0);
        if read_seq >= last {
            NotificationAction::Cancel {
                conversation_id: conversation_id.to_owned(),
            }
        } else {
            NotificationAction::None
        }
    }
}

fn push_bounded(set: &mut HashSet<String>, queue: &mut VecDeque<String>, key: String) {
    if !set.insert(key.clone()) {
        return;
    }
    queue.push_back(key);
    while queue.len() > NOTIFICATION_SEEN_CAPACITY {
        if let Some(oldest) = queue.pop_front() {
            set.remove(&oldest);
        }
    }
}

fn sender_display(message: &NotificationMessage) -> String {
    if let Some(name) = message
        .sender_name
        .as_deref()
        .map(str::trim)
        .filter(|name| !name.is_empty())
    {
        return name.to_owned();
    }
    match message.sender_kind {
        SenderKind::Account => NOTIFICATION_SENDER_FALLBACK_ACCOUNT.to_owned(),
        SenderKind::Agent => NOTIFICATION_SENDER_FALLBACK_AGENT.to_owned(),
        SenderKind::System => NOTIFICATION_SENDER_FALLBACK_SYSTEM.to_owned(),
        SenderKind::Unknown(_) => String::new(),
    }
}

fn summarize_text(text: &str) -> String {
    text.split_whitespace().collect::<Vec<_>>().join(" ")
}

fn truncate_chars(value: &str, max_chars: usize) -> String {
    if value.chars().count() <= max_chars {
        return value.to_owned();
    }
    let mut truncated: String = value.chars().take(max_chars).collect();
    truncated.push('…');
    truncated
}

fn build_message_content(
    message: &NotificationMessage,
    conversation: &NotificationConversation,
) -> NotificationContent {
    let sender = sender_display(message);
    let raw_title = conversation.title.trim();
    let title = if !raw_title.is_empty() {
        raw_title.to_owned()
    } else if !sender.is_empty() {
        sender.clone()
    } else {
        NOTIFICATION_FALLBACK_TITLE.to_owned()
    };

    let text_summary = summarize_text(&message.text);
    let base = if !text_summary.is_empty() {
        text_summary
    } else if !message.attachment_names.is_empty() {
        let name = message
            .attachment_names
            .first()
            .map(|name| name.trim())
            .filter(|name| !name.is_empty())
            .unwrap_or(NOTIFICATION_ATTACHMENT_UNNAMED);
        if message.attachment_names.len() == 1 {
            format!("[附件] {name}")
        } else {
            format!("[附件] {name} 等 {} 个文件", message.attachment_names.len())
        }
    } else {
        NOTIFICATION_EMPTY_BODY.to_owned()
    };

    let full = if conversation.is_group && !raw_title.is_empty() && !sender.is_empty() {
        format!("{sender}：{base}")
    } else {
        base
    };
    let body = truncate_chars(&full, NOTIFICATION_BODY_MAX_CHARS);

    NotificationContent {
        conversation_id: message.conversation_id.clone(),
        title,
        body,
        unread_count: conversation.unread_count.max(0).saturating_add(1),
        when_ms: message.at_ms,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::db::MessageRow;
    use crate::protocol::types::{AttachmentKind, MessageAttachment, Sender};

    fn host() -> NotificationHost {
        NotificationHost {
            authenticated: true,
            notifications_enabled: true,
            system_enabled: true,
            app_visible: false,
            active_conversation_id: None,
        }
    }

    fn meta() -> NotificationConversation {
        NotificationConversation {
            is_group: false,
            title: "小助手".to_owned(),
            unread_count: 2,
            muted: false,
        }
    }

    fn message_in(conversation_id: &str, seq: i64) -> NotificationMessage {
        NotificationMessage {
            conversation_id: conversation_id.to_owned(),
            message_id: Some(format!("m-{conversation_id}-{seq}")),
            seq,
            at_ms: 1_700_000_000_000,
            state: MessageState::Synced,
            is_mine: false,
            sender_kind: SenderKind::Agent,
            sender_name: Some("小助手".to_owned()),
            text: "你好，Pod".to_owned(),
            attachment_names: Vec::new(),
        }
    }

    fn message(seq: i64) -> NotificationMessage {
        message_in("c1", seq)
    }

    fn message_input(message: NotificationMessage) -> NotificationInput {
        NotificationInput::MessageAppended {
            message,
            replay: false,
            conversation: meta(),
        }
    }

    fn message_input_with(
        message: NotificationMessage,
        replay: bool,
        conversation: NotificationConversation,
    ) -> NotificationInput {
        NotificationInput::MessageAppended {
            message,
            replay,
            conversation,
        }
    }

    fn show_content(
        gate: &mut NotificationGate,
        input: NotificationInput,
        host: &NotificationHost,
        now_ms: u64,
    ) -> NotificationContent {
        match gate.dispatch(input, host, now_ms) {
            NotificationAction::Show(content) => content,
            other => panic!("expected Show, got {other:?}"),
        }
    }

    fn content_for(
        message: &NotificationMessage,
        conversation: &NotificationConversation,
    ) -> NotificationContent {
        build_message_content(message, conversation)
    }

    #[test]
    fn notification_key_prefers_message_id_and_scopes_seq_fallback() {
        assert_eq!(notification_key(Some(" m1 "), "c1", 7), "id:m1");
        assert_eq!(notification_key(Some("   "), "c1", 7), "seq:c1:7");
        assert_eq!(notification_key(None, "g2", 7), "seq:g2:7");
        assert_ne!(
            notification_key(None, "c1", 1),
            notification_key(None, "c2", 1)
        );
    }

    #[test]
    fn eligible_message_shows_expected_content_and_commits() {
        let mut gate = NotificationGate::new();
        let content = show_content(&mut gate, message_input(message(1)), &host(), 10_000);
        assert_eq!(content.conversation_id, "c1");
        assert_eq!(content.title, "小助手");
        assert_eq!(content.body, "你好，Pod");
        assert_eq!(content.unread_count, 3);
        assert_eq!(content.when_ms, 1_700_000_000_000);
        assert_eq!(
            gate.dispatch(message_input(message(1)), &host(), 20_000),
            NotificationAction::None,
            "same message must be deduped"
        );
    }

    #[test]
    fn eligibility_matrix_suppresses_without_consuming_state() {
        let base_host = host();
        let mut cases: Vec<(&str, NotificationInput, NotificationHost)> = Vec::new();

        cases.push((
            "replay",
            message_input_with(message(1), true, meta()),
            base_host.clone(),
        ));
        let mut m = message(1);
        m.is_mine = true;
        cases.push(("is_mine", message_input(m), base_host.clone()));
        for state in [
            MessageState::Pending,
            MessageState::Failed,
            MessageState::Abandoned,
        ] {
            let mut m = message(1);
            m.state = state;
            cases.push(("non_synced", message_input(m), base_host.clone()));
        }
        let mut m = message(1);
        m.seq = 0;
        cases.push(("seq_zero", message_input(m), base_host.clone()));
        let mut m = message(1);
        m.seq = -1;
        cases.push(("seq_negative", message_input(m), base_host.clone()));
        let mut m = message(1);
        m.sender_kind = SenderKind::System;
        m.sender_name = None;
        cases.push(("system_sender", message_input(m), base_host.clone()));
        let mut muted = meta();
        muted.muted = true;
        cases.push((
            "muted",
            message_input_with(message(1), false, muted),
            base_host.clone(),
        ));
        let mut h = base_host.clone();
        h.authenticated = false;
        cases.push(("unauthenticated", message_input(message(1)), h));
        let mut h = base_host.clone();
        h.notifications_enabled = false;
        cases.push(("notifications_off", message_input(message(1)), h));
        let mut h = base_host.clone();
        h.system_enabled = false;
        cases.push(("system_off", message_input(message(1)), h));
        let mut h = base_host.clone();
        h.app_visible = true;
        h.active_conversation_id = Some("c1".to_owned());
        cases.push(("foreground_current", message_input(message(1)), h));

        for (label, invalid, invalid_host) in cases {
            let mut gate = NotificationGate::new();
            assert_eq!(
                gate.dispatch(invalid, &invalid_host, 10_000),
                NotificationAction::None,
                "case {label} must be suppressed"
            );
            let content = show_content(&mut gate, message_input(message(1)), &base_host, 10_000);
            assert_eq!(
                content.body, "你好，Pod",
                "case {label} must not consume state"
            );
        }
    }

    #[test]
    fn foreground_suppression_only_for_visible_same_conversation() {
        let mut h = host();
        h.app_visible = true;
        h.active_conversation_id = Some("c1".to_owned());
        let mut gate = NotificationGate::new();
        assert_eq!(
            gate.dispatch(message_input(message_in("c1", 1)), &h, 10_000),
            NotificationAction::None
        );
        assert!(matches!(
            gate.dispatch(message_input(message_in("c2", 1)), &h, 10_000),
            NotificationAction::Show(_)
        ));

        let mut other = host();
        other.app_visible = true;
        other.active_conversation_id = Some("c2".to_owned());
        let mut gate = NotificationGate::new();
        assert!(matches!(
            gate.dispatch(message_input(message_in("c1", 1)), &other, 10_000),
            NotificationAction::Show(_)
        ));

        let mut hidden = host();
        hidden.app_visible = false;
        hidden.active_conversation_id = Some("c1".to_owned());
        let mut gate = NotificationGate::new();
        assert!(matches!(
            gate.dispatch(message_input(message_in("c1", 1)), &hidden, 10_000),
            NotificationAction::Show(_)
        ));

        let mut blank_active = host();
        blank_active.app_visible = true;
        blank_active.active_conversation_id = Some("  ".to_owned());
        let mut gate = NotificationGate::new();
        assert!(matches!(
            gate.dispatch(message_input(message_in("c1", 1)), &blank_active, 10_000),
            NotificationAction::Show(_)
        ));
    }

    #[test]
    fn dedupe_rejects_non_increasing_seq_and_seen_message_id() {
        let mut gate = NotificationGate::new();
        assert!(matches!(
            gate.dispatch(message_input(message(5)), &host(), 10_000),
            NotificationAction::Show(_)
        ));
        assert_eq!(
            gate.dispatch(message_input(message(5)), &host(), 20_000),
            NotificationAction::None
        );
        assert_eq!(
            gate.dispatch(message_input(message(4)), &host(), 20_000),
            NotificationAction::None,
            "lower seq is suppressed"
        );
        let mut same_id = message(6);
        same_id.message_id = Some("m-c1-5".to_owned());
        assert_eq!(
            gate.dispatch(message_input(same_id), &host(), 20_000),
            NotificationAction::None,
            "a previously seen message id is suppressed even with a higher seq"
        );
        assert!(matches!(
            gate.dispatch(message_input(message(7)), &host(), 20_000),
            NotificationAction::Show(_)
        ));
    }

    #[test]
    fn seq_fallback_keys_do_not_collide_across_conversations() {
        let mut gate = NotificationGate::new();
        let mut first = message_in("c1", 1);
        first.message_id = None;
        let mut second = message_in("c2", 1);
        second.message_id = None;
        assert!(matches!(
            gate.dispatch(message_input(first.clone()), &host(), 10_000),
            NotificationAction::Show(_)
        ));
        assert!(matches!(
            gate.dispatch(message_input(second.clone()), &host(), 10_000),
            NotificationAction::Show(_)
        ));
        assert_eq!(
            gate.dispatch(message_input(first), &host(), 20_000),
            NotificationAction::None
        );
        assert_eq!(
            gate.dispatch(message_input(second), &host(), 20_000),
            NotificationAction::None
        );
    }

    #[test]
    fn seen_message_keys_are_fifo_bounded() {
        let mut gate = NotificationGate::new();
        for index in 0..=NOTIFICATION_SEEN_CAPACITY {
            let mut m = message_in(&format!("c{index}"), 1);
            m.message_id = Some(format!("id-{index}"));
            assert!(
                matches!(
                    gate.dispatch(message_input(m), &host(), (index as u64 + 1) * 10_000),
                    NotificationAction::Show(_)
                ),
                "message {index} should show"
            );
        }
        // id-1 is still seen before id-0 is reinserted.
        let mut still_seen = message_in("c1", 2);
        still_seen.message_id = Some("id-1".to_owned());
        assert_eq!(
            gate.dispatch(message_input(still_seen), &host(), 2_000_000),
            NotificationAction::None
        );
        // id-0 was evicted after 129 inserts; its old seq high-water is still 1, so seq 2 can show.
        let mut reused = message_in("c0", 2);
        reused.message_id = Some("id-0".to_owned());
        assert!(matches!(
            gate.dispatch(message_input(reused), &host(), 2_000_000),
            NotificationAction::Show(_)
        ));
        // Reinserting id-0 evicts the next oldest key (id-1); id-2 is still seen.
        let mut next_still_seen = message_in("c2", 2);
        next_still_seen.message_id = Some("id-2".to_owned());
        assert_eq!(
            gate.dispatch(message_input(next_still_seen), &host(), 2_000_000),
            NotificationAction::None
        );
    }

    #[test]
    fn read_updated_cancels_only_when_local_read_covers_last_shown() {
        let mut gate = NotificationGate::new();
        assert!(matches!(
            gate.dispatch(message_input(message(5)), &host(), 10_000),
            NotificationAction::Show(_)
        ));
        assert_eq!(
            gate.dispatch(
                NotificationInput::ReadUpdated {
                    conversation_id: "c1".to_owned(),
                    read_seq: 4,
                    peer: false,
                },
                &host(),
                20_000
            ),
            NotificationAction::None
        );
        assert_eq!(
            gate.dispatch(
                NotificationInput::ReadUpdated {
                    conversation_id: "c1".to_owned(),
                    read_seq: 99,
                    peer: true,
                },
                &host(),
                20_000
            ),
            NotificationAction::None
        );
        assert_eq!(
            gate.dispatch(
                NotificationInput::ReadUpdated {
                    conversation_id: "c1".to_owned(),
                    read_seq: 5,
                    peer: false,
                },
                &host(),
                20_000
            ),
            NotificationAction::Cancel {
                conversation_id: "c1".to_owned(),
            }
        );
        assert_eq!(
            gate.dispatch(message_input(message(5)), &host(), 30_000),
            NotificationAction::None,
            "ReadUpdated must not clear dedupe state"
        );

        let mut fresh = NotificationGate::new();
        assert_eq!(
            fresh.dispatch(
                NotificationInput::ReadUpdated {
                    conversation_id: "c9".to_owned(),
                    read_seq: 0,
                    peer: false,
                },
                &host(),
                20_000
            ),
            NotificationAction::Cancel {
                conversation_id: "c9".to_owned(),
            },
            "default last=0 keeps Android's no-op cancel compatibility"
        );
    }

    #[test]
    fn reset_clears_dedupe_throttle_and_seen_state() {
        let mut gate = NotificationGate::new();
        assert!(matches!(
            gate.dispatch(message_input(message(1)), &host(), 10_000),
            NotificationAction::Show(_)
        ));
        assert_eq!(
            gate.dispatch(NotificationInput::Reset, &host(), 10_000),
            NotificationAction::None
        );
        assert!(matches!(
            gate.dispatch(message_input(message(1)), &host(), 10_000),
            NotificationAction::Show(_)
        ));
        gate.reset();
        assert!(matches!(
            gate.dispatch(message_input(message(1)), &host(), 10_000),
            NotificationAction::Show(_)
        ));
    }

    #[test]
    fn same_conversation_throttle_is_one_second_and_does_not_consume_state() {
        let mut gate = NotificationGate::new();
        assert!(matches!(
            gate.dispatch(message_input(message(1)), &host(), 10_000),
            NotificationAction::Show(_)
        ));
        assert_eq!(
            gate.dispatch(message_input(message(2)), &host(), 10_999),
            NotificationAction::None
        );
        assert_eq!(
            gate.dispatch(message_input(message(2)), &host(), 10_999),
            NotificationAction::None,
            "a throttled candidate must not be recorded as shown"
        );
        assert!(matches!(
            gate.dispatch(message_input(message(2)), &host(), 11_000),
            NotificationAction::Show(_)
        ));
        assert_eq!(
            gate.dispatch(message_input(message(3)), &host(), 11_999),
            NotificationAction::None
        );
        assert!(matches!(
            gate.dispatch(message_input(message(3)), &host(), 12_000),
            NotificationAction::Show(_)
        ));
    }

    #[test]
    fn global_message_throttle_is_three_per_integer_second_bucket() {
        let mut gate = NotificationGate::new();
        for conversation in ["c1", "c2", "c3"] {
            assert!(matches!(
                gate.dispatch(message_input(message_in(conversation, 1)), &host(), 20_000),
                NotificationAction::Show(_)
            ));
        }
        assert_eq!(
            gate.dispatch(message_input(message_in("c4", 1)), &host(), 20_999),
            NotificationAction::None
        );
        assert!(matches!(
            gate.dispatch(message_input(message_in("c4", 1)), &host(), 21_000),
            NotificationAction::Show(_)
        ));
        assert!(matches!(
            gate.dispatch(message_input(message_in("c5", 1)), &host(), 21_000),
            NotificationAction::Show(_)
        ));
    }

    #[test]
    fn device_request_created_shows_exact_copy_and_dedupes() {
        let mut gate = NotificationGate::new();
        let created = || NotificationInput::DeviceRequest {
            event: " created ".to_owned(),
            request_id: "dr9".to_owned(),
            server_time_ms: 1234,
        };
        let content = show_content(&mut gate, created(), &host(), 10_000);
        assert_eq!(content.conversation_id, "pod_system");
        assert_eq!(content.title, "Pod系统");
        assert_eq!(content.body, "有新设备请求待批准，请核对指纹");
        assert_eq!(content.unread_count, 0);
        assert_eq!(content.when_ms, 1234);
        assert_eq!(
            gate.dispatch(created(), &host(), 20_000),
            NotificationAction::None,
            "duplicate created request id must not notify twice"
        );
        for event in ["resolved", "unknown"] {
            assert_eq!(
                gate.dispatch(
                    NotificationInput::DeviceRequest {
                        event: event.to_owned(),
                        request_id: format!("dr-{event}"),
                        server_time_ms: 0,
                    },
                    &host(),
                    20_000
                ),
                NotificationAction::None
            );
        }
        assert_eq!(
            gate.dispatch(
                NotificationInput::DeviceRequest {
                    event: "created".to_owned(),
                    request_id: "  ".to_owned(),
                    server_time_ms: 0,
                },
                &host(),
                20_000
            ),
            NotificationAction::None
        );
    }

    #[test]
    fn device_request_records_seen_before_settings_or_foreground_suppression() {
        let mut gate = NotificationGate::new();
        let mut h = host();
        h.notifications_enabled = false;
        let created = |id: &str| NotificationInput::DeviceRequest {
            event: "created".to_owned(),
            request_id: id.to_owned(),
            server_time_ms: 5,
        };
        assert_eq!(
            gate.dispatch(created("dr1"), &h, 10_000),
            NotificationAction::None
        );
        h.notifications_enabled = true;
        assert_eq!(
            gate.dispatch(created("dr1"), &h, 20_000),
            NotificationAction::None,
            "a created suppressed by settings must still be recorded"
        );
        assert!(matches!(
            gate.dispatch(created("dr2"), &h, 20_000),
            NotificationAction::Show(_)
        ));

        let mut gate = NotificationGate::new();
        let mut fg = host();
        fg.app_visible = true;
        fg.active_conversation_id = Some("pod_system".to_owned());
        assert_eq!(
            gate.dispatch(created("dr3"), &fg, 10_000),
            NotificationAction::None
        );
        assert_eq!(
            gate.dispatch(created("dr3"), &host(), 20_000),
            NotificationAction::None,
            "foreground-suppressed device request stays recorded"
        );
        assert!(matches!(
            gate.dispatch(created("dr4"), &host(), 20_000),
            NotificationAction::Show(_)
        ));

        let mut gate = NotificationGate::new();
        let mut unauth = host();
        unauth.authenticated = false;
        assert_eq!(
            gate.dispatch(created("dr5"), &unauth, 10_000),
            NotificationAction::None
        );
        assert!(
            matches!(
                gate.dispatch(created("dr5"), &host(), 20_000),
                NotificationAction::Show(_)
            ),
            "unauthenticated created must not be recorded"
        );
    }

    #[test]
    fn device_request_foreground_requires_pod_system_sentinel_not_route_id() {
        let mut route = host();
        route.app_visible = true;
        route.active_conversation_id = Some("pod-system".to_owned());
        let mut gate = NotificationGate::new();
        assert!(
            matches!(
                gate.dispatch(
                    NotificationInput::DeviceRequest {
                        event: "created".to_owned(),
                        request_id: "dr-route".to_owned(),
                        server_time_ms: 0,
                    },
                    &route,
                    10_000
                ),
                NotificationAction::Show(_)
            ),
            "the click route id pod-system must not be compared as the active conversation sentinel"
        );

        let mut sentinel = host();
        sentinel.app_visible = true;
        sentinel.active_conversation_id = Some("pod_system".to_owned());
        let mut gate = NotificationGate::new();
        assert_eq!(
            gate.dispatch(
                NotificationInput::DeviceRequest {
                    event: "created".to_owned(),
                    request_id: "dr-sentinel".to_owned(),
                    server_time_ms: 0,
                },
                &sentinel,
                10_000
            ),
            NotificationAction::None
        );
    }

    #[test]
    fn device_request_is_exempt_from_message_throttle() {
        let mut gate = NotificationGate::new();
        assert!(matches!(
            gate.dispatch(message_input(message(1)), &host(), 10_000),
            NotificationAction::Show(_)
        ));
        for id in ["dr1", "dr2"] {
            let content = show_content(
                &mut gate,
                NotificationInput::DeviceRequest {
                    event: "created".to_owned(),
                    request_id: id.to_owned(),
                    server_time_ms: 0,
                },
                &host(),
                10_000,
            );
            assert_eq!(content.title, "Pod系统");
        }
        // Message throttle state is still in force for messages.
        assert_eq!(
            gate.dispatch(message_input(message(2)), &host(), 10_500),
            NotificationAction::None
        );
    }

    #[test]
    fn content_title_uses_conversation_then_sender_then_generic_fallback() {
        let mut m = message(1);
        let mut c = meta();
        let content = content_for(&m, &c);
        assert_eq!(content.title, "小助手");

        c.title = "  ".to_owned();
        m.sender_name = Some(" 林小满 ".to_owned());
        m.sender_kind = SenderKind::Account;
        assert_eq!(content_for(&m, &c).title, "林小满");

        m.sender_name = None;
        m.sender_kind = SenderKind::Agent;
        assert_eq!(content_for(&m, &c).title, "Agent");

        m.sender_kind = SenderKind::Account;
        assert_eq!(content_for(&m, &c).title, "对方");

        m.sender_kind = SenderKind::System;
        assert_eq!(content_for(&m, &c).title, "系统");

        m.sender_kind = SenderKind::Unknown("future-kind".to_owned());
        assert_eq!(content_for(&m, &c).title, "新消息");
    }

    #[test]
    fn content_whitespace_is_collapsed_and_body_truncates_by_unicode_scalars() {
        let mut m = message(1);
        let c = meta();
        m.text = "  第一行\n\n第二行  ".to_owned();
        assert_eq!(content_for(&m, &c).body, "第一行 第二行");

        m.text = "字".repeat(130);
        let body = content_for(&m, &c).body;
        assert_eq!(body.chars().count(), 121);
        assert!(body.ends_with('…'));
        assert_eq!(body.chars().take(120).count(), 120);

        m.text = "字".repeat(120);
        assert_eq!(content_for(&m, &c).body, "字".repeat(120));

        m.text = "😀".repeat(121);
        let body = content_for(&m, &c).body;
        assert_eq!(body.chars().count(), 121);
        assert!(body.ends_with('…'));
        assert_eq!(body.chars().filter(|ch| *ch == '😀').count(), 120);
    }

    #[test]
    fn content_attachment_only_and_empty_fallbacks() {
        let mut m = message(1);
        let c = meta();
        m.text = "".to_owned();
        m.attachment_names = vec!["photo.jpg".to_owned()];
        assert_eq!(content_for(&m, &c).body, "[附件] photo.jpg");

        m.attachment_names = vec!["report.pdf".to_owned(), "photo.jpg".to_owned()];
        assert_eq!(content_for(&m, &c).body, "[附件] report.pdf 等 2 个文件");

        m.attachment_names = vec!["   ".to_owned(), "photo.jpg".to_owned()];
        assert_eq!(content_for(&m, &c).body, "[附件] 未命名文件 等 2 个文件");

        m.text = "看这个".to_owned();
        assert_eq!(content_for(&m, &c).body, "看这个");

        m.text = "   ".to_owned();
        m.attachment_names.clear();
        assert_eq!(content_for(&m, &c).body, "收到一条新消息");

        let mut text_whitespace_with_attachment = message(1);
        text_whitespace_with_attachment.text = " \n ".to_owned();
        text_whitespace_with_attachment.attachment_names = vec!["a.txt".to_owned()];
        assert_eq!(
            content_for(&text_whitespace_with_attachment, &c).body,
            "[附件] a.txt"
        );
    }

    #[test]
    fn content_group_prefix_only_applies_with_visible_title_and_sender_display() {
        let mut m = message(1);
        m.sender_name = Some("Alice".to_owned());
        m.sender_kind = SenderKind::Account;
        m.text = "第一行\n第二行".to_owned();
        let mut group = meta();
        group.is_group = true;
        group.title = "三人小组".to_owned();
        assert_eq!(content_for(&m, &group).title, "三人小组");
        assert_eq!(content_for(&m, &group).body, "Alice：第一行 第二行");

        group.title = " ".to_owned();
        assert_eq!(content_for(&m, &group).title, "Alice");
        assert_eq!(content_for(&m, &group).body, "第一行 第二行");

        group.title = "三人小组".to_owned();
        m.sender_name = None;
        m.sender_kind = SenderKind::Unknown("future".to_owned());
        let content = content_for(&m, &group);
        assert_eq!(content.title, "三人小组");
        assert_eq!(
            content.body, "第一行 第二行",
            "must not produce a leading colon"
        );

        m.sender_kind = SenderKind::Agent;
        assert_eq!(content_for(&m, &group).body, "Agent：第一行 第二行");

        m.text = String::new();
        m.attachment_names = vec!["photo.jpg".to_owned()];
        assert_eq!(content_for(&m, &group).body, "Agent：[附件] photo.jpg");
        m.attachment_names.clear();

        m.text = "字".repeat(130);
        m.sender_name = Some("Alice".to_owned());
        m.sender_kind = SenderKind::Account;
        let body = content_for(&m, &group).body;
        assert!(body.starts_with("Alice："));
        assert_eq!(
            body.chars().count(),
            121,
            "group prefix counts toward the 120-scalar cap"
        );
        assert!(body.ends_with('…'));
    }

    #[test]
    fn content_unread_is_clamped_and_when_is_message_time() {
        let m = message(1);
        let mut c = meta();
        c.unread_count = -5;
        assert_eq!(content_for(&m, &c).unread_count, 1);
        c.unread_count = i64::MAX;
        assert_eq!(content_for(&m, &c).unread_count, i64::MAX);
        assert_eq!(content_for(&m, &c).when_ms, m.at_ms);

        let mut negative_at = m.clone();
        negative_at.at_ms = -1;
        assert_eq!(content_for(&negative_at, &c).when_ms, -1);
    }

    #[test]
    fn message_projection_from_message_row_preserves_attachment_names() {
        let row = MessageRow {
            id: 7,
            conversation_id: "g7".to_owned(),
            message_id: Some("m7".to_owned()),
            client_msg_id: None,
            seq: 3,
            at_ms: 99,
            sender: Sender {
                kind: SenderKind::Account,
                id: Some("acc0000000001".to_owned()),
                name: Some("Alice".to_owned()),
            },
            text: "hello".to_owned(),
            attachments: vec![MessageAttachment {
                kind: AttachmentKind::Chat,
                id: "0123456789abcdef0123456789abcdef".to_owned(),
                name: "a.txt".to_owned(),
                size: 3,
                mime: "text/plain".to_owned(),
                duration_ms: None,
            }],
            mentions: Vec::new(),
            reply_to_id: None,
            reply_to_seq: None,
            state: MessageState::Synced,
            is_mine: false,
            created_at: 0,
        };
        let projected = NotificationMessage::from(&row);
        assert_eq!(projected.conversation_id, "g7");
        assert_eq!(projected.message_id.as_deref(), Some("m7"));
        assert_eq!(projected.sender_kind, SenderKind::Account);
        assert_eq!(projected.sender_name.as_deref(), Some("Alice"));
        assert_eq!(projected.attachment_names, vec!["a.txt".to_owned()]);
        assert_eq!(projected.seq, 3);
        assert_eq!(projected.at_ms, 99);
    }
}
