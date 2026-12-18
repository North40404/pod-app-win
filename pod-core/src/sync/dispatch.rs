//! SSE 帧 → 内核事件分发（core/02 §6/§10；任务「事件分发」落点）。
//!
//! 一张表对应 8 类帧（`hello` 由连接会话层先行处理，在这里出现即计异常）：
//!
//! | 帧 | 事件 | 备注 |
//! |---|---|---|
//! | `message` | [`SyncEvent::MessageAppended`] / [`SyncEvent::MessageUpdated`] / 丢弃 | 由注入的 [`MessageClassifier`] 决定（core/02 §4.3 去重/结算规则由 `db` 实现） |
//! | `read` | [`SyncEvent::ReadUpdated`]（`peer:true`） | `deviceId == 本机` 视为异常回显，**不推进本设备已读** |
//! | `typing` | [`SyncEvent::Typing`] | 宿主按 `expiresAt` 节流合并 |
//! | `state` | [`SyncEvent::StateChanged`] | `rev_changed` → 宿主拉 `/sync`；`replay_complete` → 结束同步中 |
//! | `closed` | [`SyncEvent::Closed`] | 连接层随后按 13 项策略迁移状态机 |
//! | `friend` | 无（计数丢弃） | R1 不处理，P3 社交面板再接（不得断流） |
//! | `device_request` | [`SyncEvent::DeviceRequest`] | created/resolved 全字段透传（M4 §4.1；仍计 `stats.device_requests`） |
//! | 未知 `kind` | 无（计数丢弃） | 向前兼容 |
//!
//! 另：`message.seq > recv_seq + 1` 时追加 [`SyncEvent::BackfillNeeded`]（afterSeq 续补）。

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::sync::{Arc, RwLock, RwLockReadGuard, RwLockWriteGuard};
use std::time::Duration;

use crate::protocol::frames::Frame;
use crate::protocol::types::Message;

use super::cursor::{BackfillReason, Cursors};
use super::{SyncEvent, SyncEventSink};

/// `message` 帧应作为「新增 / 更新 / 重复」哪一类投递（由本地库语义决定）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MessageDisposition {
    /// 本地不存在 → 新行（`MessageAppended`）。
    Append,
    /// 命中本地行（同 `messageId`/`clientMsgId`/结算）→ 更新（`MessageUpdated`）。
    Update,
    /// 重复回放（已存在且无需更新）→ 丢弃。
    Duplicate,
}

/// 消息归属判定注入点（core/02 §4.3 先查后写；`db`/`messages` 实现）。
///
/// 实现必须无网络、无阻塞；SSE 解析线程同步调用。
pub trait MessageClassifier: Send + Sync + 'static {
    /// 判定该消息在本地库中的处置。
    fn classify(&self, message: &Message) -> MessageDisposition;
}

/// 默认分类器：全部按新增投递（仅用于测试/未接库的早期阶段）。
#[derive(Debug, Clone, Copy, Default)]
pub struct AppendAll;

impl MessageClassifier for AppendAll {
    fn classify(&self, _message: &Message) -> MessageDisposition {
        MessageDisposition::Append
    }
}

/// 内存消息索引：[`MessageClassifier`] 的宿主轻量实现（无 SQL、无网络、无长阻塞）。
///
/// # 与 `db` 的边界
///
/// `db::LocalDb` 是**单连接**（`rusqlite::Connection` 非 `Sync`），无法直接实现要求
/// `Send + Sync + 'static` 的本 trait；core/02 §4.3 的「先查后写」由 `db` 写事务保证，
/// 本类型只是 db 写路径的**只读派生镜像**：宿主在写事务提交后调用 [`Self::record`]
/// 喂入已落库消息，SSE 分发线程按内存判定事件类型（Append/Update/Duplicate），
/// **不改变落库语义**。
///
/// 判定口径（core/02 §4.3 第 1/3/4 步）：
/// - `messageId` 已存在 → `Update`；
/// - `(conversationId, seq>0)` 已存在但 `messageId` 不同 → `Duplicate`（补发/实时交错
///   导致的重复，丢弃；`seq` 改写属服务端不变量破坏，由 db 事务再判定）；
/// - 其余 → `Append`。
#[derive(Clone, Default)]
pub struct MessageIndex {
    inner: Arc<RwLock<MessageIndexData>>,
}

