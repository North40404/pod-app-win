//! 每设备游标、缺口检测与未读派生（core/02 §3.2/§4.3/§6.5/§7）。
//!
//! 库存口径与内存镜像一一对应（[`ConversationCursors`] ↔ `cursors` 表）：
//!
//! | 字段 | 语义 | 谁推进 |
//! |---|---|---|
//! | `synced_seq` | 已收到的最大 `seq`，**只用于 `since` 补拉** | SSE `message` 帧 |
//! | `recv_seq` | 本地最大**连续**已接收 `seq`（缺口判定） | SSE `message` 帧 + 宿主续补回填 |
//! | `read_seq` | 本设备已读游标（服务端权威） | `POST .../read` 回包（[`Cursors::advance_local_read`]） |
//! | `reported_seq` | 已成功上报的 `read_seq` | 同上 + [`Cursors::mark_reported`] |
//! | `peer_read_seq` | 同账号其它设备已读最大值（**仅展示**） | `read` 帧（[`Cursors::apply_peer_read`]） |
//!
//! `read` 帧不推进本设备 `read_seq`（core/02 §6.5/§7 冻结口径）；未读以服务端
//! 「每设备精确 count」为唯一权威，本地 [`counts_as_unread`] 只是同一公式的派生缓存：
//! `seq > read_seq` 且 `sender.kind != 'system'` 且**不是本账号本人**（自己 agent 计入）。
//!
//! 缺口：`seq > recv_seq + 1` 时产生 [`BackfillRequest`]（`afterSeq=after_seq`、目标
//! `until_seq`），宿主按页续补后逐条 [`Cursors::apply_backfilled_message`] 回填水位。

use std::collections::{BTreeMap, BTreeSet};

use crate::protocol::types::{Message, SenderKind};

use super::since::SinceList;

/// 单会话乱序待收敛 `seq` 集合上限（防异常服务端撑内存；超限放弃连续水位推进，P2 细化）。
pub const MAX_PENDING_SEQS: usize = 4_096;

/// 单会话记录的对端设备上限（`read` 帧仅展示，逐设备明细 P3）。
pub const MAX_PEER_DEVICES_PER_CONVERSATION: usize = 16;

/// 单会话游标快照（与 core/02 §3.2 `cursors` 表对齐）。
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct ConversationCursors {
    /// 已收到的最大 `seq`（`since` 补拉水位，**不是**已读）。
    pub synced_seq: i64,
    /// 本地最大连续已接收 `seq`（缺口判定）。
    pub recv_seq: i64,
    /// 本设备已读游标。
    pub read_seq: i64,
    /// 已成功上报的已读游标。
    pub reported_seq: i64,
    /// 同账号其它设备已读最大值（仅展示）。
    pub peer_read_seq: i64,
}

#[derive(Debug, Clone, Default)]
struct ConversationState {
    cursors: ConversationCursors,
    pending: BTreeSet<i64>,
    peer_devices: BTreeMap<String, i64>,
}

/// 每设备游标集合（内存镜像；写库由宿主按事件完成）。
#[derive(Debug, Clone, Default)]
pub struct Cursors {
    conversations: BTreeMap<String, ConversationState>,
}

/// 缺口续补请求：宿主用 `GET /conversations/{id}/messages?afterSeq=` 分页续补
/// `(after_seq, until_seq]`（core/02 §5/§6.5）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BackfillRequest {
    /// 会话 id。
    pub conversation_id: String,
    /// 续补起点（**不含**该 `seq`，直接作为 `afterSeq`）。
    pub after_seq: i64,
    /// 续补目标（**含**该 `seq`；到达后缺口闭合）。
    pub until_seq: i64,
    /// 缺口来源（补发截断或实时跳跃）。
    pub reason: BackfillReason,
}

/// 缺口来源。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BackfillReason {
    /// 实时帧跳跃（连接期间漏帧）。
    GapOnLiveFrame,
    /// 补发帧跳跃（`hello.replayMax` 截断等）。
    GapOnReplayFrame,
    /// 本地对账发现的缺口（D-BF10：`recv_seq` 落后于会话高水位/本地最大 `seq`；无新帧触发）。
    Reconcile,
}

