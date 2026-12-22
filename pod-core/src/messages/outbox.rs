//! 离线发送队列（outbox）：发送意图模型、纯状态迁移、[`Outbox`] 持久化端口与内存实现。
//!
//! 设计见 core/02 §3.4/§4.4：**`messages` 是展示事实，`outbox` 是发送意图**，两者用
//! `clientMsgId` 一一对应，创建/结算各在同一事务内（由 db 实现）。
//!
//! # 端口边界
//!
//! [`Outbox`] 是纯持久化端口：本模块只定义 trait 与内存实现（[`InMemoryOutbox`]，
//! 供测试与 `test-fakes`）；SQLite 适配器由 db 模块（Batch 2 / C1）实现，方法语义：
//!
//! - [`Outbox::put`]：按 `clientMsgId` UPSERT（重投复用同键，不新增行）；
//! - [`Outbox::find`] / [`Outbox::remove`]：单条读写；
//! - [`Outbox::due`]：`state ∈ {queued, retry}` 且 `next_attempt_at <= now`，按到期时间排序；
//! - [`Outbox::all`]：重启恢复/对账用全量快照。
//!
//! 事务边界仍归 db：`put` 与同一条消息行/会话摘要的写入必须在同一事务（core/02 §3.4）。
//!
//! # 队列语义（core/02 §4.4）
//!
//! - 重投按 `outbox.id` **单会话串行**、跨会话并发 ≤ [`OUTBOX_CONCURRENCY`]；
//! - 重启时 `state='sending'` → `retry`（`attempts+1`），见
//!   [`OutboxEntry::recover_after_restart`]；
//! - `done` 保留 24h 供对账后清理（[`OUTBOX_RETRY_MAX_AGE_MS`]）。

use super::model::{ClientMsgId, MessageState};
use super::optimistic::{
    FailureAction, MAX_OFFLINE_MS, RetryDecision, SendFailure, decide_failure, jitter_seed,
    retry_decision,
};
use crate::protocol::types::{MemberRef, MessageAttachment};

/// 单批取出的到期条目上限（防一次拉爆内存；可按需调小）。
pub const OUTBOX_DUE_LIMIT: usize = 64;

/// 跨会话发送并发上限（core/02 §4.4：单会话串行、跨会话并发 ≤4）。
pub const OUTBOX_CONCURRENCY: usize = 4;

/// `done`/失败条目的对账保留时长（core/02 §3.4：`done` 保留 24h）。
pub const OUTBOX_RETRY_MAX_AGE_MS: i64 = MAX_OFFLINE_MS;

/// outbox 条目状态（`outbox.state` CHECK 约束，core/02 §3.4 冻结）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum OutboxState {
    /// 已入队，等待发送。
    Queued,
    /// 发送中（进程重启时会被恢复为 `retry`）。
    Sending,
    /// 等待下次重试（`next_attempt_at` 到期后可发送）。
    Retry,
    /// 终态失败（可手动重试或删除）。
    Failed,
    /// 已成功结算（保留 24h 对账）。
    Done,
}

impl OutboxState {
    /// 对应 `outbox.state` 列字符串。
    #[must_use]
    pub const fn as_str(&self) -> &'static str {
        match self {
            Self::Queued => "queued",
            Self::Sending => "sending",
            Self::Retry => "retry",
            Self::Failed => "failed",
            Self::Done => "done",
        }
    }

    /// 从库中字符串还原；未知值返回 `None`（损坏数据由调用方处理）。
    #[must_use]
    pub fn from_wire(raw: &str) -> Option<Self> {
        match raw {
            "queued" => Some(Self::Queued),
            "sending" => Some(Self::Sending),
            "retry" => Some(Self::Retry),
            "failed" => Some(Self::Failed),
            "done" => Some(Self::Done),
            _ => None,
        }
    }

    /// 是否终态（不再自动发送）。
    #[must_use]
    pub const fn is_terminal(&self) -> bool {
        matches!(self, Self::Failed | Self::Done)
    }

    /// 是否到期可发送的状态。
    #[must_use]
    pub const fn is_due_eligible(&self) -> bool {
        matches!(self, Self::Queued | Self::Retry)
    }
}

