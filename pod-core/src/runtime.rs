//! 运行时门面（Batch 3）：`Core` 生命周期、本地写路径、同步事件分发与 UI 无关 API。
//!
//! # 定位（core/01 §5–§7）
//!
//! 内核自持状态、宿主只发意图/收事件：UI 线程零阻塞、零内核锁（core/01 §7 不变量 1）。
//! 本模块把 `db`/`messages`/`sync` 组装成单一门面：
//!
//! - [`Core::start`] / [`Core::stop`]：生命周期（打开账号库、启动恢复、阶段持久化）；
//! - [`Core::send`]：Command 写意图（`SendText` 乐观落库、`RetrySend` 失败重投、
//!   `MarkRead` 游标推进、`Shutdown`）；
//! - [`Core::query`]：只读 Query（结果走 `Event::QueryResult`，**不发网络**）；
//! - [`Core::conversations`] / [`Core::messages_page`] / [`Core::messages_before`]：本地只读
//!   便捷入口（P2-B 桌面主循环重建视图用，等价 `Query` 的同步形态；`messages_before` 是
//!   P2-D「上滑加载更早」的 `beforeSeq` 前插分页，返回收敛后的 [`EarlierPage`]）；
//! - [`Core::list_moments`] / `create_moment` / `update_moment` / `delete_moment`：本地动态
//!   （1.0.0「本地动态」，落本地 SQLite、不联网；服务端 `moments` 同步为后续预留）；
//! - [`Core::apply_sync_event`] / [`Core::apply_pending_sync_events`]：同步事件 →
//!   `db` 落库/游标 → 内存 [`MessageIndex`] → `Event`（写事务提交后才发事件，D-C2-10）；
//! - [`Core::poll_events`] / [`Core::drain_events`] / [`Core::snapshot`]：仅供宿主拉取。
//! - **附件（1.0.0 收尾 · task-89）**：[`Core::download_attachment`]（`GET /attachments/{id}`，
//!   只认 `Authorization` 头、无 Range/206）与 [`attachments_cache_dir`] 缓存目录 helper
//!   （`<data_dir>/cache/attachments`）；字节的落盘/解码/纹理归宿主 UI 层。
//! - **网络与登录（P2，账号 v2）**：`configure_server` / `register` / `login` / `recover` /
//!   `logout` / `send_message` / `refresh_conversations` / `refresh_sync` /
//!   `start_sync_authenticated` 把 [`net`] 与本地库/事件队列接起来（token 只进内存
//!   `AuthSession`，设备密钥进 `KeyStore`，见 [`core::Core`] 的方法文档）；`report_read`
//!   负责「本地推进 + 上报已读」。账号 v2（S4）：无 username、13 字符随机 accountId、
//!   一次性恢复码经 [`AuthOutcome`] 透传给宿主；注册/找回成功后统一走唯一提交路径。
//! - **消息缺口补拉（Backfill，M3）**：[`Core::backfill_conversation`] 按
//!   `BackfillNeeded{after_seq, until_seq}` 分页 `afterSeq` 续补 → 既有 `apply_sync_event`
//!   落库/事件（`replay:true`）→ 回填内存同步水位；返回 [`BackfillOutcome`]（字段语义见
//!   [`backfill`]；契约 `docs/pod-app-android/10-Backfill契约与记录.md` §3）。
//! - **本地缺口对账（D-BF10，M4）**：[`Core::reconcile_backfill_gaps`]（强制）与
//!   [`Core::reconcile_backfill_gaps_if_due`]（30s 节流、仅在线；宿主事件泵 apply 后调用）
//!   按 `recv_seq` 对比 `max(conversations.last_seq, 该会话 MAX(messages.seq))` 合成
//!   `BackfillNeeded{reason: Reconcile}`；`start_sync_authenticated` 成功后强制对账一次。
//!   契约 `docs/pod-app-android/14-M4契约.md` §1。
//!
//! # 与 P2 的差异（本批次边界）
//!
//! - 「内核自持 tokio runtime + actor/监督树」是 core/01 §5 的最终形态；P1 Batch 3 先提供
//!   **同步可测门面**：`LocalDb` 单连接（非 `Sync`）由宿主单线程持有，`send/query` 同步
//!   执行，`start_sync` 在宿主已有 tokio 句柄上挂 `sync::spawn_supervisor`；
//! - 网络命令是 `async fn`（传输抽象在 [`net`]），由宿主在自己的 tokio 句柄上驱动；
//!   P2 仍不内置后台「出站 worker」：失败消息保留 `failed + outbox`，由 `RetrySend`/P3
//!   worker 重投；
//! - 事件队列上限 [`EVENT_QUEUE_LIMIT`]（4096）：超限丢最旧并告警，宿主需保证 drain 频率。
//!
//! # 拒绝项（core/01 §3/§7）
//!
//! 不渲染、不弹窗、不写日志文件、不读平台环境变量/数据目录（全部经 [`CoreConfig`] 注入）；
//! 事件负载不含 rusqlite/tokio/UI 类型；`Core` 不暴露内部 `Connection` 或可变借用给宿主。