impl BackfillReason {
    /// 诊断标签。
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::GapOnLiveFrame => "gap_live",
            Self::GapOnReplayFrame => "gap_replay",
            Self::Reconcile => "gap_reconcile",
        }
    }
}

/// 对端设备已读更新（`read` 帧）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PeerReadUpdate {
    /// 会话 id。
    pub conversation_id: String,
    /// 产生回执的设备 id。
    pub device_id: String,
    /// 本次帧携带的 `readSeq`。
    pub read_seq: i64,
    /// 更新前的对端已读最大值。
    pub previous: i64,
}

/// 本设备已读推进结果（`POST .../read` 回包）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LocalReadUpdate {
    /// 更新前。
    pub previous: i64,
    /// 更新后。
    pub current: i64,
}

impl LocalReadUpdate {
    /// 是否实际推进（决定是否发 `ReadUpdated`）。
    #[must_use]
    pub const fn changed(self) -> bool {
        self.current > self.previous
    }
}

impl Cursors {
    /// 空游标集合。
    #[must_use]
    pub fn new() -> Self {
        Self {
            conversations: BTreeMap::new(),
        }
    }

    /// 会话数（诊断）。
    #[must_use]
    pub fn len(&self) -> usize {
        self.conversations.len()
    }

    /// 是否没有任何会话游标。
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.conversations.is_empty()
    }

    /// 读取单会话游标；未跟踪返回 `None`。
    #[must_use]
    pub fn get(&self, conversation_id: &str) -> Option<ConversationCursors> {
        self.conversations
            .get(conversation_id)
            .map(|state| state.cursors)
    }

    /// 读取单会话游标；未跟踪返回全 0（便于与库默认值比较）。
    #[must_use]
    pub fn conversation(&self, conversation_id: &str) -> ConversationCursors {
        self.get(conversation_id).unwrap_or_default()
    }

    /// 宿主启动时从本地库恢复游标（不触发缺口检测）。
    pub fn seed_conversation(&mut self, conversation_id: &str, cursors: ConversationCursors) {
        let state = self
            .conversations
            .entry(conversation_id.to_owned())
            .or_default();
        state.cursors = cursors;
    }

    /// 清空本机消息后同步内存游标：清掉已清空区间（<= through_seq）的缺口/待收敛集合，
    /// 把 `recv_seq`/`synced_seq` 至少推进到该会话高水位。
    ///
    /// 不清 DB；调用方已把 DB 的 `recv_seq` 推进并保留 `read_seq` 等其它游标字段。
    pub fn mark_cleared(&mut self, conversation_id: &str, through_seq: i64) {
        let state = self
            .conversations
            .entry(conversation_id.to_owned())
            .or_default();
        state.cursors.recv_seq = state.cursors.recv_seq.max(through_seq);
        state.cursors.synced_seq = state.cursors.synced_seq.max(through_seq);
        state.pending.clear();
    }

    /// 全量重同步：对齐 DB 的 `recv_seq=0`，丢弃连续水位与 pending 收敛集合；
    /// 保留 read_seq/peer_read_seq/reported_seq。
    pub fn reset_recv_for_full_resync(&mut self) {
        for state in self.conversations.values_mut() {
            state.cursors.recv_seq = 0;
            state.cursors.synced_seq = 0;
            state.pending.clear();
        }
    }

    /// 记录一条已接收的 `message` 帧，返回需要续补的缺口（如有）。
    ///
    /// `seq<=0` 的帧不推进水位（服务端 `seq` 恒 ≥1）；重复 `seq` 幂等（只更新 `synced_seq`）。
    pub fn observe_message(
        &mut self,
        conversation_id: &str,
        message: &Message,
        reason: BackfillReason,
    ) -> Option<BackfillRequest> {
        let seq = message.seq;
        if seq <= 0 {
            return None;
        }
        let state = self
            .conversations
            .entry(conversation_id.to_owned())
            .or_default();
        let gap = if seq > state.cursors.recv_seq.saturating_add(1) {
            Some(BackfillRequest {
                conversation_id: conversation_id.to_owned(),
                after_seq: state.cursors.recv_seq,
                until_seq: seq - 1,
                reason,
            })
        } else {
            None
        };
        state.advance_contiguous(seq);
        state.cursors.synced_seq = state.cursors.synced_seq.max(seq);
        gap
    }

    /// 宿主用 `afterSeq` 续补后回填水位（不重复产生缺口事件）。
    pub fn apply_backfilled_message(&mut self, conversation_id: &str, seq: i64) {
        if seq <= 0 {
            return;
        }
        let state = self
            .conversations
            .entry(conversation_id.to_owned())
            .or_default();
        state.advance_contiguous(seq);
        state.cursors.synced_seq = state.cursors.synced_seq.max(seq);
    }

    /// 应用 `read` 帧（对端设备已读）。单调上升；仅当对端最大值变大时返回更新。
    pub fn apply_peer_read(
        &mut self,
        conversation_id: &str,
        device_id: &str,
        read_seq: i64,
    ) -> Option<PeerReadUpdate> {
        if read_seq < 0 || device_id.is_empty() {
            return None;
        }
        let state = self
            .conversations
            .entry(conversation_id.to_owned())
            .or_default();
        if !state.peer_devices.contains_key(device_id)
            && state.peer_devices.len() >= MAX_PEER_DEVICES_PER_CONVERSATION
        {
            return None;
        }
        let previous = state.cursors.peer_read_seq;
        let entry = state.peer_devices.entry(device_id.to_owned()).or_insert(0);
        if read_seq > *entry {
            *entry = read_seq;
        }
        let max_peer = state.peer_devices.values().copied().max().unwrap_or(0);
        if max_peer <= previous {
            return None;
        }
        state.cursors.peer_read_seq = max_peer;
        Some(PeerReadUpdate {
            conversation_id: conversation_id.to_owned(),
            device_id: device_id.to_owned(),
            read_seq,
            previous,
        })
    }

    /// 读取对端设备已读 `seq`（未记录返回 `None`）。
    #[must_use]
    pub fn peer_read_for(&self, conversation_id: &str, device_id: &str) -> Option<i64> {
        self.conversations
            .get(conversation_id)?
            .peer_devices
            .get(device_id)
            .copied()
    }

    /// 推进本设备已读（只进不退；由 `POST .../read` 回包驱动）。
    pub fn advance_local_read(&mut self, conversation_id: &str, seq: i64) -> LocalReadUpdate {
        let state = self
            .conversations
            .entry(conversation_id.to_owned())
            .or_default();
        let previous = state.cursors.read_seq;
        if seq > previous {
            state.cursors.read_seq = seq;
        }
        LocalReadUpdate {
            previous,
            current: state.cursors.read_seq,
        }
    }

    /// 记录已成功上报的已读游标（只进不退）。
    pub fn mark_reported(&mut self, conversation_id: &str, seq: i64) {
        let state = self
            .conversations
            .entry(conversation_id.to_owned())
            .or_default();
        state.cursors.reported_seq = state.cursors.reported_seq.max(seq);
    }

    /// 生成重连 `since`（只含 `synced_seq > 0` 的会话；按会话 id 升序稳定输出）。
    ///
    /// 超过 [`SinceList::MAX_ITEMS`] 个会话时只取前 100 个（其余靠 afterSeq 续补，
    /// P2 再评估是否需要按最近活跃度挑选）。
    #[must_use]
    pub fn since(&self) -> SinceList {
        let mut list = SinceList::with_capacity(self.conversations.len());
        for (conversation_id, state) in &self.conversations {
            if state.cursors.synced_seq <= 0 {
                continue;
            }
            if list
                .push(conversation_id, state.cursors.synced_seq)
                .is_err()
            {
                break;
            }
        }
        list
    }

    /// 会话 id 迭代（诊断）。
    pub fn conversation_ids(&self) -> impl Iterator<Item = &str> + '_ {
        self.conversations.keys().map(String::as_str)
    }
}