#[derive(Debug, Clone, Default)]
struct MessageIndexData {
    /// `messageId` → `conversationId`（`m{n}` 全局唯一；带会话便于按会话清理）。
    message_ids: HashMap<String, String>,
    /// `conversationId` → 已落库的 `seq>0` 集合（`(conversationId, seq)` 去重键）。
    seqs: BTreeMap<String, BTreeSet<i64>>,
}

impl MessageIndexData {
    fn insert(&mut self, message: &Message) {
        self.insert_parts(&message.message_id, &message.conversation_id, message.seq);
    }

    fn insert_parts(&mut self, message_id: &str, conversation_id: &str, seq: i64) {
        self.message_ids
            .insert(message_id.to_owned(), conversation_id.to_owned());
        if seq > 0 {
            self.seqs
                .entry(conversation_id.to_owned())
                .or_default()
                .insert(seq);
        }
    }
}

impl MessageIndex {
    /// 空索引。
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// 记录一条已落库消息（db 写事务提交后调用；幂等）。
    pub fn record(&self, message: &Message) {
        self.write().insert(message);
    }

    /// 启动时从 DB 已有消息回填索引身份（`message_id` + `(conversation_id,seq)`）。
    /// 仅用于已确认（`message_id` 非空、seq>0）的行；pending 不进入分类索引。
    pub fn record_identity(&self, message_id: &str, conversation_id: &str, seq: i64) {
        self.write().insert_parts(message_id, conversation_id, seq);
    }

    /// 批量记录（db 批次提交后调用）。
    pub fn record_many<'a>(&self, messages: impl IntoIterator<Item = &'a Message>) {
        let mut data = self.write();
        for message in messages {
            data.insert(message);
        }
    }

    /// 移除某会话的全部索引（清空本机消息/重新回源时调用）。
    pub fn forget_conversation(&self, conversation_id: &str) {
        let mut data = self.write();
        data.seqs.remove(conversation_id);
        data.message_ids
            .retain(|_, conversation| conversation != conversation_id);
    }

    /// 清空全部索引（全量重同步前调用）。
    pub fn clear(&self) {
        *self.write() = MessageIndexData::default();
    }

    /// 已索引消息条数（诊断/测试）。
    #[must_use]
    pub fn len(&self) -> usize {
        self.read().message_ids.len()
    }

    /// 是否为空。
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    fn read(&self) -> RwLockReadGuard<'_, MessageIndexData> {
        self.inner
            .read()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    fn write(&self) -> RwLockWriteGuard<'_, MessageIndexData> {
        self.inner
            .write()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }
}

impl MessageClassifier for MessageIndex {
    fn classify(&self, message: &Message) -> MessageDisposition {
        let data = self.read();
        if data.message_ids.contains_key(&message.message_id) {
            return MessageDisposition::Update;
        }
        if message.seq > 0
            && data
                .seqs
                .get(&message.conversation_id)
                .is_some_and(|seqs| seqs.contains(&message.seq))
        {
            return MessageDisposition::Duplicate;
        }
        MessageDisposition::Append
    }
}

impl std::fmt::Debug for MessageIndex {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("MessageIndex")
            .field("messages", &self.len())
            .finish()
    }
}

/// 投递阶段：`hello.replaying=true` 到 `state{replay_complete}` 之间为补发。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DeliveryPhase {
    /// 补发帧（重连 `since` 回放）。
    Replay,
    /// 实时帧。
    Live,
}

impl DeliveryPhase {
    /// 是否补发阶段。
    #[must_use]
    pub const fn is_replay(self) -> bool {
        matches!(self, Self::Replay)
    }

    /// 对应的缺口来源标注。
    #[must_use]
    pub const fn backfill_reason(self) -> BackfillReason {
        match self {
            Self::Replay => BackfillReason::GapOnReplayFrame,
            Self::Live => BackfillReason::GapOnLiveFrame,
        }
    }
}

