//! 导出面（`#[uniffi::export]`，proc-macro；**不维护 `.udl`**，android/05 §1.2）。
//!
//! M2 全量导出（ffi-contract §2/附录 A）：生命周期 + 认证/设备/入网 + 会话/消息/同步 +
//! agents + 动态；共 33 个 `FfiCore` 方法（含 `startWithStores`/`shutdown`/`configureServer`）
//! 加 4 个辅助（`serverBaseUrl`/`storedIdentity`/`renameDevice`/`ffiAbiInfo`）。
//! Backfill 追加（10-Backfill 契约 §4）：`backfillConversation` → `FfiBackfillResult`；
//! Tail（interface 4）新增 `setDevicePlatform` / `downloadAttachmentToPath`；
//! M4（interface 5，`docs/pod-app-android/14-M4契约.md`）新增 `deleteAgent` / `purgeDevice`
//! 与 `FfiEvent::DeviceRequest`；Cleanup（interface 6）删除 `FfiEvent::DeviceRequest` 的
//! 冗余 `code` 字段；DevName（interface 7）认证入口去掉 `deviceName` 参数；
//! HideClear（interface 8）新增 `hideConversation` / `unhideConversation` /
//! `clearConversationMessages` / `clearAllConversationMessages` /
//! `conversationsIncludingHidden`（本地会话隐藏/清空，不联网）；
//! AttachmentProgress（interface 9）新增可取消附件下载句柄 `FfiAttachmentDownload`
//! （`progress` / `cancel` / `waitResult`）、`FfiAttachmentProgress` 与
//! `startAttachmentDownloadToPath`；旧 `downloadAttachmentToPath` 签名/语义不变；
//! Profile（interface 10）新增 `updateProfile(nickname, avatar) -> FfiAccountInfo`
//! （`PATCH /auth/me` 更新本人昵称/头像，至少一项）；其余方法/DTO/事件不变；
//! AgentAvatar（interface 11）`updateAgent` 新增 `avatar: String?` 参数（None = 不改，
//! Some("") = 清空，服务端按字节上限校验）；其余方法/DTO/事件不变；
//! SyncWindow（interface 12）新增 `pendingWarmStarts()` / `warmStartConversation(conversationId)` /
//! `loadOlderMessages(conversationId, beforeSeq, limit)` 及 FfiPendingWarm /
//! FfiWarmStartOutcome / FfiOlderHistoryOutcome；其余方法/事件不变；
//! GroupChat（interface 13）新增 6 个群管理方法（createGroup/renameGroup/updateGroupSettings/
//! addGroupAgent/removeGroupMember/dissolveGroup）与 FfiGroupSettings/FfiGroupSettingsPatch，
//! conversation 摘要加 settings（仅 group）、成员加 joinedAt；不新增事件/消息/窗口 API；
//! 接口升级时 `.so` + Kotlin 绑定需同批重建（checksum 校验）。
//!
//! 生成物（Kotlin，包 `com.pod.core`）形态：
//!
//! ```text
//! class FfiCore : Disposable, AutoCloseable {
//!     companion object {
//!         fun start(config: FfiCoreConfig): FfiCore
//!         fun startWithStores(config: FfiCoreConfig, keyStore: FfiKeyStore, secretStore: FfiSecretStore): FfiCore
//!     }
//!     fun configureServer(baseUrl: String)
//!     fun serverBaseUrl(): String
//!     fun storedIdentity(): FfiStoredIdentity?
//!     fun pollEvents(max: UInt): List<FfiEvent>
//!     fun shutdown()
//!     fun isRunning(): Boolean
//!     fun loginPassword(accountId: String, password: String): FfiLoginResult
//!     fun autoLogin(): FfiLoginResult
//!     fun register(password: String, nickname: String?, inviteCode: String?): FfiAuthSession
//!     fun recover(recoverySeed: String, newPassword: String): FfiAuthSession
//!     fun logout()
//!     fun wipe()
//!     fun updateProfile(nickname: String?, avatar: String?): FfiAccountInfo
//!     fun listDeviceRequests(): List<FfiPendingRequest>
//!     fun approveDeviceRequest(requestId: String)
//!     fun rejectDeviceRequest(requestId: String)
//!     fun listDevices(): List<FfiDeviceInfo>
//!     fun revokeDevice(deviceId: String)
//!     fun purgeDevice(deviceId: String)
//!     fun renameDevice(deviceId: String, name: String): FfiDeviceInfo
//!     fun beginDeviceEnrollment(accountId: String, password: String): FfiNewDeviceEnrollment
//!     fun pollDeviceEnrollment(requestId: String): FfiNewDeviceEnrollment
//!     fun completeDeviceEnrollment(requestId: String): FfiAuthSession
//!     fun cancelDeviceEnrollment(requestId: String)
//!     fun refreshSync(): Long
//!     fun refreshConversations(limit: UInt): List<FfiConversationSummary>
//!     fun conversations(limit: UInt): List<FfiConversationSummary>
//!     fun conversationsIncludingHidden(limit: UInt): List<FfiConversationSummary>
//!     fun hideConversation(conversationId: String, atMs: Long)
//!     fun unhideConversation(conversationId: String)
//!     fun clearConversationMessages(conversationId: String): UInt
//!     fun clearAllConversationMessages(): UInt
//!     fun messagesLatest(conversationId: String, limit: UInt): FfiMessagePage
//!     fun messagesBefore(conversationId: String, beforeSeq: Long, limit: UInt): FfiMessagePage
//!     fun sendText(conversationId: String, text: String, clientMsgId: String, replyToMessageId: String?): FfiMessage
//!     fun retrySend(clientMsgId: String): FfiMessage
//!     fun markRead(conversationId: String, readSeq: Long)
//!     fun setTyping(conversationId: String, typing: Boolean)
//!     fun backfillConversation(conversationId: String, afterSeq: Long, untilSeq: Long, limit: UInt): FfiBackfillResult
//!     fun pendingWarmStarts(): List<FfiPendingWarm>
//!     fun warmStartConversation(conversationId: String): FfiWarmStartOutcome
//!     fun loadOlderMessages(conversationId: String, beforeSeq: Long, limit: UInt): FfiOlderHistoryOutcome
//!     fun listAgents(): List<FfiAgentSummary>
//!     fun createAgent(name: String, visibility: String?): FfiAgentSummary
//!     fun updateAgent(agentId: String, name: String?, avatar: String?, visibility: String?): FfiAgentSummary
//!     fun deleteAgent(agentId: String)
//!     fun ensureDmAgentConversation(agentId: String): String
//!     fun listMoments(limit: UInt, cursor: String?): FfiMomentPage
//!     fun createMoment(text: String, agentId: String?): FfiMoment
//!     fun updateMoment(momentId: String, text: String): FfiMoment
//!     fun deleteMoment(momentId: String)
//!     fun createGroup(name: String, agentIds: List<String>, settings: FfiGroupSettingsPatch?): FfiConversationSummary
//!     fun renameGroup(groupId: String, name: String): FfiConversationSummary
//!     fun updateGroupSettings(groupId: String, patch: FfiGroupSettingsPatch): FfiGroupSettings
//!     fun addGroupAgent(groupId: String, agentId: String): FfiConversationSummary
//!     fun removeGroupMember(groupId: String, memberKind: String, memberId: String): FfiConversationSummary
//!     fun dissolveGroup(groupId: String)
//! }
//! fun ffiAbiInfo(): FfiAbiInfo
//! ```
//!
//! 线程约定（ffi-contract §6；客户端契约 R3）：
//!
//! - `FfiCore` 自持 **2-worker multi-thread tokio runtime**（`pod-core-ffi`）；同步 FFI 方法在
//!   `Mutex<Core>` 内 `runtime.block_on(...)` 调用 core 的 async auth/网络 API；
//!   **例外**：`download_attachment_to_path` 只在短锁内准备 `AttachmentDownloadHandle`，
//!   网络下载与原子写盘期间**不持 `Mutex<Core>`**（M4 §2.2，见该方法文档）；
//! - interface 9 附件下载：`start_attachment_download_to_path` 短锁校验后立刻返回
//!   `FfiAttachmentDownload`；下载/落盘在自有 runtime 后台 task（不持 `Mutex<Core>`）。
//!   `progress` / `cancel` 只读写独立进度状态；`wait_result` 阻塞等待，Kotlin 必须在
//!   独立 IO 线程（`Dispatchers.IO`）且**不持 `ffiGate`** 调用；
//! - SSE 监督器跑在 runtime worker 线程；认证成功后本层自动 `stop_sync` +
//!   `start_sync_authenticated(&handle)`（`logout`/`configure_server`/`wipe`/`shutdown` 由 core 停）；
//! - `poll_events` 先 `apply_pending_sync_events()` → `reconcile_backfill_gaps_if_due()`
//!   （D-BF10，内部节流）→ drain（同步事件落库/入队）；
//! - Kotlin 侧用 `ffiGate: Mutex + Dispatchers.Default` 串行调用（不要在回调里重入本对象）；
//!   **例外**：`downloadAttachmentToPath` 与 `FfiAttachmentDownload.waitResult` 必须走
//!   **不持 `ffiGate`** 的独立下载通道，否则下载挂起/等待仍会堵住事件泵（M4 §2.2）。

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard};

use futures_util::FutureExt;
use tokio::sync::watch;

use crate::db::MessageAnchor;
use crate::error::CoreError;
use crate::moments::CreateMomentRequest;
use crate::runtime::attachment_download_scheduler::{
    AutoDeferredQueue, CancelOutcome, DownloadClass, DownloadKey, DownloadPermit,
    DownloadScheduler, DownloadSchedulerError, SubscribeAck, SubscribeOrigin, SubscribeOutcome,
};
use crate::runtime::{AttachmentDownloadHandle, Core};

use super::convert::{
    abi_info, auth_outcome_to_ffi, conversation_to_ffi, earlier_page_to_ffi, login_outcome_to_ffi,
    stored_identity_to_ffi,
};
use super::dto::{
    FfiAbiInfo, FfiAccountInfo, FfiAgentSummary, FfiAttachmentCleanupBucket,
    FfiAttachmentCleanupPreview, FfiAttachmentCleanupResult, FfiAttachmentInfo,
    FfiAttachmentLimits, FfiAttachmentProgress, FfiAttachmentUploadRequest,
    FfiAttachmentUploadView, FfiAttachmentUsage, FfiAuthSession, FfiBackfillResult,
    FfiConversationSummary, FfiCoreConfig, FfiDeviceInfo, FfiDownloadClass, FfiDownloadOrigin,
    FfiEvent, FfiGroupSettings, FfiGroupSettingsPatch, FfiLoginResult, FfiMessage,
    FfiMessageContextWindow, FfiMessagePage, FfiMoment, FfiMomentPage, FfiNewDeviceEnrollment,
    FfiOlderHistoryOutcome, FfiPendingRequest, FfiPendingWarm, FfiStoredIdentity,
    FfiWarmStartOutcome,
};
use super::error::{FfiError, FfiLocalErrorKind};
use super::notification::{
    FfiNotificationAction, FfiNotificationHost, FfiNotificationInput, NotificationGateManager,
};
use super::store::{FfiKeyStore, FfiKeyStoreAdapter, FfiSecretStore, FfiSecretStoreAdapter};
use super::sync_scheduler::{
    FfiSyncEffect, FfiSyncFailure, FfiSyncPoll, FfiSyncTrigger, SyncSchedulerManager,
};
use super::upload::UploadManager;

/// 单次 `poll_events` 的批量上限（core/03 §6.4 / android/05 §3.3：避免一次跨 FFI 拷贝过多）。
///
/// Kotlin 侧建议每轮固定 `pollEvents(256u)`，空批 `delay(16..33)`；`max` 超过本值会被钳到本值。
pub const MAX_POLL_EVENTS: u32 = 256;

/// 导出面版本（日志/诊断用；**不是** FFI 兼容开关，兼容性由 UniFFI contract/checksum 保证）。
///
/// M2 = 2：全量 33 方法、`FfiEvent` v2（完整 `FfiMessage`/`FfiMoment`、`TypingChanged.member`）、
/// 删除 `FfiMessageSummary`、新增 foreign traits/`startWithStores`、`FfiStoredIdentity.server_origin`。
///
/// Backfill = 3：新增 `backfillConversation` + `FfiBackfillResult`（10-Backfill 契约 §4）；
/// 既有方法/DTO/事件不变；`.so` + Kotlin 绑定需同批重建（checksum 校验）。
///
/// Tail = 4：新增 `setDevicePlatform`（注册/入网 platform 上报）+
/// `downloadAttachmentToPath`（附件只收不发；路径落盘，不跨 FFI 传大字节）；
/// 既有方法/DTO/事件不变；`.so` + Kotlin 绑定需同批重建。
///
/// M4 = 5：新增 `deleteAgent`（DELETE /agents/{id}）与 `purgeDevice`
/// （POST /auth/devices/{id}/purge）；`FfiEvent` 新增 `DeviceRequest`（created/resolved 全字段），
/// `BackfillNeeded.reason` 新增 `gap_reconcile`（D-BF10 本地对账）；既有方法/DTO/事件不变；
/// `.so` + Kotlin 绑定需同批重建（checksum 校验）。
///
/// Cleanup = 6（2026-12-15）：`FfiEvent::DeviceRequest` 删除冗余 `code` 字段（事件字段变为
/// event / requestId / state / deviceId / newDevicePubkey / fingerprint / roles / expiresAt /
/// serverTime）；入网 DTO 同步移除 `code`；其余方法/DTO/事件不变；`.so` + Kotlin 绑定需
/// 同批重建（checksum 校验）。
///
/// DevName = 7（2026-12-15）：客户端认证路径不再上送设备名——`register` 去掉 `deviceName`
/// 参数、`recover` 去掉 `deviceName` 参数、`beginDeviceEnrollment` 去掉 `deviceName` 参数；
/// 注册/找回/入网请求体的 `device{}` 不再含 `name`（服务端按 `platform` 分配默认名，客户端
/// 只保留服务端回填的 `deviceName` 展示缓存，改名走 `renameDevice`）；其余方法/DTO/事件
/// 不变；`.so` + Kotlin 绑定需同批重建（checksum 校验）。
///
/// HideClear = 8（2026-12-16）：新增本地会话入口 `hide_conversation` / `unhide_conversation` /
/// `clear_conversation_messages` / `clear_all_conversation_messages` /
/// `conversations_including_hidden`（不联网，复用既有 `ConversationsChanged` 事件与
/// `FfiConversationSummary`）；其余方法/DTO/事件不变；`.so` + Kotlin 绑定需同批重建
/// （checksum 校验）。
///
/// AttachmentProgress = 9（2026-12-16）：新增可取消/可读进度的附件下载句柄
/// `FfiAttachmentDownload`（`progress` / `cancel` / `wait_result`）、`FfiAttachmentProgress`
/// 与 `FfiCore::start_attachment_download_to_path`；旧 `download_attachment_to_path` 签名/语义/
/// 错误形态不变；不新增事件；`.so` + Kotlin 绑定需同批重建（checksum 校验）。
///
/// Profile = 10（2026-12-19）：新增 `FfiCore::update_profile(nickname, avatar) -> FfiAccountInfo`
/// （`PATCH /auth/me` 更新本人昵称/头像；`None` = 不改，至少一项）；不新增事件/DTO；
/// 旧方法签名/语义不变；`.so` + Kotlin 绑定需同批重建（checksum 校验）。
///
/// AgentAvatar = 11（2026-12-19）：`FfiCore::update_agent` 新增 `avatar: Option<String>` 参数
/// （`None` = 不改；`Some("")` = 清空；trim/长度由服务端按 PATCH /agents/{id} 校验）；
/// `name`/`avatar`/`visibility` 至少一项；不新增 DTO/事件；`.so` + Kotlin 绑定需同批重建。
///
/// SyncWindow = 12（2026-12-19）：新增 `FfiCore::pending_warm_starts()`、
/// `warm_start_conversation(conversation_id)`、`load_older_messages(conversation_id, before_seq, limit)`
/// 与 `FfiPendingWarm` / `FfiWarmStartOutcome` / `FfiOlderHistoryOutcome`；不新增事件；
/// 旧方法签名/语义不变；`.so` + Kotlin 绑定需同批重建（checksum 校验）。
///
/// GroupChat = 13（2026-12-20）：新增 `FfiCore::create_group(name, agent_ids, settings)`、
/// `rename_group(group_id, name)`、`update_group_settings(group_id, patch)`、
/// `add_group_agent(group_id, agent_id)`、`remove_group_member(group_id, member_kind, member_id)`、
/// `dissolve_group(group_id)`；新增 `FfiGroupSettings` / `FfiGroupSettingsPatch`；
/// `FfiConversationSummary.settings`（仅 group）与 `FfiConversationMember.joined_at`；
/// 不新增事件/消息/窗口 API；`.so` + Kotlin 绑定需同批重建（checksum 校验）。
/// AttachmentUpload = 14（2026-12-21）：新增 `start_attachment_uploads` / `cancel_attachment_upload` /
/// `retry_attachment_upload` / `send_text_with_attachments` / `attachment_limits` /
/// `refresh_attachment_limits` / `attachment_usage` / `refresh_attachment_usage`；
/// 新增 `FfiAttachmentUploadRequest/View/Error/Limits/Usage` 与
/// `FfiEvent::AttachmentUploadUpdated`；旧方法（含 send_text/retry_send）不变。
///
/// AttachmentCleanup = 15（2026-12-21）：新增 `attachment_cleanup_preview`（GET
/// /attachments/cleanup-preview）与 `cleanup_attachments(scope)`（POST /attachments/cleanup），
/// 新增 `FfiAttachmentCleanupBucket` / `FfiAttachmentCleanupPreview` /
/// `FfiAttachmentCleanupResult`（usage 复用 `FfiAttachmentUsage`）；旧方法/DTO/事件不变。
///
/// NotificationRules = 18（2026-12-22，H2）：新增 FfiCore.notification_dispatch（FfiNotificationInput /
/// FfiNotificationHost / now_ms -> FfiNotificationAction）与 5 个边界类型；共享 NotificationGate
/// 纯状态机（资格/去重/节流/文案/DeviceRequest/Read 取消）在 runtime::notification_gate；
/// 不新增 FfiEvent、不持久化。旧方法/DTO/事件不变；`.so` + Kotlin 绑定需同批重建（checksum 校验）。
///
/// AttachmentDownloadScheduler = 16（2026-12-22，设计 v0.2）：新增 `FfiDownloadClass` /
/// `FfiDownloadOrigin` 与 `FfiCore::start_attachment_download_with_class`；新增共享 DownloadManager
/// （single-flight/多订阅/queued cancel/auto deferred）；`FfiAttachmentDownload` 新增 additive
/// `ack_processed()`（成功订阅完成 decode/preview/fanout 后释放 permit；drop 兜底 ack）、
/// `transfer_id()`、`subscription_id()`；旧 start/download wrapper 走同一 manager（ChatAttach+Explicit）
/// 并保持旧签名/错误形态。旧 DTO/事件不变；`.so` + Kotlin 绑定需同批重建（checksum 校验）。
pub const FFI_INTERFACE_VERSION: u32 = 19;

