//! 同步引擎：SSE 客户端、`since` 补拉、连接状态机、每设备游标与未读派生。
//!
//! 设计依据：`docs/pod-app/rust-rewrite/core/02-本地存储与同步.md` §6–§11、
//! `core/01-内核架构与API.md` §6/§7、`protocol/protocol-v4-草案.md` §5/§6。
//!
//! # 边界（core/01 §3）
//!
//! - 只做「连接 → 解帧 → 帧转内核事件」；**不渲染、不决定 UI 何时拉历史**；
//! - **不直接回调 UI**：事件经 [`SyncEventSink`] 注入；消息「新增 / 更新 / 重复」判定经
//!   [`MessageClassifier`] 注入（由 `db` + `messages` 实现 core/02 §4.3 的去重规则）；
//! - **不在库内启动全局 runtime**：宿主在自己的 `tokio` 句柄上用 [`spawn_supervisor`] 挂监督任务，
//!   用 [`CancelToken`] 取消，用 [`SyncHandle::status`] 读状态快照（core/01 §5/§7）；
//! - **不写本地库**：游标由 [`Cursors`] 在内存维护，宿主按事件落库；事件在写事务提交后才可发出
//!   （core/02 D-C2-10）。
//!
//! # 连接顺序与状态机（core/02 §6/§9）
//!
//! ```text
//! Offline → Connecting → Handshaking → CatchingUp → Online
//!                 │            │            │
//!                 └────────────┴────────────┴→ Backoff ──(退避到点)──→ Connecting
//! 连续失败 ≥10 / 持续 >5min / 无 hello 连续 3 次 → Degraded（继续退避）
//! 致命 closed / HTTP 401 / 协议版本不符 → Terminal（停止重连，发 AuthRequired）
//! ```
//!
//! 退避：`1s → 2s → 4s → 8s → 16s → 30s`（±20% 抖动，`hello` 成功归零）；
//! 45s 看门狗（3×15s 心跳）无任何字节 → 判半开断连（[`SSE_WATCHDOG`]）。
//!
//! # 重连补拉顺序（草案 §5.6，fixtures `sse/02-reconnect-since`）
//!
//! ```text
//! GET /stream?since=conversationId:seq,...   （每会话本地 syncedSeq，≤100 项）
//! → hello → 补发 message* → state{replay_complete} → 实时帧
//! ```
//!
//! 补发上限 `hello.replayMax`（默认 500）截断时，缺口经 [`SyncEvent::BackfillNeeded`] 暴露给宿主，
//! 由宿主用 `GET /conversations/{id}/messages?afterSeq=` 续补（本模块不发 REST 请求）。
//!
//! # `read` 帧口径（core/02 §6.5/§7，草案 §4.6）
//!
//! `read` 帧只推**同账号其它 app 连接**，因此只更新对端 `peer_read_seq`（仅作展示），
//! **不推进本设备 `read_seq`**；本设备游标只由 `POST /conversations/{id}/read` 的回包推进
//! （[`Cursors::advance_local_read`]）。需要「本地已读」的模块在拿到回包后调用它并自行发
//! [`SyncEvent::ReadUpdated`]（`peer: false`）。
//!
//! # 未知帧与容错（core/02 §6.2）
//!
//! - 心跳 `: keep-alive` 忽略；
//! - 被禁止的 `event:` / `id:` / `retry:` 行忽略并计数（WARN，不依赖）；
//! - 未知 `kind` → [`crate::protocol::frames::Frame::Unknown`]，记日志丢弃、不中断流；
//! - `friend` 帧 R1 不处理，按未处理帧计数丢弃（P3 社交面板再接）；
//! - 单帧 ≤1 MiB、单行 ≤64 KiB，超限直接断连；
//! - JSON 解析失败累计计数，**连续 20 次**视为协议异常断连。

use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Duration;

use crate::error::AuthRequiredReason;
use crate::protocol::frames::{ClosedReason, DeviceRequestEvent, StateReason, TypingState};
use crate::protocol::types::{MemberRef, Message, Role};

pub mod backoff;
pub mod client;
pub mod cursor;
pub mod dispatch;
pub mod since;
pub mod sse;
pub mod state;