impl std::fmt::Display for OutboxState {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

/// 一条发送意图（对应 `outbox` 表一行，core/02 §3.4）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OutboxEntry {
    /// `outbox.id`（db 分配；内存实现可为 `None`）。
    pub id: Option<i64>,
    /// 幂等键（与 `messages.client_msg_id` 一一对应）。
    pub client_msg_id: ClientMsgId,
    /// 会话 id。
    pub conversation_id: String,
    /// 正文。
    pub text: String,
    /// 已上传完成、持有协议 `id` 的附件快照。
    pub attachments: Vec<MessageAttachment>,
    /// 提及（≤32）。
    pub mentions: Vec<MemberRef>,
    /// 引用消息 `messageId`（`m{n}`）。
    pub reply_to_id: Option<String>,
    /// 引用消息本地 seq（与 reply_to_id 成对；旧值可为 None）。
    pub reply_to_seq: Option<i64>,
    /// 本地时间（乐观行 `at_ms` 的种子）。
    pub local_at: i64,
    /// 已尝试次数（每次失败 +1；成功/放弃不再增加）。
    pub attempts: u32,
    /// 下次可发送的绝对毫秒时间（0 = 立即可发）。
    pub next_attempt_at: i64,
    /// 条目状态。
    pub state: OutboxState,
    /// 最近一次失败的服务端错误码（草案 §1.5）。
    pub last_error_code: Option<String>,
    /// 最近一次失败的诊断文本（服务端 `message` 原样或网络描述；不含正文）。
    pub last_error_text: Option<String>,
    /// 入队时间（毫秒）。
    pub created_at: i64,
}

impl OutboxEntry {
    /// 构造一条 `queued` 发送意图。
    #[must_use]
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        client_msg_id: ClientMsgId,
        conversation_id: impl Into<String>,
        text: impl Into<String>,
        attachments: Vec<MessageAttachment>,
        mentions: Vec<MemberRef>,
        reply_to_id: Option<String>,
        local_at: i64,
        created_at: i64,
    ) -> Self {
        Self {
            id: None,
            client_msg_id,
            conversation_id: conversation_id.into(),
            text: text.into(),
            attachments,
            mentions,
            reply_to_id,
            reply_to_seq: None,
            local_at,
            attempts: 0,
            next_attempt_at: 0,
            state: OutboxState::Queued,
            last_error_code: None,
            last_error_text: None,
            created_at,
        }
    }

    /// 是否到期可发送（`queued/retry` 且 `next_attempt_at <= now`）。
    #[must_use]
    pub fn is_due(&self, now_ms: i64) -> bool {
        self.state.is_due_eligible() && self.next_attempt_at <= now_ms
    }

    /// 是否终态。
    #[must_use]
    pub fn is_terminal(&self) -> bool {
        self.state.is_terminal()
    }

    /// 是否为「发送中」（用于重启恢复）。
    #[must_use]
    pub fn is_sending(&self) -> bool {
        self.state == OutboxState::Sending
    }

    /// 标记发送中；仅 `queued/retry` 可进入（幂等：已发送中返回 `false`）。
    pub fn mark_sending(&mut self, now_ms: i64) -> bool {
        if !self.state.is_due_eligible() {
            return false;
        }
        self.state = OutboxState::Sending;
        self.next_attempt_at = now_ms;
        true
    }

    /// 标记成功结算（`done`）；清除错误信息。
    pub fn mark_done(&mut self, _now_ms: i64) -> bool {
        if self.state == OutboxState::Done {
            return false;
        }
        self.state = OutboxState::Done;
        self.last_error_code = None;
        self.last_error_text = None;
        true
    }

    /// 安排重试：`attempts += 1`、`state = retry`、`next_attempt_at = now + delay_ms`。
    ///
    /// 终态条目不允许再排期（返回 `false`）。
    pub fn schedule_retry(&mut self, now_ms: i64, delay_ms: i64) -> bool {
        if self.state.is_terminal() {
            return false;
        }
        self.attempts = self.attempts.saturating_add(1);
        self.state = OutboxState::Retry;
        self.next_attempt_at = now_ms.saturating_add(delay_ms.max(0));
        true
    }

    /// 标记终态失败，并保留错误码/诊断文本供 UI 决定文案。
    pub fn mark_failed(&mut self, code: Option<String>, detail: Option<String>) -> bool {
        if self.state == OutboxState::Done {
            return false;
        }
        self.state = OutboxState::Failed;
        self.last_error_code = code;
        self.last_error_text = detail;
        true
    }

    /// 重启恢复：`sending -> retry`（`attempts+1`、立即可重投，core/02 §4.4）。
    pub fn recover_after_restart(&mut self, now_ms: i64) -> bool {
        if self.state != OutboxState::Sending {
            return false;
        }
        self.attempts = self.attempts.saturating_add(1);
        self.state = OutboxState::Retry;
        self.next_attempt_at = now_ms;
        true
    }

    /// 按失败处置更新条目（纯函数；`messages.state` 的对应变更由调用方执行）。
    ///
    /// - `Retry` → `schedule_retry`；
    /// - `Fail`/`Abandon` → `mark_failed`（保留 `failure.code`）；
    /// - `Settle` → `mark_done`；
    /// - `Pause` → 不变（返回 `false`）。
    pub fn apply_failure_action(
        &mut self,
        failure: &SendFailure,
        action: &FailureAction,
        now_ms: i64,
    ) -> bool {
        match action {
            FailureAction::Retry { delay_ms, .. } => self.schedule_retry(now_ms, *delay_ms),
            FailureAction::Fail | FailureAction::Abandon => {
                self.mark_failed(failure.code.clone(), failure.detail.clone())
            }
            FailureAction::Settle => self.mark_done(now_ms),
            FailureAction::Pause => false,
        }
    }

    /// 手动重试的幂等键决策（`failed` 复用，`abandoned` 换新键）。
    #[must_use]
    pub fn retry_decision(&self, message_state: MessageState) -> RetryDecision {
        retry_decision(message_state)
    }

    /// 到期排序键：`(next_attempt_at, local_at, clientMsgId)`（确定性，便于测试）。
    #[must_use]
    fn due_order_key(&self) -> (i64, i64, &str) {
        (
            self.next_attempt_at,
            self.local_at,
            self.client_msg_id.as_str(),
        )
    }
}