/// 分发计数（诊断/测试；不投递事件）。
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct DispatchStats {
    /// `message` 帧总数。
    pub messages: u64,
    /// 判定为新增的事件数。
    pub appended: u64,
    /// 判定为更新的事件数。
    pub updated: u64,
    /// 判定为重复丢弃数。
    pub duplicates: u64,
    /// `read` 帧数。
    pub read_frames: u64,
    /// 本机 deviceId 的回显 `read` 帧（防御性丢弃）。
    pub read_ignored_own_device: u64,
    /// `typing` 帧数。
    pub typing: u64,
    /// `state` 帧数。
    pub state_frames: u64,
    /// `closed` 帧数。
    pub closed: u64,
    /// `friend` 帧数（R1 丢弃）。
    pub friend: u64,
    /// `device_request` 帧数（计数不变；同时映射为 [`SyncEvent::DeviceRequest`] 投递全字段）。
    pub device_requests: u64,
    /// 未知 `kind` 帧数。
    pub unknown: u64,
    /// 非预期位置出现的 `hello` 帧数（由会话层处理）。
    pub unexpected_hello: u64,
    /// 缺口续补事件数。
    pub backfills: u64,
}

/// 帧分发器：把一帧转成 0..2 条事件投递给 [`SyncEventSink`]，并推进内存游标。
pub struct FrameDispatcher<'a> {
    cursors: &'a mut Cursors,
    classifier: &'a dyn MessageClassifier,
    local_device_id: &'a str,
    stats: DispatchStats,
}

impl<'a> FrameDispatcher<'a> {
    /// 构造分发器（`local_device_id` 用于识别本机 `read` 回显）。
    #[must_use]
    pub fn new(
        cursors: &'a mut Cursors,
        classifier: &'a dyn MessageClassifier,
        local_device_id: &'a str,
    ) -> Self {
        Self {
            cursors,
            classifier,
            local_device_id,
            stats: DispatchStats::default(),
        }
    }

    /// 累计计数快照。
    #[must_use]
    pub fn stats(&self) -> DispatchStats {
        self.stats
    }

