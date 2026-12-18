//! 排序全序与去重（core/02 §4.1–§4.3；草案 §4.4）。
//!
//! - **排序唯一权威是 `seq`**：已确认行按 `seq` 升序；`messageId=m{n}` 不参与排序。
//! - **乐观行恒在末尾**（`seq = 0`），内部再按 `at_ms`、本地 `id` 排；
//!   这条规则让「发送中」消息不会插到已确认消息之间（core/02 §4.2）。
//! - 去重键：确认行用 `(conversationId, seq)`，乐观行用 `clientMsgId`；两者都由
//!   [`MessageKey`] 表达。SQL 侧还有唯一索引兜底（core/02 §3.3）。

use std::cmp::Ordering;

use super::model::{Message, MessageState};

/// 规范排序比较（core/02 §4.2 的 `ORDER BY` 纯函数版本）：
///
/// ```text
/// ORDER BY CASE WHEN seq > 0 THEN 0 ELSE 1 END, seq ASC, at_ms ASC, id ASC
/// ```
///
/// `at_ms` 只在同 `seq`（或同属乐观行）时兜底；它不承担主排序职责，避免双时钟漂移
/// 打乱服务端序号（旧实现以 `at` 为主序的问题见 `audit/01-client-core.md` §6.2）。
#[must_use]
pub fn cmp_message(left: &Message, right: &Message) -> Ordering {
    left.is_optimistic()
        .cmp(&right.is_optimistic())
        // 已确认行：seq 唯一权威；乐观行 seq 均为 0，下一行的 at/id 才生效。
        .then_with(|| left.seq.cmp(&right.seq))
        .then_with(|| left.at_ms.cmp(&right.at_ms))
        .then_with(|| left.id.cmp(&right.id))
}

/// 就地按规范序排序（稳定排序；相同 key 保持输入相对顺序，便于断言）。
pub fn canonical_order(messages: &mut [Message]) {
    messages.sort_by(cmp_message);
}

/// 返回按规范序排好的新 Vec（不修改入参）。
#[must_use]
pub fn sorted(mut messages: Vec<Message>) -> Vec<Message> {
    canonical_order(&mut messages);
    messages
}

/// 消息身份键（去重优先级见 core/02 §4.3）。
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum MessageKey {
    /// 已确认行：`(conversationId, seq)` 是服务端唯一身份。
    Seq {
        /// 会话 id。
        conversation_id: String,
        /// 会话内序号。
        seq: i64,
    },
    /// 乐观行：`clientMsgId` 是幂等键，也是结算时匹配服务端副本的唯一线索。
    Client {
        /// 客户端幂等键。
        client_msg_id: String,
    },
}

/// 主去重键：已确认行用 `(conversationId, seq)`，乐观行用 `clientMsgId`。
///
/// 已确认行若同时带 `clientMsgId`（结算后的行），仍以 `(conversationId, seq)` 为主键；
/// 回放时先用 `messageId` 命中更新、再用 `clientMsgId` 命中结算（core/02 §4.3 顺序）。
#[must_use]
pub fn primary_key(message: &Message) -> MessageKey {
    if let (Some(client_msg_id), false) = (&message.client_msg_id, message.is_confirmed()) {
        return MessageKey::Client {
            client_msg_id: client_msg_id.as_str().to_owned(),
        };
    }
    MessageKey::Seq {
        conversation_id: message.conversation_id.clone(),
        seq: message.seq,
    }
}

/// 丢弃重复行的原因（诊断用；不产生用户文案）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DuplicateReason {
    /// 同 `(conversationId, seq)`：正常情况下不应出现（唯一索引兜底）。
    SameSeq,
    /// 同 `clientMsgId`：结算态覆盖乐观态，或纯重复回放。
    SameClientMsgId,
    /// 同 `messageId`：同一服务端消息被重复插入。
    SameMessageId,
}

/// 一条被丢弃的重复行记录。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DroppedDuplicate {
    /// 丢弃原因。
    pub reason: DuplicateReason,
    /// 保留行（或替换后保留的行）的本地 id。
    pub kept_id: super::model::LocalRowId,
    /// 被丢弃行的本地 id。
    pub dropped_id: super::model::LocalRowId,
}

