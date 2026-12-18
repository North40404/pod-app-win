//! 单会话内存时间线与「收到消息」合并规则（core/02 §4.3、§4.5）。
//!
//! [`ConversationTimeline`] 是**有界内存窗口**的纯逻辑模型：db 仍是持久化权威，
//! 本类型负责在内存里保持「规范序 + 去重 + 结算」不变量，供 `sync`（SSE/补拉批次）
//! 与 UI（最近窗口）复用同一套规则，也便于在无 I/O 条件下做单元测试。
//!
//! # 与 core/02 §4.3 的差异（协议约束导致）
//!
//! 草案 §4.2 冻结的 [`MessageDto`] **不携带 `clientMsgId`**，因此 SSE 帧无法按
//! 「`client_msg_id` 命中」结算乐观行。结算只能发生在**发送回包路径**（客户端自己
//! 持有 `clientMsgId`）：调用 [`ConversationTimeline::apply_settlement`] 显式传入。
//! SSE 回放路径按 `message_id` / `(conversationId, seq)` 去重即可（core/02 §5
//! 「SSE 回放同一路径去重」）。该差异需在 Batch 3 与协议侧确认是否给帧补
//! `clientMsgId`；本模块两种路径都已提供，补字段后无需改判定规则。

use std::cmp::Ordering;

use crate::protocol::types::{Message as MessageDto, SenderKind};

use super::model::{ClientMsgId, LocalRowId, Message, MessageError, MessageState, OPTIMISTIC_SEQ};
use super::optimistic;
use super::order::{canonical_order, cmp_message};
use super::window::GapFill;

/// 回放冲突原因（诊断用；不产生用户文案）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ReplayConflictReason {
    /// 同 `(conversationId, seq)` 但 `messageId` 不同：疑似 seq 被改写/重用。
    SeqRewritten,
    /// 同 `messageId` 落到了不同会话：服务端不可变 id 不变量被破坏。
    MessageIdCollision,
}

/// 收到一条服务端消息时应执行的合并动作（core/02 §4.3 判定结果）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MergeAction {
    /// 1) `messageId` 命中：更新可变字段（text/attachments/mentions/sender_name），
    ///    不动 `id/seq/at`。
    Update {
        /// 命中的本地行 id。
        row_id: LocalRowId,
    },
    /// 4) 新消息：插入本地行。
    Insert,
    /// 4b) 重复回放（同 `messageId`，或 `seq <= 已收连续水位` 且无对应行）：丢弃。
    Duplicate,
    /// 3) 同 `(conversationId, seq)` 但 `messageId` 不同：丢弃并记录冲突。
    ReplayConflict {
        /// 命中的本地行 id。
        row_id: LocalRowId,
        /// 冲突原因。
        reason: ReplayConflictReason,
    },
}

/// 收到一条服务端消息的完整判定（不修改时间线）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct IncomingPlan {
    /// 合并动作。
    pub action: MergeAction,
    /// 需要补拉的缺口（`seq > 已收连续水位 + 1` 时）。
    pub gap: Option<GapFill>,
    /// 是否需要未读 +1（core/02 §4.3 第 5 步；调用方在事务内更新 `unread_count`）。
    pub unread: bool,
    /// 是否应置 `full_resync_needed`（服务端不变量破坏信号，core/02 §4.3 第 3 步）。
    pub full_resync: bool,
}

/// 应用一条服务端消息后的结果。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MergeOutcome {
    /// 实际执行的动作。
    pub action: MergeAction,
    /// 涉及行的本地 id（`Insert` 时为新分配 row id）。
    pub row_id: LocalRowId,
    /// 需要补拉的缺口（若有）。
    pub gap: Option<GapFill>,
    /// 是否需要未读 +1。
    pub unread: bool,
    /// 是否应置 `full_resync_needed`。
    pub full_resync: bool,
    /// 应用后「已收最大连续 seq」水位（core/02 §4.3 的 `last_seq` 同义量）。
    pub synced_seq: i64,
}

/// 结算乐观行的结果。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SettleOutcome {
    /// 结算后的本地行（**本地 id 不变**，I1）。
    pub message: Message,
    /// 被移除的竞态副本（同 `messageId`/`seq` 的另一行；SSE 先于 HTTP 回包到达时出现）。
    pub replaced_row: Option<LocalRowId>,
}

