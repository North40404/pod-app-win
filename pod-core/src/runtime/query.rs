//! 只读查询与快照类型（core/01 §6.4/§6.2、§7）。
//!
//! Query **只读本地库/内存**，不发网络请求（core/01 §6.4）；结果统一以
//! [`Event::QueryResult`][crate::runtime::Event::QueryResult] 事件返回，宿主按
//! `request_id` 关联。分页必须显式 `limit`（默认 50、上限 200，草案 §4.5）。
//!
//! [`Snapshot`] 是**小对象**只读快照（会话状态/连接状态/队列计数），**不含消息正文**
//! （正文走事件与 `Query::MessagesPage`，core/01 §6.2）。

use crate::db;
use crate::sync;

/// 当前账号会话身份（由宿主在登录成功后注入；内核不猜平台值，core/01 §10）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CoreIdentity {
    /// 本账号 id（13 字符 Crockford base32）。
    pub account_id: String,
    /// 本设备 id（`d{n}`；服务端分配，草案 §2.1）。
    pub device_id: String,
}

impl CoreIdentity {
    /// 构造身份（格式校验在 [`crate::runtime::Core::start`] 统一做）。
    #[must_use]
    pub fn new(account_id: impl Into<String>, device_id: impl Into<String>) -> Self {
        Self {
            account_id: account_id.into(),
            device_id: device_id.into(),
        }
    }
}

/// 只读查询（core/01 §6.4；Query 只读本地库/内存，不发网络）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Query {
    /// 会话列表（`include_hidden` 含软隐藏；`limit` 显式，上限 200）。
    Conversations {
        /// 是否包含软隐藏会话。
        include_hidden: bool,
        /// 条数上限（1..=200）。
        limit: u32,
    },
    /// 本地消息分页（锚点 `beforeSeq`/`afterSeq`/latest 三选一，草案 §4.5）。
    MessagesPage {
        /// 会话 id。
        conversation_id: String,
        /// 分页锚点。
        anchor: db::MessageAnchor,
        /// 条数上限（1..=200）。
        limit: u32,
    },
    /// 文件元数据（缓存状态/路径由 `files` 层维护）。
    FileMeta {
        /// 协议文件 id（32 位小写 hex）。
        file_id: String,
    },
    /// 同步连接状态快照（`sync::SyncStatus`）。
    SyncStatus,
    /// 诊断快照（队列深度/索引条数/库信息；不含正文）。
    Diagnostics,
}

impl Query {
    /// 稳定短名（日志/诊断用）。
    #[must_use]
    pub const fn name(&self) -> &'static str {
        match self {
            Self::Conversations { .. } => "Conversations",
            Self::MessagesPage { .. } => "MessagesPage",
            Self::FileMeta { .. } => "FileMeta",
            Self::SyncStatus => "SyncStatus",
            Self::Diagnostics => "Diagnostics",
        }
    }
}

/// Query 结果（按 [`Query`] 变体包装；`Event::QueryResult` 的负载）。
#[derive(Debug, Clone, PartialEq)]
pub enum QueryOutcome {
    /// 会话列表。
    Conversations(Vec<db::Conversation>),
    /// 本地消息分页。
    MessagesPage(db::MessagePage),
    /// 文件元数据（`None` = 未登记）。
    FileMeta(Option<db::FileRecord>),
    /// 同步连接状态。
    SyncStatus(sync::SyncStatus),
    /// 诊断。
    Diagnostics(Diagnostics),
}

/// 更早一页消息（`beforeSeq` 前插分页；[`Core::messages_before`][crate::runtime::Core::messages_before]
/// 的返回）。
///
/// 与 [`db::MessagePage`] 的差异只有 `has_more`：这里已按**本地 floor** 收敛
/// （`head_seq <= local_floor_seq` 时置 `false`），宿主可直接据此展示「已到最早」，
/// 不必再理解 `local_floor_seq` 语义。`messages` 仍为 `seq` 升序（`seq < before_seq`）。
#[derive(Debug, Clone, PartialEq)]
pub struct EarlierPage {
    /// 本页消息（`seq` 升序、乐观行末尾；全部为 `seq < before_seq`）。
    pub messages: Vec<db::MessageRow>,
    /// 本地是否还有更早一页（空页 / 已到本地 floor 时为 `false`）。
    pub has_more: bool,
    /// 本页最小已确认 `seq`（空页为 `None`）。
    pub head_seq: Option<i64>,
    /// 本页最大已确认 `seq`（空页为 `None`）。
    pub tail_seq: Option<i64>,
    /// 本地可提供的最小连续 `seq`（更早需回源，core/02 §5）。
    pub local_floor_seq: i64,
    /// 会话当前最大 `seq`（服务端 `lastSeq` 高水位；M2-b `EarlierPage.last_seq`，D9）。
    ///
    /// 与 `tail_seq` 的区别：`tail_seq` 是本页最大已确认 `seq`，`last_seq` 是会话高水位
    /// （由 `messages_before` 透传 `db::MessagePage.last_seq`）；宿主据此判断未读/尾部状态。
    pub last_seq: i64,
}

impl EarlierPage {
    /// 由本地分页结果收敛出「更早一页」视图。
    ///
    /// `has_more = page.has_more && head_seq > local_floor_seq`：db 层的 `has_more`
    /// 只回答协议方向上是否还有 `seq`，本地是否真有连续更早行由 floor 决定。
    #[must_use]
    pub fn from_page(page: db::MessagePage) -> Self {
        let has_more = page.has_more
            && page
                .head_seq
                .is_some_and(|head| head > page.local_floor_seq);
        Self {
            messages: page.messages,
            has_more,
            head_seq: page.head_seq,
            tail_seq: page.tail_seq,
            local_floor_seq: page.local_floor_seq,
            last_seq: page.last_seq,
        }
    }
}

/// 诊断快照（`Query::Diagnostics`；替代旧 `__podMem` 采集，core/01 §9）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Diagnostics {
    /// 内核版本号。
    pub version: &'static str,
    /// 消息索引条数（内存镜像）。
    pub indexed_messages: usize,
    /// outbox 待发条数。
    pub outbox_pending: i64,
    /// outbox 失败条数。
    pub outbox_failed: i64,
    /// 已持久化的同步阶段。
    pub sync_phase: db::SyncPhase,
    /// 事件队列当前深度。
    pub event_queue_depth: usize,
    /// 是否仍在运行（`stop` 后为 false）。
    pub running: bool,
}

/// 内核只读快照（小对象；消息正文不进快照，core/01 §6.2）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Snapshot {
    /// 内核版本号。
    pub version: &'static str,
    /// 账号 id。
    pub account_id: String,
    /// 设备 id。
    pub device_id: String,
    /// 是否仍在运行。
    pub running: bool,
    /// 最近一次持久化的同步阶段。
    pub sync_phase: db::SyncPhase,
    /// 连接是否处于在线（`CatchingUp`/`Online`）。
    pub online: bool,
    /// outbox 待发条数。
    pub outbox_pending: i64,
    /// outbox 失败条数。
    pub outbox_failed: i64,
    /// 消息索引条数。
    pub indexed_messages: usize,
}
