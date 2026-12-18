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
//!     fun listAgents(): List<FfiAgentSummary>
//!     fun createAgent(name: String, visibility: String?): FfiAgentSummary
//!     fun updateAgent(agentId: String, name: String?, visibility: String?): FfiAgentSummary
//!     fun deleteAgent(agentId: String)
//!     fun ensureDmAgentConversation(agentId: String): String
//!     fun listMoments(limit: UInt, cursor: String?): FfiMomentPage
//!     fun createMoment(text: String, agentId: String?): FfiMoment
//!     fun updateMoment(momentId: String, text: String): FfiMoment
//!     fun deleteMoment(momentId: String)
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

use std::sync::{Arc, Condvar, Mutex, MutexGuard};

use futures_util::FutureExt;
use tokio::sync::watch;

use crate::db::MessageAnchor;
use crate::error::CoreError;
use crate::moments::CreateMomentRequest;
use crate::runtime::{AttachmentDownloadHandle, Core};

use super::convert::{
    abi_info, auth_outcome_to_ffi, conversation_to_ffi, earlier_page_to_ffi, login_outcome_to_ffi,
    stored_identity_to_ffi,
};
use super::dto::{
    FfiAbiInfo, FfiAgentSummary, FfiAttachmentProgress, FfiAuthSession, FfiBackfillResult,
    FfiConversationSummary, FfiCoreConfig, FfiDeviceInfo, FfiEvent, FfiLoginResult, FfiMessage,
    FfiMessagePage, FfiMoment, FfiMomentPage, FfiNewDeviceEnrollment, FfiPendingRequest,
    FfiStoredIdentity,
};
use super::error::{FfiError, FfiLocalErrorKind};
use super::store::{FfiKeyStore, FfiKeyStoreAdapter, FfiSecretStore, FfiSecretStoreAdapter};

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
pub const FFI_INTERFACE_VERSION: u32 = 9;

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
}