    /// 分发一帧（`hello` 必须已在会话层消费；此处出现只计数）。
    pub fn dispatch(&mut self, frame: Frame, phase: DeliveryPhase, sink: &dyn SyncEventSink) {
        match frame {
            Frame::Hello { .. } => {
                self.stats.unexpected_hello = self.stats.unexpected_hello.saturating_add(1);
            }
            Frame::Message {
                conversation_id,
                message,
            } => {
                self.stats.messages = self.stats.messages.saturating_add(1);
                let backfill = self.cursors.observe_message(
                    &conversation_id,
                    &message,
                    phase.backfill_reason(),
                );
                let replay = phase.is_replay();
                match self.classifier.classify(&message) {
                    MessageDisposition::Append => {
                        self.stats.appended = self.stats.appended.saturating_add(1);
                        sink.emit(SyncEvent::MessageAppended {
                            conversation_id,
                            message,
                            replay,
                        });
                    }
                    MessageDisposition::Update => {
                        self.stats.updated = self.stats.updated.saturating_add(1);
                        sink.emit(SyncEvent::MessageUpdated {
                            conversation_id,
                            message,
                            replay,
                        });
                    }
                    MessageDisposition::Duplicate => {
                        self.stats.duplicates = self.stats.duplicates.saturating_add(1);
                    }
                }
                if let Some(request) = backfill {
                    self.stats.backfills = self.stats.backfills.saturating_add(1);
                    sink.emit(SyncEvent::BackfillNeeded(request));
                }
            }
            Frame::Read {
                conversation_id,
                read_seq,
                device_id,
                at,
            } => {
                self.stats.read_frames = self.stats.read_frames.saturating_add(1);
                if device_id == self.local_device_id {
                    // 服务端不向本机推自己的 read；出现按异常丢弃，且**不改本设备 read_seq**。
                    self.stats.read_ignored_own_device =
                        self.stats.read_ignored_own_device.saturating_add(1);
                    return;
                }
                if let Some(update) =
                    self.cursors
                        .apply_peer_read(&conversation_id, &device_id, read_seq)
                {
                    sink.emit(SyncEvent::ReadUpdated {
                        conversation_id,
                        read_seq: update.read_seq,
                        device_id,
                        peer: true,
                        at,
                    });
                }
            }
            Frame::Typing {
                conversation_id,
                member,
                state,
                expires_at,
            } => {
                self.stats.typing = self.stats.typing.saturating_add(1);
                sink.emit(SyncEvent::Typing {
                    conversation_id,
                    member,
                    state,
                    expires_at,
                });
            }
            Frame::State { rev, reason } => {
                self.stats.state_frames = self.stats.state_frames.saturating_add(1);
                sink.emit(SyncEvent::StateChanged { rev, reason });
            }
            Frame::Closed {
                reason,
                retry_after_ms,
            } => {
                self.stats.closed = self.stats.closed.saturating_add(1);
                let retry_after = retry_after_ms
                    .and_then(|millis| u64::try_from(millis).ok())
                    .map(Duration::from_millis);
                sink.emit(SyncEvent::Closed {
                    reason,
                    retry_after,
                });
            }
            Frame::Friend { .. } => {
                self.stats.friend = self.stats.friend.saturating_add(1);
            }
            Frame::DeviceRequest {
                event,
                request_id,
                state,
                device_id,
                new_device_pubkey,
                fingerprint,
                roles,
                expires_at,
                server_time,
            } => {
                self.stats.device_requests = self.stats.device_requests.saturating_add(1);
                sink.emit(SyncEvent::DeviceRequest {
                    event,
                    request_id,
                    state,
                    device_id,
                    new_device_pubkey,
                    fingerprint,
                    roles,
                    expires_at,
                    server_time,
                });
            }
            Frame::Unknown => {
                self.stats.unknown = self.stats.unknown.saturating_add(1);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::protocol::fixtures::{Fixtures, expand_now};
    use crate::protocol::frames::{ClosedReason, StateReason, TypingState, parse_frame};
    use crate::protocol::types::Message;
    use crate::sync::test_support::CollectSink;

    const FIXTURE_NOW_MS: i64 = 1_766_580_000_000;

    fn message(conversation_id: &str, seq: i64) -> Message {
        Message {
            message_id: format!("m{seq}"),
            conversation_id: conversation_id.to_owned(),
            seq,
            sender: crate::protocol::types::Sender {
                kind: crate::protocol::types::SenderKind::Account,
                id: Some("acc0000000002".to_owned()),
                name: None,
            },
            text: String::new(),
            at: seq * 1_000,
            attachments: Vec::new(),
            mentions: Vec::new(),
            reply_to: None,
        }
    }

    struct UpdateKnown {
        known: Vec<i64>,
    }

    impl MessageClassifier for UpdateKnown {
        fn classify(&self, message: &Message) -> MessageDisposition {
            if self.known.contains(&message.seq) {
                MessageDisposition::Update
            } else {
                MessageDisposition::Append
            }
        }
    }

    struct DropAll;

    impl MessageClassifier for DropAll {
        fn classify(&self, _message: &Message) -> MessageDisposition {
            MessageDisposition::Duplicate
        }
    }

    /// mentions[].name 快照经 SSE 帧 → 分发事件保留（S4 §5；服务端覆盖规则由服务端负责）。
    #[test]
    fn message_frame_preserves_mention_name_snapshot() {
        let frame: Frame = serde_json::from_value(serde_json::json!({
            "kind": "message",
            "conversationId": "c1",
            "message": {
                "messageId": "m9",
                "conversationId": "c1",
                "seq": 1,
                "sender": {"kind": "account", "id": "acc0000000002", "name": "阿岚"},
                "text": "@小助 你好",
                "at": 1,
                "mentions": [
                    {"kind": "agent", "id": "a2", "name": "小助"},
                    {"kind": "account", "id": "acc0000000001"}
                ]
            }
        }))
        .expect("message 帧解析");
        let sink = CollectSink::new();
        let mut cursors = Cursors::new();
        {
            let mut dispatcher = FrameDispatcher::new(&mut cursors, &AppendAll, "d2");
            dispatcher.dispatch(frame, DeliveryPhase::Live, &sink);
        }
        let events = sink.events();
        let SyncEvent::MessageAppended { message, .. } = &events[0] else {
            panic!("期望 MessageAppended，实际 {events:?}");
        };
        assert_eq!(message.mentions.len(), 2);
        assert_eq!(
            message.mentions[0].name.as_deref(),
            Some("小助"),
            "SSE 解析必须保留 mention name"
        );
        assert!(message.mentions[1].name.is_none(), "缺失 name 为 None");
    }

    #[test]
    fn message_frame_maps_to_appended_with_replay_flag() {
        let sink = CollectSink::new();
        let mut cursors = Cursors::new();
        // 预置连续水位，避免本条消息同时触发缺口事件（缺口另有用例覆盖）。
        cursors.seed_conversation(
            "c1",
            crate::sync::ConversationCursors {
                synced_seq: 3,
                recv_seq: 3,
                ..Default::default()
            },
        );
        {
            let mut dispatcher = FrameDispatcher::new(&mut cursors, &AppendAll, "d2");
            let frame = Frame::Message {
                conversation_id: "c1".to_owned(),
                message: message("c1", 4),
            };
            dispatcher.dispatch(frame, DeliveryPhase::Replay, &sink);
            assert_eq!(dispatcher.stats().appended, 1);
        }
        let events = sink.events();
        assert_eq!(events.len(), 1);
        match &events[0] {
            SyncEvent::MessageAppended {
                conversation_id,
                message,
                replay,
            } => {
                assert_eq!(conversation_id, "c1");
                assert_eq!(message.seq, 4);
                assert!(*replay);
            }
            other => panic!("期望 MessageAppended，实际 {other:?}"),
        }
        assert_eq!(cursors.conversation("c1").synced_seq, 4);
    }

    #[test]
    fn classifier_decides_appended_updated_duplicate() {
        let sink = CollectSink::new();
        let mut cursors = Cursors::new();
        {
            let classifier = UpdateKnown { known: vec![2] };
            let mut dispatcher = FrameDispatcher::new(&mut cursors, &classifier, "d2");
            for seq in [1, 2] {
                dispatcher.dispatch(
                    Frame::Message {
                        conversation_id: "c1".to_owned(),
                        message: message("c1", seq),
                    },
                    DeliveryPhase::Live,
                    &sink,
                );
            }
            assert_eq!(dispatcher.stats().appended, 1);
            assert_eq!(dispatcher.stats().updated, 1);
        }
        {
            let mut dispatcher = FrameDispatcher::new(&mut cursors, &DropAll, "d2");
            dispatcher.dispatch(
                Frame::Message {
                    conversation_id: "c1".to_owned(),
                    message: message("c1", 3),
                },
                DeliveryPhase::Live,
                &sink,
            );
            assert_eq!(dispatcher.stats().duplicates, 1);
        }
        let events = sink.events();
        assert_eq!(events.len(), 2);
        assert!(matches!(events[0], SyncEvent::MessageAppended { .. }));
        assert!(matches!(events[1], SyncEvent::MessageUpdated { .. }));
    }

    #[test]
    fn message_index_classifies_append_update_duplicate() {
        let index = MessageIndex::new();
        assert!(index.is_empty());

        let first = message("c1", 1);
        assert_eq!(index.classify(&first), MessageDisposition::Append);
        index.record(&first);
        assert_eq!(index.len(), 1);
        assert_eq!(index.classify(&first), MessageDisposition::Update);

        // 同 (conversationId, seq) 但 messageId 不同 → 重复（补发/实时交错）。
        let mut rewritten = first.clone();
        rewritten.message_id = "m999".to_owned();
        assert_eq!(index.classify(&rewritten), MessageDisposition::Duplicate);

        // 另一会话/另一条消息互不影响（`messageId=m{n}` 是全局唯一身份）。
        assert_eq!(
            index.classify(&message("c2", 2)),
            MessageDisposition::Append
        );

        // 清除会话后回到「新增」。
        index.forget_conversation("c1");
        assert_eq!(index.classify(&first), MessageDisposition::Append);
        assert_eq!(index.classify(&rewritten), MessageDisposition::Append);

        let batch = [message("c3", 1), message("c3", 2)];
        index.record_many(batch.iter());
        assert_eq!(index.len(), 2);
        index.clear();
        assert!(index.is_empty());
    }

    #[test]
    fn read_frame_updates_peer_not_local() {
        let sink = CollectSink::new();
        let mut cursors = Cursors::new();
        {
            let mut dispatcher = FrameDispatcher::new(&mut cursors, &AppendAll, "d2");
            dispatcher.dispatch(
                Frame::Read {
                    conversation_id: "c1".to_owned(),
                    read_seq: 2,
                    device_id: "d1".to_owned(),
                    at: 1_766_580_000_000,
                },
                DeliveryPhase::Live,
                &sink,
            );
            let events = sink.events();
            assert_eq!(events.len(), 1);
            assert!(matches!(
                &events[0],
                SyncEvent::ReadUpdated {
                    read_seq: 2,
                    peer: true,
                    ..
                }
            ));

            // 本机 deviceId 回显：丢弃且不推进任何已读。
            dispatcher.dispatch(
                Frame::Read {
                    conversation_id: "c1".to_owned(),
                    read_seq: 9,
                    device_id: "d2".to_owned(),
                    at: 0,
                },
                DeliveryPhase::Live,
                &sink,
            );
            assert_eq!(sink.events().len(), 1);
            assert_eq!(dispatcher.stats().read_ignored_own_device, 1);
        }
        assert_eq!(cursors.conversation("c1").peer_read_seq, 2);
        assert_eq!(cursors.conversation("c1").read_seq, 0);
    }

    #[test]
    fn typing_state_closed_map_to_events() {
        let sink = CollectSink::new();
        let mut cursors = Cursors::new();
        let mut dispatcher = FrameDispatcher::new(&mut cursors, &AppendAll, "d2");
        dispatcher.dispatch(
            Frame::Typing {
                conversation_id: "c1".to_owned(),
                member: crate::protocol::types::MemberRef {
                    kind: crate::protocol::types::MemberKind::Account,
                    id: "acc0000000002".to_owned(),
                    name: Some("阿岚".to_owned()),
                },
                state: TypingState::Start,
                expires_at: 1,
            },
            DeliveryPhase::Live,
            &sink,
        );
        dispatcher.dispatch(
            Frame::State {
                rev: 101,
                reason: StateReason::RevChanged,
            },
            DeliveryPhase::Live,
            &sink,
        );
        dispatcher.dispatch(
            Frame::Closed {
                reason: ClosedReason::SlowConsumer,
                retry_after_ms: Some(5_000),
            },
            DeliveryPhase::Live,
            &sink,
        );
        dispatcher.dispatch(Frame::Unknown, DeliveryPhase::Live, &sink);
        let events = sink.events();
        assert_eq!(events.len(), 3);
        assert!(matches!(events[0], SyncEvent::Typing { .. }));
        assert!(matches!(
            events[1],
            SyncEvent::StateChanged {
                reason: StateReason::RevChanged,
                ..
            }
        ));
        match &events[2] {
            SyncEvent::Closed {
                reason,
                retry_after,
            } => {
                assert_eq!(*reason, ClosedReason::SlowConsumer);
                assert_eq!(*retry_after, Some(Duration::from_secs(5)));
            }
            other => panic!("期望 Closed，实际 {other:?}"),
        }
        assert_eq!(dispatcher.stats().unknown, 1);
    }

    #[test]
    fn gap_emits_backfill_needed_after_message_event() {
        let sink = CollectSink::new();
        let mut cursors = Cursors::new();
        let mut dispatcher = FrameDispatcher::new(&mut cursors, &AppendAll, "d2");
        dispatcher.dispatch(
            Frame::Message {
                conversation_id: "c1".to_owned(),
                message: message("c1", 5),
            },
            DeliveryPhase::Replay,
            &sink,
        );
        let events = sink.events();
        assert_eq!(events.len(), 2);
        assert!(matches!(events[0], SyncEvent::MessageAppended { .. }));
        match &events[1] {
            SyncEvent::BackfillNeeded(request) => {
                assert_eq!(request.conversation_id, "c1");
                assert_eq!(request.after_seq, 0);
                assert_eq!(request.until_seq, 4);
                assert_eq!(request.reason, BackfillReason::GapOnReplayFrame);
            }
            other => panic!("期望 BackfillNeeded，实际 {other:?}"),
        }
    }

    #[test]
    fn device_request_frames_map_full_payload_in_order_and_keep_counts() {
        let created: Frame = serde_json::from_value(serde_json::json!({
            "kind": "device_request",
            "event": "created",
            "requestId": "dr1",
            "state": "pending",
            "deviceId": "d9",
            "newDevicePubkey": "xA9MdIDOWRFlFNUJcLPvr63O5tE928p2a8XX5_qkx78",
            "fingerprint": "6cf8a643171b990c",
            "roles": ["app", "harness"],
            "expiresAt": 1_766_580_600_000_i64,
            "serverTime": 1_766_580_000_000_i64,
            "futureField": {"ignored": true}
        }))
        .expect("created device_request 帧解析（未知字段忽略）");
        let resolved: Frame = serde_json::from_value(serde_json::json!({
            "kind": "device_request",
            "event": "resolved",
            "requestId": "dr1",
            "state": "approved",
            "deviceId": "d9",
            "newDevicePubkey": "xA9MdIDOWRFlFNUJcLPvr63O5tE928p2a8XX5_qkx78",
            "fingerprint": "6cf8a643171b990c",
            "roles": ["app"],
            "expiresAt": 1_766_580_600_000_i64,
            "serverTime": 1_766_580_000_001_i64
        }))
        .expect("resolved device_request 帧解析");
        let sink = CollectSink::new();
        let mut cursors = Cursors::new();
        let mut dispatcher = FrameDispatcher::new(&mut cursors, &AppendAll, "d1");
        dispatcher.dispatch(created, DeliveryPhase::Live, &sink);
        dispatcher.dispatch(resolved, DeliveryPhase::Live, &sink);
        assert_eq!(dispatcher.stats().device_requests, 2, "stats 仍按帧计数");
        let events = sink.events();
        assert_eq!(events.len(), 2, "2 帧 → 2 事件，不丢不合并：{events:?}");
        match &events[0] {
            SyncEvent::DeviceRequest {
                event,
                request_id,
                state,
                device_id,
                new_device_pubkey,
                fingerprint,
                roles,
                expires_at,
                server_time,
            } => {
                assert_eq!(*event, crate::protocol::frames::DeviceRequestEvent::Created);
                assert_eq!(request_id, "dr1");
                assert_eq!(state, "pending");
                assert_eq!(device_id, "d9");
                assert_eq!(
                    new_device_pubkey,
                    "xA9MdIDOWRFlFNUJcLPvr63O5tE928p2a8XX5_qkx78"
                );
                assert_eq!(fingerprint, "6cf8a643171b990c");
                assert_eq!(
                    *roles,
                    vec![
                        crate::protocol::types::Role::App,
                        crate::protocol::types::Role::Harness
                    ]
                );
                assert_eq!(*expires_at, 1_766_580_600_000);
                assert_eq!(*server_time, 1_766_580_000_000);
            }
            other => panic!("期望 DeviceRequest(created)，实际 {other:?}"),
        }
        match &events[1] {
            SyncEvent::DeviceRequest {
                event,
                state,
                roles,
                server_time,
                ..
            } => {
                assert_eq!(
                    *event,
                    crate::protocol::frames::DeviceRequestEvent::Resolved
                );
                assert_eq!(state, "approved");
                assert_eq!(*roles, vec![crate::protocol::types::Role::App]);
                assert_eq!(*server_time, 1_766_580_000_001);
            }
            other => panic!("期望 DeviceRequest(resolved)，实际 {other:?}"),
        }
        assert!(cursors.is_empty(), "device_request 帧不改游标/水位");
        assert!(
            !format!("{events:?}").contains("code"),
            "DeviceRequest 事件不再携带 code 字段：{events:?}"
        );
    }

    #[test]
    fn device_request_unknown_event_and_state_are_tolerated_and_forwarded() {
        let frame: Frame = serde_json::from_value(serde_json::json!({
            "kind": "device_request",
            "event": "expired",
            "requestId": "dr2",
            "state": "cancelled",
            "deviceId": "d10",
            "newDevicePubkey": "pubkey",
            "fingerprint": "0011223344556677",
            "roles": ["app"],
            "expiresAt": 1,
            "serverTime": 2
        }))
        .expect("未知 event 枚举取值不应使整帧解析失败");
        match &frame {
            Frame::DeviceRequest { event, state, .. } => {
                assert!(!event.is_known(), "未知 event 保留为 Unknown");
                assert_eq!(event.as_str(), "expired");
                assert_eq!(state, "cancelled");
            }
            other => panic!("期望 DeviceRequest，实际 {other:?}"),
        }
        let sink = CollectSink::new();
        let mut cursors = Cursors::new();
        let mut dispatcher = FrameDispatcher::new(&mut cursors, &AppendAll, "d1");
        dispatcher.dispatch(frame, DeliveryPhase::Live, &sink);
        let events = sink.events();
        assert_eq!(events.len(), 1);
        match &events[0] {
            SyncEvent::DeviceRequest { event, state, .. } => {
                assert_eq!(
                    *event,
                    crate::protocol::frames::DeviceRequestEvent::Unknown("expired".to_owned())
                );
                assert_eq!(state, "cancelled");
            }
            other => panic!("期望 DeviceRequest，实际 {other:?}"),
        }
    }

    /// fixtures `sse/01-frames`：每个黄金帧都按上表映射（1 帧 → 0..2 事件）。
    #[test]
    fn fixture_sse01_frames_dispatch_to_events() {
        let fixtures = Fixtures::load().expect("共享 fixtures 应可加载");
        let pack = fixtures.pack("sse/01-frames").expect("sse/01-frames");
        let sink = CollectSink::new();
        let mut cursors = Cursors::new();
        // 预置水位，使黄金帧连续接收、不产生缺口事件（缺口另有用例覆盖）。
        cursors.seed_conversation(
            "c1",
            crate::sync::ConversationCursors {
                synced_seq: 3,
                recv_seq: 3,
                ..Default::default()
            },
        );
        cursors.seed_conversation(
            "c2",
            crate::sync::ConversationCursors {
                synced_seq: 4,
                recv_seq: 4,
                ..Default::default()
            },
        );
        let mut dispatcher = FrameDispatcher::new(&mut cursors, &AppendAll, "d2");
        let mut dispatched = 0_usize;
        for case in &pack.cases {
            if case.frames.is_empty() {
                continue;
            }
            for sample in &case.frames {
                if sample.get("raw").is_some() {
                    continue; // 心跳不是帧
                }
                let expanded = expand_now(sample, FIXTURE_NOW_MS);
                let json = serde_json::to_string(&expanded).expect("帧样例可序列化");
                let frame = parse_frame(&json).expect("黄金帧应可解析");
                let kind = frame.kind().to_owned();
                let before = sink.events().len();
                let phase = if case.name.contains("replay") {
                    DeliveryPhase::Replay
                } else {
                    DeliveryPhase::Live
                };
                dispatcher.dispatch(frame, phase, &sink);
                let emitted = sink.events().len() - before;
                match kind.as_str() {
                    "message" | "typing" | "state" | "closed" | "device_request" => {
                        assert_eq!(emitted, 1, "用例 {} 帧 {kind} 应产生 1 事件", case.name);
                    }
                    "read" => {
                        assert_eq!(emitted, 1, "用例 {} 的 read 帧应产生 1 事件", case.name);
                    }
                    "hello" | "friend" => {
                        assert_eq!(emitted, 0, "用例 {} 帧 {kind} 不应产生事件", case.name);
                    }
                    other => panic!("未覆盖的帧类型：{other}"),
                }
                dispatched += 1;
            }
        }
        assert!(dispatched >= 10, "至少分发 10 帧，实际 {dispatched}");
        assert_eq!(dispatcher.stats().friend, 1);
        assert_eq!(
            dispatcher.stats().device_requests,
            2,
            "device_request 帧仍计数（created + resolved 各 1）"
        );
        let all_events = sink.events();
        let device_requests: Vec<&SyncEvent> = all_events
            .iter()
            .filter(|event| matches!(event, SyncEvent::DeviceRequest { .. }))
            .collect();
        assert_eq!(
            device_requests.len(),
            2,
            "device_request 不再只计数：2 帧 → 2 事件"
        );
        // 补发帧：message-replay 用例带 replaying 语义（帧本身无标记，由阶段决定）。
        let events = sink.events();
        let replay_messages = events
            .iter()
            .filter(|event| matches!(event, SyncEvent::MessageAppended { replay: true, .. }))
            .count();
        assert!(replay_messages >= 1, "补发阶段消息应带 replay=true");
    }
}