#[cfg(test)]
pub(crate) mod test_support;

pub use backoff::{
    BASE_BACKOFF_MS, BackoffPolicy, FailureAction, FailureKind, FixedJitter, Jitter,
    MAX_BACKOFF_MS, SystemJitter,
};
pub use client::{SseClient, SseClientConfig, SyncDeps, SyncHandle, spawn_supervisor};
pub use cursor::{
    BackfillReason, BackfillRequest, ConversationCursors, Cursors, LocalReadUpdate, PeerReadUpdate,
};
pub use dispatch::{
    AppendAll, DeliveryPhase, DispatchStats, FrameDispatcher, MessageClassifier,
    MessageDisposition, MessageIndex,
};
pub use since::{SinceError, SinceList};
pub use sse::{DecoderStats, SseDecoder, SseError};
pub use state::{HelloError, HelloExpectation, HelloInfo, SyncMachine, SyncPhase, validate_hello};

/// SSE 看门狗：3×15s 心跳内无任何字节 → 判半开（core/02 §6.3）。
pub const SSE_WATCHDOG: Duration = Duration::from_secs(45);

/// 首帧 `hello` 等待上限（core/02 §6.3）。
pub const HELLO_TIMEOUT: Duration = Duration::from_secs(15);

/// 连续无 `hello` 的上限，达到后进入 `Degraded`（core/02 §6.3）。
pub const HELLO_FAILURE_LIMIT: u32 = 3;

/// 连续失败 ≥10 → `Degraded`（core/02 §6.4）。
pub const DEGRADED_FAILURE_LIMIT: u32 = 10;

/// 持续失败 >5min → `Degraded`（core/02 §6.4）。
pub const DEGRADED_DURATION_LIMIT: Duration = Duration::from_secs(300);

/// 稳定在线多久后把「连续失败 streak」归零（配合 `Degraded` 阈值；README 未冻结，实现取值）。
pub const STABLE_ONLINE_RESET: Duration = Duration::from_secs(60);

/// `Retry-After` 采纳上限（429 退避）；超过按上限截断。
pub const MAX_HONORED_RETRY_AFTER: Duration = Duration::from_secs(300);

/// 连接/请求共用 User-Agent（不含账号/token 等敏感信息）。
pub const USER_AGENT: &str = concat!("pod-core/", env!("CARGO_PKG_VERSION"));

/// 同步侧连接状态快照（`core/01 §6.5 ConnectionChanged` 的子集，供 UI/诊断读取）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SyncStatus {
    /// 当前连接阶段。
    pub phase: SyncPhase,
    /// 当前重连尝试序号（`hello` 成功后归零）。
    pub reconnect_attempt: u32,
    /// 连续无 `hello` 次数。
    pub hello_failures: u32,
    /// 连续失败次数。
    pub consecutive_failures: u32,
    /// 最近一次 `hello.rev`（用于 `hello.rev != 本地 rev` 时触发 `/sync`）。
    pub last_hello_rev: Option<i64>,
    /// 最近一次失败原因（已脱敏，不含 token/正文）。
    pub last_error: Option<String>,
}

impl SyncStatus {
    /// 初始状态：未连接（重启后不假装在线，core/02 §9）。
    #[must_use]
    pub fn offline() -> Self {
        Self {
            phase: SyncPhase::Offline,
            reconnect_attempt: 0,
            hello_failures: 0,
            consecutive_failures: 0,
            last_hello_rev: None,
            last_error: None,
        }
    }
}

impl Default for SyncStatus {
    fn default() -> Self {
        Self::offline()
    }
}