/// Android 侧内核门面（Kotlin：`FfiCore`；内部持 `Arc`，Kotlin 侧需 `destroy()`/`use {}` 释放）。
///
/// 线程约定：
/// - 单例：一个进程只应 `start` 一次（内核持单连接本地库）；
/// - 普通同步方法在 Kotlin 侧**串行**调用（`ffiGate` + `Dispatchers.Default`）；
///   `download_attachment_to_path` 与 [`FfiAttachmentDownload::wait_result`] 的网络/等待期间
///   不持 `Mutex<Core>`，Kotlin 侧也不得持 `ffiGate`（独立下载通道；M4 §2.2）；
///   `start_attachment_download_to_path` 只做短锁校验即返回，后台 task 不持 Core 锁；
/// - 事件/回调处理里禁止再同步调用本对象（防重入死锁）。
#[derive(uniffi::Object)]
pub struct FfiCore {
    /// 内核门面（`Core` 非 `Sync`：持单连接 `LocalDb`；用 `Mutex` 串行化跨语言调用）。
    /// `Arc` 供后台附件下载 task 在短锁内做代次核对/错误收口。
    inner: Arc<Mutex<Core>>,
    /// 网络/SSE 运行时（2 worker multi-thread；`block_on` 在调用线程上 poll future）。
    runtime: tokio::runtime::Runtime,
    /// interface 14：附件上传调度/后台任务/事件队列（网络期间不持 Core Mutex）。
    upload_manager: Arc<UploadManager>,
    /// interface 16：附件下载调度/单飞/多订阅/commit lane（网络与写盘不持 Core Mutex）。
    download_manager: Arc<DownloadManager>,
    /// interface 17：共享 backfill/warm-start 状态机 sidecar（独立 Mutex；不持 Core Mutex 做策略计算）。
    sync_scheduler: SyncSchedulerManager,
    /// interface 18：共享通知规则 gate 的 per-FfiCore 内存 sidecar（独立 Mutex；无 I/O）。
    notification_gate: NotificationGateManager,
}

/// 一次可取消的附件下载**订阅**句柄（interface 9/16；由 start_attachment_download[_with_class] 返回）。
///
/// 一个 transfer 可被多个 subscription 共享（同 key single-flight）：`progress()` 读本订阅快照，
/// `wait_result()` 阻塞等待本订阅 destination 的写入结果（成功字节数 / FfiError；取消/代次变化
/// 为 `Cancelled`）。`cancel()` 只取消本订阅；最后一个订阅者取消才中止网络 task。方法名/签名
/// 保持 interface 9 不变；**不持 Mutex<Core>**，Kotlin 仍需放 IO 线程、不持 ffiGate。
#[derive(uniffi::Object)]
pub struct FfiAttachmentDownload {
    manager: Arc<DownloadManager>,
    subscription: Arc<DownloadSubscription>,
}

#[uniffi::export]
impl FfiCore {
    /// 生产构造器：启动内核并注入平台安全存储（`FfiKeyStore`/`FfiSecretStore` foreign traits）。
    ///
    /// - `server_base_url` 为空串 → 用占位 `https://pod.invalid` 且**不** configure（网络未配置）；
    /// - 非空 → 启动后 best-effort `configure_server`（失败只告警，不使 start 失败）；
    /// - 失败抛 `FfiException`：`Local(Config/Storage)`（配置/库问题）或 `Local(Crypto)` 等。
    #[uniffi::constructor]
    pub fn start_with_stores(
        config: FfiCoreConfig,
        key_store: Arc<dyn FfiKeyStore>,
        secret_store: Arc<dyn FfiSecretStore>,
    ) -> Result<Arc<Self>, FfiError> {
        let raw = config.server_base_url.trim().to_owned();
        let (effective, auto_configure) = if raw.is_empty() {
            // 仅用于通过 `CoreConfig::validate`（只校验 http(s) 前缀）；不联网。
            ("https://pod.invalid".to_owned(), false)
        } else {
            (raw, true)
        };
        Self::start_inner(
            config,
            effective,
            Some((key_store, secret_store)),
            auto_configure,
        )
    }

    /// 既有构造器（M1 保留；**仅测试/预览**）：显式使用内存 store、不 configure。
    ///
    /// 生产（Android）必须用 [`Self::start_with_stores`]，否则重启后设备密钥丢失。
    #[uniffi::constructor]
    pub fn start(config: FfiCoreConfig) -> Result<Arc<Self>, FfiError> {
        let effective = config.server_base_url.clone();
        Self::start_inner(config, effective, None, false)
    }

    /// 热切换服务端 base URL（等价 `Core::configure_server`；本地语义，不探测 `/info`）。
    ///
    /// 成功后会清内存会话/停同步并发 `SessionStateChanged(LoggedOut)`；Kotlin 负责排空该事件
    /// 并抑制重复 `CoreEvent.SessionStateChanged`（客户端 N1）。
    pub fn configure_server(&self, base_url: String) -> Result<(), FfiError> {
        let before = self.server_base_url();
        let mut core = self.lock();
        let entered = self.runtime.enter();
        let result = core.configure_server(&base_url).map_err(FfiError::from);
        let after = core.config().server.base_url.clone();
        drop(entered);
        drop(core);
        let changed = !before
            .trim_end_matches('/')
            .eq_ignore_ascii_case(after.trim_end_matches('/'));
        if result.is_ok() && changed {
            // 换服/换账号：旧 epoch 待发上传全部作废，不能把旧 server fileId 带入新服务。
            self.upload_manager.dispose();
            self.download_manager.dispose();
            self.sync_scheduler.reset();
        }
        result
    }

    /// 当前已应用的服务端 base URL（规范化值；占位 `https://pod.invalid` 也可能出现，
    /// Kotlin 不应回显占位，应自维护 `serverBaseUrl`）。
    pub fn server_base_url(&self) -> String {
        self.lock().config().server.base_url.clone()
    }

    /// 设置注册/找回/入网时上送的设备平台（`None`/空 → 不上送；未知归一 `other`）。
    ///
    /// 宿主能力而非账号数据：`wipe`/`configure_server` 不重置。Android 应在 `start` 后调用一次
    /// `set_device_platform(Some("android"))`；失败只记录，不阻断启动。
    pub fn set_device_platform(&self, platform: Option<String>) -> Result<(), FfiError> {
        let mut core = self.lock();
        core.set_device_platform(platform.as_deref());
        Ok(())
    }

    /// 本机已绑定身份（含 `server_origin`；供换服短路/自动登录防误判/诊断）。
    pub fn stored_identity(&self) -> Result<Option<FfiStoredIdentity>, FfiError> {
        let core = self.lock();
        let Some(identity) = core.stored_identity().map_err(FfiError::from)? else {
            return Ok(None);
        };
        let server_origin = core.stored_server_origin().map_err(FfiError::from)?;
        Ok(Some(stored_identity_to_ffi(identity, server_origin)))
    }

    /// 取出至多 `max` 条事件（同步、立即返回；`max` 被钳到 [`MAX_POLL_EVENTS`]）。
    ///
    /// 先 `apply_pending_sync_events()` 把 SSE 线程经 mpsc 投递的同步事件落库/入队（失败时
    /// 以 `FfiEvent::Error { scope: "sync.apply" }` 同批返回），再 drain 事件队列。
    /// D-BF10：apply 之后调用 `Core::reconcile_backfill_gaps_if_due()`（内部 30s 节流、仅
    /// 已同步在线；只读本地库、不发网络）；新发现缺口的 `FfiEvent::BackfillNeeded` 与本批
    /// 事件同批返回（出错时 `FfiEvent::Error { scope: "sync.reconcile" }`）。
    /// 空批返回空列表；事件顺序由内核保证，FFI 不重排。
    pub fn poll_events(&self, max: u32) -> Vec<FfiEvent> {
        let limit = max.min(MAX_POLL_EVENTS) as usize;
        if limit == 0 {
            return Vec::new();
        }
        let mut out = Vec::new();
        #[allow(unused_assignments)]
        let mut core_events = Vec::new();
        #[allow(unused_assignments)]
        let mut auth_lost = false;
        {
            let mut core = self.lock();
            if let Err(error) = core.apply_pending_sync_events() {
                out.push(FfiEvent::Error {
                    scope: "sync.apply".to_owned(),
                    message: error.to_string(),
                });
            }
            // D-BF10：apply 之后做本地缺口对账（内部节流；仅运行/已认证/有监督器且已在线）。
            if let Err(error) = core.reconcile_backfill_gaps_if_due() {
                out.push(FfiEvent::Error {
                    scope: "sync.reconcile".to_owned(),
                    message: error.to_string(),
                });
            }
            let raw_events = core.poll_events(limit);
            auth_lost = raw_events.iter().any(|event| {
                matches!(
                    event,
                    crate::runtime::Event::AuthRequired { .. }
                        | crate::runtime::Event::SessionStateChanged {
                            state: crate::runtime::SessionState::LoggedOut,
                            ..
                        }
                )
            });
            core_events = raw_events.into_iter().map(FfiEvent::from).collect();
        }
        if auth_lost {
            // 登出/换服/401 后旧 epoch 上传全部丢弃（旧任务晚到结果不再入新队列）。
            self.upload_manager.dispose();
            self.download_manager.dispose();
            self.sync_scheduler.reset();
        }
        out.extend(core_events);
        // Q11：Ready 超 expiresAt → Expired（先发过期事件再取本批；不自动重传）。
        self.upload_manager.expire_due();
        let remaining = limit.saturating_sub(out.len());
        if remaining > 0 {
            out.extend(self.upload_manager.poll_events(remaining));
        }
        out
    }

    /// 关闭内核（幂等；发最终 `Shutdown` 事件后不再投递）。
    ///
    /// 不销毁 tokio runtime（`FfiCore` 被 Kotlin `destroy()`/GC 释放时随之 drop）；
    /// 可重复调用；`isRunning()` 之后为 `false`。
    pub fn shutdown(&self) -> Result<(), FfiError> {
        self.upload_manager.dispose();
        self.download_manager.dispose();
        self.sync_scheduler.reset();
        self.lock().stop().map_err(FfiError::from)
    }

    /// 是否仍在运行（`shutdown` 后为 `false`；轮询协程退出条件）。
    pub fn is_running(&self) -> bool {
        self.lock().is_running()
    }

    // -----------------------------------------------------------------------
    // 认证（M2-a）
    // -----------------------------------------------------------------------

    /// 密码 + 设备签名登录（要求本机已有设备身份；新装返回 `DeviceNotRegistered`）。
    ///
    /// 成功后自动启 SSE 同步（best-effort）。
    pub fn login_password(
        &self,
        account_id: String,
        password: String,
    ) -> Result<FfiLoginResult, FfiError> {
        let mut core = self.lock();
        let outcome = self
            .runtime
            .block_on(core.login_password(&account_id, &password))
            .map_err(FfiError::from)?;
        let result = login_outcome_to_ffi(outcome);
        if matches!(&result, FfiLoginResult::Authenticated { .. }) {
            start_sync_best_effort(&self.runtime, &mut core);
        }
        Ok(result)
    }

    /// 自动登录 = 设备密钥挑战登录（`Core::login`；无密码）。
    ///
    /// 本机无可用身份（未注册/密钥缺失/换服/密钥损坏）→ `DeviceNotRegistered`。
    pub fn auto_login(&self) -> Result<FfiLoginResult, FfiError> {
        let mut core = self.lock();
        let outcome = self
            .runtime
            .block_on(core.login())
            .map_err(FfiError::from)?;
        let result = login_outcome_to_ffi(outcome);
        if matches!(&result, FfiLoginResult::Authenticated { .. }) {
            start_sync_best_effort(&self.runtime, &mut core);
        }
        Ok(result)
    }

    /// 注册并登录（首设备；返回一次性恢复种子 26 字符**小写** Crockford）。
    ///
    /// 不上送设备名（服务端按 `set_device_platform` / `platform` 分配默认名）；改名走
    /// [`Self::rename_device`]。
    pub fn register(
        &self,
        password: String,
        nickname: Option<String>,
        invite_code: Option<String>,
    ) -> Result<FfiAuthSession, FfiError> {
        let mut core = self.lock();
        let outcome = self
            .runtime
            .block_on(core.register(
                password.as_str(),
                nickname.as_deref(),
                invite_code.as_deref(),
            ))
            .map_err(FfiError::from)?;
        start_sync_best_effort(&self.runtime, &mut core);
        Ok(auth_outcome_to_ffi(outcome))
    }