/// 去重结果。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct DedupeReport {
    /// 去重后的消息（已按规范序排序）。
    pub kept: Vec<Message>,
    /// 被丢弃的重复行。
    pub dropped: Vec<DroppedDuplicate>,
}

/// 状态「权威度」排序：结算态优先于乐观态，乐观态中 pending 优先于 failed/abandoned。
///
/// 用于同 `clientMsgId` 出现两行时的取舍（正常不应发生，唯一索引兜底）。
fn state_rank(state: MessageState) -> u8 {
    match state {
        MessageState::Synced => 3,
        MessageState::Pending => 2,
        MessageState::Failed => 1,
        MessageState::Abandoned => 0,
    }
}

/// 对消息集合做防御性去重（排序 + 按 key 合并）。
///
/// 正常路径由 `db` 唯一索引与 `ConversationTimeline`（`super::timeline`）
/// 保证不重复；本函数用于「从库读出的窗口 + 乐观行」在内存拼接后的兜底。
/// 先按 [`cmp_message`] 规范序排序，使「先出现者」= 规范序靠前者（`seq` 小的历史行
/// 不会被后到的乱序输入顶掉）；然后按规则合并：
///
/// 1. 确认行同 `(conversationId, seq)` → 保留先出现者（同 seq 是更强的重复信号，
///    先于 `messageId` 判定，便于区分「同序号重写」与「同 id 被重复插入」）；
/// 2. 同 `messageId` → 保留先出现者（服务端不可变 id）；
/// 3. 同 `clientMsgId` → 结算态优先；两个乐观态保留 `state_rank` 更高者；
/// 4. 输出保持规范序。
#[must_use]
pub fn dedupe(mut messages: Vec<Message>) -> DedupeReport {
    canonical_order(&mut messages);
    let mut kept: Vec<Message> = Vec::with_capacity(messages.len());
    let mut dropped: Vec<DroppedDuplicate> = Vec::new();

    for message in messages {
        // 3) clientMsgId 已存在：结算态覆盖乐观态，否则保留权威度更高者。
        let client_hit = message.client_msg_id.as_ref().and_then(|client_msg_id| {
            kept.iter().position(|existing| {
                existing
                    .client_msg_id
                    .as_ref()
                    .is_some_and(|id| id == client_msg_id)
            })
        });
        if let Some(index) = client_hit {
            let kept_rank = state_rank(kept[index].state);
            let new_rank = state_rank(message.state);
            if new_rank > kept_rank {
                let old = std::mem::replace(&mut kept[index], message);
                dropped.push(DroppedDuplicate {
                    reason: DuplicateReason::SameClientMsgId,
                    kept_id: kept[index].id,
                    dropped_id: old.id,
                });
            } else {
                dropped.push(DroppedDuplicate {
                    reason: DuplicateReason::SameClientMsgId,
                    kept_id: kept[index].id,
                    dropped_id: message.id,
                });
            }
            continue;
        }

        // 1) 确认行同 (conversationId, seq)：保留先出现者（I3：同 seq 绝不出现两行）。
        if message.is_confirmed() {
            let seq_hit = kept.iter().position(|existing| {
                existing.is_confirmed()
                    && existing.conversation_id == message.conversation_id
                    && existing.seq == message.seq
            });
            if let Some(index) = seq_hit {
                dropped.push(DroppedDuplicate {
                    reason: DuplicateReason::SameSeq,
                    kept_id: kept[index].id,
                    dropped_id: message.id,
                });
                continue;
            }
        }

        // 2) messageId 已存在：同一服务端消息，丢弃新行。
        let message_id_hit = message.message_id.as_deref().and_then(|message_id| {
            kept.iter()
                .position(|existing| existing.message_id.as_deref() == Some(message_id))
        });
        if let Some(index) = message_id_hit {
            dropped.push(DroppedDuplicate {
                reason: DuplicateReason::SameMessageId,
                kept_id: kept[index].id,
                dropped_id: message.id,
            });
            continue;
        }

        kept.push(message);
    }

    DedupeReport { kept, dropped }
}