/// 同步引擎投递给内核上层的事件（帧 → 内核事件，core/02 §6/§10）。
///
/// 事件**只含领域数据**（`Clone + Send`），不含 UI / rusqlite / tokio 类型（core/01 §7 不变量 3）。
/// 同一消费者内事件全序，顺序等于帧顺序；`MessageAppended` 先于其派生的 `MessageUpdated`
/// （本模块的 `message` 帧按 [`MessageClassifier`] 的判定二选一，同一帧只发一条）。
#[derive(Debug, Clone, PartialEq)]
pub enum SyncEvent {
    /// 连接阶段变化（Idle/Connecting/…/Terminal）。
    ConnectionChanged {
        /// 新阶段。
        phase: SyncPhase,
        /// 当前重连尝试序号。
        reconnect_attempt: u32,
    },
    /// 新消息（`message` 帧且分类为新增；`replay=true` 表示补发帧）。
    MessageAppended {
        /// 会话 id（`c{n}` / `g{n}`）。
        conversation_id: String,
        /// 完整消息 DTO（草案 §4.2）。
        message: Message,
        /// 是否补发（`hello.replaying` 到 `state{replay_complete}` 之间）。
        replay: bool,
    },
    /// 已存在消息的更新（`message` 帧命中本地行，core/02 §4.3 规则 1/2）。
    MessageUpdated {
        /// 会话 id。
        conversation_id: String,
        /// 完整消息 DTO（服务端最新字段）。
        message: Message,
        /// 是否补发。
        replay: bool,
    },
    /// 已读游标更新：`peer=true` 为对端设备（`read` 帧，仅展示）；`peer=false` 为本机
    /// `MarkRead` 回包推进（由宿主调用 [`Cursors::advance_local_read`] 后自行发出）。
    ReadUpdated {
        /// 会话 id。
        conversation_id: String,
        /// 已读 `seq`。
        read_seq: i64,
        /// 产生回执的设备 id。
        device_id: String,
        /// 是否对端设备（`read` 帧恒为 `true`）。
        peer: bool,
        /// 服务端时间（毫秒）；本机回包无该值时可为 0。
        at: i64,
    },
    /// 成员输入状态（`typing` 帧；宿主按 `expiresAt` 自行节流合并）。
    Typing {
        /// 会话 id。
        conversation_id: String,
        /// 正在输入的成员。
        member: MemberRef,
        /// `start` / `stop`。
        state: TypingState,
        /// 过期时间（毫秒）。
        expires_at: i64,
    },
    /// 新设备请求通知（`device_request` 帧；v0.4 §9.4；只发 app 连接，不推 harness）。
    ///
    /// `created` / `resolved` 均原样映射（M4 §4.1）；字段与帧 1:1。
    /// 不写本地库、不改游标；由 `Core::apply_sync_event` 转为 `Event::DeviceRequest`。
    DeviceRequest {
        /// `created` / `resolved`（未知取值保留原始串）。
        event: DeviceRequestEvent,
        /// 请求 id（`dr{n}`）。
        request_id: String,
        /// pending 状态（`pending` / `approved` / `rejected`，原样透传）。
        state: String,
        /// 预分配设备 id。
        device_id: String,
        /// 新设备公钥（公开值）。
        new_device_pubkey: String,
        /// 设备公钥指纹（16 hex）。
        fingerprint: String,
        /// 申请角色。
        roles: Vec<Role>,
        /// 过期时间（毫秒）。
        expires_at: i64,
        /// 服务端时间（毫秒）。
        server_time: i64,
    },
    /// 结构版本 / 补发完成（`state` 帧）：`rev_changed` → 宿主拉 `/sync`；`replay_complete` →
    /// 结束「同步中」并重算未读（core/02 §10.1）。
    StateChanged {
        /// 结构版本。
        rev: i64,
        /// `rev_changed` / `replay_complete`。
        reason: StateReason,
    },
    /// 检测到消息缺口（补发被截断/实时帧跳跃）：宿主用 `afterSeq` 续补
    /// `(after_seq, until_seq]`（core/02 §5/§6.5）。
    BackfillNeeded(BackfillRequest),
    /// 需要重新认证（401 / 致命 `closed` / 协议版本不符）；宿主做单飞重登（core/03 §5.3）。
    AuthRequired {
        /// 原因。
        reason: AuthRequiredReason,
    },
    /// 服务端主动断开（13 项 `closed.reason`）；事件后按策略可能重连或终止（core/02 §6.4）。
    Closed {
        /// 冻结的 13 项原因。
        reason: ClosedReason,
        /// 建议退避（`slow_consumer` / `connection_limit` / `server_shutdown` 可能带）。
        retry_after: Option<Duration>,
    },
}