/// 批量写入历史页的结果（core/02 §4.5；拉历史不影响未读、不推进 `readSeq`）。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct HistoryOutcome {
    /// 新插入行数。
    pub inserted: usize,
    /// 按 `messageId` 更新可变字段的行数。
    pub updated: usize,
    /// 重复丢弃行数。
    pub duplicates: usize,
    /// 冲突丢弃行数（`ReplayConflict`）。
    pub conflicts: usize,
    /// 本批中最大的已确认 `seq`（空批为 `None`）。
    pub max_seq: Option<i64>,
}

/// 单会话消息时间线（内存最近窗口；纯逻辑、无 I/O）。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ConversationTimeline {
    /// 规范序消息（[`cmp_message`]），乐观行恒在末尾。
    messages: Vec<Message>,
    /// 已收最大连续 `seq`（core/02 §4.3 的 `last_seq`；0 = 尚未收到任何消息）。
    synced_seq: i64,
}

impl ConversationTimeline {
    /// 空时间线（水位 0）。
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// 用已有消息构造（自动规范排序；水位默认取最大已确认 seq，可用
    /// [`Self::set_synced_seq`] 覆盖为真实水位）。
    #[must_use]
    pub fn from_messages(mut messages: Vec<Message>) -> Self {
        canonical_order(&mut messages);
        let synced_seq = messages
            .iter()
            .rev()
            .find(|m| m.is_confirmed())
            .map_or(0, |m| m.seq);
        Self {
            messages,
            synced_seq,
        }
    }

    /// 当前已收最大连续 `seq` 水位。
    #[must_use]
    pub fn synced_seq(&self) -> i64 {
        self.synced_seq
    }

    /// 由 `sync`/`db` 注入真实水位（启动从库里 `last_seq` 读回，I5：清空消息不重置）。
    pub fn set_synced_seq(&mut self, synced_seq: i64) {
        self.synced_seq = synced_seq.max(0);
    }

    /// 规范序消息切片。
    #[must_use]
    pub fn messages(&self) -> &[Message] {
        &self.messages
    }

    /// 消息条数。
    #[must_use]
    pub fn len(&self) -> usize {
        self.messages.len()
    }