    /// 找回账号（恢复种子 + 新密码 + 新设备；返回**新**一次性恢复种子）。
    ///
    /// 不上送设备名（服务端按 platform 分配默认名）；改名走 [`Self::rename_device`]。
    pub fn recover(
        &self,
        recovery_seed: String,
        new_password: String,
    ) -> Result<FfiAuthSession, FfiError> {
        let mut core = self.lock();
        let outcome = self
            .runtime
            .block_on(core.recover(&recovery_seed, &new_password))
            .map_err(FfiError::from)?;
        start_sync_best_effort(&self.runtime, &mut core);
        Ok(auth_outcome_to_ffi(outcome))
    }

    /// 登出：core 本地清 token/会话、停同步并发 `SessionStateChanged(LoggedOut)`；
    /// 非 401 网络失败仍返回 `Err`（本地登出已完成；Kotlin 抛出并显示 banner，客户端 N2）。
    pub fn logout(&self) -> Result<(), FfiError> {
        let result = {
            let mut core = self.lock();
            self.runtime.block_on(core.logout()).map_err(FfiError::from)
        };
        // 不论网络/logout 成败，本地已登出；旧 epoch 上传不得污染新会话。
        self.upload_manager.dispose();
        self.download_manager.dispose();
        self.sync_scheduler.reset();
        result
    }

    /// 清空本机账号数据（`Core::wipe`）：停同步、清会话/token/已知密钥/入网暂存密钥、
    /// 删库与缓存并重开空库、清空旧事件队列，发 `SessionStateChanged(LoggedOut)` +
    /// `ConversationsChanged(0)`；保留 running/net/server/config。
    ///
    /// Kotlin 随后 `keyStore.clearAll()` / `secretStore.clearAll()`（清 `identity/` 残留）。
    pub fn wipe(&self) -> Result<(), FfiError> {
        self.upload_manager.dispose();
        self.download_manager.dispose();
        self.sync_scheduler.reset();
        self.lock().wipe().map_err(FfiError::from)
    }

    /// 更新本人资料（`PATCH /auth/me`；`nickname`/`avatar` 至少一个，`None` = 不改）。
    ///
    /// 成功返回服务端权威的新 `FfiAccountInfo`，并在 core 内更新/持久化本地 AccountProfile；
    /// 失败不改本地缓存。服务端校验（昵称 trim/空值回退、头像空串清空、invalid_*）原样经
    /// FfiError 透传；成功不新增事件（调用方使用返回值刷新界面）。
    pub fn update_profile(
        &self,
        nickname: Option<String>,
        avatar: Option<String>,
    ) -> Result<FfiAccountInfo, FfiError> {
        let mut core = self.lock();
        let profile = self
            .runtime
            .block_on(core.update_profile(nickname.as_deref(), avatar.as_deref()))
            .map_err(FfiError::from)?;
        Ok(FfiAccountInfo::from(profile))
    }

    // -----------------------------------------------------------------------
    // 设备管理（老设备视角；M2-a）
    // -----------------------------------------------------------------------

    /// 待批准的新设备请求（列表；不含 pubkey/requestToken）。
    pub fn list_device_requests(&self) -> Result<Vec<FfiPendingRequest>, FfiError> {
        let mut core = self.lock();
        let requests = self
            .runtime
            .block_on(core.list_device_requests())
            .map_err(FfiError::from)?;
        Ok(requests.into_iter().map(FfiPendingRequest::from).collect())
    }

    /// 批准一条 pending（core 内部重新拉列表 + 本机 app 设备私钥签名）。
    pub fn approve_device_request(&self, request_id: String) -> Result<(), FfiError> {
        let mut core = self.lock();
        let _ = self
            .runtime
            .block_on(core.approve_device_request(&request_id))
            .map_err(FfiError::from)?;
        Ok(())
    }

    /// 拒绝一条 pending。
    pub fn reject_device_request(&self, request_id: String) -> Result<(), FfiError> {
        let mut core = self.lock();
        self.runtime
            .block_on(core.reject_device_request(&request_id))
            .map_err(FfiError::from)
    }

    /// 列出账号全部设备（含角色/指纹/当前标记）。
    pub fn list_devices(&self) -> Result<Vec<FfiDeviceInfo>, FfiError> {
        let mut core = self.lock();
        let devices = self
            .runtime
            .block_on(core.list_devices())
            .map_err(FfiError::from)?;
        Ok(devices.into_iter().map(FfiDeviceInfo::from).collect())
    }

    /// 吊销单设备（当前设备由服务端 403 `forbidden_device`，UI 已拦截）。
    pub fn revoke_device(&self, device_id: String) -> Result<(), FfiError> {
        let mut core = self.lock();
        self.runtime
            .block_on(core.revoke_device(&device_id))
            .map_err(FfiError::from)
    }

    /// 删除已吊销设备（M4 §3.1：`POST /auth/devices/{deviceId}/purge`）。
    ///
    /// 仅允许已吊销且非当前设备；未吊销/当前设备 → 409 `device_not_revoked`，
    /// 不存在/跨账号 → 404 `device_not_found`；成功返回 `Ok(())` 后宿主刷新 `listDevices()`。
    /// 401 走 core 统一 `AuthRequired`；其它错误同时入队 `Event::Error("net.devices.purge")`。
    pub fn purge_device(&self, device_id: String) -> Result<(), FfiError> {
        let mut core = self.lock();
        self.runtime
            .block_on(core.purge_device(&device_id))
            .map_err(FfiError::from)
    }

    /// 重命名设备（可选；1.0 UI 未用）。
    pub fn rename_device(
        &self,
        device_id: String,
        name: String,
    ) -> Result<FfiDeviceInfo, FfiError> {
        let mut core = self.lock();
        let device = self
            .runtime
            .block_on(core.rename_device(&device_id, &name))
            .map_err(FfiError::from)?;
        Ok(FfiDeviceInfo::from(device))
    }

    // -----------------------------------------------------------------------
    // 新设备入网（M2-a；服务端无独立 complete 端点，由 core 组合）
    // -----------------------------------------------------------------------

    /// 开始新设备入网（未登录时；生成并暂存新设备密钥，POST `/auth/device-requests`）。
    ///
    /// 不上送设备名（服务端按 platform 分配默认名；`deviceName` 由 `pollDeviceEnrollment`
    /// 回填，仅本地展示缓存）。返回 fingerprint/requestId 等；`requestToken` 仅留 core 内存。
    /// 同账号未终态记录幂等返回。
    pub fn begin_device_enrollment(
        &self,
        account_id: String,
        password: String,
    ) -> Result<FfiNewDeviceEnrollment, FfiError> {
        let mut core = self.lock();
        let info = self
            .runtime
            .block_on(core.begin_device_enrollment(&account_id, &password))
            .map_err(FfiError::from)?;
        Ok(FfiNewDeviceEnrollment::from(info))
    }

    /// 轮询入网请求（服务端终态也 200，state 原样透传；token 错/不存在 → 404）。
    pub fn poll_device_enrollment(
        &self,
        request_id: String,
    ) -> Result<FfiNewDeviceEnrollment, FfiError> {
        let mut core = self.lock();
        let info = self
            .runtime
            .block_on(core.poll_device_enrollment(&request_id))
            .map_err(FfiError::from)?;
        Ok(FfiNewDeviceEnrollment::from(info))
    }

    /// 完成入网：轮询确认 approved → 用入网设备密钥挑战登录 → `commit_auth` → 启同步。
    ///
    /// 幂等（已完成重复调用返回同一会话、不重复发事件）；pending → 409 `request_not_pending`；
    /// 终态 → 409 `device_request_already_resolved`；未知/失效 → 404 `device_request_not_found`。
    pub fn complete_device_enrollment(
        &self,
        request_id: String,
    ) -> Result<FfiAuthSession, FfiError> {
        let mut core = self.lock();
        let outcome = self
            .runtime
            .block_on(core.complete_device_enrollment(&request_id))
            .map_err(FfiError::from)?;
        start_sync_best_effort(&self.runtime, &mut core);
        Ok(auth_outcome_to_ffi(outcome))
    }

    /// 取消入网（本地移除记录 + 删暂存密钥；不联网/不撤销服务端）；幂等、不抛错。
    pub fn cancel_device_enrollment(&self, request_id: String) -> Result<(), FfiError> {
        let mut core = self.lock();
        core.cancel_device_enrollment(&request_id);
        Ok(())
    }

    // -----------------------------------------------------------------------
    // 会话 / 消息 / 同步（M2-b）
    // -----------------------------------------------------------------------

    /// 补拉结构/sync（`Core::refresh_sync`；返回本地 `rev`）。
    pub fn refresh_sync(&self) -> Result<i64, FfiError> {
        let mut core = self.lock();
        self.runtime
            .block_on(core.refresh_sync())
            .map_err(FfiError::from)
    }

    /// 刷新会话列表（网络 + 落库；发 `ConversationsChanged`）。
    pub fn refresh_conversations(
        &self,
        limit: u32,
    ) -> Result<Vec<FfiConversationSummary>, FfiError> {
        let mut core = self.lock();
        let conversations = self
            .runtime
            .block_on(core.refresh_conversations(limit))
            .map_err(FfiError::from)?;
        collect_conversations(&core, conversations)
    }

    /// 本地会话列表（`include_hidden=false`；不联网）。
    pub fn conversations(&self, limit: u32) -> Result<Vec<FfiConversationSummary>, FfiError> {
        let core = self.lock();
        let conversations = core.conversations(false, limit).map_err(FfiError::from)?;
        collect_conversations(&core, conversations)
    }

    /// 本地会话列表（含已隐藏会话；`include_hidden=true`；不联网）。
    pub fn conversations_including_hidden(
        &self,
        limit: u32,
    ) -> Result<Vec<FfiConversationSummary>, FfiError> {
        let core = self.lock();
        let conversations = core.conversations(true, limit).map_err(FfiError::from)?;
        collect_conversations(&core, conversations)
    }

    /// 隐藏会话（仅本机列表软隐藏；保留历史/未读/游标；不联网）。
    pub fn hide_conversation(&self, conversation_id: String, at_ms: i64) -> Result<(), FfiError> {
        let mut core = self.lock();
        core.hide_conversation(&conversation_id, at_ms)
            .map_err(FfiError::from)
    }

    /// 重新显示隐藏会话（不联网）。
    pub fn unhide_conversation(&self, conversation_id: String) -> Result<(), FfiError> {
        let mut core = self.lock();
        core.unhide_conversation(&conversation_id)
            .map_err(FfiError::from)
    }

    /// 设置/取消置顶（仅本地；不联网；成功发 pref→ConversationsChanged）。
    pub fn set_conversation_pinned(
        &self,
        conversation_id: String,
        pinned: bool,
        at_ms: i64,
    ) -> Result<(), FfiError> {
        let mut core = self.lock();
        core.set_conversation_pinned(&conversation_id, pinned, at_ms)
            .map_err(FfiError::from)
    }

    /// 设置/取消免打扰（仅本地；不联网；成功发 pref→ConversationsChanged）。
    pub fn set_conversation_muted(
        &self,
        conversation_id: String,
        muted: bool,
    ) -> Result<(), FfiError> {
        let mut core = self.lock();
        core.set_conversation_muted(&conversation_id, muted)
            .map_err(FfiError::from)
    }

    /// 清空本机某会话消息（保留会话/游标/水位；服务端消息不动；不联网）。
    ///
    /// 返回删除的消息数；`usize` 在 FFI 边界饱和转换为 `u32`。
    pub fn clear_conversation_messages(&self, conversation_id: String) -> Result<u32, FfiError> {
        let mut core = self.lock();
        let deleted = core
            .clear_conversation_messages(&conversation_id)
            .map_err(FfiError::from)?;
        Ok(count_to_u32(deleted))
    }

    /// 清空全部本机会话消息（保留会话/游标/水位；本机预览/未读清零；服务端不动；不联网）。
    ///
    /// 返回删除的消息数；`usize` 在 FFI 边界饱和转换为 `u32`。
    pub fn clear_all_conversation_messages(&self) -> Result<u32, FfiError> {
        let mut core = self.lock();
        let deleted = core
            .clear_all_conversation_messages()
            .map_err(FfiError::from)?;
        Ok(count_to_u32(deleted))
    }

    /// 最新一页消息（`MessageAnchor::Latest`）。
    pub fn messages_latest(
        &self,
        conversation_id: String,
        limit: u32,
    ) -> Result<FfiMessagePage, FfiError> {
        let core = self.lock();
        let page = core
            .messages_page(&conversation_id, MessageAnchor::Latest, limit)
            .map_err(FfiError::from)?;
        Ok(FfiMessagePage::from(page))
    }

    /// 上滑加载更早一页（`beforeSeq`；返回 core floor 收敛后的页，含 `last_seq`）。
    pub fn messages_before(
        &self,
        conversation_id: String,
        before_seq: i64,
        limit: u32,
    ) -> Result<FfiMessagePage, FfiError> {
        let core = self.lock();
        let page = core
            .messages_before(&conversation_id, before_seq, limit)
            .map_err(FfiError::from)?;
        Ok(earlier_page_to_ffi(page))
    }

    /// 发送文本（乐观落库 → 网络 → 结算；支持 `replyToMessageId`）。
    ///
    /// 返回结算后的完整消息；事件 `MessageAppended/Updated` 仍会到达（客户端按 `clientMsgId`
    /// 幂等合并，`ChatMessageLogic.canReplace` 防回退）。
    pub fn send_text(
        &self,
        conversation_id: String,
        text: String,
        client_msg_id: String,
        reply_to_message_id: Option<String>,
    ) -> Result<FfiMessage, FfiError> {
        let mut core = self.lock();
        let row = self
            .runtime
            .block_on(core.send_message_with_reply(
                &conversation_id,
                &text,
                &client_msg_id,
                reply_to_message_id.as_deref(),
            ))
            .map_err(FfiError::from)?;
        Ok(FfiMessage::from(row))
    }

    /// 重试发送失败消息（按 `clientMsgId` 定位本地行后复用同键重发；不新增行）。
    pub fn retry_send(&self, client_msg_id: String) -> Result<FfiMessage, FfiError> {
        let mut core = self.lock();
        let row = self
            .runtime
            .block_on(core.retry_send(&client_msg_id))
            .map_err(FfiError::from)?;
        Ok(FfiMessage::from(row))
    }

    // -----------------------------------------------------------------------
    // 附件上传（interface 14；attachment-send-contract §5.4）
    // -----------------------------------------------------------------------

    /// 批量启动聊天附件上传（原子预检 + 入队；立即返回 queued 快照，不等待网络）。
    ///
    /// 队列满 → FfiError::Backpressure；本地 file_max/count/quota 超限 → FfiError::Protocol。
    /// 进度/状态由 FfiEvent::AttachmentUploadUpdated 后续推送；上传任务不持 Core Mutex。
    pub fn start_attachment_uploads(
        &self,
        requests: Vec<FfiAttachmentUploadRequest>,
    ) -> Result<Vec<FfiAttachmentUploadView>, FfiError> {
        self.upload_manager.start_batch(requests)
    }

    /// 取消/移除上传（幂等）：queued 零网络；uploading 取消；ready 进入 cancelled + best-effort DELETE。
    pub fn cancel_attachment_upload(&self, upload_id: u64) -> Result<(), FfiError> {
        self.upload_manager.cancel_upload(upload_id)
    }

    /// Failed → Queued 手动重试（尾部 FIFO、attempt+1）；重验 file size 上限。
    pub fn retry_attachment_upload(
        &self,
        upload_id: u64,
    ) -> Result<FfiAttachmentUploadView, FfiError> {
        self.upload_manager.retry_upload(upload_id)
    }