/// outbox 持久化端口（SQLite 适配器由 db 模块实现；见模块文档的事务边界）。
///
/// 方法均为同步阻塞语义：调用方（`sync`/`db-writer`）负责放到专用线程执行，
/// 不在 async 上下文直接调用（core/01 §5「禁止项」）。
pub trait Outbox {
    /// 适配器错误（db 侧通常为 `CoreError::Storage` 的收敛类型）。
    type Error: std::error::Error + Send + Sync + 'static;

    /// 按 `clientMsgId` UPSERT 一条发送意图（重投复用同键，不新增行）。
    fn put(&mut self, entry: &OutboxEntry) -> Result<(), Self::Error>;

    /// 按 `clientMsgId` 查询。
    fn find(&self, client_msg_id: &ClientMsgId) -> Result<Option<OutboxEntry>, Self::Error>;

    /// 按 `clientMsgId` 移除，返回被移除的条目。
    fn remove(&mut self, client_msg_id: &ClientMsgId) -> Result<Option<OutboxEntry>, Self::Error>;

    /// 取出到期条目（`queued/retry` 且 `next_attempt_at <= now`），按到期时间升序。
    fn due(&self, now_ms: i64, limit: usize) -> Result<Vec<OutboxEntry>, Self::Error>;

    /// 全量快照（重启恢复/对账；按入队时间升序）。
    fn all(&self) -> Result<Vec<OutboxEntry>, Self::Error>;
}

/// 内存 outbox（测试/`test-fakes`；不持久化，不跨进程）。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct InMemoryOutbox {
    entries: Vec<OutboxEntry>,
}

impl InMemoryOutbox {
    /// 空队列。
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// 条目数量。
    #[must_use]
    pub fn len(&self) -> usize {
        self.entries.len()
    }

    /// 是否为空。
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }
}

/// 内存 outbox 的（实际上不会发生的）错误类型；保留给 trait 关联类型。
#[derive(Debug, thiserror::Error, PartialEq, Eq)]
pub enum OutboxError {
    /// 条目不存在（当前内存实现不会返回，保留给 db 适配器语义参照）。
    #[error("发送队列条目不存在：{0}")]
    NotFound(String),
}

impl Outbox for InMemoryOutbox {
    type Error = OutboxError;

    fn put(&mut self, entry: &OutboxEntry) -> Result<(), Self::Error> {
        match self
            .entries
            .iter_mut()
            .find(|existing| existing.client_msg_id == entry.client_msg_id)
        {
            Some(existing) => existing.clone_from(entry),
            None => self.entries.push(entry.clone()),
        }
        Ok(())
    }

    fn find(&self, client_msg_id: &ClientMsgId) -> Result<Option<OutboxEntry>, Self::Error> {
        Ok(self
            .entries
            .iter()
            .find(|entry| &entry.client_msg_id == client_msg_id)
            .cloned())
    }

    fn remove(&mut self, client_msg_id: &ClientMsgId) -> Result<Option<OutboxEntry>, Self::Error> {
        if let Some(index) = self
            .entries
            .iter()
            .position(|entry| &entry.client_msg_id == client_msg_id)
        {
            Ok(Some(self.entries.remove(index)))
        } else {
            Ok(None)
        }
    }

    fn due(&self, now_ms: i64, limit: usize) -> Result<Vec<OutboxEntry>, Self::Error> {
        let mut due: Vec<OutboxEntry> = self
            .entries
            .iter()
            .filter(|entry| entry.is_due(now_ms))
            .cloned()
            .collect();
        due.sort_by(|left, right| left.due_order_key().cmp(&right.due_order_key()));
        due.truncate(limit);
        Ok(due)
    }