/// 事件接收端（由宿主 `runtime` 实现，转成 `Event::*` 并入统一事件队列）。
///
/// 实现必须是 `Send + Sync` 且**非阻塞**（事件队列满的背压策略归宿主，core/01 §7 不变量 6）。
pub trait SyncEventSink: Send + Sync + 'static {
    /// 投递一条同步事件（同步调用，不得阻塞）。
    fn emit(&self, event: SyncEvent);
}

impl SyncEventSink for std::sync::mpsc::Sender<SyncEvent> {
    fn emit(&self, event: SyncEvent) {
        // 接收端已断开视为宿主已关闭：静默忽略，由监督器退出兜底。
        let _ = self.send(event);
    }
}

impl SyncEventSink for tokio::sync::mpsc::UnboundedSender<SyncEvent> {
    fn emit(&self, event: SyncEvent) {
        let _ = self.send(event);
    }
}

/// 简单内存事件收集器（[`SyncEventSink`] 的测试/宿主轻量实现）。
///
/// 生产宿主用 `runtime` 的统一事件队列；本实现供单元测试、桌面原型与诊断使用。
/// 锁内只做 `Vec::push`，可视为无阻塞（不触发 I/O、不等待网络）。
#[derive(Clone, Default)]
pub struct MemorySink {
    events: Arc<Mutex<Vec<SyncEvent>>>,
}

impl MemorySink {
    /// 空收集器。
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// 已收集事件的快照（按投递顺序）。
    #[must_use]
    pub fn events(&self) -> Vec<SyncEvent> {
        lock(&self.events).clone()
    }

    /// 已收集事件数。
    #[must_use]
    pub fn len(&self) -> usize {
        lock(&self.events).len()
    }

    /// 是否尚未收集到事件。
    #[must_use]
    pub fn is_empty(&self) -> bool {
        lock(&self.events).is_empty()
    }

    /// 清空已收集事件（保留 sink 可继续投递）。
    pub fn clear(&self) {
        lock(&self.events).clear();
    }

    /// 取走全部事件（测试断言后清空，避免重复）。
    #[must_use]
    pub fn take(&self) -> Vec<SyncEvent> {
        std::mem::take(&mut *lock(&self.events))
    }
}

impl SyncEventSink for MemorySink {
    fn emit(&self, event: SyncEvent) {
        lock(&self.events).push(event);
    }
}

impl std::fmt::Debug for MemorySink {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("MemorySink")
            .field("events", &self.len())
            .finish()
    }
}

/// token 提供者：每次建连/重连时读取当前 token（轮换后宿主机更新它）。
///
/// token **不落日志**：错误信息与状态快照一律不含 token（core/02 §15）。
pub trait TokenProvider: Send + Sync + 'static {
    /// 当前可用的 Bearer token；`None` = 需要登录（发 [`SyncEvent::AuthRequired`]）。
    fn current_token(&self) -> Option<String>;
}

impl<F> TokenProvider for F
where
    F: Fn() -> Option<String> + Send + Sync + 'static,
{
    fn current_token(&self) -> Option<String> {
        self()
    }
}

/// 可被宿主读写的 token 持有者（登录/登出/轮换时更新）。
#[derive(Clone)]
pub struct StaticToken {
    token: Arc<Mutex<Option<String>>>,
}

impl StaticToken {
    /// 以初始 token 构造（`None` = 未登录）。
    #[must_use]
    pub fn new(token: impl Into<Option<String>>) -> Self {
        Self {
            token: Arc::new(Mutex::new(token.into())),
        }
    }

    /// 更新 token（`None` = 清空，监督器下次建连会发 `AuthRequired`）。
    pub fn set(&self, token: Option<String>) {
        *lock(&self.token) = token;
    }

    /// 是否持有 token（不暴露值）。
    #[must_use]
    pub fn has_token(&self) -> bool {
        lock(&self.token).is_some()
    }
}

impl std::fmt::Debug for StaticToken {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("StaticToken")
            .field("has_token", &self.has_token())
            .finish()
    }
}

impl TokenProvider for StaticToken {
    fn current_token(&self) -> Option<String> {
        lock(&self.token).clone()
    }
}