    /// 发送文本 + 已上传的 chat 附件（interface 14；旧 send_text 不变）。
    /// 本地已把 draft 附件消费进发送消息（乐观行/outbox 已提交）时释放 per-conv ≤10 草稿名额。
    ///
    /// 不联网、不 DELETE server pending（失败消息仍可用本地 row refs 重试）；只移除
    /// conversation 下给定 uploadIds 中 ready/failed/expired/cancelled 的 manager 项。
    /// queued/uploading 请先 cancel_attachment_upload；未知/重复 id 幂等。
    pub fn release_attachment_upload_drafts(
        &self,
        conversation_id: String,
        upload_ids: Vec<u64>,
    ) -> Result<(), FfiError> {
        self.upload_manager
            .release_drafts(&conversation_id, &upload_ids);
        Ok(())
    }

    ///
    /// attachments 只取 kind/fileId/id 作为引用；name/size/mime 仅用于本地乐观行快照，
    /// 发送成功后以服务端响应回填为准；顺序=传入顺序（应=待发区选择顺序）。
    pub fn send_text_with_attachments(
        &self,
        conversation_id: String,
        text: String,
        client_msg_id: String,
        reply_to_message_id: Option<String>,
        attachments: Vec<FfiAttachmentInfo>,
    ) -> Result<FfiMessage, FfiError> {
        let file_ids: Vec<String> = attachments
            .iter()
            .map(|item| item.file_id.clone())
            .collect();
        let attachments: Vec<crate::protocol::types::MessageAttachment> =
            attachments.into_iter().map(Into::into).collect();
        let row = {
            let mut core = self.lock();
            // 分两步：先 prepare（本地校验 + 乐观行/outbox 提交）。prepare 成功即表示这些
            // Ready 上传项已被本地消息消费 → 立即释放草稿名额（不 DELETE server pending），
            // 之后即使 HTTP 失败也不占 per-conv ≤10；失败重试仍用本地 row refs。
            let attempt = core
                .prepare_send_with_attachments(
                    &conversation_id,
                    &text,
                    &client_msg_id,
                    reply_to_message_id.as_deref(),
                    &attachments,
                )
                .map_err(FfiError::from)?;
            self.upload_manager.mark_bound(&conversation_id, &file_ids);
            match attempt {
                crate::runtime::core::SendAttempt::Settled(row) => row,
                crate::runtime::core::SendAttempt::Network {
                    client,
                    conversation_id: wire_conversation_id,
                    request,
                } => {
                    let result = self
                        .runtime
                        .block_on(client.send_message(&wire_conversation_id, &request));
                    core.finish_send(&client_msg_id, result)
                        .map_err(FfiError::from)?
                }
            }
        };
        Ok(FfiMessage::from(row))
    }

    /// 缓存的上传限制（无网络；from_server=false 表示协议默认兜底）。
    pub fn attachment_limits(&self) -> Result<FfiAttachmentLimits, FfiError> {
        let limits = self.lock().attachment_limits();
        Ok(FfiAttachmentLimits {
            file_max_bytes: limits.file_max_bytes,
            attachment_quota_bytes: limits.attachment_quota_bytes,
            attachment_pending_ttl_ms: limits.attachment_pending_ttl_ms,
            max_attachments_per_message: limits.max_attachments_per_message,
            from_server: limits.from_server,
        })
    }

    /// 刷新 /info.limits（GET /info）；成功 from_server=true。
    pub fn refresh_attachment_limits(&self) -> Result<FfiAttachmentLimits, FfiError> {
        let mut core = self.lock();
        let limits = self
            .runtime
            .block_on(core.refresh_attachment_limits())
            .map_err(FfiError::from)?;
        Ok(FfiAttachmentLimits {
            file_max_bytes: limits.file_max_bytes,
            attachment_quota_bytes: limits.attachment_quota_bytes,
            attachment_pending_ttl_ms: limits.attachment_pending_ttl_ms,
            max_attachments_per_message: limits.max_attachments_per_message,
            from_server: limits.from_server,
        })
    }

    /// 缓存的上传统计（无缓存为 0；上传成功/GET usage 更新）。
    pub fn attachment_usage(&self) -> Result<FfiAttachmentUsage, FfiError> {
        let usage = self.lock().attachment_usage();
        Ok(FfiAttachmentUsage {
            used_bytes: usage.used_bytes,
            quota_bytes: usage.quota_bytes,
            file_count: usage.file_count,
        })
    }

    /// REFRESH GET /attachments/usage（服务端权威）并更新缓存。
    pub fn refresh_attachment_usage(&self) -> Result<FfiAttachmentUsage, FfiError> {
        let mut core = self.lock();
        let usage = self
            .runtime
            .block_on(core.refresh_attachment_usage())
            .map_err(FfiError::from)?;
        Ok(FfiAttachmentUsage {
            used_bytes: usage.used_bytes,
            quota_bytes: usage.quota_bytes,
            file_count: usage.file_count,
        })
    }

    /// 上报已读（本地推进 + 上报；`ReadUpdated` / `ConversationChanged` 由后续事件/合成给出）。
    /// GET /attachments/cleanup-preview（interface 15；app token）。
    ///
    /// 返回 server 权威 preview（buckets 固定顺序 + cutoffAt + 最新 usage）；成功后
    /// usage 已回写 core cache（随后 attachment_usage() 可见）。无 preview 本地缓存。
    pub fn attachment_cleanup_preview(&self) -> Result<FfiAttachmentCleanupPreview, FfiError> {
        let mut core = self.lock();
        let preview = self
            .runtime
            .block_on(core.attachment_cleanup_preview())
            .map_err(FfiError::from)?;
        Ok(FfiAttachmentCleanupPreview {
            cutoff_at: preview.cutoff_at,
            buckets: preview
                .buckets
                .into_iter()
                .map(|bucket| FfiAttachmentCleanupBucket {
                    scope: bucket.scope,
                    file_count: bucket.file_count,
                    bytes: bucket.bytes,
                })
                .collect(),
            usage: attachment_usage_to_ffi(&preview.usage),
        })
    }

    /// POST /attachments/cleanup（interface 15；scope 严格 token）。
    ///
    /// 非法 scope → FfiError::Protocol 400 invalid_request（零网络）；成功响应 usage 回写
    /// core cache。重复清理由 server 幂等返回 removed=0；不改本地消息/附件引用。
    pub fn cleanup_attachments(
        &self,
        scope: String,
    ) -> Result<FfiAttachmentCleanupResult, FfiError> {
        let mut core = self.lock();
        let result = self
            .runtime
            .block_on(core.cleanup_attachments(&scope))
            .map_err(FfiError::from)?;
        Ok(FfiAttachmentCleanupResult {
            scope: result.scope,
            removed_files: result.removed_files,
            removed_bytes: result.removed_bytes,
            usage: attachment_usage_to_ffi(&result.usage),
        })
    }

    pub fn mark_read(&self, conversation_id: String, read_seq: i64) -> Result<(), FfiError> {
        let mut core = self.lock();
        self.runtime
            .block_on(core.report_read(&conversation_id, read_seq))
            .map_err(FfiError::from)
    }

    /// 上报输入状态（尽力而为：未配置网络/未登录时 core 直接 `Ok(())`）。
    pub fn set_typing(&self, conversation_id: String, typing: bool) -> Result<(), FfiError> {
        let mut core = self.lock();
        self.runtime
            .block_on(core.send_typing(&conversation_id, typing))
            .map_err(FfiError::from)
    }

    /// 补拉会话消息缺口 `(after_seq, until_seq]`（host 由 `FfiEvent::BackfillNeeded` 触发）。
    ///
    /// 语义（`docs/pod-app-android/10-Backfill契约与记录.md` §3/§4）：
    /// - 仅已登录、网络已配置时可用；不主动触发/重启同步；调用期间占 `Mutex<Core>`
    ///   （事件泵延迟 ≈ 调用耗时，按既有设计接受）。补回消息走既有 `apply_sync_event`
    ///   → `MessageAppended/Updated(replay:true)` 事件，**不新增事件类型**，下一批
    ///   `pollEvents` 可见；同批/后续事件顺序与实时帧一致。
    /// - 单次最多 10 页（`limit` 1..=200，host 传 100）；`complete=false` 时 host 以
    ///   `after_seq = last_seq` 续调（总计 ≤10 轮/缺口）；`until_seq <= after_seq` 立即返回
    ///   `{fetched:0, applied:0, last_seq:after_seq, complete:true}`；空页/服务端无更多 →
    ///   `complete=true`；达到 10 页仍未覆盖 `until_seq` → `complete=false`。
    /// - 幂等：重复调用/重复消息按既有 `apply_incoming_message`（messageId/seq/clientMsgId）
    ///   幂等，不重复插入。
    /// - 错误沿用 `FfiError`（不新增变体）：401 → `AuthRequired`（core 已 `note_net_error`
    ///   清 token/停同步并发 `AuthRequired` 事件）；404/400 非重试；Transport/5xx/429 返回
    ///   Err 且 core **不发** `Event::Error`（由 host 重试，避免瞬时失败误报“同步异常”）。
    /// - `FfiEvent::BackfillNeeded` 事件保留（由 Kotlin host 队列化/去重/重试）。
    pub fn backfill_conversation(
        &self,
        conversation_id: String,
        after_seq: i64,
        until_seq: i64,
        limit: u32,
    ) -> Result<FfiBackfillResult, FfiError> {
        let mut core = self.lock();
        let outcome = self
            .runtime
            .block_on(core.backfill_conversation(&conversation_id, after_seq, until_seq, limit))
            .map_err(FfiError::from)?;
        Ok(FfiBackfillResult::from(outcome))
    }

    // -----------------------------------------------------------------------
    // 同步窗口 / warm-start（task-4；FFI interface 12）
    // -----------------------------------------------------------------------

    /// 待 warm-start 的会话窗口状态（core 是唯一 owner；host 只读，不自行重算 gap/水位）。
    ///
    /// 返回值来自 `Core::pending_warm_starts()`（只含 state=warm_pending）；元素为
    /// FfiPendingWarm：conversationId / targetSeq / generation / serverRetainedFromSeq? /
    /// remoteHasMore? / updatedAt。列表按 conversation_id 升序；空列表 = 无待办。
    pub fn pending_warm_starts(&self) -> Result<Vec<FfiPendingWarm>, FfiError> {
        let core = self.lock();
        let rows = core.pending_warm_starts().map_err(FfiError::from)?;
        Ok(rows.into_iter().map(FfiPendingWarm::from).collect())
    }

    /// 对一个 warm_pending 会话执行 latest 一页 warm-start（core `GET messages?limit=200`）。
    ///
    /// 成功原子替换窗口并返回 FfiWarmStartOutcome（逐字段见 DTO）；`stale=true` 表示 await
    /// 期间 window_state/generation 已变、迟回包未写入（其余字段为 0/None 占位）。
    /// 失败沿用 FfiError；仅 AuthRequired 会走 core 的 note_net_error；不发新事件。
    pub fn warm_start_conversation(
        &self,
        conversation_id: String,
    ) -> Result<FfiWarmStartOutcome, FfiError> {
        let mut core = self.lock();
        let outcome = self
            .runtime
            .block_on(core.warm_start_conversation(&conversation_id))
            .map_err(FfiError::from)?;
        Ok(FfiWarmStartOutcome::from(outcome))
    }

    /// 显式按需回源更早一页（`GET messages?beforeSeq`；不等价于本地 messagesBefore）。
    ///
    /// `before_seq >= 1`、`limit <= MAX_QUERY_LIMIT` 由 core 校验；成功返回
    /// FfiOlderHistoryOutcome（含独立 serverHasMore / retainedFromSeq，不修改 recv/synced/read）。
    /// 401 走 core 的统一 AuthRequired 出口；其余错误原样透传。
    pub fn load_older_messages(
        &self,
        conversation_id: String,
        before_seq: i64,
        limit: u32,
    ) -> Result<FfiOlderHistoryOutcome, FfiError> {
        let mut core = self.lock();
        let outcome = self
            .runtime
            .block_on(core.load_older_messages(&conversation_id, before_seq, limit))
            .map_err(FfiError::from)?;
        Ok(FfiOlderHistoryOutcome::from(outcome))
    }

    /// 历史引用只读上下文窗口（sync FFI；core 两阶段锁外 fetch，≤2 GET）。
    ///
    /// 网络期间不持 Core 锁/不占 Kotlin ffiGate；AuthRequired 由 core 统一出口 Err；
    /// after 非 auth 失败返回 partial。
    pub fn read_message_context(
        &self,
        conversation_id: String,
        target_message_id: String,
        target_seq: i64,
        limit: u32,
    ) -> Result<FfiMessageContextWindow, FfiError> {
        let handle = {
            let core = self.lock();
            core.begin_message_context(&conversation_id, &target_message_id, target_seq, limit)
                .map_err(FfiError::from)?
        };
        let outcome = self.runtime.block_on(handle.fetch());
        let mut core = self.lock();
        let window = core
            .finish_message_context(&handle, outcome)
            .map_err(FfiError::from)?;
        Ok(FfiMessageContextWindow::from(window))
    }

    // -----------------------------------------------------------------------
    // 群聊一期管理（group-chat-contract v1 §4；FFI interface 13）
    // -----------------------------------------------------------------------

    /// 建群（`POST /groups`；请求者 account 自动 owner；settings 缺省时仅发送 name/agentIds）。
    ///
    /// 成功写回服务端返回的 group（title/members/settings 单一真源）并 emit 既有
    /// `ConversationsChanged`；返回写回后的会话摘要（含 group settings / joinedAt）。
    /// 权限/校验（群名、agent 归属、人数、开关）只在 server，FFI/core 不复制。
    pub fn create_group(
        &self,
        name: String,
        agent_ids: Vec<String>,
        settings: Option<FfiGroupSettingsPatch>,
    ) -> Result<FfiConversationSummary, FfiError> {
        let mut core = self.lock();
        let conversation = self
            .runtime
            .block_on(core.create_group(&name, &agent_ids, settings.map(Into::into)))
            .map_err(FfiError::from)?;
        conversation_summary(&core, conversation)
    }

    /// 改群名（`PATCH /groups/{gid}`）；成功返回写回后的会话摘要（含 settings/members）。
    pub fn rename_group(
        &self,
        group_id: String,
        name: String,
    ) -> Result<FfiConversationSummary, FfiError> {
        let mut core = self.lock();
        let conversation = self
            .runtime
            .block_on(core.rename_group(&group_id, &name))
            .map_err(FfiError::from)?;
        conversation_summary(&core, conversation)
    }

    /// 改群设置（`PATCH /groups/{gid}/settings`）；patch 至少一项（空 patch 由 server 400）。
    ///
    /// 返回 server 回填的三字段完整快照（core 已写本地 settings_json，单一来源）。
    pub fn update_group_settings(
        &self,
        group_id: String,
        patch: FfiGroupSettingsPatch,
    ) -> Result<FfiGroupSettings, FfiError> {
        let mut core = self.lock();
        let settings = self
            .runtime
            .block_on(core.update_group_settings(&group_id, patch.into()))
            .map_err(FfiError::from)?;
        Ok(FfiGroupSettings::from(settings))
    }

    /// 加自己的 agent（`POST /groups/{gid}/members`；校验/归属在 server）。
    /// 成功返回写回后的会话摘要（成员含 joinedAt；settings 来自本地单一来源）。
    pub fn add_group_agent(
        &self,
        group_id: String,
        agent_id: String,
    ) -> Result<FfiConversationSummary, FfiError> {
        let mut core = self.lock();
        let conversation = self
            .runtime
            .block_on(core.add_group_agent(&group_id, &agent_id))
            .map_err(FfiError::from)?;
        conversation_summary(&core, conversation)
    }