pub mod agents;
pub mod attachment_download_scheduler;
pub mod attachment_scheduler;
pub mod attachment_upload_retry;
pub mod backfill;
pub mod command;
pub mod core;
pub mod enrollment;
pub mod event;
pub mod message_context;
pub mod net;
pub mod notification_gate;
pub mod query;
pub mod sync_maintenance_scheduler;

pub use agents::{
    AGENT_NAME_MAX_CHARS, AgentAttachState, AgentSummary, DEFAULT_AGENT_NAME,
    DEFAULT_AGENT_VISIBILITY, R1_AGENT_VISIBILITIES, validate_agent_name,
    validate_agent_visibility,
};
pub use attachment_download_scheduler::{
    AUTO_DEFERRED_CAPACITY, AutoDeferredEntry, AutoDeferredQueue, AutoDeferredQueueFull,
    CancelOutcome, DownloadClass, DownloadKey, DownloadPermit, DownloadScheduler,
    DownloadSchedulerError, GLOBAL_MAX_IN_FLIGHT, SubscribeAck, SubscribeOrigin, SubscribeOutcome,
};
pub use attachment_scheduler::{SchedulerError, UploadClass, UploadPermit, UploadScheduler};
pub use attachment_upload_retry::{
    UPLOAD_MAX_ATTEMPTS, UploadFailureResult, UploadRetryPlan, apply_upload_failure,
    plan_upload_failure, upload_retry_after_ms,
};
pub use backfill::{BackfillOutcome, MAX_BACKFILL_PAGES};
pub use command::Command;
pub use core::{
    ATTACHMENTS_CACHE_SUBDIR, AttachmentDownloadHandle, AttachmentLimitsSnapshot,
    AttachmentUploadHandle, BACKFILL_RECONCILE_INTERVAL, Core, EVENT_QUEUE_LIMIT, MAX_QUERY_LIMIT,
    OlderHistoryOutcome, SYNC_WINDOW_MESSAGES, WarmStartOutcome, attachments_cache_dir,
};
pub use enrollment::DeviceEnrollmentInfo;
pub use event::{Event, SessionState};
pub use message_context::{
    ContextMessage, MessageContextFetchOutcome, MessageContextHandle, MessageContextPhase,
    MessageContextWindow,
};
pub use net::{AuthOutcome, LoginOutcome, StoredIdentity};
pub use notification_gate::{
    NOTIFICATION_ATTACHMENT_UNNAMED, NOTIFICATION_BODY_MAX_CHARS, NOTIFICATION_EMPTY_BODY,
    NOTIFICATION_FALLBACK_TITLE, NOTIFICATION_GLOBAL_MAX_PER_SECOND,
    NOTIFICATION_MESSAGE_MIN_INTERVAL_MS, NOTIFICATION_SEEN_CAPACITY,
    NOTIFICATION_SENDER_FALLBACK_ACCOUNT, NOTIFICATION_SENDER_FALLBACK_AGENT,
    NOTIFICATION_SENDER_FALLBACK_SYSTEM, NotificationAction, NotificationContent,
    NotificationConversation, NotificationGate, NotificationHost, NotificationInput,
    NotificationMessage, POD_SYSTEM_CONVERSATION_ID, POD_SYSTEM_DEVICE_REQUEST_BODY,
    POD_SYSTEM_TITLE, notification_key,
};
pub use query::{CoreIdentity, Diagnostics, EarlierPage, Query, QueryOutcome, Snapshot};
pub use sync_maintenance_scheduler::{
    BackfillDeferReason, BackfillFailReason, SyncAction, SyncEffect, SyncFailureFacts,
    SyncFailureKind, SyncJobKind, SyncMaintenanceScheduler, SyncPoll, SyncSchedulerConfig,
    SyncTrigger, WarmCandidate,
};

/// 默认分页条数（草案 §4.5：50；上限 [`MAX_QUERY_LIMIT`]）。
pub const DEFAULT_QUERY_LIMIT: u32 = crate::protocol::DEFAULT_PAGE_LIMIT;