    /// 是否为空。
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.messages.is_empty()
    }

    /// 当前窗口内最小已确认 `seq`（上滑 `beforeSeq` 锚；无已确认行时为 `None`）。
    #[must_use]
    pub fn window_min_seq(&self) -> Option<i64> {
        self.messages
            .iter()
            .find(|m| m.is_confirmed())
            .map(|m| m.seq)
    }

    /// 按 `seq` 查行（仅已确认行有非 0 seq）。
    #[must_use]
    pub fn find_by_seq(&self, seq: i64) -> Option<&Message> {
        self.messages
            .iter()
            .find(|m| m.is_confirmed() && m.seq == seq)
    }

    /// 按 `clientMsgId` 查行（乐观行/结算行）。
    #[must_use]
    pub fn find_by_client_msg_id(&self, client_msg_id: &ClientMsgId) -> Option<&Message> {
        self.messages
            .iter()
            .find(|m| m.client_msg_id.as_ref() == Some(client_msg_id))
    }

    /// 按服务端 `messageId` 查行。
    #[must_use]
    pub fn find_by_message_id(&self, message_id: &str) -> Option<&Message> {
        self.messages
            .iter()
            .find(|m| m.message_id.as_deref() == Some(message_id))
    }

    /// 乐观行（`seq = 0`）的引用集合，按规范序。
    #[must_use]
    pub fn optimistic_messages(&self) -> Vec<&Message> {
        self.messages.iter().filter(|m| m.is_optimistic()).collect()
    }

    /// 计算「收到一条服务端消息」的合并动作（core/02 §4.3 第 1/3/4/5 步）。
    ///
    /// - `self_account_id`：本账号 id（13 字符 accountId），用于判定 `is_mine`/未读；
    /// - `read_seq`：本设备已读游标（未读判定 `seq > read_seq`）。
    #[must_use]
    pub fn plan_incoming(
        &self,
        dto: &MessageDto,
        self_account_id: &str,
        read_seq: i64,
    ) -> IncomingPlan {
        // 1) messageId 命中：更新可变字段，不动 id/seq/at。
        if let Some(existing) = self.find_by_message_id(&dto.message_id) {
            if existing.conversation_id != dto.conversation_id {
                return IncomingPlan {
                    action: MergeAction::ReplayConflict {
                        row_id: existing.id,
                        reason: ReplayConflictReason::MessageIdCollision,
                    },
                    gap: None,
                    unread: false,
                    full_resync: true,
                };
            }
            return IncomingPlan {
                action: MergeAction::Update {
                    row_id: existing.id,
                },
                gap: None,
                unread: false,
                full_resync: false,
            };
        }

        // 3) 同 (conversationId, seq) 已存在：同 messageId 视为重复回放，
        //    不同 messageId 视为冲突（不覆盖历史，I4）。
        if let Some(existing) = self.find_by_seq(dto.seq) {
            let same_message = existing.message_id.as_deref() == Some(dto.message_id.as_str());
            return IncomingPlan {
                action: if same_message {
                    MergeAction::Duplicate
                } else {
                    MergeAction::ReplayConflict {
                        row_id: existing.id,
                        reason: ReplayConflictReason::SeqRewritten,
                    }
                },
                gap: None,
                unread: false,
                full_resync: !same_message && dto.seq <= self.synced_seq,
            };
        }

        // 4b) 落在已收连续水位以下且无对应行：重复回放，丢弃。
        if dto.seq <= self.synced_seq {
            return IncomingPlan {
                action: MergeAction::Duplicate,
                gap: None,
                unread: false,
                full_resync: false,
            };
        }

        // 4) 新消息：登记缺口（afterSeq = 已收连续水位）。
        IncomingPlan {
            action: MergeAction::Insert,
            gap: super::window::gap_from_incoming(self.synced_seq, dto.seq),
            unread: counts_unread(dto, self_account_id, read_seq),
            full_resync: false,
        }
    }

    /// 应用一条服务端消息（SSE / 实时路径）。
    ///
    /// `row_id` 是 db 为新行分配的 `messages.id`；`Update`/`Duplicate`/冲突路径忽略它。
    /// 返回值中的 `gap`/`unread`/`full_resync` 由调用方在同一事务内处理。
    pub fn apply_incoming(
        &mut self,
        row_id: LocalRowId,
        dto: &MessageDto,
        self_account_id: &str,
        read_seq: i64,
    ) -> MergeOutcome {
        let plan = self.plan_incoming(dto, self_account_id, read_seq);
        let action = plan.action.clone();
        let mut applied_row_id = row_id;

        match &plan.action {
            MergeAction::Update {
                row_id: existing_id,
            } => {
                applied_row_id = *existing_id;
                if let Some(existing) = self.messages.iter_mut().find(|m| m.id == *existing_id) {
                    existing.apply_authoritative(dto);
                }
            }
            MergeAction::Insert => {
                let is_mine = is_self_account(dto, self_account_id);
                let message = Message::from_dto(row_id, dto, is_mine, dto.at);
                self.insert_canonical(message);
                self.advance_synced_seq();
            }
            MergeAction::Duplicate | MergeAction::ReplayConflict { .. } => {
                applied_row_id = match &plan.action {
                    MergeAction::ReplayConflict { row_id, .. } => *row_id,
                    _ => {
                        // Duplicate：无行可指，用 0 表示「未落库」（UI 不需要行 id）。
                        self.find_by_message_id(&dto.message_id).map_or(0, |m| m.id)
                    }
                };
            }
        }

        MergeOutcome {
            action,
            row_id: applied_row_id,
            gap: plan.gap,
            unread: plan.unread,
            full_resync: plan.full_resync,
            synced_seq: self.synced_seq,
        }
    }

    /// 批量写入一页历史（core/02 §4.5）；拉历史不推进 `readSeq`、不影响未读、不 bump `rev`。
    ///
    /// `last_seq` 为该页响应中的会话 `lastSeq`（用于在拿到尾页时校准水位）。
    pub fn apply_history(
        &mut self,
        entries: impl IntoIterator<Item = (LocalRowId, MessageDto)>,
        last_seq: Option<i64>,
        self_account_id: &str,
    ) -> HistoryOutcome {
        let mut outcome = HistoryOutcome::default();

        for (row_id, dto) in entries {
            if let Some(existing) = self.find_by_message_id(&dto.message_id) {
                let existing_conversation = existing.conversation_id.clone();
                if existing_conversation == dto.conversation_id {
                    if let Some(existing) = self
                        .messages
                        .iter_mut()
                        .find(|m| m.message_id.as_deref() == Some(dto.message_id.as_str()))
                    {
                        existing.apply_authoritative(&dto);
                    }
                    outcome.updated += 1;
                } else {
                    outcome.conflicts += 1;
                }
                continue;
            }

            if let Some(existing) = self.find_by_seq(dto.seq) {
                let same_message = existing.message_id.as_deref() == Some(dto.message_id.as_str());
                if same_message {
                    outcome.duplicates += 1;
                } else {
                    outcome.conflicts += 1;
                }
                continue;
            }

            let is_mine = is_self_account(&dto, self_account_id);
            self.insert_canonical(Message::from_dto(row_id, &dto, is_mine, dto.at));
            outcome.inserted += 1;
            outcome.max_seq = Some(outcome.max_seq.map_or(dto.seq, |seq| seq.max(dto.seq)));
        }

        // 尾页（含会话 lastSeq）到达时校准水位；I5：水位只升不降。
        if let Some(last_seq) = last_seq
            && outcome.max_seq.is_some_and(|max| max >= last_seq)
        {
            self.synced_seq = self.synced_seq.max(last_seq);
        }
        self.advance_synced_seq();

        outcome
    }

    /// 结算乐观行（发送成功 / 幂等命中 `duplicate:true`，core/02 §4.4 第 5 步）。
    ///
    /// - 本地 id 不变（I1）；
    /// - 若 SSE 已先插入同 `messageId` 的竞态副本，移除它并记入 `replaced_row`
    ///   （I3：同 seq 绝不出现两行）；
    /// - 乐观行不存在但同 `messageId` 行已存在 → 视为已结算，返回该行（幂等）。
    pub fn apply_settlement(
        &mut self,
        client_msg_id: &ClientMsgId,
        dto: &MessageDto,
    ) -> Result<SettleOutcome, MessageError> {
        let found = self
            .messages
            .iter()
            .position(|m| m.client_msg_id.as_ref() == Some(client_msg_id));
        let Some(index) = found else {
            // 幂等命中：本地已是结算态（如重试时服务端已有该消息）。
            if let Some(existing) = self.find_by_message_id(&dto.message_id) {
                return Ok(SettleOutcome {
                    message: existing.clone(),
                    replaced_row: None,
                });
            }
            return Err(MessageError::UnknownClientMsgId(
                client_msg_id.as_str().to_owned(),
            ));
        };

        if self.messages[index].is_confirmed() {
            return Ok(SettleOutcome {
                message: self.messages[index].clone(),
                replaced_row: None,
            });
        }

        let optimistic_row = self.messages[index].clone();
        let settled = optimistic::settle_optimistic(&optimistic_row, dto)?;

        // 移除竞态副本（同 messageId 或同 (conversationId, seq) 的其它行）。
        let duplicate_index = self.messages.iter().position(|m| {
            m.id != optimistic_row.id
                && (m.message_id.as_deref() == Some(dto.message_id.as_str())
                    || (m.is_confirmed()
                        && m.conversation_id == dto.conversation_id
                        && m.seq == dto.seq))
        });
        let replaced_row = duplicate_index.map(|dup| self.messages.remove(dup).id);

        let settle_index = self
            .messages
            .iter()
            .position(|m| m.id == optimistic_row.id)
            .ok_or_else(|| MessageError::UnknownClientMsgId(client_msg_id.as_str().to_owned()))?;
        self.messages[settle_index] = settled.clone();
        canonical_order(&mut self.messages);
        self.advance_synced_seq();

        Ok(SettleOutcome {
            message: settled,
            replaced_row,
        })
    }

    /// 失败置态（`pending -> failed/abandoned`，core/02 §4.4 失败表）。
    pub fn apply_failure(
        &mut self,
        client_msg_id: &ClientMsgId,
        state: MessageState,
    ) -> Result<Message, MessageError> {
        let index = self
            .messages
            .iter()
            .position(|m| m.client_msg_id.as_ref() == Some(client_msg_id));
        let Some(index) = index else {
            return Err(MessageError::UnknownClientMsgId(
                client_msg_id.as_str().to_owned(),
            ));
        };
        let failed = optimistic::fail_optimistic(&self.messages[index], state)?;
        self.messages[index] = failed.clone();
        Ok(failed)
    }

    /// 手动重试：`failed -> pending`（同 `clientMsgId`；放弃态返回
    /// [`MessageError::NeedsNewClientMsgId`]）。
    pub fn apply_retry(&mut self, client_msg_id: &ClientMsgId) -> Result<Message, MessageError> {
        let index = self
            .messages
            .iter()
            .position(|m| m.client_msg_id.as_ref() == Some(client_msg_id));
        let Some(index) = index else {
            return Err(MessageError::UnknownClientMsgId(
                client_msg_id.as_str().to_owned(),
            ));
        };
        let retried = optimistic::retry_optimistic(&self.messages[index])?;
        self.messages[index] = retried.clone();
        Ok(retried)
    }

    /// 移除乐观行（例如用户删除发送失败的消息，未落服务端）。
    pub fn remove_optimistic(&mut self, client_msg_id: &ClientMsgId) -> Option<Message> {
        let index = self
            .messages
            .iter()
            .position(|m| m.client_msg_id.as_ref() == Some(client_msg_id) && m.is_optimistic())?;
        let message = self.messages.remove(index);
        Some(message)
    }

    /// 插入一条本地消息（乐观行或历史行），保持规范序并校验唯一 key。
    pub fn insert_message(&mut self, message: Message) -> Result<(), MessageError> {
        let client_conflict = message
            .client_msg_id
            .as_ref()
            .is_some_and(|client_msg_id| self.find_by_client_msg_id(client_msg_id).is_some());
        if client_conflict {
            return Err(MessageError::DuplicateKey {
                conversation_id: message.conversation_id,
                seq: message.seq,
            });
        }
        if message.is_confirmed() && self.find_by_seq(message.seq).is_some() {
            return Err(MessageError::DuplicateKey {
                conversation_id: message.conversation_id,
                seq: message.seq,
            });
        }
        self.insert_canonical(message);
        self.advance_synced_seq();
        Ok(())
    }

    /// 按规范序插入（不检查唯一性，内部使用）。
    fn insert_canonical(&mut self, message: Message) {
        let position = self
            .messages
            .partition_point(|existing| cmp_message(existing, &message) == Ordering::Less);
        self.messages.insert(position, message);
    }

    /// 推进「已收最大连续 seq」：从当前水位开始，逐条检查是否存在下一 seq。
    fn advance_synced_seq(&mut self) {
        if self.synced_seq < 0 {
            self.synced_seq = 0;
        }
        loop {
            let next = self.synced_seq.saturating_add(1);
            if self.find_by_seq(next).is_none() {
                break;
            }
            self.synced_seq = next;
        }
    }
}

/// 服务端消息是否「本账号本人发出」（`is_mine`；自己 agent 的消息为 `false`）。
#[must_use]
pub fn is_self_account(dto: &MessageDto, self_account_id: &str) -> bool {
    dto.sender.kind == SenderKind::Account && dto.sender.id.as_deref() == Some(self_account_id)
}

/// 未读判定（core/02 §4.3 第 5 步、草案 §4.6）：
/// `seq > read_seq` 且不是 `system`、也不是本账号本人消息；**自己 agent 的消息计入**。
#[must_use]
pub fn counts_unread(dto: &MessageDto, self_account_id: &str, read_seq: i64) -> bool {
    dto.seq > read_seq
        && dto.sender.kind != SenderKind::System
        && !is_self_account(dto, self_account_id)
}

/// 乐观行的初始 `seq`（便于测试/断言，避免魔法数）。
#[must_use]
pub const fn optimistic_seq() -> i64 {
    OPTIMISTIC_SEQ
}