    /// 移除群成员（`DELETE /groups/{gid}/members/{memberKind}/{memberId}`；一期仅 agent）。
    /// 成功返回写回后的会话摘要（被移除成员不再出现；历史消息保留）。
    pub fn remove_group_member(
        &self,
        group_id: String,
        member_kind: String,
        member_id: String,
    ) -> Result<FfiConversationSummary, FfiError> {
        let mut core = self.lock();
        let conversation = self
            .runtime
            .block_on(core.remove_group_member(&group_id, &member_kind, &member_id))
            .map_err(FfiError::from)?;
        conversation_summary(&core, conversation)
    }

    /// 解散群（`POST /groups/{gid}/dissolve`，无 body）；成功隐藏本地群、清 window pending，
    /// emit 既有 `ConversationsChanged`，返回 `()`。
    pub fn dissolve_group(&self, group_id: String) -> Result<(), FfiError> {
        let mut core = self.lock();
        self.runtime
            .block_on(core.dissolve_group(&group_id))
            .map_err(FfiError::from)
    }

    // -----------------------------------------------------------------------
    // 附件（M3；1.0 只收不发：下载到宿主指定路径，不跨 FFI 传大字节）
    // -----------------------------------------------------------------------

    /// 旧 blocking 下载入口（interface 4 保留）：委托共享 DownloadManager 的
    /// `ChatAttach + Explicit` subscription 并阻塞等待结果（旧语义；不持 Core 锁）。
    ///
    /// 前置校验/错误形态/原子写保持旧口径；并发/单飞/队列由 download scheduler 统一管理。
    pub fn download_attachment_to_path(
        &self,
        file_id: String,
        dest_path: String,
    ) -> Result<u64, FfiError> {
        let handle = self.download_manager.start(
            file_id,
            dest_path,
            DownloadClass::ChatAttach,
            SubscribeOrigin::Explicit,
        )?;
        handle.wait_result()
    }

    /// 启动一次可取消、可读进度的附件下载（interface 9 兼容 wrapper）。
    ///
    /// 委托共享 DownloadManager；默认 class=`ChatAttach`、origin=`Explicit`（旧签名/返回类型不变）。
    /// 同一个 `file_id` 的后续调用会 single-flight join 同一 transfer；`cancel()` 只取消本订阅。
    pub fn start_attachment_download_to_path(
        &self,
        file_id: String,
        dest_path: String,
    ) -> Result<Arc<FfiAttachmentDownload>, FfiError> {
        self.download_manager.start(
            file_id,
            dest_path,
            DownloadClass::ChatAttach,
            SubscribeOrigin::Explicit,
        )
    }

    /// interface 16：带调度类/来源的附件下载订阅入口。
    ///
    /// - class：Interactive / ChatAttach / DriveBulk；origin：Explicit / AutoPrefetch。
    /// - AutoPrefetch 超 auto 水位/总 waiting 满：不抛 QueueFull，manager 内部 deferred 队列后返回
    ///   handle（progress=0；wait_result 在容量恢复/重试后成功）；deferred 队列满时 caller 收到
    ///   Backpressure 且自动调用方必须静默 skip（不 Failed、不弹错）。
    /// - Explicit 队列满：FfiError::Backpressure（Android 显示「下载队列已满，请稍后再试」）。
    /// - 同 key 多订阅共享一次网络/进度/结果；最后一个订阅者 cancel 才中止 transfer。
    pub fn start_attachment_download_with_class(
        &self,
        file_id: String,
        dest_path: String,
        download_class: FfiDownloadClass,
        download_origin: FfiDownloadOrigin,
    ) -> Result<Arc<FfiAttachmentDownload>, FfiError> {
        self.download_manager.start(
            file_id,
            dest_path,
            download_class.into(),
            download_origin.into(),
        )
    }

    // -----------------------------------------------------------------------
    // 联系人（M2-c）
    // -----------------------------------------------------------------------

    /// 列出本账号 agent（网络刷新 + 本地会话解析）。
    pub fn list_agents(&self) -> Result<Vec<FfiAgentSummary>, FfiError> {
        let mut core = self.lock();
        let agents = self
            .runtime
            .block_on(core.list_agents())
            .map_err(FfiError::from)?;
        Ok(agents.into_iter().map(FfiAgentSummary::from).collect())
    }

    /// 新建 agent（`visibility` 缺省由 core 取默认 `private`）。
    pub fn create_agent(
        &self,
        name: String,
        visibility: Option<String>,
    ) -> Result<FfiAgentSummary, FfiError> {
        let mut core = self.lock();
        let agent = self
            .runtime
            .block_on(core.create_agent(&name, visibility.as_deref()))
            .map_err(FfiError::from)?;
        Ok(FfiAgentSummary::from(agent))
    }

    /// 更新 agent（`name`/`avatar`/`visibility` 均可空，空表示不改；至少一项）。
    ///
    /// `avatar`: `None` = 不改，`Some("")` = 清空；不本地 trim/校验长度（服务端权威，
    /// 失败返回 invalid_avatar），成功返回更新后的 FfiAgentSummary（含新 avatar）。
    pub fn update_agent(
        &self,
        agent_id: String,
        name: Option<String>,
        avatar: Option<String>,
        visibility: Option<String>,
    ) -> Result<FfiAgentSummary, FfiError> {
        let mut core = self.lock();
        let agent = self
            .runtime
            .block_on(core.update_agent(
                &agent_id,
                name.as_deref(),
                avatar.as_deref(),
                visibility.as_deref(),
            ))
            .map_err(FfiError::from)?;
        Ok(FfiAgentSummary::from(agent))
    }

    /// 删除联系人（M4 §3.2 修订口径：`DELETE /agents/{id}`，仅软删 agent）。
    ///
    /// 不 detach/不解绑桥接、不通知 harness、不删历史消息/本地会话；成功不发事件、
    /// 不改本地库——宿主成功后自行刷新联系人（`listAgents()`）与会话显示。
    /// 401 走 core 统一 `AuthRequired`；其它错误同时入队 `Event::Error("net.agents.delete")`。
    pub fn delete_agent(&self, agent_id: String) -> Result<(), FfiError> {
        let mut core = self.lock();
        self.runtime
            .block_on(core.delete_agent(&agent_id))
            .map_err(FfiError::from)
    }

    /// 确保与 agent 的 DM 会话存在（返回会话 id；新建时 core 发 `ConversationsChanged`）。
    pub fn ensure_dm_agent_conversation(&self, agent_id: String) -> Result<String, FfiError> {
        let mut core = self.lock();
        self.runtime
            .block_on(core.ensure_dm_agent_conversation(&agent_id))
            .map_err(FfiError::from)
    }

    // -----------------------------------------------------------------------
    // 动态（M2-c；1.0.0 本地动态）
    // -----------------------------------------------------------------------

    /// 动态列表（倒序游标分页；`cursor` 为空 = 第一页）。
    pub fn list_moments(
        &self,
        limit: u32,
        cursor: Option<String>,
    ) -> Result<FfiMomentPage, FfiError> {
        let core = self.lock();
        let page = core
            .list_moments(cursor.as_deref(), limit)
            .map_err(FfiError::from)?;
        Ok(FfiMomentPage::from(page))
    }

    /// 发布动态（本地；`agent_id` 非空表示以 agent 身份发布）。
    pub fn create_moment(
        &self,
        text: String,
        agent_id: Option<String>,
    ) -> Result<FfiMoment, FfiError> {
        let mut core = self.lock();
        let request = CreateMomentRequest {
            text,
            attachments: Vec::new(),
            agent_id,
            client_moment_id: None,
            visibility: None,
        };
        let moment = core
            .create_moment(request, crate::db::now_ms())
            .map_err(FfiError::from)?;
        Ok(FfiMoment::from(moment))
    }

    /// 编辑动态（不存在/已删 → 404 `not_found`）。
    pub fn update_moment(&self, moment_id: String, text: String) -> Result<FfiMoment, FfiError> {
        let mut core = self.lock();
        let updated = core
            .update_moment(&moment_id, &text, crate::db::now_ms())
            .map_err(FfiError::from)?;
        match updated {
            Some(moment) => Ok(FfiMoment::from(moment)),
            None => Err(FfiError::Protocol {
                code: "not_found".to_owned(),
                status: 404,
                server_message: "动态不存在或已删除".to_owned(),
                retryable: false,
                details: None,
            }),
        }
    }

    /// 删除动态（幂等；本地软删）。
    pub fn delete_moment(&self, moment_id: String) -> Result<(), FfiError> {
        let mut core = self.lock();
        let _ = core
            .delete_moment(&moment_id, crate::db::now_ms())
            .map_err(FfiError::from)?;
        Ok(())
    }

    // -----------------------------------------------------------------------
    // H1 sync maintenance scheduler (interface 17; pure state machine in FFI sidecar)
    // -----------------------------------------------------------------------

    /// 新 BackfillNeeded 缺口（host 只转发 core 事件；不自行建 queue）。
    pub fn sync_scheduler_enqueue_backfill(
        &self,
        conversation_id: String,
        after_seq: i64,
        until_seq: i64,
    ) {
        self.sync_scheduler
            .enqueue_backfill(conversation_id, after_seq, until_seq);
    }

    /// 刷新 warm 候选快照（core pendingWarmStarts 顺序；只取 conversationId/generation）。
    pub fn sync_scheduler_update_warm_candidates(&self, candidates: Vec<FfiPendingWarm>) {
        self.sync_scheduler.update_warm_candidates(candidates);
    }

    /// UI 可见会话 hint / 当前前台会话。
    pub fn sync_scheduler_hint_warm_start(&self, conversation_id: String, foreground: bool) {
        self.sync_scheduler
            .hint_warm_start(conversation_id, foreground);
    }

    /// 状态触发：Online/Offline/SyncStateChanged/RefreshSucceeded/AuthSucceeded。
    pub fn sync_scheduler_on_trigger(&self, trigger: FfiSyncTrigger) {
        self.sync_scheduler.on_trigger(trigger);
    }

    /// 取至多一个 single-lane action 或最早 wake 时刻（nowMs 为 host 单调时间）。
    pub fn sync_scheduler_next(&self, now_ms: u64) -> FfiSyncPoll {
        self.sync_scheduler.next(now_ms)
    }

    /// 报告 backfill 成功结果（四个 report 全部带 nowMs；retry/wake 以此刻计算）。
    pub fn sync_scheduler_report_backfill(
        &self,
        job_id: u64,
        now_ms: u64,
        result: FfiBackfillResult,
    ) -> Vec<FfiSyncEffect> {
        self.sync_scheduler.report_backfill(job_id, now_ms, result)
    }

    /// 报告 backfill 失败 facts（host 只搬运；classify/retry/terminal 由 scheduler 决定）。
    pub fn sync_scheduler_report_backfill_error(
        &self,
        job_id: u64,
        now_ms: u64,
        failure: FfiSyncFailure,
    ) -> Vec<FfiSyncEffect> {
        self.sync_scheduler
            .report_backfill_error(job_id, now_ms, failure)
    }

    /// 报告 warm-start 成功/stale 结果（保留 lastSeq/stale 供 crop/promote）。
    pub fn sync_scheduler_report_warm(
        &self,
        job_id: u64,
        now_ms: u64,
        result: FfiWarmStartOutcome,
    ) -> Vec<FfiSyncEffect> {
        self.sync_scheduler.report_warm(job_id, now_ms, result)
    }

    /// 报告 warm-start 失败 facts（transient/terminal/NotReady/Cancelled/Auth 由 scheduler 分类）。
    pub fn sync_scheduler_report_warm_error(
        &self,
        job_id: u64,
        now_ms: u64,
        failure: FfiSyncFailure,
    ) -> Vec<FfiSyncEffect> {
        self.sync_scheduler
            .report_warm_error(job_id, now_ms, failure)
    }

    /// 清空 scheduler 全部内存状态（host 登录成功路径的唯一 reset；FFI 生命周期点为兜底）。
    pub fn sync_scheduler_reset(&self) {
        self.sync_scheduler.reset();
    }

    // -----------------------------------------------------------------------
    // H2 notification rules (interface 18; pure NotificationGate sidecar)
    // -----------------------------------------------------------------------

    /// Shared notification rules (pure NotificationGate in runtime::notification_gate).
    ///
    /// Dispatch every relevant CoreEvent in the same ordered stream as messages/session state:
    /// MessageAppended / DeviceRequest / ReadUpdated, plus Reset at session boundaries. Reset
    /// must happen before later messages of the new/old session; do not reset from an independent
    /// sessionState collector (A1). The gate owns only in-memory dedupe/throttle state; no I/O,
    /// no persistence. now_ms is a host monotonic millisecond clock used only for message throttle.
    /// Returned content strings are canonical; Android must not rebuild copy. FfiCore state lives
    /// in the per-instance notification_gate sidecar and is cleared only by a Reset input.
    pub fn notification_dispatch(
        &self,
        input: FfiNotificationInput,
        host: FfiNotificationHost,
        now_ms: u64,
    ) -> FfiNotificationAction {
        self.notification_gate.dispatch(input, host, now_ms)
    }
}

#[uniffi::export]
impl FfiAttachmentDownload {
    /// 最新进度快照（线程安全；total=None 表示响应未提供 Content-Length）。响应快照共享 transfer 级进度；
    /// 新订阅加入 in-flight transfer 时从当前 transfer 进度开始；完成后不再变化。
    pub fn progress(&self) -> FfiAttachmentProgress {
        self.subscription.state.progress()
    }

    /// 取消本订阅（幂等、非阻塞、任意线程可调）：只移除本 subscription 的 interest；最后一个订阅者取消
    /// 才取消网络 task。queued/deferred 取消零网络；in-flight 由 cancel token 中止（permit 等 task 退出
    /// 才在 on_finished 释放）。返回后本订阅 wait_result 为 Cancelled（迟到的 commit 已完成除外）。
    pub fn cancel(&self) {
        self.manager.cancel_subscription(&self.subscription);
    }

    /// 阻塞等待本订阅结果：本订阅 destination 的写入字节数；失败/取消/代次失效按既有 FfiError 形态。
    /// 不持 Mutex<Core>；调用方必须放独立 IO 线程且不持 ffiGate；可重复读取（幂等）。
    pub fn wait_result(&self) -> Result<u64, FfiError> {
        self.subscription.state.wait_result()
    }

    /// 所属 transfer id（同 key 多订阅共享；0 = auto deferred 尚未被准入）。
    pub fn transfer_id(&self) -> u64 {
        self.subscription
            .binding
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .transfer_id
            .unwrap_or(0)
    }

    /// 本订阅 id（0 = auto deferred 尚未被准入）。
    pub fn subscription_id(&self) -> u64 {
        self.subscription
            .binding
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .subscription_id
            .unwrap_or(0)
    }

    /// v0.1/B2：成功订阅的宿主在完成 decode/preview/fanout 后调用，释放本订阅对 permit 的持有。
    /// 幂等（多次调用 no-op）；失败/取消/queued 的订阅无需也不影响。未调用时 handle drop 兜底 ack。
    /// 只有同一 transfer 的所有成功订阅都 ack（或 drop）后才 on_finished、派发下一个等待项。
    pub fn ack_processed(&self) {
        if !self.subscription.ack_once() {
            return;
        }
        self.manager.subscription_acknowledged(&self.subscription);
    }
}

impl Drop for FfiAttachmentDownload {
    /// 未显式 ack_processed 就 drop：兜底 ack（旧调用/旧测试不会悬挂；但要覆盖 decode 的完整 permit
    /// 边界必须请宿主在 decode/preview/fanout 完成后显式 ack_processed）。
    fn drop(&mut self) {
        if self.subscription.ack_once() {
            self.manager.subscription_acknowledged(&self.subscription);
        }
    }
}

#[derive(Debug, Clone, Copy, Default)]
struct DownloadSubscriptionBinding {
    subscription_id: Option<u64>,
    transfer_id: Option<u64>,
    deferred_id: Option<u64>,
}