impl ConversationState {
    fn advance_contiguous(&mut self, seq: i64) {
        if seq <= self.cursors.recv_seq {
            return;
        }
        self.pending.insert(seq);
        while self
            .pending
            .remove(&self.cursors.recv_seq.saturating_add(1))
        {
            self.cursors.recv_seq = self.cursors.recv_seq.saturating_add(1);
        }
        if self.pending.len() > MAX_PENDING_SEQS {
            // 有界：放弃连续水位推进（等待宿主整段续补后回填），避免内存无界增长。
            self.pending.clear();
        }
    }
}

/// 未读公式（core/02 §7 / 草案 §4.6）：`seq > read_seq`、非 `system`、**非本账号本人**。
///
/// 自己 agent 的消息**计入**未读（异步回复）；`is_mine` 与「本账号 sender」等价。
#[must_use]
pub fn counts_as_unread(message: &Message, read_seq: i64, my_account_id: &str) -> bool {
    if message.seq <= read_seq {
        return false;
    }
    match message.sender.kind {
        SenderKind::System => false,
        SenderKind::Agent => true,
        SenderKind::Account => message.sender.id.as_deref() != Some(my_account_id),
        SenderKind::Unknown(_) => true,
    }
}

/// 未读增量（0/1）；与 [`counts_as_unread`] 同一口径，便于事务内累加。
#[must_use]
pub fn unread_delta(message: &Message, read_seq: i64, my_account_id: &str) -> i64 {
    i64::from(counts_as_unread(message, read_seq, my_account_id))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::protocol::types::Sender;

    fn message(conversation_id: &str, seq: i64) -> Message {
        Message {
            message_id: format!("m{seq}"),
            conversation_id: conversation_id.to_owned(),
            seq,
            sender: Sender {
                kind: SenderKind::Account,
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

    fn message_from(conversation_id: &str, seq: i64, kind: SenderKind, sender_id: &str) -> Message {
        let mut message = message(conversation_id, seq);
        message.sender = Sender {
            kind,
            id: Some(sender_id.to_owned()),
            name: None,
        };
        message
    }

    #[test]
    fn contiguous_messages_advance_both_watermarks() {
        let mut cursors = Cursors::new();
        for seq in 1..=3 {
            assert_eq!(
                cursors.observe_message("c1", &message("c1", seq), BackfillReason::GapOnLiveFrame),
                None
            );
        }
        let state = cursors.conversation("c1");
        assert_eq!(state.synced_seq, 3);
        assert_eq!(state.recv_seq, 3);
    }

    #[test]
    fn gap_produces_backfill_request_and_out_of_order_fills_it() {
        let mut cursors = Cursors::new();
        let gap = cursors
            .observe_message("c1", &message("c1", 5), BackfillReason::GapOnReplayFrame)
            .expect("seq=5 首帧应报缺口");
        assert_eq!(gap.after_seq, 0);
        assert_eq!(gap.until_seq, 4);
        assert_eq!(gap.reason, BackfillReason::GapOnReplayFrame);
        assert_eq!(cursors.conversation("c1").recv_seq, 0);
        assert_eq!(cursors.conversation("c1").synced_seq, 5);

        // 乱序补齐 1..=4 后，连续水位推进到 5。
        for seq in [4, 2, 3, 1] {
            cursors.observe_message("c1", &message("c1", seq), BackfillReason::GapOnLiveFrame);
        }
        let state = cursors.conversation("c1");
        assert_eq!(state.recv_seq, 5);
        assert_eq!(state.synced_seq, 5);
    }

    #[test]
    fn duplicate_frame_is_idempotent() {
        let mut cursors = Cursors::new();
        cursors.observe_message("c1", &message("c1", 1), BackfillReason::GapOnLiveFrame);
        assert_eq!(
            cursors.observe_message("c1", &message("c1", 1), BackfillReason::GapOnLiveFrame),
            None
        );
        let state = cursors.conversation("c1");
        assert_eq!(state.recv_seq, 1);
        assert_eq!(state.synced_seq, 1);
    }

    #[test]
    fn backfilled_messages_advance_watermark_without_new_gap_events() {
        let mut cursors = Cursors::new();
        cursors.observe_message("c1", &message("c1", 3), BackfillReason::GapOnReplayFrame);
        cursors.apply_backfilled_message("c1", 1);
        cursors.apply_backfilled_message("c1", 2);
        let state = cursors.conversation("c1");
        assert_eq!(state.recv_seq, 3);
        assert_eq!(state.synced_seq, 3);
    }

    #[test]
    fn since_lists_only_tracked_conversations_in_id_order() {
        let mut cursors = Cursors::new();
        cursors.observe_message("c2", &message("c2", 3), BackfillReason::GapOnLiveFrame);
        cursors.observe_message("c1", &message("c1", 2), BackfillReason::GapOnLiveFrame);
        cursors.seed_conversation("c9", ConversationCursors::default());
        let since = cursors.since();
        assert_eq!(since.encode(), "c1:2,c2:3");
        assert!(cursors.get("c9").is_some());
    }

    #[test]
    fn peer_read_is_monotonic_and_aggregated() {
        let mut cursors = Cursors::new();
        let first = cursors.apply_peer_read("c1", "d1", 2).expect("首次应更新");
        assert_eq!(first.previous, 0);
        assert!(cursors.apply_peer_read("c1", "d1", 1).is_none(), "只进不退");
        assert!(
            cursors.apply_peer_read("c1", "d1", 2).is_none(),
            "相同值不重复发"
        );
        cursors
            .apply_peer_read("c1", "d2", 5)
            .expect("另一设备推进");
        assert_eq!(cursors.conversation("c1").peer_read_seq, 5);
        assert_eq!(cursors.peer_read_for("c1", "d1"), Some(2));
        assert_eq!(cursors.peer_read_for("c1", "d2"), Some(5));
        assert_eq!(cursors.peer_read_for("c1", "d3"), None);
        // 本地 read_seq 不受 read 帧影响（core/02 §6.5/§7）。
        assert_eq!(cursors.conversation("c1").read_seq, 0);
    }

    #[test]
    fn peer_device_table_is_bounded() {
        let mut cursors = Cursors::new();
        for index in 0..MAX_PEER_DEVICES_PER_CONVERSATION {
            // 逐设备递增 readSeq，保证每次都是「对端最大值变大」的有效更新。
            let read_seq = i64::try_from(index + 1).expect("设备序号可转为 i64");
            cursors
                .apply_peer_read("c1", &format!("d{index}"), read_seq)
                .expect("未超上限");
        }
        assert!(
            cursors.apply_peer_read("c1", "d_overflow", 1).is_none(),
            "超过设备上限的新设备不再记录"
        );
    }

    #[test]
    fn local_read_advances_monotonically() {
        let mut cursors = Cursors::new();
        let update = cursors.advance_local_read("c1", 4);
        assert_eq!(
            update,
            LocalReadUpdate {
                previous: 0,
                current: 4
            }
        );
        assert!(update.changed());
        let update = cursors.advance_local_read("c1", 2);
        assert_eq!(
            update,
            LocalReadUpdate {
                previous: 4,
                current: 4
            }
        );
        assert!(!update.changed());
        cursors.mark_reported("c1", 6);
        assert_eq!(cursors.conversation("c1").reported_seq, 6);
        cursors.mark_reported("c1", 3);
        assert_eq!(cursors.conversation("c1").reported_seq, 6);
    }

    #[test]
    fn unread_formula_matches_contract() {
        // 自己的消息不计。
        assert!(!counts_as_unread(
            &message_from("c1", 5, SenderKind::Account, "acc0000000001"),
            0,
            "acc0000000001"
        ));
        // 对端消息计。
        assert!(counts_as_unread(
            &message_from("c1", 5, SenderKind::Account, "acc0000000002"),
            0,
            "acc0000000001"
        ));
        // 已读之后不计。
        assert!(!counts_as_unread(
            &message_from("c1", 5, SenderKind::Account, "acc0000000002"),
            5,
            "acc0000000001"
        ));
        // 自己 agent 的消息计入（异步回复）。
        assert!(counts_as_unread(
            &message_from("c1", 6, SenderKind::Agent, "a1"),
            5,
            "acc0000000001"
        ));
        // system 不计。
        assert!(!counts_as_unread(
            &message_from("c1", 6, SenderKind::System, "s1"),
            5,
            "acc0000000001"
        ));
        // 未知 sender kind：按「非本人」保守计入。
        assert!(counts_as_unread(
            &message_from("c1", 6, SenderKind::Unknown("bot".to_owned()), "x1"),
            5,
            "acc0000000001"
        ));
        assert_eq!(
            unread_delta(
                &message_from("c1", 6, SenderKind::Agent, "a1"),
                5,
                "acc0000000001"
            ),
            1
        );
        assert_eq!(
            unread_delta(
                &message_from("c1", 6, SenderKind::System, "s1"),
                5,
                "acc0000000001"
            ),
            0
        );
    }
}
