//! 消息纯逻辑：本地消息模型、排序/去重、乐观发送、离线发送队列与分页窗口。
//!
//! # 定位
//!
//! 设计见 `docs/pod-app/rust-rewrite/core/02-本地存储与同步.md` §4/§5 与
//! `docs/pod-app/rust-rewrite/core/01-内核架构与API.md` §6.1/§7：本模块是
//! **无 I/O、无全局状态、不持有数据库、不联网** 的纯逻辑层，UI 与内核共用同一套
//! 规则（core/01 §6.1 例外：纯函数模块直接以同步函数导出，不经过 Command/Event）。
//!
//! # 与 db / sync 的边界
//!
//! - `db`（Batch 2 / C1）负责 SQLite 行读写与事务；本模块只给出「该写什么」的判定
//!   （[`IncomingPlan`]、[`MergeAction`]、[`HistoryOutcome`] 等），**不执行 SQL**。
//! - `sync`（Batch 2 / C3）负责网络与 SSE；本模块不联网、不产生时间戳（时间一律
//!   由调用方传入），也不决定 UI 何时拉历史。
//! - 离线队列的持久化通过 [`Outbox`] trait 注入：db 侧适配器实现该 trait（由 C1
//!   提供）；本模块自带 [`InMemoryOutbox`] 供单元测试与 `test-fakes` 使用。
//!
//! # 必须保持的不变量（core/02 §4.1）
//!
//! - **I1**：乐观结算（写回 `seq/at/messageId`）不改本地行 id，UI 不重建行。
//! - **I2**：`clientMsgId` 本地唯一且只属一条消息，重投复用同值（幂等键）。
//! - **I3**：`(conversationId, seq>0)` 唯一，服务器副本与本地乐观行永远是同一行。
//! - **I4**：回放不得覆盖已存在且 `clientMsgId` 不同的历史行（防 seq 回绕改写历史）。
//! - **I5**：清空消息不重置 `lastSeq`（本模块不提供清零水位的入口）。
//!
//! 排序唯一权威是 `seq`；`messageId=m{n}` 只用于引用/跨设备定位，**不用于排序**
//! （草案 §4.2/§4.4、core/02 §4.2）。乐观行 `seq = 0` 恒排在末尾。
//!
//! # 子模块
//!
//! - `model`：本地 `Message` 行模型、`ClientMsgId`、与协议 DTO 的双向映射；
//! - `order`：排序全序与去重（`(conversationId, seq)` / `clientMsgId`）；
//! - `timeline`：单会话内存时间线，落地 core/02 §4.3 的收到消息合并规则；
//! - `optimistic`：乐观发送状态机、结算/失败/重试、失败码分类与退避；
//! - `outbox`：发送意图队列（[`Outbox`] trait + 内存实现 + 纯状态迁移）；
//! - `window`：首屏窗口、上滑 `beforeSeq` 锚、缺口 `afterSeq` 补拉决策。

mod model;
mod optimistic;
mod order;
mod outbox;
mod timeline;
mod window;

pub use model::{
    ClientMsgId, LocalRowId, Message, MessageError, MessageState, OPTIMISTIC_SEQ, SendEvent,
    is_valid_client_msg_id, is_valid_message_id, validate_outgoing,
};
pub use optimistic::{
    BACKOFF_BASE_MS, BACKOFF_CAP_MS, FailureAction, FailureCategory, MAX_ATTEMPTS, MAX_OFFLINE_MS,
    RetryDecision, SendFailure, backoff_delay_ms, classify_code, classify_core_error,
    decide_failure, duplicate_is_success, fail_optimistic, jitter_seed, next_message_state,
    retry_decision, retry_optimistic, settle_optimistic, stable_seed,
};
pub use order::{
    DedupeReport, DroppedDuplicate, DuplicateReason, MessageKey, canonical_order, cmp_message,
    dedupe, primary_key, sorted,
};
pub use outbox::{
    InMemoryOutbox, OUTBOX_CONCURRENCY, OUTBOX_DUE_LIMIT, OUTBOX_RETRY_MAX_AGE_MS, Outbox,
    OutboxEntry, OutboxError, OutboxQueue, OutboxState,
};
pub use timeline::{
    ConversationTimeline, HistoryOutcome, IncomingPlan, MergeAction, MergeOutcome,
    ReplayConflictReason, SettleOutcome, counts_unread, is_self_account, optimistic_seq,
};
pub use window::{
    GapFill, OlderLoad, OlderLoadInput, PageDirection, PageQuery, WindowRange, clamp_page_limit,
    default_page_limit, first_screen, first_screen_range, gap_from_incoming, gap_pages_needed,
    newer_range, older_range, page_contains_seq, page_query_params, plan_older_load,
    split_optimistic,
};

/// 协议类型别名再导出：`MessageDto` 是线协议 DTO，[`Message`] 是本地行模型。
pub use crate::protocol::types::{
    MemberRef, Message as MessageDto, MessageAttachment, Sender, SenderKind,
};

/// 消息模块默认分页大小（草案 §4.5 / core/02 §5：默认 50、上限 200）。
pub const DEFAULT_PAGE_LIMIT: usize = crate::protocol::DEFAULT_PAGE_LIMIT as usize;

/// 消息模块分页上限（草案 §4.5 冻结）。
pub const MAX_PAGE_LIMIT: usize = crate::protocol::MAX_PAGE_LIMIT as usize;

#[cfg(test)]
mod tests;