struct DownloadSubscription {
    state: Arc<AttachmentDownloadState>,
    acked: AtomicBool,
    key: DownloadKey,
    file_id: String,
    dest_path: String,
    class: DownloadClass,
    binding: Mutex<DownloadSubscriptionBinding>,
    /// 创建时捕获的 ApiClient 句柄；首个订阅成为 transfer owner 时移入 TransferRuntime。
    initial_handle: Mutex<Option<AttachmentDownloadHandle>>,
}

impl DownloadSubscription {
    fn new(
        state: Arc<AttachmentDownloadState>,
        key: DownloadKey,
        file_id: String,
        dest_path: String,
        class: DownloadClass,
        handle: AttachmentDownloadHandle,
    ) -> Self {
        Self {
            state,
            acked: AtomicBool::new(false),
            key,
            file_id,
            dest_path,
            class,
            binding: Mutex::new(DownloadSubscriptionBinding::default()),
            initial_handle: Mutex::new(Some(handle)),
        }
    }

    fn binding_copy(&self) -> DownloadSubscriptionBinding {
        *self
            .binding
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    /// 只在首次 ack 返回 true（幂等；drop 与显式 ack 共用）。
    fn ack_once(&self) -> bool {
        !self.acked.swap(true, Ordering::SeqCst)
    }

    fn is_acked(&self) -> bool {
        self.acked.load(Ordering::SeqCst)
    }

    fn set_binding(&self, subscription_id: u64, transfer_id: u64) {
        let mut binding = self
            .binding
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        binding.subscription_id = Some(subscription_id);
        binding.transfer_id = Some(transfer_id);
        binding.deferred_id = None;
    }
}

/// FFI-05 测试 hook：commit precheck 后、prepare/rename 前的同步回调。
#[cfg(test)]
type TestDownloadCommitHook = Arc<dyn Fn(&str) + Send + Sync>;

/// task-73 测试 hook：cancel 读 binding 前触发（用于构造 drain 准入与 cancel 的竞态窗口）。
#[cfg(test)]
type TestDownloadCancelHook = Arc<dyn Fn() + Send + Sync>;

/// DownloadManager 的状态锁（只在短临界区持有；不持 Core Mutex 做网络/磁盘）。
struct DownloadManager {
    core: Arc<Mutex<Core>>,
    runtime: tokio::runtime::Handle,
    state: Mutex<DownloadState>,
    /// FFI-05：单一 commit 串行门（tokio FIFO Mutex）+ spawn_blocking 做真正的文件系统 IO。
    commit_gate: tokio::sync::Mutex<()>,
    #[cfg(test)]
    test_commit_hook: Mutex<Option<TestDownloadCommitHook>>,
    #[cfg(test)]
    test_cancel_before_lock_hook: Mutex<Option<TestDownloadCancelHook>>,
    /// task-73 测试：当前阻塞在 per-transfer ack Notify 上的 finish_success 数量（只读观测）。
    #[cfg(test)]
    ack_waiters: std::sync::atomic::AtomicUsize,
}

struct DownloadState {
    epoch: u64,
    scheduler: DownloadScheduler,
    transfers: HashMap<u64, DownloadTransferRuntime>,
    subscriptions: HashMap<u64, Arc<DownloadSubscription>>,
    deferred_auto: AutoDeferredQueue<Arc<DownloadSubscription>>,
}

struct DownloadTransferRuntime {
    file_id: String,
    generation: u64,
    handle: AttachmentDownloadHandle,
    cancel: watch::Sender<bool>,
    task_started: bool,
    subscribers: HashMap<u64, Arc<DownloadSubscription>>,
    last_progress: (u64, Option<u64>),
    /// task-73：每 transfer 独立 ack 通知；多 transfer 并发等 ack 时互不串线。
    ack_notify: Arc<tokio::sync::Notify>,
}

impl DownloadManager {
    fn new(core: Arc<Mutex<Core>>, runtime: tokio::runtime::Handle) -> Self {
        Self {
            core,
            runtime,
            state: Mutex::new(DownloadState {
                epoch: 0,
                scheduler: DownloadScheduler::new(),
                transfers: HashMap::new(),
                subscriptions: HashMap::new(),
                deferred_auto: AutoDeferredQueue::new(64),
            }),
            commit_gate: tokio::sync::Mutex::new(()),
            #[cfg(test)]
            test_commit_hook: Mutex::new(None),
            #[cfg(test)]
            test_cancel_before_lock_hook: Mutex::new(None),
            #[cfg(test)]
            ack_waiters: std::sync::atomic::AtomicUsize::new(0),
        }
    }

    fn lock_state(&self) -> MutexGuard<'_, DownloadState> {
        self.state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    fn lock_core(&self) -> MutexGuard<'_, Core> {
        lock_core(&self.core)
    }