    fn all(&self) -> Result<Vec<OutboxEntry>, Self::Error> {
        let mut all = self.entries.clone();
        all.sort_by(|left, right| {
            (left.created_at, left.client_msg_id.as_str())
                .cmp(&(right.created_at, right.client_msg_id.as_str()))
        });
        Ok(all)
    }
}

/// 队列协调器：把纯状态迁移套在 [`Outbox`] 端口上。
///
/// 只做「读条目 → 纯迁移 → 写回」；与 `messages` 表的事务合并由 db 适配器保证。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct OutboxQueue<S: Outbox> {
    store: S,
}

impl<S: Outbox> OutboxQueue<S> {
    /// 用注入的存储构造队列。
    pub fn new(store: S) -> Self {
        Self { store }
    }

    /// 只读存储。
    #[must_use]
    pub fn store(&self) -> &S {
        &self.store
    }

    /// 可写存储（对账/清理等直接操作）。
    pub fn store_mut(&mut self) -> &mut S {
        &mut self.store
    }

    /// 取回存储。
    #[must_use]
    pub fn into_store(self) -> S {
        self.store
    }

    /// 新发送意图入队（`queued`）。
    pub fn enqueue(&mut self, entry: &OutboxEntry) -> Result<(), S::Error> {
        self.store.put(entry)
    }

    /// 取消/删除一条发送意图（本地删除失败消息时调用）。
    pub fn cancel(&mut self, client_msg_id: &ClientMsgId) -> Result<Option<OutboxEntry>, S::Error> {
        self.store.remove(client_msg_id)
    }

    /// 查询单条。
    pub fn get(&self, client_msg_id: &ClientMsgId) -> Result<Option<OutboxEntry>, S::Error> {
        self.store.find(client_msg_id)
    }

    /// 取出到期可发条目（默认上限 [`OUTBOX_DUE_LIMIT`]）。
    pub fn due(&self, now_ms: i64) -> Result<Vec<OutboxEntry>, S::Error> {
        self.store.due(now_ms, OUTBOX_DUE_LIMIT)
    }

    /// 标记开始发送（`queued/retry -> sending`）。
    pub fn begin_sending(
        &mut self,
        client_msg_id: &ClientMsgId,
        now_ms: i64,
    ) -> Result<Option<OutboxEntry>, S::Error> {
        let Some(mut entry) = self.store.find(client_msg_id)? else {
            return Ok(None);
        };
        if !entry.mark_sending(now_ms) {
            return Ok(None);
        }
        self.store.put(&entry)?;
        Ok(Some(entry))
    }

    /// 结算成功（`-> done`）。
    pub fn settle(
        &mut self,
        client_msg_id: &ClientMsgId,
        now_ms: i64,
    ) -> Result<Option<OutboxEntry>, S::Error> {
        let Some(mut entry) = self.store.find(client_msg_id)? else {
            return Ok(None);
        };
        if !entry.mark_done(now_ms) {
            return Ok(None);
        }
        self.store.put(&entry)?;
        Ok(Some(entry))
    }

    /// 记录一次失败并落定处置（返回处置供调用方同步 `messages.state`）。
    ///
    /// `offline_ms`：本地判定离线时长（在线发送传 0）。
    pub fn record_failure(
        &mut self,
        client_msg_id: &ClientMsgId,
        failure: &SendFailure,
        offline_ms: i64,
        now_ms: i64,
    ) -> Result<Option<(OutboxEntry, FailureAction)>, S::Error> {
        let Some(mut entry) = self.store.find(client_msg_id)? else {
            return Ok(None);
        };
        let action = decide_failure(
            failure,
            entry.attempts,
            offline_ms,
            now_ms,
            jitter_seed(client_msg_id),
        );
        if !entry.apply_failure_action(failure, &action, now_ms) {
            // Pause：不改条目，但返回处置供调用方统一处理。
            return Ok(Some((entry, action)));
        }
        self.store.put(&entry)?;
        Ok(Some((entry, action)))
    }

    /// 重启恢复：`sending -> retry`（`attempts+1`），返回恢复条数。
    pub fn recover_after_restart(&mut self, now_ms: i64) -> Result<usize, S::Error> {
        let mut recovered = 0;
        for mut entry in self.store.all()? {
            if entry.recover_after_restart(now_ms) {
                self.store.put(&entry)?;
                recovered += 1;
            }
        }
        Ok(recovered)
    }

    /// 当前「发送中」条目数（用于并发上限判断）。
    pub fn sending_count(&self) -> Result<usize, S::Error> {
        Ok(self
            .store
            .all()?
            .iter()
            .filter(|entry| entry.is_sending())
            .count())
    }
}