/// 一次可取消的附件下载句柄（interface 9；由 `FfiCore::start_attachment_download_to_path` 返回）。
///
/// 采用**进度快照读取**（不引入 Kotlin→Rust 回调）：`progress()` 返回原子更新的最新
/// [`FfiAttachmentProgress`]，`total=None` 表示响应未提供 `Content-Length`；`cancel()` 幂等、
/// 任意线程可调；`wait_result()` 阻塞等待最终结果（成功字节数/既有 `FfiError`；取消/代次
/// 变化均返回 [`FfiError::Cancelled`]）。`wait_result()` **不持 `Mutex<Core>`**，但会阻塞
/// 调用线程，Kotlin 必须放独立 IO 线程（`Dispatchers.IO`）且**不持 `ffiGate`**。
/// 丢弃/关闭本对象不隐式取消后台 task；中止请显式调用 `cancel()`。
#[derive(uniffi::Object)]
pub struct FfiAttachmentDownload {
    /// 进度/取消/结果共享状态（只碰独立状态锁，不持 `Mutex<Core>`）。
    state: Arc<AttachmentDownloadState>,
    /// 取消广播：后台 task 在 `tokio::select!` 中监听，并立即 drop 下载 future。
    cancel: watch::Sender<bool>,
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
        let mut core = self.lock();
        let entered = self.runtime.enter();
        let result = core.configure_server(&base_url).map_err(FfiError::from);
        drop(entered);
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
        let mut core = self.lock();
        let mut out = Vec::new();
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
        out.extend(core.poll_events(limit).into_iter().map(FfiEvent::from));
        out
    }

    /// 关闭内核（幂等；发最终 `Shutdown` 事件后不再投递）。
    ///
    /// 不销毁 tokio runtime（`FfiCore` 被 Kotlin `destroy()`/GC 释放时随之 drop）；
    /// 可重复调用；`isRunning()` 之后为 `false`。
    pub fn shutdown(&self) -> Result<(), FfiError> {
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
        let mut core = self.lock();
        self.runtime.block_on(core.logout()).map_err(FfiError::from)
    }

    /// 清空本机账号数据（`Core::wipe`）：停同步、清会话/token/已知密钥/入网暂存密钥、
    /// 删库与缓存并重开空库、清空旧事件队列，发 `SessionStateChanged(LoggedOut)` +
    /// `ConversationsChanged(0)`；保留 running/net/server/config。
    ///
    /// Kotlin 随后 `keyStore.clearAll()` / `secretStore.clearAll()`（清 `identity/` 残留）。
    pub fn wipe(&self) -> Result<(), FfiError> {
        self.lock().wipe().map_err(FfiError::from)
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

    /// 上报已读（本地推进 + 上报；`ReadUpdated` / `ConversationChanged` 由后续事件/合成给出）。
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
    // 附件（M3；1.0 只收不发：下载到宿主指定路径，不跨 FFI 传大字节）
    // -----------------------------------------------------------------------

    /// 下载聊天附件 `GET /attachments/{fileId}` 并原子写入 `dest_path`，返回写入字节数。
    ///
    /// 契约：`docs/pod-app-android/14-M4契约.md` §2.2（下载异步化）与
    /// `11-M2收尾与M3契约.md` §ATT-1。
    ///
    /// # 锁与并发（M4 §2.2）
    ///
    /// - **网络 I/O 与写盘期间不持 `Mutex<Core>`**：短锁 `begin_attachment_download` 校验
    ///   `fileId`/运行/网络/token 并取 `AttachmentDownloadHandle`（克隆 `ApiClient` + 捕获
    ///   认证代次）→ 释锁 → `runtime.block_on(handle.download(file_id))` → 成功再短锁核对
    ///   代次 → 锁外 `write_attachment_atomically`。下载挂起期间其它 FFI 命令 / `pollEvents` /
    ///   发送 / 刷新 / backfill 均可正常拿锁执行；
    /// - **Kotlin 侧也不得持 `ffiGate`** 调用本方法（独立下载通道；Android 侧改造不在本 crate）。
    ///
    /// # 语义（保持既有错误形态/原子写）
    ///
    /// - 只接受 32 位小写 hex `fileId`（core 校验；非法 → `Protocol(400 invalid_request)`）；
    /// - `dest_path` 由宿主提供且父目录必须已存在；只在成功后把临时文件 rename 到目标，
    ///   失败不留半成品。IO 失败 → `Local(Storage)`；不新增错误变体；
    /// - 结果按**认证代次**（`AuthSession::generation`）收口：
    ///   - 成功但代次已变（下载期间登出/换服/重登）→ 不写目标文件，返回 [`FfiError::Cancelled`]；
    ///   - 失败且代次已变 → 丢弃旧结果（不 `note_net_error`、不清新 token、不发事件），
    ///     返回 [`FfiError::Cancelled`]；
    ///   - 失败且代次未变 → 短锁 `finish_attachment_download_error` 走既有
    ///     `note_net_error("net.attachment", …)`：401 清 token/停同步/发 `Event::AuthRequired`
    ///     并返回 `AuthRequired`；非 401（404/Transport/5xx…）入队
    ///     `Event::Error{scope:"net.attachment"}` 并返回对应 `FfiError`；
    /// - 前置校验失败（非法 fileId / 未配置网络 / 未登录）在准备句柄时直接返回对应
    ///   `FfiError`（不联网；其中"已 configure 未登录" → `AuthRequired(login_required)`）。
    pub fn download_attachment_to_path(
        &self,
        file_id: String,
        dest_path: String,
    ) -> Result<u64, FfiError> {
        // 1) 短锁准备句柄（校验 + 克隆 ApiClient + 捕获认证代次）；之后立刻释放 core 锁。
        let handle = {
            let mut core = self.lock();
            core.begin_attachment_download(&file_id)
                .map_err(FfiError::from)?
        };
        let generation = handle.generation();

        // 2) 锁外网络 I/O（不持 Mutex<Core>）：挂起期间事件泵/其它命令照常。
        let bytes = match self.runtime.block_on(handle.download(&file_id)) {
            Ok(bytes) => bytes,
            Err(error) => {
                // 3) 失败回 core（短锁）：仅代次未变才走统一 note_net_error 出口；
                //    代次已变（登出/换服/重登）→ 丢弃，返回 Cancelled，不污染新会话。
                return Err(finish_attachment_download_failure(
                    &self.inner,
                    generation,
                    error,
                ));
            }
        };

        // 4) 成功：短锁核对认证代次 → 锁外原子写盘（临时文件 → rename；失败不留半成品）。
        finish_attachment_download_success(&self.inner, generation, &dest_path, &bytes)
    }

    /// 启动一次**可取消、可读进度**的附件下载到 `dest_path`（interface 9）。
    ///
    /// # 设计与线程
    ///
    /// - 采用「可取消句柄 + 原子进度快照」：不引入 Kotlin→Rust 进度回调（避免跨 FFI
    ///   回调重入/异常传播）；Kotlin 通过 [`FfiAttachmentDownload::progress`] 读
    ///   [`FfiAttachmentProgress`]（`received` 单调，`total` 未知为 `None`），通过
    ///   [`FfiAttachmentDownload::cancel`] 请求取消；
    /// - 本方法**同步完成与旧 `download_attachment_to_path` 相同的前置校验/错误**（非法
    ///   `file_id` / 未配置网络 / 未登录等，不联网），短锁 `begin_attachment_download` 后
    ///   立即返回；网络下载与原子写盘在 `FfiCore` 自有 runtime 后台 task 完成，期间
    ///   **不持 `Mutex<Core>`**（只在失败收口与成功前代次核对时短锁）；
    /// - 取消通过 `tokio::sync::watch` 在 `tokio::select!` 中 drop 下载 future 实现；
    ///   写盘提交前生效 → 不写目标/不留 `.podpart`，`wait_result` 返回
    ///   [`FfiError::Cancelled`]（不新增错误变体）；认证代次变化（登出/换服/重登）同样返回
    ///   `Cancelled` 且不写盘。失败仍经 `finish_attachment_download_error` 走既有
    ///   `note_net_error("net.attachment", …)` 出口；
    /// - [`FfiAttachmentDownload::wait_result`] 阻塞等待结果，**不持 Core 锁**；Kotlin 必须
    ///   放独立 IO 线程（`Dispatchers.IO`）并**不持 `ffiGate`**（与旧方法同一独立下载通道）。
    ///   `progress`/`cancel` 线程安全、随时可调；写盘已开始后到达的 `cancel` 视为晚到
    ///   （以 `wait_result` 最终结果为准）；结果可重复读取（幂等）。
    pub fn start_attachment_download_to_path(
        &self,
        file_id: String,
        dest_path: String,
    ) -> Result<Arc<FfiAttachmentDownload>, FfiError> {
        // 1) 短锁：与旧方法一致的同步前置校验并取句柄（不联网/不写盘）。
        let handle = {
            let mut core = self.lock();
            core.begin_attachment_download(&file_id)
                .map_err(FfiError::from)?
        };
        let generation = handle.generation();

        // 2) 独立共享状态 + 取消广播；返回句柄后后台 task 在 FfiCore runtime 执行。
        let state = Arc::new(AttachmentDownloadState::default());
        let (cancel, cancel_rx) = watch::channel(false);
        let core_state = Arc::clone(&self.inner);
        let task_state = Arc::clone(&state);
        let guard_state = Arc::clone(&state);
        let task = async move {
            let task = std::panic::AssertUnwindSafe(run_attachment_download_task(
                core_state, handle, generation, file_id, dest_path, task_state, cancel_rx,
            ));
            if FutureExt::catch_unwind(task).await.is_err() {
                guard_state.finish(Err(FfiError::Internal {
                    incident_id: "ffi-attachment-download-panic".to_owned(),
                }));
            }
        };
        spawn_attachment_download_task(&self.runtime, Arc::clone(&state), task);
        Ok(Arc::new(FfiAttachmentDownload { state, cancel }))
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

    /// 更新 agent（`name`/`visibility` 均可空，空表示不改）。
    pub fn update_agent(
        &self,
        agent_id: String,
        name: Option<String>,
        visibility: Option<String>,
    ) -> Result<FfiAgentSummary, FfiError> {
        let mut core = self.lock();
        let agent = self
            .runtime
            .block_on(core.update_agent(&agent_id, name.as_deref(), visibility.as_deref()))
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
}

#[uniffi::export]
impl FfiAttachmentDownload {
    /// 最新进度快照（线程安全；`total=None` 表示响应未提供 Content-Length）。
    ///
    /// `received` 单调不减（只在更大的 `received` 到来时推进）；下载成功后的最终值等于
    /// `wait_result` 返回的写入字节数。随时可调，不持 `Mutex<Core>`。
    pub fn progress(&self) -> FfiAttachmentProgress {
        self.state.progress()
    }

    /// 请求取消（幂等、非阻塞、可在任意线程调用）。
    ///
    /// 在写盘提交前生效 → 不写目标/不留 `.podpart`，`wait_result` 返回
    /// [`FfiError::Cancelled`]；在 `wait_result` 等待前/等待中调用均有效。若下载已进入
    /// 写盘提交，取消晚到（以 `wait_result` 最终结果为准）。重复调用无副作用。
    pub fn cancel(&self) {
        self.state.request_cancel();
        let _ = self.cancel.send(true);
    }

    /// 阻塞等待下载结果：成功返回写入字节数；失败与旧 `download_attachment_to_path`
    /// 同一 `FfiError` 形态；取消/认证代次变化返回 [`FfiError::Cancelled`]。
    ///
    /// **不持 `Mutex<Core>`**，但会阻塞调用线程；Kotlin 必须放独立 IO 线程
    /// （`Dispatchers.IO`），**不得持 `ffiGate`**。可在 `cancel()` 之前或之后调用：
    /// 等待中 `cancel()` 也会让本次等待返回 `Cancelled`；同一结果可重复读取（幂等）。
    pub fn wait_result(&self) -> Result<u64, FfiError> {
        self.state.wait_result()
    }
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
        Ok(Arc::new(Self {
            inner: Arc::new(Mutex::new(core)),
            runtime,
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

/// 附件下载失败收口（新旧 FFI 出口共用）：仅认证代次未变才走 `note_net_error` 出口；
/// 代次已变（登出/换服/重登）丢弃旧结果并返回 [`FfiError::Cancelled`]。
fn finish_attachment_download_failure(
    core: &Mutex<Core>,
    generation: u64,
    error: CoreError,
) -> FfiError {
    let handled = {
        let mut core = lock_core(core);
        core.finish_attachment_download_error(generation, "net.attachment", &error)
    };
    if handled {
        FfiError::from(error)
    } else {
        FfiError::Cancelled
    }
}

/// 已收到完整字节后的统一成功出口：写临时文件（锁外）→ **在会话锁内**再次核对认证代次并 commit。
///
/// commit 与会话 `set`/`clear` 共用同一锁，因此“代次校验 + rename”和登出/换服线性化：
/// 切换先发生则删除临时文件并返回 Cancelled；commit 先完成则文件属于有效代次。
fn finish_attachment_download_success(
    core: &Mutex<Core>,
    generation: u64,
    dest_path: &str,
    bytes: &[u8],
) -> Result<u64, FfiError> {
    let still_current = {
        let core = lock_core(core);
        core.attachment_generation_is_current(generation)
    };
    if !still_current {
        return Err(FfiError::Cancelled);
    }
    let prepared = prepare_attachment_write(dest_path, bytes)?;
    let committed =
        lock_core(core).with_current_attachment_generation(generation, move || prepared.commit());
    match committed {
        Some(outcome) => outcome,
        None => Err(FfiError::Cancelled),
    }
}

/// future 被 runtime 丢弃时保证 [`AttachmentDownloadState`] 有终态并唤醒 `wait_result`。
/// `finish` 幂等：正常已收尾后再 drop 不会覆盖原结果。
struct AttachmentDownloadDropGuard {
    state: Arc<AttachmentDownloadState>,
}

impl Drop for AttachmentDownloadDropGuard {
    fn drop(&mut self) {
        self.state.finish(Err(FfiError::Cancelled));
    }
}

/// 在 `FfiCore` 自有 runtime 上启动一次附件下载 task。
///
/// Drop 守卫由本 helper 统一安装；调用方只需传入下载任务本体。
fn spawn_attachment_download_task<F>(
    runtime: &tokio::runtime::Runtime,
    state: Arc<AttachmentDownloadState>,
    task: F,
) where
    F: std::future::Future<Output = ()> + Send + 'static,
{
    // 守卫必须在 spawn **之前**构造并 move 进 future（捕获字段）：async 块体内的 `let`
    // 要等首次 poll 才执行；若刚 spawn 的 future 在首 poll 前被 runtime 丢弃，那时 `Drop` 仍要运行，
    // 才能保证 state 有终态并唤醒阻塞的 wait_result(Condvar)。
    let finish_guard = AttachmentDownloadDropGuard { state };
    runtime.spawn(async move {
        let _finish_guard = finish_guard;
        task.await;
    });
}

/// `FfiAttachmentDownload` 的独立共享状态（**不持** `Mutex<Core>`；锁内不做网络/磁盘 I/O）。
struct AttachmentDownloadState {
    snapshot: Mutex<AttachmentDownloadSnapshot>,
    done: Condvar,
}

#[derive(Default)]
struct AttachmentDownloadSnapshot {
    received: u64,
    total: Option<u64>,
    /// 写盘提交前收到取消请求；与 `begin_commit` 同一把状态锁线性化。
    cancel_requested: bool,
    outcome: Option<Result<u64, FfiError>>,
}

impl Default for AttachmentDownloadState {
    fn default() -> Self {
        Self {
            snapshot: Mutex::new(AttachmentDownloadSnapshot::default()),
            done: Condvar::new(),
        }
    }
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

    /// 进度单调：只接受更大的 `received`；`total` 一旦已知不被 `None` 覆盖。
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

    fn request_cancel(&self) {
        let mut snapshot = self.lock_snapshot();
        if snapshot.outcome.is_none() {
            snapshot.cancel_requested = true;
        }
    }

    /// 写目标前在状态锁内检查取消（与 `request_cancel` 线性化）；`true` 之后开始提交，
    /// 晚到的取消不会回滚已提交写盘。
    fn begin_commit(&self) -> bool {
        let snapshot = self.lock_snapshot();
        snapshot.outcome.is_none() && !snapshot.cancel_requested
    }

    fn finish(&self, outcome: Result<u64, FfiError>) {
        let mut snapshot = self.lock_snapshot();
        if snapshot.outcome.is_some() {
            return;
        }
        if let Ok(written) = &outcome {
            // 成功时最终进度等于写入字节数（即使传输层未回调最后一次进度）。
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

/// 后台下载 task：`select!` 监听取消 → drop 下载 future；成功仅在取消/代次核对后原子写盘；
/// 失败短锁回 core 走既有错误出口。全程不持 `Mutex<Core>` 做网络/磁盘 I/O。
#[allow(clippy::too_many_arguments)]
async fn run_attachment_download_task(
    core_state: Arc<Mutex<Core>>,
    handle: AttachmentDownloadHandle,
    generation: u64,
    file_id: String,
    dest_path: String,
    state: Arc<AttachmentDownloadState>,
    mut cancel_rx: watch::Receiver<bool>,
) {
    let progress_state = Arc::clone(&state);
    let on_progress = move |received: u64, total: Option<u64>| {
        progress_state.report_progress(received, total);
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
        _ = &mut cancelled => {
            state.finish(Err(FfiError::Cancelled));
            return;
        }
        result = &mut download => result,
    };
    match result {
        Ok(bytes) => {
            if !state.begin_commit() {
                state.finish(Err(FfiError::Cancelled));
                return;
            }
            let outcome =
                finish_attachment_download_success(&core_state, generation, &dest_path, &bytes);
            state.finish(outcome);
        }
        Err(error) => {
            let mapped = finish_attachment_download_failure(&core_state, generation, error);
            state.finish(Err(mapped));
        }
    }
}

impl Drop for FfiCore {
    /// 释放前尽力停内核（停 SSE + 发 Shutdown）；`shutdown()` 已调用时 `is_running=false` 跳过。
    /// `runtime` 字段在内核之后 drop（字段按声明顺序），SSE 任务随 runtime 关闭而终止。
    fn drop(&mut self) {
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