    /// 启动一次下载订阅（FFI16）/旧 wrapper 的共同入口。返回的 subscription handle 即 FFI 对象。
    fn start(
        self: &Arc<Self>,
        file_id: String,
        dest_path: String,
        class: DownloadClass,
        origin: SubscribeOrigin,
    ) -> Result<Arc<FfiAttachmentDownload>, FfiError> {
        // 前置校验与旧路径一致：非法 fileId / 未运行 / 未配网络 / 未登录 → 相同 FfiError，不联网。
        let handle = {
            let mut core = self.lock_core();
            core.begin_attachment_download(&file_id)
                .map_err(FfiError::from)?
        };
        let key = DownloadKey::ChatAttachment(file_id.clone());
        let state = Arc::new(AttachmentDownloadState::default());

        let mut download_state = self.lock_state();
        let epoch = download_state.epoch;
        match download_state
            .scheduler
            .subscribe(key.clone(), class, origin)
        {
            Ok(ack) => {
                let subscription = Arc::new(DownloadSubscription::new(
                    state, key, file_id, dest_path, class, handle,
                ));
                let mut permits = register_subscription(&mut download_state, &subscription, ack);
                // task-73 ②：Explicit 启动成功时，把同 key 的所有 deferred auto **吸收**进这个新
                // transfer（scheduler active-join，单飞共享，不再第二次 HTTP）；只从 deferred 队列
                // 摘除同 key 条目，其它 key 的 deferred 顺序不动。作为对比：旧实现只 drain 队头，
                // 同 key deferred 不在队头时会残留；等 explicit on_finished 后再重试就会重复下载。
                if origin == SubscribeOrigin::Explicit {
                    permits.extend(absorb_deferred_auto_for_key_locked(
                        &mut download_state,
                        &subscription.key,
                    ));
                }
                drop(download_state);
                self.spawn_permits(permits);
                self.drain_deferred_auto();
                Ok(Arc::new(FfiAttachmentDownload {
                    manager: Arc::clone(self),
                    subscription,
                }))
            }
            Err(DownloadSchedulerError::AutoPrefetchDeferred { .. }) => {
                let subscription = Arc::new(DownloadSubscription::new(
                    state,
                    key.clone(),
                    file_id,
                    dest_path,
                    class,
                    handle,
                ));
                let deferred_id = match download_state.deferred_auto.enqueue(
                    key,
                    class,
                    Arc::clone(&subscription),
                ) {
                    Ok(id) => id,
                    Err(_) => {
                        drop(download_state);
                        return Err(FfiError::Backpressure {
                            reason: format!(
                                "auto download deferred queue full (epoch {epoch}): 请稍后再试"
                            ),
                        });
                    }
                };
                subscription
                    .binding
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner())
                    .deferred_id = Some(deferred_id);
                drop(download_state);
                Ok(Arc::new(FfiAttachmentDownload {
                    manager: Arc::clone(self),
                    subscription,
                }))
            }
            Err(error) => {
                drop(download_state);
                Err(download_scheduler_error_to_ffi(error))
            }
        }
    }

    /// 取消本订阅：deferred/queued 直接移除（零网络）；in-flight 只有最后订阅者才发 cancel token。
    ///
    /// task-73 ③：binding（deferred_id vs subscription_id）必须在 **state 锁内**重读；否则
    /// binding_copy→state 锁窗口里 drain 可能已把 deferred 准入成 subscription/transfer，
    /// cancel 仍拿旧 deferred_id → remove None → 误 no-op。锁内读后，dequeue/register 与
    /// cancel 的 binding 变更同锁串行，二者必得其一：要么移除 deferred，要么取消新 subscription。
    fn cancel_subscription(self: &Arc<Self>, subscription: &Arc<DownloadSubscription>) {
        if subscription.state.has_outcome() {
            return;
        }
        // 先 clone 再调用，确保 hook mutex guard 在 hook() 前释放（hook 可重入 cancel）。
        #[cfg(test)]
        let cancel_hook = self
            .test_cancel_before_lock_hook
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone();
        #[cfg(test)]
        if let Some(hook) = cancel_hook {
            hook();
        }
        let mut send_cancel: Option<watch::Sender<bool>> = None;
        let mut drain_deferred = false;
        {
            let mut state = self.lock_state();
            // 取到 state 锁后重查 outcome：hook/等待窗口里 drain 准入并快速成功时，晚到 cancel 不得
            // 再把已成功/已终结的 subscription 当活订阅取消（first-win 结果已有 outcome）。
            if subscription.state.has_outcome() {
                return;
            }
            let binding = subscription.binding_copy();
            if let Some(deferred_id) = binding.deferred_id {
                if state.deferred_auto.remove(deferred_id).is_none() {
                    // 同锁内不存在该 deferred → 只能是重复 cancel/已准入；重读 binding 再判定。
                    // （正常路径在锁内已读到新 binding；这里保留直接 return 以保持重复 cancel no-op。）
                    return;
                }
                if let Ok(mut binding) = subscription.binding.lock() {
                    binding.deferred_id = None;
                }
                subscription.state.finish(Err(FfiError::Cancelled));
                drop(state);
                return;
            }
            let Some(subscription_id) = binding.subscription_id else {
                return;
            };
            let Some(transfer_id) = binding.transfer_id else {
                return;
            };
            state.subscriptions.remove(&subscription_id);
            if let Some(transfer) = state.transfers.get_mut(&transfer_id) {
                transfer.subscribers.remove(&subscription_id);
            }
            let outcome = state.scheduler.cancel_subscription(subscription_id);
            subscription.state.finish(Err(FfiError::Cancelled));
            match outcome {
                CancelOutcome::Detached => {}
                CancelOutcome::CancelledQueued { transfer_id } => {
                    state.transfers.remove(&transfer_id);
                    drain_deferred = true;
                }
                CancelOutcome::CancelInFlight { transfer_id } => {
                    if let Some(transfer) = state.transfers.get(&transfer_id) {
                        send_cancel = Some(transfer.cancel.clone());
                    }
                }
                CancelOutcome::Noop => {}
            }
        }
        if let Some(sender) = send_cancel {
            let _ = sender.send(true);
        }
        if drain_deferred {
            self.drain_deferred_auto();
        }
    }

    /// B2/task-73：某个成功订阅 ack_processed 或 handle drop；**只**唤醒该订阅所属 transfer 的
    /// finish_success（per-transfer Notify；多类 transfer 同时等 ack 不串线）。
    fn subscription_acknowledged(&self, subscription: &Arc<DownloadSubscription>) {
        let Some(transfer_id) = subscription.binding_copy().transfer_id else {
            return; // deferred 尚未准入：is_acked 已置 true，准入后由成功收口直接使用。
        };
        let notify = {
            let state = self.lock_state();
            state
                .transfers
                .get(&transfer_id)
                .map(|transfer| Arc::clone(&transfer.ack_notify))
        };
        if let Some(notify) = notify {
            notify.notify_one();
        }
    }

    /// 容量恢复/取消后，从 adapter 的 deferred FIFO 逐个尝试 AutoPrefetch；成功后注册/唤醒。
    fn drain_deferred_auto(self: &Arc<Self>) {
        let mut permits: Vec<DownloadPermit> = Vec::new();
        {
            let mut state = self.lock_state();
            loop {
                let Some(subscription) = state
                    .deferred_auto
                    .peek_front()
                    .map(|entry| Arc::clone(&entry.payload))
                else {
                    break;
                };
                match state.scheduler.subscribe(
                    subscription.key.clone(),
                    subscription.class,
                    SubscribeOrigin::AutoPrefetch,
                ) {
                    Ok(ack) => {
                        state.deferred_auto.pop_front();
                        permits.extend(register_subscription(&mut state, &subscription, ack));
                    }
                    Err(DownloadSchedulerError::AutoPrefetchDeferred { .. }) => break,
                    Err(_) => {
                        state.deferred_auto.pop_front();
                        if let Ok(mut binding) = subscription.binding.lock() {
                            binding.deferred_id = None;
                        }
                        subscription.state.finish(Err(FfiError::Cancelled));
                    }
                }
            }
        }
        self.spawn_permits(permits);
    }

    /// 对 scheduler 新发的 permits 启动网络任务（每个 transfer 最多一次 task）。
    fn spawn_permits(self: &Arc<Self>, permits: Vec<DownloadPermit>) {
        for permit in permits {
            let job = {
                let mut state = self.lock_state();
                let epoch = state.epoch;
                let Some(transfer) = state.transfers.get_mut(&permit.transfer_id) else {
                    continue;
                };
                if transfer.task_started {
                    continue;
                }
                transfer.task_started = true;
                (
                    epoch,
                    transfer.file_id.clone(),
                    transfer.handle.clone(),
                    transfer.cancel.subscribe(),
                )
            };
            let (epoch, file_id, handle, cancel_rx) = job;
            let manager = Arc::clone(self);
            let guard = TransferTaskGuard {
                manager: Arc::clone(self),
                transfer_id: permit.transfer_id,
                epoch,
                armed: true,
            };
            let task_manager = Arc::clone(&manager);
            self.runtime.spawn(async move {
                let mut guard = guard;
                let task = std::panic::AssertUnwindSafe(task_manager.run_transfer(
                    permit.transfer_id,
                    epoch,
                    file_id,
                    handle,
                    cancel_rx,
                ));
                if FutureExt::catch_unwind(task).await.is_err() {
                    manager.task_aborted(permit.transfer_id, epoch);
                }
                guard.armed = false;
            });
        }
    }

    async fn run_transfer(
        self: Arc<Self>,
        transfer_id: u64,
        epoch: u64,
        file_id: String,
        handle: AttachmentDownloadHandle,
        mut cancel_rx: watch::Receiver<bool>,
    ) {
        let progress_manager = Arc::clone(&self);
        let on_progress = move |received: u64, total: Option<u64>| {
            progress_manager.report_progress(transfer_id, epoch, received, total);
        };
        let cancelled = async {
            loop {
                if *cancel_rx.borrow() {
                    return;
                }
                if cancel_rx.changed().await.is_err() {
                    return;
                }
            }
        };
        tokio::pin!(cancelled);
        let download = handle.download_with_progress(&file_id, &on_progress);
        tokio::pin!(download);
        let result = tokio::select! {
            biased;
            _ = &mut cancelled => None,
            result = &mut download => Some(result),
        };
        match result {
            None => self.finish_cancelled(transfer_id, epoch),
            Some(Ok(bytes)) => self.finish_success(transfer_id, epoch, bytes).await,
            Some(Err(error)) => self.finish_failure(transfer_id, epoch, error),
        }
    }

    fn report_progress(&self, transfer_id: u64, epoch: u64, received: u64, total: Option<u64>) {
        let subscribers = {
            let mut state = self.lock_state();
            if state.epoch != epoch {
                return;
            }
            let Some(transfer) = state.transfers.get_mut(&transfer_id) else {
                return;
            };
            transfer.last_progress.0 = transfer.last_progress.0.max(received);
            if total.is_some() {
                transfer.last_progress.1 = total;
            }
            transfer.subscribers.values().cloned().collect::<Vec<_>>()
        };
        for subscription in subscribers {
            subscription.state.report_progress(received, total);
        }
    }

    /// 成功：一次网络 bytes → 对每个 distinct destination 走单写者 commit lane；结果逐个回填。
    /// 新订阅可在 commit 期间 join（loop 重新收集未完成订阅者）；全部结束后才 on_finished。
    async fn finish_success(self: &Arc<Self>, transfer_id: u64, epoch: u64, bytes: Vec<u8>) {
        let bytes = Arc::new(bytes);
        let generation = {
            let state = self.lock_state();
            if state.epoch != epoch {
                return;
            }
            let Some(transfer) = state.transfers.get(&transfer_id) else {
                return;
            };
            transfer.generation
        };
        let mut committed: HashMap<String, Result<u64, FfiError>> = HashMap::new();

        loop {
            // 1) 给已有 commit 结果的订阅者回填最终 outcome。
            //    F7（review）：后加入订阅者的 assignment 也必须在 state 锁内做 epoch 检查并 finish，
            //    与 dispose 的 first-win 线性化（不能在锁外 finish(Ok) 被已完成的 dispose 抢先）。
            {
                let state = self.lock_state();
                if state.epoch != epoch {
                    return;
                }
                let Some(transfer) = state.transfers.get(&transfer_id) else {
                    return;
                };
                let assignments: Vec<(Arc<DownloadSubscription>, Result<u64, FfiError>)> = transfer
                    .subscribers
                    .values()
                    .filter(|subscription| !subscription.state.has_outcome())
                    .filter_map(|subscription| {
                        committed
                            .get(&subscription.dest_path)
                            .map(|result| (Arc::clone(subscription), result.clone()))
                    })
                    .collect();
                for (subscription, result) in assignments {
                    subscription.state.finish(result);
                }
            }

            // 2) 收集尚未 commit 的 destination。
            let pending_dests: Vec<String> = {
                let state = self.lock_state();
                if state.epoch != epoch {
                    return;
                }
                let Some(transfer) = state.transfers.get(&transfer_id) else {
                    return;
                };
                let mut missing = Vec::new();
                for subscription in transfer.subscribers.values() {
                    if subscription.state.has_outcome()
                        || committed.contains_key(&subscription.dest_path)
                        || missing.contains(&subscription.dest_path)
                    {
                        continue;
                    }
                    missing.push(subscription.dest_path.clone());
                }
                missing
            };
            if !pending_dests.is_empty() {
                for dest in pending_dests {
                    let result = self.commit_one(&dest, &bytes, generation, epoch).await;
                    // B7: postcheck（generation+epoch）与设置 outcome 在同一 state 短锁内完成。
                    // dispose 先获得锁→epoch 已变→删目标（若已写）并返回（dispose 已把状态置 Cancelled）；
                    // finish_success 先设好 Ok outcome→稍后 dispose 的 finish 是 first-win no-op，成功不被反杀。
                    let state = self.lock_state();
                    if state.epoch != epoch {
                        if result.is_ok() {
                            let _ = std::fs::remove_file(&dest);
                        }
                        return;
                    }
                    // 持 state+Core 两个短锁完成 generation 复核 + outcome 设置：认证代次在
                    // 判定与 finish 之间无法插入（与 test_lock().session().clear() 互斥）。
                    let core_guard = self.lock_core();
                    let generation_current =
                        core_guard.attachment_generation_is_current(generation);
                    let result = if generation_current {
                        result
                    } else {
                        if result.is_ok() {
                            let _ = std::fs::remove_file(&dest);
                        }
                        Err(FfiError::Cancelled)
                    };
                    committed.insert(dest.clone(), result.clone());
                    let subscriptions: Vec<Arc<DownloadSubscription>> = state
                        .transfers
                        .get(&transfer_id)
                        .map(|transfer| {
                            transfer
                                .subscribers
                                .values()
                                .filter(|subscription| {
                                    subscription.dest_path == dest
                                        && !subscription.state.has_outcome()
                                })
                                .cloned()
                                .collect()
                        })
                        .unwrap_or_default();
                    for subscription in subscriptions {
                        subscription.state.finish(result.clone());
                    }
                    drop(core_guard);
                    drop(state);
                }
                continue;
            }

            // 3) 所有当前订阅者都有 outcome（B2：成功订阅还要等 host ack_processed / handle drop）
            //    → 同一 state 短临界区判定并 on_finished；dispose 与 finalize 以 state 锁线性化。
            let mut permits_opt: Option<Vec<DownloadPermit>> = None;
            let mut wait_notify: Option<Arc<tokio::sync::Notify>> = None;
            {
                let mut state = self.lock_state();
                if state.epoch != epoch {
                    return;
                }
                let Some(transfer) = state.transfers.get(&transfer_id) else {
                    return;
                };
                let all_done = transfer
                    .subscribers
                    .values()
                    .all(|subscription| subscription.state.has_outcome());
                if all_done {
                    let all_acked = transfer.subscribers.values().all(|subscription| {
                        !subscription.state.outcome_is_ok() || subscription.is_acked()
                    });
                    if all_acked {
                        let subscription_ids: Vec<u64> =
                            transfer.subscribers.keys().copied().collect();
                        let permits = state.scheduler.on_finished(transfer_id);
                        state.transfers.remove(&transfer_id);
                        for subscription_id in subscription_ids {
                            state.subscriptions.remove(&subscription_id);
                        }
                        permits_opt = Some(permits);
                    } else {
                        // task-73：只等本 transfer 自己的 Notify；其它 transfer 的 ack 不会消费掉唤醒。
                        wait_notify = Some(Arc::clone(&transfer.ack_notify));
                    }
                }
            }
            if let Some(permits) = permits_opt {
                self.spawn_permits(permits);
                self.drain_deferred_auto();
                break;
            }
            if let Some(notify) = wait_notify {
                // notify_one 存 permit（单 waiter 每 transfer）；ack/dispose 在检查与 await 间到达不会丢唤醒。
                #[cfg(test)]
                self.ack_waiters.fetch_add(1, Ordering::SeqCst);
                notify.notified().await;
                #[cfg(test)]
                self.ack_waiters.fetch_sub(1, Ordering::SeqCst);
            }
            // 有新订阅者在切换窗口加入 → 再循环给它 commit / 回填。
        }
    }

    /// 失败：同一网络错误对当前所有订阅者生效；401/非401 统一出口每 transfer 只走一次。
    #[allow(unused_assignments)]
    fn finish_failure(self: &Arc<Self>, transfer_id: u64, epoch: u64, error: CoreError) {
        let generation = {
            let state = self.lock_state();
            if state.epoch != epoch {
                return;
            }
            let Some(transfer) = state.transfers.get(&transfer_id) else {
                return;
            };
            transfer.generation
        };
        let mapped = {
            let handled = self.lock_core().finish_attachment_download_error(
                generation,
                "net.attachment",
                &error,
            );
            if handled {
                FfiError::from(error)
            } else {
                FfiError::Cancelled
            }
        };
        let mut subscriptions: Vec<Arc<DownloadSubscription>> = Vec::new();
        let mut permits = Vec::new();
        {
            let mut state = self.lock_state();
            if state.epoch != epoch {
                return;
            }
            let Some(transfer) = state.transfers.remove(&transfer_id) else {
                return;
            };
            let subscription_ids: Vec<u64> = transfer.subscribers.keys().copied().collect();
            subscriptions.extend(transfer.subscribers.values().cloned());
            for subscription_id in subscription_ids {
                state.subscriptions.remove(&subscription_id);
            }
            permits = state.scheduler.on_finished(transfer_id);
        }
        for subscription in subscriptions {
            subscription.state.finish(Err(mapped.clone()));
        }
        self.spawn_permits(permits);
        self.drain_deferred_auto();
    }

    /// 取消/运行中被丢弃：finish 所有仍挂 subscriber 的 state 为 Cancelled，释放 slot，清理。
    #[allow(unused_assignments)]
    fn finish_cancelled(self: &Arc<Self>, transfer_id: u64, epoch: u64) {
        let mut subscriptions: Vec<Arc<DownloadSubscription>> = Vec::new();
        let mut permits = Vec::new();
        {
            let mut state = self.lock_state();
            if state.epoch != epoch {
                return;
            }
            let Some(transfer) = state.transfers.remove(&transfer_id) else {
                return;
            };
            let subscription_ids: Vec<u64> = transfer.subscribers.keys().copied().collect();
            subscriptions.extend(transfer.subscribers.values().cloned());
            for subscription_id in subscription_ids {
                state.subscriptions.remove(&subscription_id);
            }
            permits = state.scheduler.on_finished(transfer_id);
        }
        for subscription in subscriptions {
            subscription.state.finish(Err(FfiError::Cancelled));
        }
        self.spawn_permits(permits);
        self.drain_deferred_auto();
    }

    /// 任务 future 被 runtime drop / panic：唤醒挂起的 wait_result、把该 transfer 从 scheduler 摘除，
    /// 并且 **不丢 on_finished 返回的 permits**：继续 spawn 下一批 + drain deferred（task-73 ⑤）。
    /// 正常 dispose 先 epoch++ 时直接返回（不 spawn 到已关闭 runtime）；正常 finish 路径不受影响。
    #[allow(unused_assignments)]
    fn task_aborted(self: &Arc<Self>, transfer_id: u64, epoch: u64) {
        let mut subscriptions: Vec<Arc<DownloadSubscription>> = Vec::new();
        let mut permits = Vec::new();
        {
            let mut state = self.lock_state();
            if state.epoch != epoch {
                return;
            }
            let Some(transfer) = state.transfers.remove(&transfer_id) else {
                return;
            };
            let subscription_ids: Vec<u64> = transfer.subscribers.keys().copied().collect();
            subscriptions.extend(transfer.subscribers.values().cloned());
            for subscription_id in subscription_ids {
                state.subscriptions.remove(&subscription_id);
            }
            permits = state.scheduler.on_finished(transfer_id);
        }
        for subscription in subscriptions {
            subscription.state.finish(Err(FfiError::Cancelled));
        }
        // task-73 ⑤：abort 与 normal finish 同等归还许可/派发等待项，不把 permits 丢掉。
        self.spawn_permits(permits);
        self.drain_deferred_auto();
    }

    /// FFI-05 commit lane：全局单写者；generation 前后短锁复核；commit 全程不持 Core/state 锁。
    async fn commit_one(
        &self,
        dest_path: &str,
        bytes: &Arc<Vec<u8>>,
        generation: u64,
        epoch: u64,
    ) -> Result<u64, FfiError> {
        let _gate = self.commit_gate.lock().await;
        if self.lock_state().epoch != epoch {
            return Err(FfiError::Cancelled);
        }
        if !self
            .lock_core()
            .attachment_generation_is_current(generation)
        {
            return Err(FfiError::Cancelled);
        }

        #[cfg(test)]
        let commit_hook = self
            .test_commit_hook
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .clone();
        #[cfg(test)]
        if let Some(hook) = commit_hook {
            hook(dest_path);
        }

        let dest = dest_path.to_owned();
        let payload = Arc::clone(bytes);
        let result = tokio::task::spawn_blocking(move || {
            let prepared = prepare_attachment_write(&dest, &payload)?;
            prepared.commit()
        })
        .await
        .unwrap_or_else(|error| Err(storage_error(format!("附件写盘线程失败：{error}"))));
        // postcheck + 订阅 outcome 的最终判定由 finish_success 在同一 state 短临界区内完成
        // （B7：与 dispose 的 epoch++/finish(Cancelled) 线性化）。
        result
    }

    /// 生命周期 dispose（logout/wipe/换服/shutdown/AuthRequired）：清 scheduler、取消 tokens、所有
    /// 订阅状态 finish(Cancelled)、清 deferred、**唤醒所有等 ack 的 finish_success**；epoch++ 使迟到
    /// task 回调失效。task-73：等 ack 的 future 必须被唤醒并看到 epoch 已变而退出，否则 host 仍持
    /// handle 时会永久泄漏 task。
    fn dispose(&self) {
        let (states, senders, ack_notifies) = {
            let mut state = self.lock_state();
            state.epoch = state.epoch.wrapping_add(1);
            state.scheduler.clear();
            let mut states: Vec<Arc<AttachmentDownloadState>> = Vec::new();
            for subscription in state.subscriptions.values() {
                states.push(Arc::clone(&subscription.state));
            }
            for entry in state.deferred_auto.iter() {
                states.push(Arc::clone(&entry.payload.state));
            }
            let senders: Vec<watch::Sender<bool>> = state
                .transfers
                .values()
                .map(|transfer| transfer.cancel.clone())
                .collect();
            let ack_notifies: Vec<Arc<tokio::sync::Notify>> = state
                .transfers
                .values()
                .map(|transfer| Arc::clone(&transfer.ack_notify))
                .collect();
            state.transfers.clear();
            state.subscriptions.clear();
            state.deferred_auto.clear();
            (states, senders, ack_notifies)
        };
        for state in states {
            state.finish(Err(FfiError::Cancelled));
        }
        for sender in senders {
            let _ = sender.send(true);
        }
        // Wakes finish_success blocked on per-transfer ack wait; they re-check epoch and exit.
        for notify in ack_notifies {
            notify.notify_one();
        }
    }
}

struct TransferTaskGuard {
    manager: Arc<DownloadManager>,
    transfer_id: u64,
    epoch: u64,
    armed: bool,
}

impl Drop for TransferTaskGuard {
    fn drop(&mut self) {
        if self.armed {
            self.manager.task_aborted(self.transfer_id, self.epoch);
        }
    }
}

/// 注册 scheduler ack 到 manager maps（同时设置 subscription binding）；返回本次产生的全部 permits。
fn register_subscription(
    state: &mut DownloadState,
    subscription: &Arc<DownloadSubscription>,
    ack: SubscribeAck,
) -> Vec<DownloadPermit> {
    let is_new = matches!(
        ack.outcome,
        SubscribeOutcome::StartedWaiting | SubscribeOutcome::StartedInFlight
    );
    let initial_handle = subscription
        .initial_handle
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .take();
    if is_new {
        let handle = initial_handle.expect("new download transfer requires initial handle");
        let (cancel, _) = watch::channel(false);
        state.transfers.insert(
            ack.transfer_id,
            DownloadTransferRuntime {
                file_id: subscription.file_id.clone(),
                generation: handle.generation(),
                handle,
                cancel,
                task_started: false,
                subscribers: HashMap::new(),
                last_progress: (0, None),
                ack_notify: Arc::new(tokio::sync::Notify::new()),
            },
        );
    }
    subscription.set_binding(ack.subscription_id, ack.transfer_id);
    state
        .subscriptions
        .insert(ack.subscription_id, Arc::clone(subscription));
    if let Some(transfer) = state.transfers.get_mut(&ack.transfer_id) {
        transfer
            .subscribers
            .insert(ack.subscription_id, Arc::clone(subscription));
        let (received, total) = transfer.last_progress;
        subscription.state.report_progress(received, total);
    }
    ack.permits
}

/// task-73 ②：Explicit 新 transfer 成功后，把同 key 的全部 deferred auto 订阅挂到该 active transfer。
/// 返回这些 join 产生的 permits（promotion 命中空位时可能非空，宿主必须一并 spawn）。
fn absorb_deferred_auto_for_key_locked(
    state: &mut DownloadState,
    key: &DownloadKey,
) -> Vec<DownloadPermit> {
    let mut deferred_ids = Vec::new();
    for entry in state.deferred_auto.iter() {
        if &entry.key == key {
            deferred_ids.push(entry.id);
        }
    }
    let mut permits = Vec::new();
    for deferred_id in deferred_ids {
        let Some(subscription) = state.deferred_auto.remove(deferred_id) else {
            continue;
        };
        match state.scheduler.subscribe(
            subscription.key.clone(),
            subscription.class,
            SubscribeOrigin::AutoPrefetch,
        ) {
            Ok(ack) => permits.extend(register_subscription(state, &subscription, ack)),
            Err(_) => {
                // 仅异常兜底：显式 transfer 本应保证 active key 存在。若仍失败，不把 waiter 丢在
                // deferred 队列里悬着；以 Cancelled 收口（不产生额外 HTTP）。
                if let Ok(mut binding) = subscription.binding.lock() {
                    binding.deferred_id = None;
                }
                subscription.state.finish(Err(FfiError::Cancelled));
            }
        }
    }
    permits
}