/// 取消令牌（取消树中 `session → sync` 的一环，core/01 §7 不变量 4）。
///
/// 不依赖 `tokio-util`（Batch 2 依赖集只含 tokio/reqwest；避免额外 crate）；
/// 语义与 `CancellationToken` 等价：可克隆、可重复取消、`cancelled()` 可被多处等待。
#[derive(Clone)]
pub struct CancelToken {
    inner: Arc<CancelInner>,
}

#[derive(Debug)]
struct CancelInner {
    tx: tokio::sync::watch::Sender<bool>,
}

impl CancelToken {
    /// 新建未取消的令牌。
    #[must_use]
    pub fn new() -> Self {
        let (tx, _rx) = tokio::sync::watch::channel(false);
        Self {
            inner: Arc::new(CancelInner { tx }),
        }
    }

    /// 触发取消（幂等；已取消再调用无副作用）。
    pub fn cancel(&self) {
        // `send_replace` 即使当前无 receiver 也会更新值（`send` 在无 receiver 时返回 Err 且不写入）。
        self.inner.tx.send_replace(true);
    }

    /// 是否已取消（同步查询，供循环条件使用）。
    #[must_use]
    pub fn is_cancelled(&self) -> bool {
        *self.inner.tx.borrow()
    }

    /// 等待取消完成；若监督任务已全部退出（发送端释放）也视为取消返回。
    pub async fn cancelled(&self) {
        let mut rx = self.inner.tx.subscribe();
        if *rx.borrow() {
            return;
        }
        while rx.changed().await.is_ok() {
            if *rx.borrow() {
                return;
            }
        }
    }
}

impl Default for CancelToken {
    fn default() -> Self {
        Self::new()
    }
}

impl std::fmt::Debug for CancelToken {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("CancelToken")
            .field("cancelled", &self.is_cancelled())
            .finish()
    }
}

/// 取锁并忽略 poison（poison 只说明某次持锁线程 panic，数据仍可用；不 panic 扩散）。
pub(crate) fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn cancel_token_wakes_waiters_and_is_idempotent() {
        let token = CancelToken::new();
        assert!(!token.is_cancelled());
        let waiter_token = token.clone();
        let waiter = tokio::spawn(async move {
            waiter_token.cancelled().await;
        });
        token.cancel();
        assert!(token.is_cancelled());
        waiter.await.expect("等待取消不应 panic");
        // 重复取消 / 取消后再等待都立即返回（`send_replace` 保证无 receiver 时也写入）。
        token.cancel();
        token.cancelled().await;
        let late = token.clone();
        late.cancelled().await;
    }

    #[tokio::test]
    async fn cancel_token_already_cancelled_returns_immediately() {
        let token = CancelToken::new();
        token.cancel();
        token.cancelled().await;
        assert!(token.is_cancelled());
    }

    #[test]
    fn static_token_provider_hides_value() {
        let token = StaticToken::new(Some("secret-token".to_owned()));
        assert_eq!(token.current_token().as_deref(), Some("secret-token"));
        assert!(token.has_token());
        // Debug 不泄露 token 值。
        let debug = format!("{token:?}");
        assert!(!debug.contains("secret-token"), "debug={debug}");
        token.set(None);
        assert!(token.current_token().is_none());
    }

    #[test]
    fn sync_status_offline_matches_contract() {
        let status = SyncStatus::offline();
        assert_eq!(status.phase, SyncPhase::Offline);
        assert_eq!(status.reconnect_attempt, 0);
        assert!(status.last_hello_rev.is_none());
        assert_eq!(status, SyncStatus::default());
    }

    #[test]
    fn memory_sink_collects_events_in_order() {
        let sink = MemorySink::new();
        assert!(sink.is_empty());
        let event = SyncEvent::Closed {
            reason: ClosedReason::ServerShutdown,
            retry_after: Some(Duration::from_secs(1)),
        };
        sink.emit(event.clone());
        sink.emit(SyncEvent::AuthRequired {
            reason: AuthRequiredReason::TokenRejected,
        });
        assert_eq!(sink.len(), 2);
        assert_eq!(sink.events()[0], event);
        let taken = sink.take();
        assert_eq!(taken.len(), 2);
        assert!(sink.is_empty());
        sink.emit(event);
        sink.clear();
        assert!(sink.is_empty());
        assert!(format!("{sink:?}").contains("events: 0"));
    }
}