fn download_scheduler_error_to_ffi(error: DownloadSchedulerError) -> FfiError {
    match error {
        DownloadSchedulerError::QueueFull {
            class,
            waiting,
            capacity,
        } => FfiError::Backpressure {
            reason: format!("下载队列已满，请稍后再试（{class:?} waiting={waiting}/{capacity}）"),
        },
        DownloadSchedulerError::AutoPrefetchDeferred { .. } => FfiError::Backpressure {
            reason: "auto download deferred".to_owned(),
        },
        DownloadSchedulerError::InvalidOrigin { .. } => FfiError::Protocol {
            code: "invalid_request".to_owned(),
            status: 400,
            server_message: "AutoPrefetch 仅允许 Interactive".to_owned(),
            retryable: false,
            details: None,
        },
    }
}

impl From<FfiDownloadClass> for DownloadClass {
    fn from(value: FfiDownloadClass) -> Self {
        match value {
            FfiDownloadClass::Interactive => Self::Interactive,
            FfiDownloadClass::ChatAttach => Self::ChatAttach,
            FfiDownloadClass::DriveBulk => Self::DriveBulk,
        }
    }
}

impl From<FfiDownloadOrigin> for SubscribeOrigin {
    fn from(value: FfiDownloadOrigin) -> Self {
        match value {
            FfiDownloadOrigin::Explicit => Self::Explicit,
            FfiDownloadOrigin::AutoPrefetch => Self::AutoPrefetch,
        }
    }
}

/// 每订阅的进度/终态快照。wait_result 用 Condvar（不持 Core/manager state）。
#[derive(Default)]
struct AttachmentDownloadState {
    snapshot: Mutex<AttachmentDownloadSnapshot>,
    done: Condvar,
}

#[derive(Default)]
struct AttachmentDownloadSnapshot {
    received: u64,
    total: Option<u64>,
    outcome: Option<Result<u64, FfiError>>,
}

impl AttachmentDownloadState {
    fn lock_snapshot(&self) -> MutexGuard<'_, AttachmentDownloadSnapshot> {
        self.snapshot
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    fn progress(&self) -> FfiAttachmentProgress {
        let snapshot = self.lock_snapshot();
        FfiAttachmentProgress {
            received: snapshot.received,
            total: snapshot.total,
        }
    }

    fn has_outcome(&self) -> bool {
        self.lock_snapshot().outcome.is_some()
    }

    fn outcome_is_ok(&self) -> bool {
        matches!(self.lock_snapshot().outcome, Some(Ok(_)))
    }

    /// 进度单调：只接受更大的 received；total 一旦已知不被 None 覆盖。
    fn report_progress(&self, received: u64, total: Option<u64>) {
        let mut snapshot = self.lock_snapshot();
        if snapshot.outcome.is_some() {
            return;
        }
        snapshot.received = snapshot.received.max(received);
        if total.is_some() {
            snapshot.total = total;
        }
    }

    fn finish(&self, outcome: Result<u64, FfiError>) {
        let mut snapshot = self.lock_snapshot();
        if snapshot.outcome.is_some() {
            return;
        }
        if let Ok(written) = &outcome {
            snapshot.received = *written;
        }
        snapshot.outcome = Some(outcome);
        self.done.notify_all();
    }

    fn wait_result(&self) -> Result<u64, FfiError> {
        let mut snapshot = self.lock_snapshot();
        loop {
            if let Some(outcome) = &snapshot.outcome {
                return outcome.clone();
            }
            snapshot = self
                .done
                .wait(snapshot)
                .unwrap_or_else(|poisoned| poisoned.into_inner());
        }
    }
}

/// 兼容旧 FFI-01 drop-guard 测试：spawn 后未被 poll 就被 drop runtime 时，wait_result 必须被唤醒。
#[cfg(test)]
struct AttachmentDownloadDropGuard {
    state: Arc<AttachmentDownloadState>,
}

#[cfg(test)]
impl Drop for AttachmentDownloadDropGuard {
    fn drop(&mut self) {
        self.state.finish(Err(FfiError::Cancelled));
    }
}

#[cfg(test)]
fn spawn_attachment_download_task<F>(
    runtime: &tokio::runtime::Runtime,
    state: Arc<AttachmentDownloadState>,
    task: F,
) where
    F: std::future::Future<Output = ()> + Send + 'static,
{
    let finish_guard = AttachmentDownloadDropGuard { state };
    runtime.spawn(async move {
        let _finish_guard = finish_guard;
        task.await;
    });
}

impl FfiCore {
    /// 启动内部实现（C1 `start_with_stores` 注入 stores/自动 configure；C2 `start` 内存/不 configure）。
    fn start_inner(
        config: FfiCoreConfig,
        effective_url: String,
        stores: Option<(Arc<dyn FfiKeyStore>, Arc<dyn FfiSecretStore>)>,
        auto_configure: bool,
    ) -> Result<Arc<Self>, FfiError> {
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .thread_name("pod-core-ffi")
            .enable_all()
            .build()
            .map_err(|_| FfiError::Internal {
                incident_id: "ffi-runtime-init".to_owned(),
            })?;
        let (core_config, identity) = config.into_core_parts_with_url(effective_url.clone());
        let mut core = Core::start(core_config, identity).map_err(FfiError::from)?;
        if let Some((key_store, secret_store)) = stores {
            core.install_key_store(Arc::new(FfiKeyStoreAdapter::new(key_store)));
            core.install_secret_store(Arc::new(FfiSecretStoreAdapter::new(secret_store)));
        }
        if auto_configure {
            let entered = runtime.enter();
            if let Err(error) = core.configure_server(&effective_url) {
                tracing::warn!(%error, "FFI start: configure_server 失败，网络层未配置");
            }
            drop(entered);
        }
        let inner = Arc::new(Mutex::new(core));
        let upload_manager = Arc::new(UploadManager::new(
            Arc::clone(&inner),
            runtime.handle().clone(),
        ));
        let download_manager = Arc::new(DownloadManager::new(
            Arc::clone(&inner),
            runtime.handle().clone(),
        ));
        Ok(Arc::new(Self {
            inner,
            runtime,
            upload_manager,
            download_manager,
            sync_scheduler: SyncSchedulerManager::new(),
            notification_gate: NotificationGateManager::new(),
        }))
    }

    /// 取锁并忽略 poison：FFI 调用内的 panic 已被 uniffi 捕获（android/05 §2.3），
    /// 数据仍由内核单线程持有，继续可用比直接 abort 更符合宿主预期。
    fn lock(&self) -> MutexGuard<'_, Core> {
        lock_core(&self.inner)
    }
}

/// 独立状态/Core 锁（poison 忽略：FFI 调用内异常处理后仍保持可用，与既有口径一致）。
fn lock_core(core: &Mutex<Core>) -> MutexGuard<'_, Core> {
    core.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
}

impl Drop for FfiCore {
    /// 释放前尽力停内核（停 SSE + 发 Shutdown）；`shutdown()` 已调用时 `is_running=false` 跳过。
    /// `runtime` 字段在内核之后 drop（字段按声明顺序），SSE 任务随 runtime 关闭而终止。
    fn drop(&mut self) {
        // 先取消下载订阅/唤醒 waitResult（旧 P0 Drop 守卫之外的新 manager 路径）。
        self.download_manager.dispose();
        self.sync_scheduler.reset();
        let mut core = self.lock();
        if core.is_running() {
            let _ = core.stop();
        }
    }
}

/// 测试用：进入内核锁（安装 mock transport / 直接驱动 core；调用期间不得再调其它 `FfiCore` 方法）。
#[cfg(test)]
impl FfiCore {
    pub(super) fn test_lock(&self) -> MutexGuard<'_, Core> {
        self.lock()
    }

    /// FFI-05 测试：在 commit lane 的 precheck 之后、prepare/rename 之前注入阻塞/计数 hook。
    pub(super) fn set_download_commit_hook_for_test(&self, hook: Option<TestDownloadCommitHook>) {
        *self
            .download_manager
            .test_commit_hook
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = hook;
    }

    /// task-73 测试：cancel 在取 state 锁前触发（用于让 drain 先准入 deferred 的竞态窗口）。
    pub(super) fn set_download_cancel_before_lock_hook_for_test(
        &self,
        hook: Option<TestDownloadCancelHook>,
    ) {
        *self
            .download_manager
            .test_cancel_before_lock_hook
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = hook;
    }

    /// task-73 测试：当前阻塞在 per-transfer ack Notify 上的 finish_success 任务数。
    pub(super) fn download_ack_waiters_for_test(&self) -> usize {
        self.download_manager.ack_waiters.load(Ordering::SeqCst)
    }
}

/// 认证成功后尽力启动 SSE 同步（失败只告警，不使认证失败；契约 §6.5）。
fn start_sync_best_effort(runtime: &tokio::runtime::Runtime, core: &mut Core) {
    core.stop_sync();
    let handle = runtime.handle();
    if let Err(error) = core.start_sync_authenticated(handle) {
        tracing::warn!(%error, "FFI: SSE 同步监督器启动失败（非致命）");
    }
}

fn storage_error(detail: impl Into<String>) -> FfiError {
    FfiError::Local {
        kind: FfiLocalErrorKind::Storage,
        detail: detail.into(),
    }
}

/// 把已下载字节准备为同目录临时文件（不提交）：父目录必须存在；失败尽力清理临时文件；
/// 不记录完整目标路径（只记字节数/错误）。commit 必须在代次仍有效时调用。
struct PreparedAttachmentWrite {
    tmp: std::path::PathBuf,
    dest: std::path::PathBuf,
    written: u64,
}

impl PreparedAttachmentWrite {
    /// 删除旧目标并 rename 临时文件（调用方必须已锁定认证代次）。
    fn commit(mut self) -> Result<u64, FfiError> {
        if self.dest.exists()
            && let Err(error) = std::fs::remove_file(&self.dest)
        {
            return Err(storage_error(format!("替换旧附件缓存失败：{error}")));
        }
        if let Err(error) = std::fs::rename(&self.tmp, &self.dest) {
            return Err(storage_error(format!("提交附件缓存失败：{error}")));
        }
        self.tmp = std::path::PathBuf::new();
        Ok(self.written)
    }
}

impl Drop for PreparedAttachmentWrite {
    fn drop(&mut self) {
        if !self.tmp.as_os_str().is_empty() {
            let _ = std::fs::remove_file(&self.tmp);
        }
    }
}

/// 把已下载字节原子写入宿主指定路径：同目录临时文件 → 删除旧目标 → rename。
///
/// 父目录必须存在；不创建任意目录。失败尽力清理临时文件；不记录完整目标路径（只记字节数/错误）。
#[cfg(test)]
pub(super) fn write_attachment_atomically(dest_path: &str, bytes: &[u8]) -> Result<u64, FfiError> {
    prepare_attachment_write(dest_path, bytes)?.commit()
}

/// 锁外写临时文件（校验路径、父目录、写入并 flush）；提交见 [`PreparedAttachmentWrite::commit`]。
fn prepare_attachment_write(
    dest_path: &str,
    bytes: &[u8],
) -> Result<PreparedAttachmentWrite, FfiError> {
    use std::fs::OpenOptions;
    use std::io::Write as _;
    use std::path::Path;
    use std::time::{SystemTime, UNIX_EPOCH};

    let dest = Path::new(dest_path);
    if dest.as_os_str().is_empty() {
        return Err(storage_error("附件目标路径为空"));
    }
    let parent = dest
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
        .ok_or_else(|| storage_error("附件目标路径缺少父目录"))?;
    if !parent.is_dir() {
        return Err(storage_error("附件目标目录不存在"));
    }
    let file_name = dest
        .file_name()
        .and_then(|name| name.to_str())
        .filter(|name| !name.is_empty())
        .unwrap_or("attachment");
    let stamp = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_nanos())
        .unwrap_or(0);
    let tmp = parent.join(format!(
        ".{file_name}.{}.{stamp}.podpart",
        std::process::id()
    ));

    let write_result = (|| -> std::io::Result<()> {
        let mut file = OpenOptions::new().write(true).create_new(true).open(&tmp)?;
        file.write_all(bytes)?;
        file.flush()?;
        Ok(())
    })();
    if let Err(error) = write_result {
        let _ = std::fs::remove_file(&tmp);
        return Err(storage_error(format!("写入附件临时文件失败：{error}")));
    }
    Ok(PreparedAttachmentWrite {
        tmp,
        dest: dest.to_path_buf(),
        written: bytes.len() as u64,
    })
}

/// 单条会话 → FFI 摘要（补齐本地 `read_seq`；仅 group 填 settings）。
fn conversation_summary(
    core: &Core,
    conversation: crate::db::Conversation,
) -> Result<FfiConversationSummary, FfiError> {
    let read_seq = core
        .conversation_read_seq(&conversation.conversation_id)
        .map_err(FfiError::from)?;
    Ok(conversation_to_ffi(&conversation, read_seq))
}

/// 批量映射会话摘要（逐条补齐 `read_seq`；`read_seq` 来自本地游标，缺失为 0）。
fn collect_conversations(
    core: &Core,
    conversations: Vec<crate::db::Conversation>,
) -> Result<Vec<FfiConversationSummary>, FfiError> {
    let mut out = Vec::with_capacity(conversations.len());
    for conversation in conversations {
        let read_seq = core
            .conversation_read_seq(&conversation.conversation_id)
            .map_err(FfiError::from)?;
        out.push(conversation_to_ffi(&conversation, read_seq));
    }
    Ok(out)
}

/// 附件 usage → FFI 快照（字段一一对应；cleanup/usage/upload 同一口径）。
fn attachment_usage_to_ffi(usage: &crate::net::AttachmentUsage) -> FfiAttachmentUsage {
    FfiAttachmentUsage {
        used_bytes: usage.used_bytes,
        quota_bytes: usage.quota_bytes,
        file_count: usage.file_count,
    }
}

/// `usize → u32` 饱和转换（不在 FFI 边界裸截断计数）。
fn count_to_u32(count: usize) -> u32 {
    u32::try_from(count).unwrap_or(u32::MAX)
}

/// 启动自检信息（业务版本；Kotlin 侧在 `start` 成功后记录一次即可）。
#[uniffi::export]
#[must_use]
pub fn ffi_abi_info() -> FfiAbiInfo {
    abi_info(FFI_INTERFACE_VERSION)
}

#[cfg(test)]
mod drop_guard_tests {
    use super::*;
    use std::future::pending;
    use std::sync::mpsc;
    use std::time::Duration;

    /// FFI-01：守卫必须在 future 创建（spawn）时就存在；若任务在首次 poll 前随 runtime 被丢弃，
    /// wait_result 也必须被唤醒为 Cancelled，不能永久等 Condvar。
    #[test]
    fn drop_guard_is_armed_before_first_poll() {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("current-thread runtime");
        let state = Arc::new(AttachmentDownloadState::default());
        let waiting = Arc::clone(&state);
        let (tx, rx) = mpsc::channel();
        let waiter = std::thread::spawn(move || {
            let _ = tx.send(waiting.wait_result());
        });
        spawn_attachment_download_task(&runtime, Arc::clone(&state), pending::<()>());
        // current_thread runtime 从未 block_on；spawned future 一次也没有被 poll，drop 即丢弃它。
        drop(runtime);
        let outcome = rx
            .recv_timeout(Duration::from_secs(1))
            .expect("drop runtime 后 wait_result 必须被唤醒");
        assert_eq!(outcome, Err(FfiError::Cancelled));
        waiter.join().expect("wait_result thread");
    }
}
