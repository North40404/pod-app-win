//! `Core` 运行时门面：启动/停止、本地写路径、同步事件分发与只读查询。
//!
//! # 职责（core/01 §5–§7）
//!
//! - **生命周期**：`start`（打开账号库 → 修复 outbox → 置 `Idle` → 发 `SessionStarted`）
//!   与 `stop`（取消同步/根取消令牌 → 阶段置 `Idle` → 发 `Shutdown`）；磁盘库与内存库两种
//!   启动形态共享同一实现；
//! - **本地写路径**：[`Core::append_local_message`] 乐观落库（消息 + outbox 单事务，由
//!   `db::LocalDb::create_pending_message` 保证）→ 发 `MessageAppended`；
//!   [`Core::send_failed`] 是失败重投入口（`failed → pending` + outbox `queued`）；
//! - **同步事件**：[`Core::apply_sync_event`] 把 `SyncEvent` 分发到 `db` 与
//!   [`MessageIndex`]（内存只读镜像），并在写事务提交后产出 `Event`（core/02 D-C2-10）；
//!   [`Core::apply_pending_sync_events`] 从注入的 `SyncEventSink` 队列批量取出后分发；
//! - **门面**：`Command`/`Query`/`Event` 最小集，`poll_events`/`drain_events`/`snapshot`
//!   只读消费。
//!
//! # 线程与并发（core/01 §7）
//!
//! `LocalDb` 是单连接（非 `Sync`），因此 `Core` 由宿主在**单线程**持有并同步调用
//! （桌面 UI 线程 / Android 单协程）；内核后台任务通过 `sync` 模块的 `SyncEventSink`
//! 投递事件，宿主定期 `apply_pending_sync_events` 消费。真正的「自持 tokio runtime +
//! actor 调度」在 P2 接入；本批次先提供可测的同步门面，语义不变。
//!
//! `Core` **不**直接联网、不创建 runtime、不持有 UI 类型；同步监督任务由宿主在自己的
//! `tokio` 句柄上用 [`Core::start_sync`] 挂载（`sync::spawn_supervisor`）。

use std::collections::{HashMap, VecDeque};
use std::sync::Arc;
use std::sync::mpsc;
use std::time::{Duration, Instant};

use crate::config::CoreConfig;
use crate::crypto::{
    DeviceKey, KeyId, KeyStore, RecoverySeed, SecretStore, TokenRecord,
    build_approve_device_message, build_device_request_message, build_recover_message,
    build_recovery_proof_message, canonical_roles, key_store_error, normalize_account_id,
    password_sha256_hex, remove_token, save_token,
};
use crate::db::{
    self, ConversationUpsert, DbOptions, LocalDb, MessageRow, MessageState, OptimisticMessage,
    PendingMessage, Settlement, SyncPhase as DbSyncPhase, WindowStateRow,
};
use crate::error::CoreError;
use crate::messages::{self, ClientMsgId};
use crate::moments::{
    self, CreateMomentRequest, Moment, MomentCursor, MomentPage, MomentStore as _, NewMoment,
    snapshot_from_ref, validate_create, validate_moment_id, validate_moment_text,
};
use crate::net::{
    ATTACHMENT_CLEANUP_SCOPES, AccountProfile, AddGroupMemberRequest, ApiClient,
    AttachmentCleanupPreview, AttachmentCleanupResult, AttachmentUsage, AuthSession,
    CreateAgentRequest, CreateGroupRequest, DeviceInfo, DeviceRequestApproveResponse,
    DeviceRequestCreateRequest, DeviceRequestStatus, GroupSettings, GroupSettingsPatch,
    HttpTransport, InfoLimits, MessageAnchor, RecoveryProof, RenameGroupRequest, ReqwestTransport,
    SessionInfo, SyncResponse, UpdateAgentRequest, UpdateProfileRequest, UploadAttachmentResponse,
    dto::DeviceRegistration, dto::RegisterRequest,
};
use crate::protocol::errors::{ErrorDetails, codes};
use crate::protocol::frames::StateReason;
use crate::protocol::types::{
    AttachmentKind, ConversationListResponse, Message, MessageAttachment, Role, SendMessageRequest,
    SendMessageResponse, Sender, SenderKind,
};
use crate::sync::SseClientConfig;
use crate::sync::{
    BackfillReason, BackfillRequest, CancelToken, ConversationCursors, Cursors, MessageIndex,
    SyncDeps, SyncEvent, SyncEventSink, SyncHandle, SyncPhase as ConnectionPhase, SyncStatus,
    TokenProvider,
};

use super::agents::{self, AgentSummary};
use super::backfill::{BackfillOutcome, MAX_BACKFILL_PAGES};
use super::command::Command;
use super::enrollment::{
    DeviceEnrollmentInfo, PendingEnrollment, STATE_APPROVED, STATE_EXPIRED, STATE_INVALIDATED,
    STATE_PENDING, STATE_REJECTED, is_terminal_state,
};
use super::event::{Event, SessionState};
use super::message_context::{
    MessageContextFetchOutcome, MessageContextHandle, MessageContextWindow, build_context_messages,
    context_error_code, empty_context_window,
};
use super::net::{
    AuthOutcome, CoreNetwork, LoginOutcome, META_ACCOUNT_ID, META_ACCOUNT_PROFILE, META_DEVICE_ID,
    META_KEY_ID, META_SERVER_ORIGIN, is_usable_stored_identity, load_account_profile,
    load_stored_identity, normalize_device_platform, send_request_from_row,
    upsert_from_conversation, upsert_from_sync,
};
use super::query::{CoreIdentity, Diagnostics, EarlierPage, Query, QueryOutcome, Snapshot};

/// UI 事件队列上限（core/01 §7 不变量 6：4096；超限丢最旧并告警）。
pub const EVENT_QUEUE_LIMIT: usize = 4096;

/// 单次查询分页条数上限（草案 §4.5 冻结）。
pub const MAX_QUERY_LIMIT: u32 = crate::protocol::MAX_PAGE_LIMIT;

/// task-4：每会话自动同步/回填窗口默认条数（不是 cache.message_window=500）。
pub const SYNC_WINDOW_MESSAGES: i64 = 200;

/// task-4：一次 warm-start 的结果（host 只读，不读/算水位）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WarmStartOutcome {
    pub conversation_id: String,
    pub fetched: u32,
    pub applied: u32,
    pub head_seq: Option<i64>,
    pub last_seq: i64,
    pub recv_seq: i64,
    pub synced_seq: i64,
    pub local_floor_seq: i64,
    pub stale: bool,
}

impl WarmStartOutcome {
    fn stale(conversation_id: &str) -> Self {
        Self {
            conversation_id: conversation_id.to_owned(),
            fetched: 0,
            applied: 0,
            head_seq: None,
            last_seq: 0,
            recv_seq: 0,
            synced_seq: 0,
            local_floor_seq: 0,
            stale: true,
        }
    }
}

/// task-4：显式按需回源更早一页的结果（独立于本地分页 has_more）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OlderHistoryOutcome {
    pub conversation_id: String,
    pub fetched: u32,
    pub applied: u32,
    pub head_seq: Option<i64>,
    pub tail_seq: Option<i64>,
    pub local_floor_seq: i64,
    pub server_has_more: bool,
    pub retained_from_seq: Option<i64>,
}

/// 本地缺口对账节流间隔（D-BF10，默认 30s；`docs/pod-app-android/14-M4契约.md` §1.2）。
///
/// 两处使用：`reconcile_backfill_gaps_if_due` 的全局扫描间隔（距上次扫描不足则跳过），
/// 以及「同一缺口 `(conversation_id, after_seq, until_seq)` 30s 内最多重新投递一次」。
pub const BACKFILL_RECONCILE_INTERVAL: Duration = Duration::from_secs(30);

/// 附件磁盘缓存子目录（相对 `data_dir`）：`cache/attachments`（task-89）。
///
/// 与 `files` 模块的 `cache/files/<kind>/<aa>/<file_id>` 命名空间**分开**：附件按
/// `cache/attachments/<file_id>` 平铺（UI 侧 `attachments` 模块负责原子写与大小/条数 LRU）。
pub const ATTACHMENTS_CACHE_SUBDIR: &str = "cache/attachments";

/// 附件磁盘缓存目录：`<data_dir>/cache/attachments`（只拼路径，不创建目录）。
///
/// 宿主/worker 共用同一 helper，避免两边各写一份路径公式（core/02 §2.1）。
#[must_use]
pub fn attachments_cache_dir(data_dir: impl AsRef<std::path::Path>) -> std::path::PathBuf {
    data_dir.as_ref().join("cache").join("attachments")
}

/// 内核门面（单线程持有；持有本地库、配置、同步句柄与取消令牌）。
pub struct Core {
    config: CoreConfig,
    identity: CoreIdentity,
    /// 最近一次认证/资料更新/`/sync` 返回的本人资料；随 `meta.account_profile_json` 持久化。
    account_profile: Option<AccountProfile>,
    db: LocalDb,
    index: MessageIndex,
    events: VecDeque<Event>,
    sync_events: mpsc::Receiver<SyncEvent>,
    sync_sink: Arc<dyn SyncEventSink>,
    sync: Option<SyncHandle>,
    cancel: CancelToken,
    request_seq: u64,
    running: bool,
    last_phase: ConnectionPhase,
    /// 最近一次认证失效/主动登出/换服后为 `true`；期间晚到的 `ConnectionChanged(Terminal)`
    /// 被丢弃并保持 Offline，直到 `accept_token` 重新认证成功（EX-1：AuthRequired → OFFLINE）。
    auth_invalidated: bool,
    /// 网络客户端（`configure_server`/`install_transport` 之后才有）。
    net: Option<CoreNetwork>,
    /// 内存认证会话（token 生命周期；与 `net` 客户端共享同一 `Arc`）。
    session: AuthSession,
    /// 设备密钥存储（平台实现注入；默认内存实现，供测试/临时会话）。
    key_store: Arc<dyn KeyStore>,
    /// token 安全存储（平台实现注入；默认内存实现；token 明文只在 `SecretStore` 与内存会话）。
    secret_store: Arc<dyn SecretStore>,
    /// 注册/找回/入网时上送的设备平台（`None` = 不上送）。
    ///
    /// 宿主能力而非账号数据：`wipe`/`configure_server` 不重置；由
    /// [`Core::set_device_platform`] 设置（Android 传 `android`；服务端据此分配默认设备名）。
    device_platform: Option<String>,
    /// 启动时注入的初始身份（`wipe` 复位用；M2-a，ffi-contract §2.5.3/§3.1.5）。
    initial_identity: CoreIdentity,
    /// 新设备入网 pending 记录（仅内存；`requestToken` 不落盘/不跨 FFI，M2-a）。
    pending_enrollments: HashMap<String, PendingEnrollment>,
    /// 本地缺口对账（D-BF10）：上次扫描时间（`None` = 本次同步会话尚未扫描）。
    /// `reconcile_backfill_gaps_if_due` 以它做 30s 全局节流；`stop_sync`/新监督器复位。
    reconcile_last_scan: Option<Instant>,
    /// 本地缺口对账（D-BF10）：已投递缺口 `(conversation_id, after_seq, until_seq)` → 投递时间。
    /// 同一缺口 30s 内不重复投递；已消失的缺口在下一次扫描时清除。
    reconcile_gap_emitted: HashMap<(String, i64, i64), Instant>,
    /// 最近一次 /info.limits 缓存（None = 用默认兜底；`from_server=false`）。
    attachment_limits: Option<InfoLimits>,
    /// 最近一次上传响应/GET usage 的缓存（None = 未知，getter 返回零值）。
    attachment_usage: Option<AttachmentUsage>,
}

/// 鉴权附件下载句柄（M4 附件下载异步化基础设施；`docs/pod-app-android/14-M4契约.md` §2.2）。
///
/// 由 [`Core::begin_attachment_download`] / [`Core::attachment_download_handle`] 在短锁内创建：
/// 克隆 `ApiClient`（共享传输 + 共享 `AuthSession`）并捕获创建时的
/// [`AuthSession::generation`]。句柄**不持 `Core` 锁、不引用 `Core` 状态**，`Clone + Send + Sync`，
/// 可在释放内核锁后于 FFI 调用线程或后台线程执行 [`Self::download`]。
///
/// 调用方约定（与宿主既有错误出口一致）：
/// - 失败：短锁回 core 调 [`Core::finish_attachment_download_error`]（仅代次相同才
///   `note_net_error`；代次已变则丢弃旧结果）；
/// - 成功：提交目标文件前用 [`Core::attachment_generation_is_current`]（或
///   [`Self::generation`]）核对；代次已变（登出/换服/重登）不得写目标。
#[derive(Clone)]
pub struct AttachmentDownloadHandle {
    /// 创建时克隆的 API 客户端（共享 `HttpTransport` 与 `AuthSession`）。
    client: ApiClient,
    /// 创建时捕获的 `AuthSession::generation()`。
    generation: u64,
}

impl AttachmentDownloadHandle {
    /// 创建句柄时捕获的认证代次（[`AuthSession::generation`]）。
    #[must_use]
    pub fn generation(&self) -> u64 {
        self.generation
    }

    /// 下载附件字节：`GET /attachments/{id}`（只认 `Authorization` 头；无 Range/206）。
    ///
    /// 与 [`Core::download_attachment`] 同一请求语义：先做**无状态**的 `fileId` 校验
    /// （32 位小写 hex，非法 → 协议 400 `invalid_request`；不改变既有校验口径），再调用
    /// [`ApiClient::download_attachment`]；**不持 `Core` 锁**、不读写 core 状态/事件/游标。
    /// 401 以 `CoreError::AuthRequired` 返回，由调用方在核对代次后经
    /// [`Core::finish_attachment_download_error`] 统一处理。
    pub async fn download(&self, file_id: &str) -> Result<Vec<u8>, CoreError> {
        self.download_with_progress(file_id, &|_, _| {}).await
    }

    /// 同 [`Self::download`]，但通过流式传输回报下载进度（`received`, `total` 可未知）。
    ///
    /// 宿主在后台线程 `select!` 取消时直接 drop 本 future 即可中止网络请求；
    /// 本句柄仍不持 `Core` 锁。
    pub async fn download_with_progress(
        &self,
        file_id: &str,
        progress: &(dyn Fn(u64, Option<u64>) + Send + Sync),
    ) -> Result<Vec<u8>, CoreError> {
        validate_attachment_file_id(file_id)?;
        self.client
            .download_attachment_with_progress(file_id, progress)
            .await
    }
}

impl std::fmt::Debug for AttachmentDownloadHandle {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("AttachmentDownloadHandle")
            .field("generation", &self.generation)
            .finish_non_exhaustive()
    }
}

/// `Core::prepare_send` 的结果（FLOW-PERF-01：发送的本地准备阶段 vs 网络阶段拆分）。
///
/// - `Settled(row)`：已终态（例如幂等命中 `synced`），不再发网络；
/// - `Network { client, conversation_id, request }`：HTTP 交给宿主网络 runtime 的独立
///   任务；返回后调 [`Core::finish_send`] 结算（同 `clientMsgId` 幂等）。
pub enum SendAttempt {
    /// 已有可复用的终态本地行。
    Settled(MessageRow),
    /// 待发送：共享 `AuthSession` 的 `ApiClient` 克隆 + 请求。
    Network {
        /// 网络客户端克隆。
        client: ApiClient,
        /// 目标会话 id。
        conversation_id: String,
        /// 已构造好的发送请求。
        request: SendMessageRequest,
    },
}

/// 上传限制/使用量快照（attachment-send-contract §5.4；core 唯一缓存，FFI 只投影）。
///
/// `from_server=false` 表示尚未 refresh /info，四个数值是协议默认兜底（不阻塞上传）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AttachmentLimitsSnapshot {
    /// 单文件上限（字节）。
    pub file_max_bytes: u64,
    /// 账号聊天附件配额（字节）。
    pub attachment_quota_bytes: u64,
    /// pending 附件 TTL（毫秒）。
    pub attachment_pending_ttl_ms: u64,
    /// 单条消息附件数上限。
    pub max_attachments_per_message: u32,
    /// 是否来自服务端 /info（false = 默认兜底）。
    pub from_server: bool,
}

impl Default for AttachmentLimitsSnapshot {
    fn default() -> Self {
        Self {
            file_max_bytes: u64::try_from(crate::net::DEFAULT_FILE_MAX_BYTES).unwrap_or(0),
            attachment_quota_bytes: u64::try_from(crate::net::DEFAULT_ATTACHMENT_QUOTA_BYTES)
                .unwrap_or(0),
            attachment_pending_ttl_ms: u64::try_from(crate::net::DEFAULT_ATTACHMENT_PENDING_TTL_MS)
                .unwrap_or(0),
            max_attachments_per_message: crate::net::DEFAULT_MAX_ATTACHMENTS_PER_MESSAGE,
            from_server: false,
        }
    }
}

impl AttachmentLimitsSnapshot {
    fn from_info(limits: &InfoLimits) -> Self {
        // 契约 §6.1：/info.limits 缺字段 → 该字段回退协议默认（非 0），from_server 仍 true。
        let defaults = Self::default();
        let positive_u64 = |value: i64, fallback: u64| {
            if value > 0 {
                u64::try_from(value).unwrap_or(fallback)
            } else {
                fallback
            }
        };
        Self {
            file_max_bytes: positive_u64(limits.file_max_bytes, defaults.file_max_bytes),
            attachment_quota_bytes: positive_u64(
                limits.attachment_quota_bytes,
                defaults.attachment_quota_bytes,
            ),
            attachment_pending_ttl_ms: positive_u64(
                limits.attachment_pending_ttl_ms,
                defaults.attachment_pending_ttl_ms,
            ),
            max_attachments_per_message: if limits.max_attachments_per_message > 0 {
                limits.max_attachments_per_message
            } else {
                defaults.max_attachments_per_message
            },
            from_server: true,
        }
    }
}

/// 锁外流式上传句柄：短锁取得 ApiClient + 认证代次，网络期间不持 Core 锁。
///
/// 由 [`Core::attachment_upload_handle`] 构造；失败/成功统一由调用方核对 generation 后提交。
#[derive(Clone)]
pub struct AttachmentUploadHandle {
    client: ApiClient,
    generation: u64,
}

impl AttachmentUploadHandle {
    /// 创建句柄时捕获的认证代次。
    #[must_use]
    pub fn generation(&self) -> u64 {
        self.generation
    }

    /// 流式上传一文件（旧 upload_attachment 的 streaming 版本）。
    ///
    /// 不持 Core 锁；progress 为节流后 0..=total；cancel 触发或 drop future 中止。
    #[allow(clippy::too_many_arguments)]
    pub async fn upload_file(
        &self,
        file_name: &str,
        source_path: &std::path::Path,
        upload_id: Option<&str>,
        progress: &(dyn Fn(u64, u64) + Send + Sync),
        cancel: &CancelToken,
    ) -> Result<UploadAttachmentResponse, CoreError> {
        self.client
            .upload_attachment_file(file_name, source_path, upload_id, progress, cancel)
            .await
    }

    /// best-effort 删除 pending 附件（取消/移除 Ready 后；调用方忽略 404）。
    pub async fn delete_pending(&self, file_id: &str) -> Result<(), CoreError> {
        self.client.delete_attachment(file_id).await
    }
}

impl Core {
    /// 启动内核（打开 `config.profile_db_path()` 账号库）。
    ///
    /// 顺序（core/02 §12）：校验配置/身份 → 创建数据目录骨架 → 打开库（PRAGMA → 迁移 →
    /// `quick_check`，损坏库隔离）→ 修复上次进程残留（`sending → retry`）→ 阶段置 `Idle`
    /// （重启不假装在线，core/02 §9）→ 发 `SessionStarted`。
    pub fn start(config: CoreConfig, identity: CoreIdentity) -> Result<Self, CoreError> {
        validate_identity(&identity)?;
        config
            .validate()
            .map_err(|error| CoreError::Config(error.to_string()))?;
        config
            .ensure_data_dirs()
            .map_err(|error| CoreError::Storage(format!("创建数据目录失败：{error}")))?;
        let db =
            LocalDb::open_with_options(config.profile_db_path(), &DbOptions::from_config(&config))?;
        Self::finish_start(config, identity, db)
    }

    /// 启动内存库内核（单元测试/临时会话；不创建目录、不落盘）。
    pub fn start_in_memory(config: CoreConfig, identity: CoreIdentity) -> Result<Self, CoreError> {
        validate_identity(&identity)?;
        let db = LocalDb::open_in_memory()?;
        Self::finish_start(config, identity, db)
    }

    fn finish_start(
        config: CoreConfig,
        identity: CoreIdentity,
        mut db: LocalDb,
    ) -> Result<Self, CoreError> {
        let repaired = db.repair_outbox_on_startup()?;
        if repaired > 0 {
            tracing::info!(repaired, "启动恢复：outbox sending → retry");
        }
        // FLOW-PERF-04：上次进程崩溃/断电时没机会结算的 pending 消息 → failed（可重试），
        // 否则它会永久显示「发送中」且无人消费它的 outbox。正常退出走 send_failed，不会触发这里。
        let interrupted = db.fail_interrupted_sends_on_startup()?;
        if interrupted > 0 {
            tracing::info!(
                interrupted,
                "启动恢复：中断的 pending 消息 → failed（可重试）"
            );
        }
        db.set_sync_phase(DbSyncPhase::Idle)?;
        let account_profile = load_account_profile(&db)?;
        let (sender, receiver) = mpsc::channel();
        let initial_identity = identity.clone();
        let mut core = Self {
            config,
            identity,
            account_profile,
            db,
            index: MessageIndex::new(),
            events: VecDeque::new(),
            sync_events: receiver,
            sync_sink: Arc::new(sender),
            sync: None,
            cancel: CancelToken::new(),
            request_seq: 0,
            running: true,
            last_phase: ConnectionPhase::Offline,
            auth_invalidated: false,
            net: None,
            session: AuthSession::new(),
            key_store: Arc::new(crate::crypto::InMemoryKeyStore::new()),
            secret_store: Arc::new(crate::crypto::InMemorySecretStore::new()),
            device_platform: None,
            initial_identity,
            pending_enrollments: HashMap::new(),
            reconcile_last_scan: None,
            reconcile_gap_emitted: HashMap::new(),
            attachment_limits: None,
            attachment_usage: None,
        };
        // CORE-07：启动从 DB 已确认消息重建分类器镜像（pending 无 message_id，不进入索引）。
        for (message_id, conversation_id, seq) in core.db.message_index_entries()? {
            core.index
                .record_identity(&message_id, &conversation_id, seq);
        }
        core.emit(Event::SessionStarted {
            account_id: core.identity.account_id.clone(),
            device_id: core.identity.device_id.clone(),
        });
        tracing::info!(
            account_id = %core.identity.account_id,
            device_id = %core.identity.device_id,
            "pod-core 已启动"
        );
        Ok(core)
    }

    /// 在宿主 `tokio` 句柄上挂载同步监督任务（`sync::spawn_supervisor`）。
    ///
    /// 事件出口与消息分类器被替换为内核自己的 `SyncEventSink` 与 [`MessageIndex`]；
    /// 宿主用 [`Core::apply_pending_sync_events`] 消费。**不创建 runtime**（core/01 §5）。
    pub fn start_sync(
        &mut self,
        runtime: &tokio::runtime::Handle,
        mut deps: SyncDeps,
    ) -> Result<(), CoreError> {
        self.ensure_running()?;
        if self.sync.is_some() {
            return Err(not_ready("同步监督器已在运行；先 stop_sync"));
        }
        // 新监督器不继承旧队列：旧监督器尚未 apply 的事件（旧 AuthRequired/Terminal/缺口中补）
        // 不得在新同步会话里生效（停止/换服/重新登录后旧队列不得出现）。
        while self.sync_events.try_recv().is_ok() {}
        // 新同步会话重新开始本地缺口对账节流（D-BF10）：上一次会话的投递时间不沿用。
        self.reconcile_last_scan = None;
        self.reconcile_gap_emitted.clear();
        deps.sink = Arc::clone(&self.sync_sink);
        deps.classifier = Arc::new(self.index.clone());
        let handle = crate::sync::spawn_supervisor(runtime, deps)?;
        self.sync = Some(handle);
        Ok(())
    }

    /// 取消同步监督任务（宿主登出/切账号/换服/重新认证；幂等）。
    ///
    /// 同时**排空** `sync_events` 队列：被取消的旧监督器已入队但尚未 apply 的事件
    /// （如 `AuthRequired` 之后的 `ConnectionChanged(Terminal)`、旧缺口的 `BackfillNeeded`）
    /// 不得在停止/换服/重新登录后被应用到新会话（EX-1/EX-3）。
    pub fn stop_sync(&mut self) {
        if let Some(handle) = self.sync.take() {
            handle.cancel();
        }
        while self.sync_events.try_recv().is_ok() {}
        // 旧同步会话结束：本地缺口对账节流状态一并复位（重新认证/重连后强制对账可立即投递）。
        self.reconcile_last_scan = None;
        self.reconcile_gap_emitted.clear();
    }

    /// 关闭内核：取消同步/根取消令牌 → 清空内存 token → 阶段置 `Idle` → 发 `Shutdown`；幂等。
    pub fn stop(&mut self) -> Result<(), CoreError> {
        if !self.running {
            return Ok(());
        }
        self.running = false;
        self.cancel.cancel();
        self.stop_sync();
        self.session.clear();
        self.attachment_limits = None;
        self.attachment_usage = None;
        self.last_phase = ConnectionPhase::Offline;
        self.db.set_sync_phase(DbSyncPhase::Idle)?;
        self.emit(Event::Shutdown);
        tracing::info!("pod-core 已停止");
        Ok(())
    }

    /// 是否仍在运行（`stop` 后为 false）。
    #[must_use]
    pub fn is_running(&self) -> bool {
        self.running
    }

    /// 当前账号身份。
    #[must_use]
    pub fn identity(&self) -> &CoreIdentity {
        &self.identity
    }

    /// 本地库中持久化的网络身份（账号/设备/密钥 `keyId`）；未注册过设备时返回 `None`。
    ///
    /// 宿主启动时用它把平台 `KeyStore`（Windows DPAPI / Android Keystore）绑定到账号，
    /// 从而在进程重启后仍能用设备密钥挑战登录（core/03 §5.3）；只读查询，不发网络。
    pub fn stored_identity(&self) -> Result<Option<super::net::StoredIdentity>, CoreError> {
        self.ensure_running()?;
        super::net::load_stored_identity(&self.db)
    }

    /// 本地 `meta` 中持久化的服务端 origin（`net.serverOrigin`）；未注册/未绑定过返回 `None`。
    ///
    /// 供宿主做换服短路（ffi-contract §3.1.6 / 客户端契约 R17/N4）：`stored_identity()` 的
    /// 设备密钥只对同一 origin 有效；`server_origin != 当前 baseUrl` 时宿主应直接按
    /// `DeviceNotRegistered` 引导注册/找回/入网，避免把旧 key 发往新服。只读本地库，不发网络。
    pub fn stored_server_origin(&self) -> Result<Option<String>, CoreError> {
        self.ensure_running()?;
        Ok(self.db.meta_get(META_SERVER_ORIGIN)?)
    }

    /// 启动配置（只读）。
    #[must_use]
    pub fn config(&self) -> &CoreConfig {
        &self.config
    }

    /// 当前同步连接状态（未挂载监督器时返回 `offline`）。
    #[must_use]
    pub fn sync_status(&self) -> SyncStatus {
        self.sync
            .as_ref()
            .map_or_else(SyncStatus::offline, SyncHandle::status)
    }

    /// 发 Command（同步执行；UI 线程只入队不等待，P2 接入 actor 后改为真队列）。
    pub fn send(&mut self, command: Command) -> Result<(), CoreError> {
        if matches!(command, Command::Shutdown) {
            return self.stop();
        }
        self.ensure_running()?;
        match command {
            Command::SendText {
                client_msg_id,
                conversation_id,
                text,
                attachments,
                mentions,
                reply_to_id,
                at_ms,
            } => {
                let client_msg_id = ClientMsgId::parse(client_msg_id).map_err(map_message_error)?;
                let input = OptimisticMessage {
                    conversation_id,
                    client_msg_id: client_msg_id.as_str().to_owned(),
                    text,
                    attachments,
                    mentions,
                    reply_to_id,
                    reply_to_seq: None,
                    sender: Sender {
                        kind: SenderKind::Account,
                        id: Some(self.identity.account_id.clone()),
                        name: None,
                    },
                    at_ms,
                };
                self.append_local_message(input)?;
                Ok(())
            }
            Command::RetrySend { client_msg_id } => {
                self.send_failed(&client_msg_id)?;
                Ok(())
            }
            Command::MarkRead {
                conversation_id,
                read_seq,
                at_ms,
            } => self.mark_read(&conversation_id, read_seq, at_ms),
            Command::Shutdown => unreachable!("Shutdown 已在上方提前返回"),
        }
    }

    /// 解析可引用 target（H-4 权威校验）：须同会话、已 synced、非 system、message_id 非空、seq>0；
    /// 否则 `invalid_reply`。空/修剪后为空的 id 返回 None（没有引用）。
    fn resolve_reply_pointer(
        &self,
        conversation_id: &str,
        reply_to_id: &str,
    ) -> Result<Option<(String, i64)>, CoreError> {
        let target_id = reply_to_id.trim();
        if target_id.is_empty() {
            return Ok(None);
        }
        let Some(target) = self.db.message_by_message_id(target_id)? else {
            return Err(invalid_reply(
                "被引用的消息不存在或不属于本会话（草案 §4.2）",
            ));
        };
        let Some(message_id) = target.message_id.clone() else {
            return Err(invalid_reply("被引用的消息尚未确认（草案 §4.2）"));
        };
        if target.conversation_id != conversation_id
            || target.state != MessageState::Synced
            || target.sender.kind == SenderKind::System
            || message_id.is_empty()
            || target.seq <= 0
        {
            return Err(invalid_reply(
                "被引用的消息不存在、未确认、为系统消息或不属于本会话（草案 §4.2）",
            ));
        }
        Ok(Some((message_id, target.seq)))
    }

    /// 乐观追加一条本地消息（消息 + outbox 单事务 → 发 `MessageAppended`）。
    ///
    /// 校验：正文/附件（`messages::validate_outgoing`）、`clientMsgId` 格式；会话必须已由
    /// 结构同步登记（否则返回 `NotReady`，避免用猜测的会话类型建行）。
    /// Windows `Command::SendText` 的 reply 指针走 best-effort 回填 seq；
    /// `prepare_send_with_attachments` 仍会做权威 H-4 校验与拒绝。
    pub fn append_local_message(
        &mut self,
        mut input: OptimisticMessage,
    ) -> Result<PendingMessage, CoreError> {
        self.ensure_running()?;
        messages::validate_outgoing(&input.text, &input.attachments).map_err(map_message_error)?;
        ClientMsgId::parse(input.client_msg_id.clone()).map_err(map_message_error)?;
        let normalized_reply = input
            .reply_to_id
            .as_deref()
            .map(str::trim)
            .filter(|id| !id.is_empty())
            .map(str::to_owned);
        match normalized_reply {
            Some(id) => {
                input.reply_to_id = Some(id);
                if input.reply_to_seq.is_none()
                    && let Ok(Some((_, seq))) = self.resolve_reply_pointer(
                        &input.conversation_id,
                        input.reply_to_id.as_deref().unwrap_or_default(),
                    )
                {
                    input.reply_to_seq = Some(seq);
                }
            }
            None => {
                input.reply_to_id = None;
                input.reply_to_seq = None;
            }
        }
        if self.db.get_conversation(&input.conversation_id)?.is_none() {
            return Err(not_ready(format!(
                "会话 {} 未登记（先应用结构同步）",
                input.conversation_id
            )));
        }
        let pending = self.db.create_pending_message(&input)?;
        tracing::debug!(
            conversation_id = %input.conversation_id,
            client_msg_id = %input.client_msg_id,
            "乐观消息已落库"
        );
        self.emit(Event::MessageAppended {
            message: Box::new(pending.message.clone()),
            replay: false,
        });
        Ok(pending)
    }

    /// 失败发送重试入口（`failed → pending` + outbox `queued`，复用同 `clientMsgId`）。
    ///
    /// `synced`/`pending` 行原样返回且不重复发事件（幂等）；`abandoned` 行拒绝
    /// （须换新 `clientMsgId`，core/02 §4.4）。
    pub fn send_failed(&mut self, client_msg_id: &str) -> Result<MessageRow, CoreError> {
        self.ensure_running()?;
        ClientMsgId::parse(client_msg_id).map_err(map_message_error)?;
        let before = self.db.message_by_client_msg_id(client_msg_id)?;
        let row = self.db.requeue_failed_send(client_msg_id)?;
        if before
            .as_ref()
            .is_none_or(|previous| previous.state != MessageState::Failed)
        {
            // 幂等命中：状态未变化，不重复通知。
            return Ok(row);
        }
        self.emit(Event::MessageUpdated {
            message: Box::new(row.clone()),
            replay: false,
        });
        Ok(row)
    }

    /// 宿主中断发送（超时/取消/退出/旧 epoch 结果丢弃）后，把仍未结算的 `pending` 行
    /// 明确置 `failed`（可经既有 `RetrySend` 用同 clientMsgId 幂等重试）；`synced` / 已
    /// `failed` / `abandoned` 原样返回。FLOW-PERF-04：避免「发送中」永久残留。
    pub fn fail_send_interrupted(&mut self, client_msg_id: &str) -> Result<MessageRow, CoreError> {
        self.ensure_running()?;
        ClientMsgId::parse(client_msg_id).map_err(map_message_error)?;
        let existing = self
            .db
            .message_by_client_msg_id(client_msg_id)?
            .ok_or_else(|| CoreError::Protocol {
                status: 404,
                code: codes::NOT_FOUND.to_owned(),
                message: "未找到该 clientMsgId 对应的消息".to_owned(),
                retryable: false,
                details: None,
            })?;
        if existing.state != MessageState::Pending {
            return Ok(existing);
        }
        let failed = self.db.fail_optimistic(
            client_msg_id,
            MessageState::Failed,
            Some("send_interrupted"),
            Some("发送被中断，请重试"),
        )?;
        self.emit(Event::MessageUpdated {
            message: Box::new(failed.clone()),
            replay: false,
        });
        Ok(failed)
    }

    // -----------------------------------------------------------------
    // 本地动态（1.0.0「本地动态」；protocol/07 §5；不联网）
    // -----------------------------------------------------------------

    /// 拉取本地动态列表（游标分页，`createdAt + id` 倒序）。
    ///
    /// `cursor` 为上一页 [`MomentPage::cursor`] 回传的游标串；`limit` 走统一分页校验
    /// （1..=200，草案 §4.5）。1.0.0 只读本地 SQLite `moments` 表，**不发网络请求**；
    /// 服务端 `GET /moments` 同步为 1.0.0 后预留（在宿主 HTTP 层拉取后落同表）。
    pub fn list_moments(&self, cursor: Option<&str>, limit: u32) -> Result<MomentPage, CoreError> {
        self.ensure_running()?;
        validate_limit(limit)?;
        let cursor = cursor
            .map(MomentCursor::decode)
            .transpose()
            .map_err(map_moment_error)?;
        Ok(self
            .db
            .moment_page(&self.identity.account_id, cursor.as_ref(), limit)?)
    }

    /// 读取单条本地动态（不存在/已软删返回 `None`）。
    pub fn get_moment(&self, moment_id: &str) -> Result<Option<Moment>, CoreError> {
        self.ensure_running()?;
        validate_moment_id(moment_id).map_err(map_moment_error)?;
        Ok(self.db.moment_get(&self.identity.account_id, moment_id)?)
    }

    /// 发布一条本地动态（落本地 SQLite，重启保留；**不联网**）。
    ///
    /// `at_ms` 为宿主本地时钟（1.0.0 无服务端时间；同步后以服务端 `createdAt` 覆盖）。
    /// `clientMomentId` 只做形态校验：1.0.0 本地单进程无重试路径，服务端幂等键在 P3 使用。
    pub fn create_moment(
        &mut self,
        request: CreateMomentRequest,
        at_ms: i64,
    ) -> Result<Moment, CoreError> {
        self.ensure_running()?;
        validate_create(&request).map_err(map_moment_error)?;
        let input = NewMoment {
            account_id: self.identity.account_id.clone(),
            author_agent_id: request.agent_id.clone(),
            text: request.text.clone(),
            attachments: request.attachments.iter().map(snapshot_from_ref).collect(),
            created_at: at_ms,
            updated_at: at_ms,
        };
        let moment = self.db.moment_insert(&input)?;
        tracing::debug!(moment_id = %moment.id, "本地动态已发布（1.0.0 本地动态）");
        self.emit(Event::MomentCreated {
            moment: Box::new(moment.clone()),
        });
        Ok(moment)
    }

    /// 编辑本地动态正文（`id`/作者/创建时间不变，只更新 `text`/`updated_at`）。
    ///
    /// 目标不存在/已软删返回 `None`（不发事件）；空正文/格式非法 → 协议 400 形态。
    pub fn update_moment(
        &mut self,
        moment_id: &str,
        text: &str,
        at_ms: i64,
    ) -> Result<Option<Moment>, CoreError> {
        self.ensure_running()?;
        validate_moment_id(moment_id).map_err(map_moment_error)?;
        validate_moment_text(text).map_err(map_moment_error)?;
        if text.trim().is_empty() {
            return Err(map_moment_error(moments::MomentError::EmptyMoment));
        }
        let updated = self
            .db
            .moment_update(&self.identity.account_id, moment_id, text, at_ms)?;
        if let Some(moment) = &updated {
            self.emit(Event::MomentUpdated {
                moment: Box::new(moment.clone()),
            });
        }
        Ok(updated)
    }

    /// 软删本地动态（保留行用于未来同步/恢复；列表不再返回）。
    ///
    /// 返回 `true` 表示本次真的删除；幂等：不存在/已删返回 `false` 且不发事件。
    pub fn delete_moment(&mut self, moment_id: &str, at_ms: i64) -> Result<bool, CoreError> {
        self.ensure_running()?;
        validate_moment_id(moment_id).map_err(map_moment_error)?;
        let deleted = self
            .db
            .moment_soft_delete(&self.identity.account_id, moment_id, at_ms)?;
        if deleted {
            tracing::debug!(moment_id, "本地动态已软删");
            self.emit(Event::MomentDeleted {
                moment_id: moment_id.to_owned(),
            });
        }
        Ok(deleted)
    }

    /// 应用一条同步事件：分发到 `db`（落库/游标/阶段）与内存 [`MessageIndex`]，
    /// 写事务提交后产出 [`Event`]（D-C2-10）。
    pub fn apply_sync_event(&mut self, event: SyncEvent) -> Result<Vec<Event>, CoreError> {
        self.ensure_running()?;
        let mut produced = Vec::new();
        match event {
            SyncEvent::MessageAppended {
                conversation_id,
                message,
                replay,
            } => {
                self.apply_incoming_message(&mut produced, &conversation_id, &message, replay)?;
            }
            SyncEvent::MessageUpdated {
                conversation_id,
                message,
                replay,
            } => {
                self.apply_incoming_message(&mut produced, &conversation_id, &message, replay)?;
            }
            SyncEvent::ReadUpdated {
                conversation_id,
                read_seq,
                device_id,
                peer,
                at,
            } => {
                let applied_seq = if peer {
                    self.db.set_peer_read_seq(&conversation_id, read_seq, at)?;
                    read_seq
                } else {
                    self.db
                        .advance_read_seq(&conversation_id, read_seq, at)?
                        .read_seq
                };
                let unread = self
                    .db
                    .get_conversation(&conversation_id)?
                    .map_or(0, |conversation| conversation.unread_count);
                tracing::debug!(
                    conversation_id = %conversation_id,
                    device_id = %device_id,
                    peer,
                    read_seq = applied_seq,
                    "已读游标更新"
                );
                self.record(
                    &mut produced,
                    Event::ReadUpdated {
                        conversation_id,
                        read_seq: applied_seq,
                        unread,
                        peer,
                    },
                );
            }
            SyncEvent::Typing {
                conversation_id,
                member,
                state,
                expires_at,
            } => {
                self.record(
                    &mut produced,
                    Event::TypingChanged {
                        conversation_id,
                        member,
                        state,
                        expires_at,
                    },
                );
            }
            SyncEvent::DeviceRequest {
                event,
                request_id,
                state,
                device_id,
                new_device_pubkey,
                fingerprint,
                roles,
                expires_at,
                server_time,
            } => {
                // M4 §4.1：纯事件透传（不写库/不改游标/不影响 stats.device_requests）。
                self.record(
                    &mut produced,
                    Event::DeviceRequest {
                        event,
                        request_id,
                        state,
                        device_id,
                        new_device_pubkey,
                        fingerprint,
                        roles,
                        expires_at,
                        server_time,
                    },
                );
            }
            SyncEvent::ConnectionChanged {
                phase,
                reconnect_attempt,
            } => {
                if phase == ConnectionPhase::Terminal && self.auth_invalidated {
                    // 认证失效后的终态归一（EX-1）：AuthRequired 已把阶段置 Offline；
                    // 晚到/同批残余的 Terminal（未被 stop_sync 排空）不得把 Android 的
                    // connectionPhase 再次打成 TERMINAL（EX-1 要求 AuthRequired → OFFLINE）。
                    tracing::debug!("认证失效后的 Terminal 连接阶段已丢弃（保持 Offline）");
                } else {
                    self.last_phase = phase;
                    self.db.set_sync_phase(map_phase(phase))?;
                    self.record(
                        &mut produced,
                        Event::ConnectionChanged {
                            phase,
                            reconnect_attempt,
                        },
                    );
                }
            }
            SyncEvent::StateChanged { rev, reason } => {
                if rev > 0 {
                    self.db.set_rev(rev, db::now_ms())?;
                }
                if reason == StateReason::ReplayComplete {
                    self.db.set_sync_phase(DbSyncPhase::Online)?;
                    // 补发完成：按最终状态重算未读（core/02 §10.1）。
                    let recomputed = self.db.recompute_recent_unread(200)?;
                    tracing::debug!(recomputed, "补发完成，重算未读");
                }
                self.record(&mut produced, Event::SyncStateChanged { rev, reason });
            }
            SyncEvent::BackfillNeeded(request) => {
                let state = self.db.window_state(&request.conversation_id)?;
                let pending = state.as_ref().is_some_and(|state| state.is_warm_pending());
                let window_policy_active = state
                    .as_ref()
                    .is_some_and(|state| state.is_windowed() || state.is_cleared());
                let recv = self
                    .db
                    .cursor(&request.conversation_id)?
                    .map_or(0, |cursor| cursor.recv_seq);
                let gap_len = request.until_seq.saturating_sub(recv);
                let server_cleaned_prefix = state.as_ref().is_some_and(|state| {
                    state.server_retained_from_seq > 0
                        && state.server_retained_from_seq.saturating_sub(1) > recv
                });
                // 未初始化/无行 = 旧 legacy 测试/升级前无状态：保持旧 backfill 路径（迁移已给旧库补 windowed）。
                if !pending
                    && (server_cleaned_prefix
                        || (window_policy_active && gap_len > SYNC_WINDOW_MESSAGES))
                {
                    self.db.mark_window_warm_pending(
                        &request.conversation_id,
                        request.until_seq,
                        db::now_ms(),
                    )?;
                } else if !pending {
                    self.record(&mut produced, Event::BackfillNeeded(request));
                }
            }
            SyncEvent::AuthRequired { reason } => {
                // SSE 终态（device_revoked / token 轮换 / 401 / closed）与命令 401 走同一失效语义：
                // 清内存 token、尽力删 SecretStore token、停同步（并排空旧队列）→ 阶段 Offline
                // → 向外发 AuthRequired。
                self.session.clear();
                self.attachment_limits = None;
                self.attachment_usage = None;
                self.remove_persisted_token_best_effort();
                self.stop_sync();
                self.auth_invalidated = true;
                self.reset_sync_phase_to_offline();
                self.record(&mut produced, Event::AuthRequired { reason });
            }
            SyncEvent::Closed {
                reason,
                retry_after,
            } => {
                self.record(
                    &mut produced,
                    Event::Closed {
                        reason,
                        retry_after,
                    },
                );
            }
        }
        Ok(produced)
    }

    /// 从 [`Core::sync_sink`] 队列批量取出同步事件并应用（宿主在主循环调用）。
    pub fn apply_pending_sync_events(&mut self) -> Result<Vec<Event>, CoreError> {
        let mut events = Vec::new();
        while let Ok(event) = self.sync_events.try_recv() {
            events.extend(self.apply_sync_event(event)?);
        }
        Ok(events)
    }

    /// 同步事件出口（交给 `SyncDeps::sink` 或宿主自己的监督器）。
    #[must_use]
    pub fn sync_sink(&self) -> Arc<dyn SyncEventSink> {
        Arc::clone(&self.sync_sink)
    }

    /// 登记/更新会话（结构同步 `/sync` 文档应用后调用；core/02 §10.2）。
    pub fn upsert_conversation(&mut self, input: &ConversationUpsert) -> Result<(), CoreError> {
        self.ensure_running()?;
        self.db.upsert_conversation(input)?;
        Ok(())
    }

    // -----------------------------------------------------------------
    // 网络与登录（P2；core/01 §6.3 的 Login/Logout/SwitchServer 子集）
    // -----------------------------------------------------------------

    /// 注入平台设备密钥存储（Windows DPAPI / Android Keystore；core/03 §3）。
    ///
    /// 未注入时使用内存实现（仅当前进程有效）；跨进程免密登录要求平台实现在
    /// `start` 之后、`register`/`login` 之前注入。
    pub fn install_key_store(&mut self, store: Arc<dyn KeyStore>) {
        self.key_store = store;
    }

    /// 注入平台 token 安全存储（core/03 §5.2）；未注入时为内存实现。
    pub fn install_secret_store(&mut self, store: Arc<dyn SecretStore>) {
        self.secret_store = store;
    }

    /// 设置注册/注册找回/新设备入网时上送的平台（`None` = 不上送）。
    ///
    /// 服务端按平台分配默认设备名（客户端不再上送设备名；改名走 [`Core::rename_device`]）。
    /// 归一规则与服务端一致：trim + lowercase；空 → `None`；未知值 → `Some("other")`。
    /// 平台是宿主能力而非账号数据：`wipe`/`configure_server` 不重置。
    pub fn set_device_platform(&mut self, platform: Option<&str>) {
        self.device_platform = normalize_device_platform(platform);
    }

    /// 当前认证会话（只读；`token()` 只在鉴权边界短暂使用，core/03 §5.1）。
    #[must_use]
    pub fn session(&self) -> &AuthSession {
        &self.session
    }

    /// 网络层是否已配置（`configure_server`/`install_transport` 之后）。
    #[must_use]
    pub fn is_network_configured(&self) -> bool {
        self.net.is_some()
    }

    /// 配置服务端并创建 HTTP 客户端（**同址幂等**；异址清旧服务器会话/token/pending）。
    ///
    /// - **同址**（origin 相等：trim 尾 `/` + `eq_ignore_ascii_case`，与 Kotlin `sameServerOrigin`
    ///   对齐）：`net.is_some()` → 仅更新 `config.base_url`（normalized）并返回，**不**停同步/
    ///   清 session/删 token/清 pending/发事件；`net.is_none()`（初始 auto-configure）→ 只建
    ///   transport + `CoreNetwork` 并更新 base_url，**不**发 `LoggedOut`、不清 session。
    /// - **异址**：停同步（排空旧同步队列）→ 清 session → 尽力删旧 origin 的 SecretStore token
    ///   → 清 pending 入网记录（暂存密钥；`completed` 正式设备密钥保留）→ 更新 base_url/重建
    ///   网络 → 设 `last_phase=Offline` + DB `sync_phase=Idle` → 发 `SessionStateChanged(LoggedOut)`。
    ///   旧 origin 的 meta/设备密钥/本地库**不删**（切回旧服仍可用设备密钥+密码登录）。
    pub fn configure_server(&mut self, base_url: &str) -> Result<(), CoreError> {
        self.ensure_running()?;
        let normalized = crate::net::normalize_base_url(base_url)?;
        let previous_origin = self.config.server.base_url.trim_end_matches('/').to_owned();
        let same_origin = same_server_origin(&previous_origin, &normalized);
        if same_origin {
            // 同址：只幂等确保网络层可用（初始 auto-configure 时 net 仍为 None）。
            if self.net.is_some() {
                self.config.server.base_url = normalized;
                return Ok(());
            }
            let transport = Arc::new(ReqwestTransport::new(&self.config.http)?);
            self.config.server.base_url = normalized.clone();
            self.net = Some(CoreNetwork::new(
                normalized,
                transport,
                self.session.clone(),
            )?);
            return Ok(());
        }
        // 异址：清旧服务器会话/token/pending；旧设备身份与本地库保留（切回旧服仍可用）。
        let transport = Arc::new(ReqwestTransport::new(&self.config.http)?);
        self.stop_sync();
        self.session.clear();
        self.attachment_limits = None;
        self.attachment_usage = None;
        self.auth_invalidated = true;
        // 旧服务器的持久化 token 一并清理；失败只告警（启动不读回 token，内存会话已清）。
        self.remove_persisted_token_best_effort_for(&previous_origin);
        // 入网 requestToken 只对原服务器有效；换服后连同暂存密钥一并丢弃
        // （`completed` 记录的 key 已是正式设备密钥，不删）。
        self.clear_pending_enrollments();
        self.config.server.base_url = normalized.clone();
        self.net = Some(CoreNetwork::new(
            normalized,
            transport,
            self.session.clone(),
        )?);
        self.reset_sync_phase_to_offline();
        self.emit_session_state(false);
        Ok(())
    }

    /// 注入自定义 HTTP 传输（单测/诊断/代理；生产用 `configure_server` 的 `reqwest` 实现）。
    pub fn install_transport(
        &mut self,
        transport: Arc<dyn HttpTransport>,
    ) -> Result<(), CoreError> {
        self.ensure_running()?;
        let normalized = crate::net::normalize_base_url(&self.config.server.base_url)?;
        self.net = Some(CoreNetwork::new(
            normalized,
            transport,
            self.session.clone(),
        )?);
        Ok(())
    }

    /// 注册账号 + 首设备（S4 §3.1：`POST /auth/register`，成功 200；**无 username**）。
    ///
    /// 前置守卫（裁决 B）：本地 meta 已有完整网络身份绑定（`net.accountId/deviceId/keyId`）时
    /// 直接返回 `NotReady`，**不发网络、不覆盖 meta/key/DB**（单机单账号模型；清本地数据后
    /// 再注册属后续桌面任务）。
    ///
    /// 流程：生成 Ed25519 设备密钥 → 暂存 `KeyStore` → 上送公钥注册 → 身份 meta →
    /// token `SecretStore` + 内存会话 → 发 [`Event::SessionStateChanged`]；返回含一次性
    /// 恢复口令的 [`AuthOutcome`]（S4 §3.4：必须交给 UI 一次性展示）。
    pub async fn register(
        &mut self,
        password: &str,
        nickname: Option<&str>,
        invite_code: Option<&str>,
    ) -> Result<AuthOutcome, CoreError> {
        self.ensure_running()?;
        if load_stored_identity(&self.db)?.is_some() {
            return Err(not_ready(
                "本机已绑定账号：注册新账号前请先清空本机数据（服务器端旧账号不受影响）",
            ));
        }
        let client = self.api_client()?;
        let key = self.prepare_device_key()?;
        let recovery_seed = RecoverySeed::generate();
        let recovery_key = recovery_seed.derive_key();
        let recovery_pubkey = recovery_key.public_key_base64url();
        let proof_at = db::now_ms();
        let proof_message = build_recovery_proof_message(&recovery_pubkey, proof_at);
        let recovery_proof = crate::net::dto::RecoveryProof {
            at: proof_at,
            signature: recovery_key.sign(&proof_message),
        };
        let request = RegisterRequest {
            password: password.to_owned(),
            nickname: nickname.map(str::to_owned),
            invite_code: invite_code.map(str::to_owned),
            device: DeviceRegistration {
                pubkey: key.public_key_base64url(),
                platform: self.device_platform.clone(),
            },
            recovery_pubkey,
            recovery_proof,
        };
        let outcome = match client.register(&request).await {
            Ok(outcome) => outcome,
            Err(error) => {
                self.discard_device_key(&key);
                self.note_net_error("net.register", &error);
                return Err(error);
            }
        };
        self.commit_auth(&outcome.session, &key, outcome.token.into_string())?;
        tracing::info!(
            account_id = %outcome.session.account_id,
            device_id = %outcome.session.device_id,
            "设备注册成功"
        );
        Ok(AuthOutcome {
            session: outcome.session,
            recovery_seed: Some(recovery_seed),
        })
    }

    /// 挑战登录（S4 §3.2：`/auth/challenge` → 设备密钥签 canonical → `/auth/login`）。
    ///
    /// 本机已注册设备时用**设备密钥**登录（密码不参与，S4 §3.2）；本机没有可用设备身份
    /// （meta 缺失、旧顺序 ID、换服务器、密钥丢失）时返回 [`LoginOutcome::DeviceNotRegistered`]，
    /// 由宿主引导注册/找回（core/01 §11：不猜账号）。
    pub async fn login(&mut self) -> Result<LoginOutcome, CoreError> {
        self.ensure_running()?;
        let client = self.api_client()?;
        let Some((stored, key)) = self.load_registered_device()? else {
            return Ok(LoginOutcome::DeviceNotRegistered);
        };
        let session = match client
            .login(&key, &stored.account_id, &stored.device_id)
            .await
        {
            Ok(session) => session,
            Err(error) => {
                self.note_net_error("net.login", &error);
                return Err(error);
            }
        };
        let account_id = session.session.account_id.clone();
        let outcome =
            self.finish_device_login(session.session, &key, session.token.into_string())?;
        tracing::info!(account_id = %account_id, "挑战登录成功");
        Ok(outcome)
    }

    /// 密码 + 设备签名登录（自动登录关闭时用；设备密钥仍必须存在）。
    ///
    /// `account_id` 来自登录表单；服务端会把它与 deviceId、密码、设备签名一起校验。
    pub async fn login_password(
        &mut self,
        account_id: &str,
        password: &str,
    ) -> Result<LoginOutcome, CoreError> {
        self.ensure_running()?;
        let Some(account_id) = normalize_account_id(account_id) else {
            return Err(invalid_request(
                "accountId 应为 13 字符 Crockford base32（小写）",
            ));
        };
        let client = self.api_client()?;
        let Some((stored, key)) = self.load_registered_device()? else {
            return Ok(LoginOutcome::DeviceNotRegistered);
        };
        let session = match client
            .login_password(&key, &account_id, &stored.device_id, password)
            .await
        {
            Ok(session) => session,
            Err(error) => {
                self.note_net_error("net.login.password", &error);
                return Err(error);
            }
        };
        let account_id = session.session.account_id.clone();
        let outcome =
            self.finish_device_login(session.session, &key, session.token.into_string())?;
        tracing::info!(account_id = %account_id, "密码登录成功");
        Ok(outcome)
    }

    /// 更新本人资料（`PATCH /auth/me`）：`nickname` / `avatar` 至少一个（`None` = 不改）。
    ///
    /// 成功：把服务端返回的新 `AccountProfile` 写入本地缓存（内存 + `meta.account_profile_json`）
    /// 并原样返回；本地校验/网络/服务端任一失败均不改缓存。昵称归一（trim / 空值回退默认值）
    /// 与头像（空串清空）语义由服务端负责；401 走统一 `AuthRequired` 出口。
    pub async fn update_profile(
        &mut self,
        nickname: Option<&str>,
        avatar: Option<&str>,
    ) -> Result<AccountProfile, CoreError> {
        self.ensure_running()?;
        if nickname.is_none() && avatar.is_none() {
            return Err(invalid_request(
                "至少提供一个要修改的字段（nickname / avatar）",
            ));
        }
        let request = UpdateProfileRequest {
            nickname: nickname.map(str::to_owned),
            avatar: avatar.map(str::to_owned),
        };
        let client = self.api_client()?;
        let profile = match client.update_profile(&request).await {
            Ok(profile) => profile,
            Err(error) => {
                self.note_net_error("net.profile.update", &error);
                return Err(error);
            }
        };
        self.store_account_profile(&profile)?;
        tracing::info!(account_id = %profile.account_id, "本人资料已更新");
        Ok(profile)
    }

    /// 最近一次认证/资料更新/`/sync` 得到的本人资料（本地缓存；不重新联网）。
    #[must_use]
    pub fn account_profile(&self) -> Option<&AccountProfile> {
        self.account_profile.as_ref()
    }

    /// 持久化并更新内存里的本人 `AccountProfile`（成功后才是新的；写库失败保持旧内存值）。
    fn store_account_profile(&mut self, profile: &AccountProfile) -> Result<(), CoreError> {
        let raw = serde_json::to_string(profile).map_err(|error| {
            CoreError::Storage(format!("保存本地 AccountProfile 失败：{error}"))
        })?;
        self.db.meta_set(META_ACCOUNT_PROFILE, &raw)?;
        self.account_profile = Some(profile.clone());
        Ok(())
    }
    /// 挑战登录与密码登录共用的设备身份加载链：meta → usable → origin 匹配 → KeyStore → DeviceKey。
    ///
    /// 无绑定/身份不可用/换服务器/key 丢失 → `Ok(None)`（LoginOutcome::DeviceNotRegistered）；
    /// 解析或 KeyStore 失败返回原 `CoreError`。`login` 与 `login_password` 的唯一差异只剩参数校验与
    /// 请求函数。
    fn load_registered_device(
        &self,
    ) -> Result<Option<(super::net::StoredIdentity, DeviceKey)>, CoreError> {
        let Some(stored) = load_stored_identity(&self.db)? else {
            return Ok(None);
        };
        if !is_usable_stored_identity(&stored) {
            // 旧顺序 ID/损坏绑定：视为「本机无可用身份」（S4 §4.7），不清 meta、不硬错。
            tracing::warn!("本地网络身份格式不可用（旧格式或损坏）：按未注册处理");
            return Ok(None);
        }
        if self.stored_origin_mismatch()? {
            // 换服务器不共享设备身份（core/03 §5.3：命名空间隔离；trim '/' + 忽略大小写）。
            return Ok(None);
        }
        let key_id = KeyId::parse(stored.key_id.clone())?;
        let Some(record) = self
            .key_store
            .load(&key_id)
            .map_err(|error| CoreError::from(key_store_error(error)))?
        else {
            return Ok(None);
        };
        let key = DeviceKey::from_record(&record)?;
        Ok(Some((stored, key)))
    }

    /// 挑战/密码登录成功后的唯一落点：commit_auth（meta→token/会话→事件）并构造 LoginOutcome。
    fn finish_device_login(
        &mut self,
        session: SessionInfo,
        key: &DeviceKey,
        token: String,
    ) -> Result<LoginOutcome, CoreError> {
        self.commit_auth(&session, key, token)?;
        Ok(LoginOutcome::Authenticated(session))
    }

    // -----------------------------------------------------------------
    // 新设备入网（M2-a，ffi-contract §2.5 / §3.1.1–§3.1.4）
    // -----------------------------------------------------------------

    /// 新设备入网第 1 步：生成新设备密钥并创建服务端 pending（`POST /auth/device-requests`）。
    ///
    /// 客户端**不上送设备名**：服务端按 `platform` 分配默认名（`deviceName` 仅由 `poll` 回填，
    /// 作为本地展示缓存；改名走 [`Core::rename_device`]）。
    ///
    /// # 校验顺序（固定，ffi-contract §2.5.2 E1）
    ///
    /// 运行中 → 已登录（`NotReady`）→ `accountId`（`400 invalid_account_id`）→ 密码非空
    /// （`400 invalid_password`）→ 单机单账号守卫（本机已绑定**其它**账号 → `NotReady`；
    /// 同账号允许重新入网）→ 本地幂等（同账号存在未终态/未过期/未完成记录 → 直接返回原记录，
    /// **不联网、不新建密钥**）→ 清理过期/终态旧记录（删暂存密钥）→ 网络已配置 → 生成并
    /// 暂存密钥 → 签 proof → 创建 pending。
    ///
    /// # 失败语义
    ///
    /// - `KeyStore` 写入失败 → `Crypto`；
    /// - 服务端/传输失败 → 回滚暂存密钥 + 返回错误并发 `Event::Error`；错密码 401 是
    ///   `Protocol{401, invalid_credentials}`（**不是** `AuthRequired`：入网阶段尚未登录）；
    /// - `requestToken` 只在内存（[`PendingEnrollment`]），不落盘/不进日志/不跨 FFI。
    pub async fn begin_device_enrollment(
        &mut self,
        account_id: &str,
        password: &str,
    ) -> Result<DeviceEnrollmentInfo, CoreError> {
        self.ensure_running()?;
        if self.session.has_token() {
            return Err(not_ready("已登录：新设备入网只能在未登录时开始"));
        }
        let Some(account_id) = normalize_account_id(account_id) else {
            return Err(enrollment_error(
                codes::INVALID_ACCOUNT_ID,
                400,
                "accountId 应为 13 字符 Crockford base32（小写）",
            ));
        };
        if password.is_empty() {
            return Err(enrollment_error(
                codes::INVALID_PASSWORD,
                400,
                "密码不能为空",
            ));
        }
        if self.stored_origin_mismatch()? {
            // 换服后旧 origin 的绑定仍在：新服务器入网前必须 wipe（与 login/login_password 同源校验）。
            return Err(not_ready(
                "本机已绑定其它服务器：换服后入网前请先清空本机数据",
            ));
        }
        if let Some(previous) = load_stored_identity(&self.db)?
            && previous.account_id != account_id
        {
            return Err(not_ready("本机已绑定其它账号：请先清空本机数据后再入网"));
        }

        let now = db::now_ms();
        // 本地幂等：同账号、未终态（pending/approved）、未过期、未完成 → 直接返回原记录。
        if let Some((request_id, pending)) = self
            .pending_enrollments
            .iter()
            .find(|(_, pending)| pending.account_id == account_id && pending.is_active(now))
        {
            return Ok(pending.info(request_id));
        }
        // 清理过期/终态旧记录（含其它账号）并删其**暂存**密钥；同账号未过期 pending 保留，
        // 旧身份密钥不在 begin 删（`complete` 成功后再删，ffi-contract §2.5.1）。
        self.prune_stale_enrollments(now);

        let client = self.api_client()?;
        let key = self.prepare_device_key()?;
        let roles = canonical_roles(&["app".to_owned()])?;
        let proof_at = now;
        let canonical = build_device_request_message(
            &account_id,
            &roles,
            &key.public_key_base64url(),
            proof_at,
        );
        let signature = key.sign(canonical.as_bytes()).to_base64url();
        let request = DeviceRequestCreateRequest {
            account_id: account_id.clone(),
            password: Some(password.to_owned()),
            roles: vec![Role::App],
            device: DeviceRegistration {
                pubkey: key.public_key_base64url(),
                platform: self.device_platform.clone(),
            },
            proof: RecoveryProof {
                at: proof_at,
                signature,
            },
        };
        let created = match client.create_device_request(&request).await {
            Ok(created) => created,
            Err(error) => {
                self.discard_device_key(&key);
                self.note_net_error("net.enrollment.begin", &error);
                return Err(error);
            }
        };
        let request_id = created.request_id;
        let record = PendingEnrollment {
            request_token: zeroize::Zeroizing::new(created.request_token),
            key_id: key.key_id().clone(),
            account_id,
            device_id: created.device_id,
            // 设备名不再上送：begin 响应无 deviceName → 先为空；`poll` 以服务端默认名回填。
            device_name: String::new(),
            fingerprint: created.fingerprint,
            created_at: now,
            expires_at: created.expires_at,
            state: STATE_PENDING.to_owned(),
            completed: None,
        };
        let info = record.info(&request_id);
        self.pending_enrollments.insert(request_id, record);
        tracing::info!(
            request_id = %info.request_id,
            device_id = %info.device_id,
            "新设备入网 pending 已创建（等待老设备批准）"
        );
        Ok(info)
    }

    /// 新设备入网第 2 步：用内存中的 `requestToken` 轮询 pending 状态
    /// （`GET /auth/device-requests/{id}`，ffi-contract §2.5.2 E2）。
    ///
    /// - 未知 `requestId`（或已 `cancel`）→ `Protocol{404, device_request_not_found}`（**不发网络**）；
    /// - 404 `device_request_not_found` → 删暂存密钥、移除记录、返回 Err（预期终态，不 `note_net_error`）；
    /// - 其它错误（Transport/5xx）→ `note_net_error` + 保留记录/密钥（可重试）；
    /// - 成功：以服务端回填 `state`/`device_id`/`device_name`/`fingerprint`/`created_at`/`expires_at`；
    ///   `rejected`/`expired`/`invalidated` → 删暂存密钥、**保留记录**（供 `complete` 返回 409）；
    ///   `pending`/`approved` → 保留密钥与记录；未知 state 原样返回（不自动 complete）。
    pub async fn poll_device_enrollment(
        &mut self,
        request_id: &str,
    ) -> Result<DeviceEnrollmentInfo, CoreError> {
        self.ensure_running()?;
        let Some(pending) = self.pending_enrollments.get(request_id) else {
            return Err(enrollment_not_found());
        };
        let request_token = zeroize::Zeroizing::new(pending.request_token.to_string());
        let client = self.api_client()?;
        let status = match client.poll_device_request(request_id, &request_token).await {
            Ok(status) => status,
            Err(error) if is_device_request_not_found(&error) => {
                self.discard_enrollment(request_id);
                return Err(error);
            }
            Err(error) => {
                self.note_net_error("net.enrollment.poll", &error);
                return Err(error);
            }
        };
        let info = self.update_enrollment_from_status(request_id, &status)?;
        if is_terminal_state(&info.state) {
            // 服务端已终态：删暂存密钥；记录保留（`complete` 据此返回 409 already_resolved）。
            if let Some(pending) = self.pending_enrollments.get(request_id) {
                let key_id = pending.key_id.clone();
                self.discard_device_key_by_id(key_id.as_str());
            }
        }
        Ok(info)
    }

    /// 新设备入网第 3 步：轮询确认 `approved` → 挑战登录 → `commit_auth`（ffi-contract §2.5.2 E3）。
    ///
    /// 状态机/错误码：
    ///
    /// - 已完成（`completed=Some`）→ 幂等返回同一 [`AuthOutcome`]（不联网、不重复发事件）；
    /// - 已登录（非本记录 completed）→ `NotReady("已登录：请先 logout 再完成新设备入网")`；
    /// - 本地终态 → `Protocol{409, device_request_already_resolved, details.reason=state}`（不联网）；
    /// - 服务端 `pending` → `Protocol{409, request_not_pending}`（保留密钥/记录，可再 poll/complete）；
    /// - 服务端 `rejected`/`expired`/`invalidated` → 删密钥 + `409 device_request_already_resolved`；
    /// - 404 → 清理记录+密钥 + `404 device_request_not_found`；
    /// - 登录失败（非终态）→ 保留记录/密钥可重试（401 为 `Protocol`，不会误发 `AuthRequired`）；
    /// - 成功：`commit_auth` 成为本机正式设备（入网密钥保留），若旧身份 key 不同则 best-effort 删除。
    pub async fn complete_device_enrollment(
        &mut self,
        request_id: &str,
    ) -> Result<AuthOutcome, CoreError> {
        self.ensure_running()?;
        let Some(pending) = self.pending_enrollments.get(request_id) else {
            return Err(enrollment_not_found());
        };
        // 1) 幂等：本记录已完成 → 返回同一会话（不联网、不重复发事件）。
        if let Some(session) = pending.completed.clone() {
            return Ok(AuthOutcome {
                session,
                recovery_seed: None,
            });
        }
        // 2) 已登录（且不是本记录的 completed）→ 要求先登出。
        if self.session.has_token() {
            return Err(not_ready("已登录：请先 logout 再完成新设备入网"));
        }
        // 3) 本地终态 → 409 already_resolved（不联网）。
        if pending.is_terminal() {
            return Err(enrollment_already_resolved(&pending.state.clone()));
        }
        let request_token = zeroize::Zeroizing::new(pending.request_token.to_string());

        // 4) 先轮询服务端确认状态（老设备批准后才会 approved）。
        let client = self.api_client()?;
        let status = match client.poll_device_request(request_id, &request_token).await {
            Ok(status) => status,
            Err(error) if is_device_request_not_found(&error) => {
                self.discard_enrollment(request_id);
                return Err(enrollment_not_found());
            }
            Err(error) => {
                self.note_net_error("net.enrollment.complete", &error);
                return Err(error);
            }
        };
        let info = self.update_enrollment_from_status(request_id, &status)?;
        match info.state.as_str() {
            STATE_PENDING => return Err(enrollment_not_pending()),
            STATE_REJECTED | STATE_EXPIRED | STATE_INVALIDATED => {
                if let Some(pending) = self.pending_enrollments.get(request_id) {
                    let key_id = pending.key_id.clone();
                    self.discard_device_key_by_id(key_id.as_str());
                }
                return Err(enrollment_already_resolved(&info.state));
            }
            STATE_APPROVED => {}
            _ => {
                // 未知状态：按「未批准」处理（保留记录/密钥；不删 key、不自动 complete）。
                return Err(enrollment_not_pending());
            }
        }

        // 5) 取入网密钥；缺失/损坏 → 清理记录（best-effort）并返回 Crypto（UI 引导重新 begin）。
        let (key_id, account_id, device_id) = match self.pending_enrollments.get(request_id) {
            Some(pending) => (
                pending.key_id.clone(),
                pending.account_id.clone(),
                pending.device_id.clone(),
            ),
            None => return Err(enrollment_not_found()),
        };
        let record = self
            .key_store
            .load(&key_id)
            .map_err(|error| CoreError::from(key_store_error(error)))?;
        let Some(record) = record else {
            self.discard_enrollment(request_id);
            return Err(CoreError::Crypto("本机入网设备密钥缺失或损坏".to_owned()));
        };
        let key = match DeviceKey::from_record(&record) {
            Ok(key) => key,
            Err(_) => {
                self.discard_enrollment(request_id);
                return Err(CoreError::Crypto("本机入网设备密钥缺失或损坏".to_owned()));
            }
        };
        // 旧身份（同账号重入网）用于成功后清理旧密钥。
        let previous = load_stored_identity(&self.db)?;

        // 6) 挑战登录（`pod-v4-login`，role=app；错误均为 Protocol/Transport，不误发 AuthRequired）。
        let session = match client.login(&key, &account_id, &device_id).await {
            Ok(session) => session,
            Err(error) => {
                self.note_net_error("net.enrollment.login", &error);
                return Err(error);
            }
        };
        self.stop_sync();
        self.commit_auth(&session.session, &key, session.token.into_string())?;
        let new_key_id = key.key_id().as_str().to_owned();
        if let Some(previous) = &previous
            && previous.key_id != new_key_id
        {
            self.discard_device_key_by_id(&previous.key_id);
        }
        if let Some(pending) = self.pending_enrollments.get_mut(request_id) {
            pending.completed = Some(session.session.clone());
            pending.state = STATE_APPROVED.to_owned();
        }
        tracing::info!(
            request_id,
            account_id = %session.session.account_id,
            device_id = %session.session.device_id,
            "新设备入网完成（挑战登录成功）"
        );
        Ok(AuthOutcome {
            session: session.session,
            recovery_seed: None,
        })
    }

    /// 取消新设备入网（同步、不联网、无返回值；ffi-contract §2.5.2 E4）。
    ///
    /// - 记录不存在或已完成 → 无操作（幂等；已完成记录的密钥已成为正式设备密钥，不删）；
    /// - 否则：删暂存密钥并移除记录（等价 Fake 的 `invalidated` 终态）；之后 `poll`/`complete`
    ///   返回 `404 device_request_not_found`；
    /// - **不向服务端撤销**（老设备侧可能仍显示该 pending，直至过期/被拒）。
    pub fn cancel_device_enrollment(&mut self, request_id: &str) {
        if !self.running {
            return;
        }
        let Some(pending) = self.pending_enrollments.get(request_id) else {
            return;
        };
        if pending.completed.is_some() {
            return;
        }
        let key_id = pending.key_id.clone();
        self.pending_enrollments.remove(request_id);
        self.discard_device_key_by_id(key_id.as_str());
    }

    /// 列出本账号待批准的新设备请求（app token）。
    ///
    /// M2（D7/§3.3.1）：`&mut self` + `ErrorMode::Api`——401 清 token、停同步并发
    /// `Event::AuthRequired`（非 401 失败发 `Event::Error`）；失败统一经 [`Self::finish_net`]。
    pub async fn list_device_requests(&mut self) -> Result<Vec<DeviceRequestStatus>, CoreError> {
        let result = match self.api_client() {
            Ok(client) => client
                .list_device_requests()
                .await
                .map(|response| response.requests),
            Err(error) => Err(error),
        };
        self.finish_net("net.devices", result)
    }

    /// 用本机 app 设备私钥批准一条 pending（v0.4 §6.4）。
    ///
    /// M2（D7/§3.3.1）：`&mut self`；401 走统一认证失效出口（清 token + 停同步 + 事件）。
    pub async fn approve_device_request(
        &mut self,
        request_id: &str,
    ) -> Result<DeviceRequestApproveResponse, CoreError> {
        let result = self.approve_device_request_inner(request_id).await;
        self.finish_net("net.devices", result)
    }

    /// 拒绝一条 pending（app token）。M2：`&mut self` + 401 统一认证失效出口。
    pub async fn reject_device_request(&mut self, request_id: &str) -> Result<(), CoreError> {
        let result = match self.api_client() {
            Ok(client) => {
                client
                    .reject_device_request(
                        request_id,
                        &crate::net::DeviceRequestRejectRequest::default(),
                    )
                    .await
            }
            Err(error) => Err(error),
        };
        self.finish_net("net.devices", result)
    }

    /// 设备管理：列出账号全部设备（含角色/指纹）。M2：`&mut self` + 401 统一认证失效出口。
    pub async fn list_devices(&mut self) -> Result<Vec<DeviceInfo>, CoreError> {
        let result = match self.api_client() {
            Ok(client) => client.list_devices().await.map(|response| response.devices),
            Err(error) => Err(error),
        };
        self.finish_net("net.devices", result)
    }

    /// 设备管理：重命名。M2：`&mut self` + 401 统一认证失效出口。
    pub async fn rename_device(
        &mut self,
        device_id: &str,
        name: &str,
    ) -> Result<DeviceInfo, CoreError> {
        let result = match self.api_client() {
            Ok(client) => client.rename_device(device_id, name).await,
            Err(error) => Err(error),
        };
        self.finish_net("net.devices", result)
    }

    /// 设备管理：吊销单设备。M2：`&mut self` + 401 统一认证失效出口。
    pub async fn revoke_device(&mut self, device_id: &str) -> Result<(), CoreError> {
        let result = match self.api_client() {
            Ok(client) => client.revoke_device(device_id).await,
            Err(error) => Err(error),
        };
        self.finish_net("net.devices", result)
    }

    /// 设备管理：删除已吊销设备（`POST /auth/devices/{deviceId}/purge`，M4 §3.1）。
    ///
    /// - `device_id` 先去首尾空白；空 → 协议 400 `invalid_request`（不联网），非法字符由
    ///   `ApiClient` 的路径段校验拒绝（同样 400）；
    /// - 服务端只允许删本账号**已吊销**且非当前设备的设备：未吊销/当前设备 →
    ///   `409 device_not_revoked`，不存在/跨账号 → `404 device_not_found`（原样透传）；
    /// - 错误统一经 [`Self::finish_net`] → `note_net_error("net.devices.purge", …)`：
    ///   401 清 token/停同步/发 `Event::AuthRequired`，其它非致命错误发
    ///   `Event::Error { scope: "net.devices.purge" }`；
    /// - 成功返回 `Ok(())`：不改本地库、不发事件（无设备缓存）；宿主按契约在返回后
    ///   自行 [`Core::list_devices`] 刷新列表。
    pub async fn purge_device(&mut self, device_id: &str) -> Result<(), CoreError> {
        self.ensure_running()?;
        let device_id = device_id.trim();
        if device_id.is_empty() {
            return Err(invalid_request("deviceId 不能为空（M4 §3.1）"));
        }
        let result = match self.api_client() {
            Ok(client) => client.purge_device(device_id).await,
            Err(error) => Err(error),
        };
        self.finish_net("net.devices.purge", result)
    }

    /// 找回账号（S4 §3.3 前置验收项：`POST /auth/recover`）。
    ///
    /// 顺序：恢复种子本地解析 → 派生旧恢复公钥 → 服务端按公钥解析 accountId →
    /// 跨账号守卫 → 暂存新设备密钥 → 签名找回 → 成功后停同步、`commit_auth`
    /// 换绑新设备/新 token、删旧设备密钥 → 返回含**新**恢复种子的 [`AuthOutcome`]。
    ///
    /// 失败语义：删除暂存密钥；本地 session/token/meta/旧设备密钥**完全不变**（§3.4）。
    pub async fn recover(
        &mut self,
        recovery_seed: &str,
        new_password: &str,
    ) -> Result<AuthOutcome, CoreError> {
        self.ensure_running()?;
        if self.stored_origin_mismatch()? {
            // 换服后旧 origin 的绑定仍在：新服务器找回前必须 wipe（与 login/login_password 同源校验）。
            return Err(not_ready(
                "本机已绑定其它服务器：换服后找回前请先清空本机数据",
            ));
        }
        let old_seed = RecoverySeed::parse(recovery_seed)
            .map_err(|_| invalid_request("恢复种子格式不正确（26 字符 Crockford）"))?;
        let old_recovery_key = old_seed.derive_key();
        let old_recovery_pubkey = old_recovery_key.public_key_base64url();
        if new_password.is_empty() {
            return Err(invalid_request("newPassword 不能为空（S4 §3.3）"));
        }
        let previous = load_stored_identity(&self.db)?;
        let client = self.api_client()?;
        let key = self.prepare_device_key()?;
        let new_recovery_seed = RecoverySeed::generate();
        let new_recovery_key = new_recovery_seed.derive_key();
        let new_recovery_pubkey = new_recovery_key.public_key_base64url();
        let new_password_hash = password_sha256_hex(new_password);
        let challenge = match client
            .recover_challenge(
                "",
                &old_recovery_pubkey,
                &key.public_key_base64url(),
                &new_recovery_pubkey,
                &new_password_hash,
            )
            .await
        {
            Ok(challenge) => challenge,
            Err(error) => {
                self.discard_device_key(&key);
                self.note_net_error("net.recover.challenge", &error);
                return Err(error);
            }
        };
        let Some(account_id) = normalize_account_id(&challenge.account_id) else {
            self.discard_device_key(&key);
            return Err(CoreError::Protocol {
                status: 200,
                code: "internal".to_owned(),
                message: "找回 challenge 未返回合法 accountId（种子找回）".to_owned(),
                retryable: false,
                details: None,
            });
        };
        // 跨账号守卫：单机单账号模型下禁止把本地库切到另一个账号（含旧格式绑定）。
        if let Some(previous) = &previous
            && (!crate::crypto::is_valid_account_id(&previous.account_id)
                || previous.account_id != account_id)
        {
            self.discard_device_key(&key);
            return Err(not_ready(
                "本机已绑定其它账号（或旧格式身份）：请清除本地数据后再找回",
            ));
        }
        let canonical = build_recover_message(
            &account_id,
            &key.public_key_base64url(),
            &new_recovery_pubkey,
            &new_password_hash,
            &challenge.nonce,
            challenge.at,
        );
        let signature = old_recovery_key.sign(&canonical);
        let device = DeviceRegistration {
            pubkey: key.public_key_base64url(),
            platform: self.device_platform.clone(),
        };
        let outcome = match client
            .recover(&crate::net::RecoverParams {
                account_id: &account_id,
                nonce: &challenge.nonce,
                at: challenge.at,
                signature: &signature,
                new_password,
                new_recovery_pubkey: &new_recovery_pubkey,
                device: &device,
            })
            .await
        {
            Ok(outcome) => outcome,
            Err(error) => {
                self.discard_device_key(&key);
                self.note_net_error("net.recover", &error);
                return Err(error);
            }
        };
        // 服务端已切换：旧 token/旧设备已吊销，旧 SSE 会收 closed{account_recovered}；
        // 先停同步，再提交新绑定（宿主据事件重启同步）。
        self.stop_sync();
        let old_key_id = previous.as_ref().map(|identity| identity.key_id.clone());
        self.commit_auth(&outcome.session, &key, outcome.token.into_string())?;
        if let Some(old_key_id) = old_key_id {
            self.discard_device_key_by_id(&old_key_id);
        }
        tracing::info!(
            account_id = %outcome.session.account_id,
            device_id = %outcome.session.device_id,
            "账号找回成功（旧设备/旧 token 已吊销）"
        );
        Ok(AuthOutcome {
            session: outcome.session,
            recovery_seed: Some(new_recovery_seed),
        })
    }

    /// 登出（草案 §10：`POST /auth/logout`）：**清 token、保留设备密钥**。
    ///
    /// 尽力而为：网络失败/401 也完成本地登出（清内存会话 + `SecretStore` 记录），
    /// 仅把非 401 错误返回给调用方。
    pub async fn logout(&mut self) -> Result<(), CoreError> {
        self.ensure_running()?;
        let client = self.net.as_ref().map(|network| network.client.clone());
        let mut failure: Option<CoreError> = None;
        if let Some(client) = client {
            match client.logout().await {
                Ok(()) | Err(CoreError::AuthRequired { .. }) => {}
                Err(error) => {
                    self.note_net_error("net.logout", &error);
                    failure = Some(error);
                }
            }
        }
        self.session.clear();
        self.attachment_limits = None;
        self.attachment_usage = None;
        let origin = self.config.server.base_url.trim_end_matches('/').to_owned();
        self.remove_persisted_token_best_effort_for(&origin);
        self.stop_sync();
        // I-06：登出后窗口 remote 状态（server_retained_from_seq/remote_has_more）不得带入下一次会话。
        self.db.clear_window_remote(db::now_ms())?;
        self.auth_invalidated = true;
        self.reset_sync_phase_to_offline();
        self.emit_session_state(false);
        match failure {
            Some(error) => Err(error),
            None => Ok(()),
        }
    }

    /// 清空本机账号数据（M2-a；`wipe()`，ffi-contract §3.1.5 / D16）。
    ///
    /// 清：本地库（会话/消息/草稿/缓存/身份 meta）、已知设备密钥、`SecretStore` token、
    /// pending 入网记录与暂存密钥、内存索引/事件队列/身份；**保留**：`running=true`、
    /// 已配置的 `net`（服务器 base URL + 传输，可立即重新 `register`/`recover`/`begin`）、
    /// `config`、`KeyStore`/`SecretStore` 注入。**不删**服务端数据、不删 `identity` 目录
    /// （平台 Keystore 文件由宿主 `clearAll()` 负责，ffi-contract §2.6）。
    ///
    /// 顺序：停同步 → 清内存会话 → 尽力删已知密钥/token → 关旧库 → 删库文件/WAL/SHM 与
    /// 附件缓存 → 重建空库（同一 `data_dir`）→ 内存态复位 → 清空旧事件队列 → 只投
    /// `SessionStateChanged(LoggedOut)` + `ConversationsChanged{0}`。
    ///
    /// 失败：重建库失败返回 [`CoreError::Storage`]（此时 `self.db` 已是空内存库，`running`
    /// 仍为 true——极端故障路径记录日志即可，ffi-contract §3.1.5 边界）。
    pub fn wipe(&mut self) -> Result<(), CoreError> {
        self.ensure_running()?;
        self.stop_sync();
        self.session.clear();
        self.attachment_limits = None;
        self.attachment_usage = None;
        self.last_phase = ConnectionPhase::Offline;
        self.auth_invalidated = true;

        // 1) 尽力清理已知密钥 / token（失败只告警，不阻断本地重置；宿主随后 clearAll 兜底）。
        let origin = self.config.server.base_url.trim_end_matches('/').to_owned();
        self.remove_persisted_token_best_effort_for(&origin);
        if let Ok(Some(identity)) = load_stored_identity(&self.db)
            && let Ok(key_id) = KeyId::parse(identity.key_id.clone())
        {
            let _ = self.key_store.delete(&key_id);
        }
        self.clear_pending_enrollments_for_wipe();

        // 2) 关旧库 → 删库文件/缓存 → 重开空库（保留同一 data_dir）。
        self.db = LocalDb::open_in_memory()?; // 先释放 profile.db 句柄
        let db_path = self.config.profile_db_path();
        let _ = std::fs::remove_file(&db_path);
        let _ = std::fs::remove_file(format!("{}-wal", db_path.display()));
        let _ = std::fs::remove_file(format!("{}-shm", db_path.display()));
        let _ = std::fs::remove_dir_all(self.config.files_cache_dir());
        let _ = std::fs::remove_dir_all(self.config.tmp_cache_dir());
        let _ = std::fs::remove_dir_all(attachments_cache_dir(&self.config.data_dir));
        let _ = self.config.ensure_data_dirs();
        self.db = LocalDb::open_with_options(&db_path, &DbOptions::from_config(&self.config))
            .map_err(|error| CoreError::Storage(format!("重建本地库失败：{error}")))?;

        // 3) 内存态归零（保留 net/config/注入的 store；身份回初始占位）。
        self.index = MessageIndex::new();
        self.identity = self.initial_identity.clone();
        self.account_profile = None;
        self.request_seq = 0;
        for _ in self.sync_events.try_iter() {}
        self.events.clear();

        // 4) 事件（清空旧队列后只投这两条；FFI 全量映射）。
        self.emit_session_state(false);
        self.emit(Event::ConversationsChanged { count: 0 });
        tracing::info!("本机数据已清空（wipe：库/密钥/token/缓存/入网记录）");
        Ok(())
    }

    /// 发送文本消息：**乐观落库 → HTTP → 结算/失败**（core/02 §4.4）。
    ///
    /// - 同 `clientMsgId` 已 `synced` → 直接返回本地行（幂等，不重发）；
    /// - `failed` → 重排为 `pending` 后重发（复用同键，不新增行）；
    /// - 认证/未就绪/取消类失败 → 保留 `pending` 状态（重新登录后可再次调用）；
    /// - 其它失败 → 置 `failed` 并发 [`Event::MessageUpdated`]（宿主用 `RetrySend` 重投）；
    /// - 成功（含服务端 `duplicate:true` 幂等命中）→ 结算 `messageId/seq/at` 并清 outbox。
    pub async fn send_message(
        &mut self,
        conversation_id: &str,
        text: &str,
        client_msg_id: &str,
    ) -> Result<MessageRow, CoreError> {
        self.send_message_inner(conversation_id, text, client_msg_id, None, &[])
            .await
    }

    /// 发送文本消息并引用一条本地已有消息（M2-b；`sendText(..., replyToMessageId)`）。
    ///
    /// `reply_to_id` 非空（trim 后）时写入 `OptimisticMessage.reply_to_id`，发送请求带
    /// `replyTo{messageId,seq}`；目标必须**已在本地且属于本会话**（草案 §4.2：被引用消息
    /// 须同会话且存在），否则本地返回 `Protocol{400, invalid_reply}`（不发网络）。
    /// `send_message(..)` 等价于 `reply_to_id = None`（签名/语义不变，桌面端无需改）。
    pub async fn send_message_with_reply(
        &mut self,
        conversation_id: &str,
        text: &str,
        client_msg_id: &str,
        reply_to_id: Option<&str>,
    ) -> Result<MessageRow, CoreError> {
        self.send_message_inner(conversation_id, text, client_msg_id, reply_to_id, &[])
            .await
    }

    /// 发送文本 + 已上传的 chat 附件引用（attachment-send-contract §5.2/§5.4）。
    ///
    /// `attachments` 是 Ready 上传项的 MessageAttachment 快照（kind=chat、file id、name/size/mime
    /// 来自 upload 200）；请求只带 {kind,id} 引用。text 可空但 text+attachments 不可同时为空。
    /// 重试走既有 retry_send：从本地行 attachments/clientMsgId 重建请求，不重新上传。
    pub async fn send_text_with_attachments(
        &mut self,
        conversation_id: &str,
        text: &str,
        client_msg_id: &str,
        reply_to_id: Option<&str>,
        attachments: &[MessageAttachment],
    ) -> Result<MessageRow, CoreError> {
        self.send_message_inner(
            conversation_id,
            text,
            client_msg_id,
            reply_to_id,
            attachments,
        )
        .await
    }

    /// send_text_with_attachments 的同义别名（core 内/Windows 直连命名）。
    pub async fn send_message_with_attachments(
        &mut self,
        conversation_id: &str,
        text: &str,
        client_msg_id: &str,
        reply_to_id: Option<&str>,
        attachments: &[MessageAttachment],
    ) -> Result<MessageRow, CoreError> {
        self.send_text_with_attachments(
            conversation_id,
            text,
            client_msg_id,
            reply_to_id,
            attachments,
        )
        .await
    }

    /// 发送内部实现（`reply_to_id` 为 `None` 即普通发送；对已存在的 `clientMsgId` 行，
    /// 引用目标以本地行 `reply_to_id` 为准，保证幂等域体一致）。
    async fn send_message_inner(
        &mut self,
        conversation_id: &str,
        text: &str,
        client_msg_id: &str,
        reply_to_id: Option<&str>,
        attachments: &[MessageAttachment],
    ) -> Result<MessageRow, CoreError> {
        match self.prepare_send_with_attachments(
            conversation_id,
            text,
            client_msg_id,
            reply_to_id,
            attachments,
        )? {
            SendAttempt::Settled(row) => Ok(row),
            SendAttempt::Network {
                client,
                conversation_id,
                request,
            } => {
                let result = client.send_message(&conversation_id, &request).await;
                self.finish_send(client_msg_id, result)
            }
        }
    }

    /// 发送的本地准备阶段（FLOW-PERF-01；旧 text-only 签名/语义不变）：等价 attachments=[]。
    pub fn prepare_send(
        &mut self,
        conversation_id: &str,
        text: &str,
        client_msg_id: &str,
        reply_to_id: Option<&str>,
    ) -> Result<SendAttempt, CoreError> {
        self.prepare_send_with_attachments(conversation_id, text, client_msg_id, reply_to_id, &[])
    }

    /// 带附件引用的本地准备阶段（attachment-send-contract §3.3/§5.2）：**不等待网络**。
    ///
    /// - 新消息：validate_outgoing(text, attachments) + chat-only/32hex/不重复/≤10 校验；
    /// - 乐观行快照=上传 200 的 MessageAttachment（name/size/mime），请求体仍只序列化
    ///   AttachmentRef {kind,id}（send_request_from_row 不含 name/size/mime）；
    /// - 已存在 clientMsgId 行（幂等重试）：一律以本地行的 attachments/reply_to 为准，忽略
    ///   本次传入的 attachments（保证同 key 重试体一致；重试不重新上传）。
    pub fn prepare_send_with_attachments(
        &mut self,
        conversation_id: &str,
        text: &str,
        client_msg_id: &str,
        reply_to_id: Option<&str>,
        attachments: &[MessageAttachment],
    ) -> Result<SendAttempt, CoreError> {
        self.ensure_running()?;
        let client = self.api_client()?;
        self.session.require_token()?;
        ClientMsgId::parse(client_msg_id).map_err(map_message_error)?;

        let mut legacy_reply_seq: Option<i64> = None;
        let mut message = if let Some(existing) = self.db.message_by_client_msg_id(client_msg_id)? {
            // 先校验 legacy 指针，再决定是否 requeue（invalid_reply 不得把 failed 行改成 pending）。
            if matches!(existing.state, MessageState::Pending | MessageState::Failed)
                && existing.reply_to_seq.is_none()
                && let Some(reply_id) = existing
                    .reply_to_id
                    .as_deref()
                    .map(str::trim)
                    .filter(|id| !id.is_empty())
            {
                legacy_reply_seq = Some(
                    self.resolve_reply_pointer(conversation_id, reply_id)?
                        .ok_or_else(|| invalid_reply("被引用的消息非法（草案 §4.2）"))?
                        .1,
                );
            }
            match existing.state {
                MessageState::Synced => return Ok(SendAttempt::Settled(existing)),
                MessageState::Abandoned => {
                    return Err(not_ready(format!(
                        "放弃态消息需新的 clientMsgId：{client_msg_id}（core/02 §4.4）"
                    )));
                }
                MessageState::Pending | MessageState::Failed => {
                    if existing.state == MessageState::Failed {
                        let requeued = self.db.requeue_failed_send(client_msg_id)?;
                        self.emit(Event::MessageUpdated {
                            message: Box::new(requeued.clone()),
                            replay: false,
                        });
                        requeued
                    } else {
                        existing
                    }
                }
            }
        } else {
            messages::validate_outgoing(text, attachments).map_err(map_message_error)?;
            validate_chat_attachment_refs(attachments)?;
            // 引用目标：必须在本地、属本会话、已 synced、非 system 且 seq>0（H-4 权威校验）。
            let reply_pointer = match reply_to_id.map(str::trim).filter(|id| !id.is_empty()) {
                Some(target_id) => Some(
                    self.resolve_reply_pointer(conversation_id, target_id)?
                        .ok_or_else(|| invalid_reply("被引用的消息非法（草案 §4.2）"))?,
                ),
                None => None,
            };
            let (reply_to_id, reply_to_seq) = match reply_pointer {
                Some((message_id, seq)) => (Some(message_id), Some(seq)),
                None => (None, None),
            };
            let input = OptimisticMessage {
                conversation_id: conversation_id.to_owned(),
                client_msg_id: client_msg_id.to_owned(),
                text: text.to_owned(),
                attachments: attachments.to_vec(),
                mentions: Vec::new(),
                reply_to_id,
                reply_to_seq,
                sender: Sender {
                    kind: SenderKind::Account,
                    id: Some(self.identity.account_id.clone()),
                    name: None,
                },
                at_ms: db::now_ms(),
            };
            self.append_local_message(input)?.message
        };
        if message.conversation_id != conversation_id {
            return Err(not_ready(format!(
                "clientMsgId {client_msg_id} 已用于另一个会话（幂等域冲突）"
            )));
        }
        // legacy 查到的 seq 仅内存补（不写 DB）；请求仍以 row 的 (reply_to_id, seq) 为唯一来源。
        if message.reply_to_seq.is_none()
            && let Some(seq) = legacy_reply_seq
        {
            message.reply_to_seq = Some(seq);
        }
        let request = send_request_from_row(&message);
        Ok(SendAttempt::Network {
            client,
            conversation_id: conversation_id.to_owned(),
            request,
        })
    }

    /// 应用发送响应（FLOW-PERF-01）：成功结算（settle + outbox done + index + MessageUpdated）；
    /// 失败走既有 `fail_pending_send`。`result` 对应 `client.send_message(...)` 的返回。
    pub fn finish_send(
        &mut self,
        client_msg_id: &str,
        result: Result<SendMessageResponse, CoreError>,
    ) -> Result<MessageRow, CoreError> {
        let response = match result {
            Ok(response) => response,
            Err(error) => return self.fail_pending_send(client_msg_id, error),
        };
        let settlement = Settlement {
            client_msg_id: client_msg_id.to_owned(),
            message_id: response.message.message_id.clone(),
            seq: response.message.seq,
            at_ms: response.message.at,
            reply_to: response.message.reply_to.clone(),
        };
        let settled = self.db.settle_optimistic(&settlement, db::now_ms())?;
        // 服务端响应回填 name/size/mime（attachment-send-contract §3.1）：与本地 upload 200
        // 快照有差异时以服务端响应覆盖；纯文本响应为空且本地也空时无写入。
        let settled = if settled.attachments != response.message.attachments {
            self.db.update_message_attachments(
                settled.id,
                &settled.conversation_id,
                &response.message.attachments,
            )?
        } else {
            settled
        };
        self.db.mark_outbox_done(client_msg_id)?;
        self.index.record(&response.message);
        self.emit(Event::MessageUpdated {
            message: Box::new(settled.clone()),
            replay: false,
        });
        Ok(settled)
    }

    /// 失败发送重试（M2-b；`retrySend(clientMsgId)`）：按 `clientMsgId` 定位本地行并复用
    /// [`Core::send_message`] 重发。
    ///
    /// - `failed` 行 → `send_message` 内部重排 `pending` 后重发（复用同键，不新增行）；
    /// - `pending` 行 → 直接重发（服务端按 `clientMsgId` 幂等去重）；
    /// - `synced` 行 → 不联网，直接返回本地行；
    /// - `abandoned` 行 → `NotReady`（需新 `clientMsgId`，core/02 §4.4）；
    /// - 找不到行 → `Protocol{404, not_found}`；`clientMsgId` 非法 → 400 `invalid_client_msg_id`。
    pub async fn retry_send(&mut self, client_msg_id: &str) -> Result<MessageRow, CoreError> {
        self.ensure_running()?;
        let client_msg_id = ClientMsgId::parse(client_msg_id).map_err(map_message_error)?;
        let row = self
            .db
            .message_by_client_msg_id(client_msg_id.as_str())?
            .ok_or_else(|| CoreError::Protocol {
                status: 404,
                code: codes::NOT_FOUND.to_owned(),
                message: "未找到该 clientMsgId 对应的消息".to_owned(),
                retryable: false,
                details: None,
            })?;
        self.send_message(&row.conversation_id, &row.text, client_msg_id.as_str())
            .await
    }

    /// 应用服务端会话更新；若本地隐藏的会话 `last_seq` 前进（有新消息），恢复显示。
    ///
    /// 现有 DB `upsert_conversation` 不覆盖本地 `hidden_at`（结构同步不碰本地状态）；
    /// 这里只在「服务端高水位前进」这一新消息信号下解除隐藏，兼容离线期间新消息在
    /// 结构刷新先于消息补拉落库的场景（消息体随后由 Backfill 补齐）。
    fn apply_server_conversation(
        &mut self,
        input: &db::ConversationUpsert,
    ) -> Result<(), CoreError> {
        let previous = self.db.get_conversation(&input.conversation_id)?;
        let was_hidden = previous
            .as_ref()
            .is_some_and(|conversation| conversation.is_hidden());
        let previous_last_seq = previous.map_or(0, |conversation| conversation.last_seq);
        let _was_new = self.db.upsert_conversation_seed_window(input)?;
        if was_hidden && input.last_seq > previous_last_seq {
            self.db
                .set_conversation_hidden(&input.conversation_id, None)?;
        }
        Ok(())
    }

    /// 刷新会话列表（`GET /conversations` → 本地 upsert + 服务端 `unread`/`readSeq`）。
    ///
    /// 返回刷新后的本地会话列表（按本地排序）；发 [`Event::ConversationsChanged`]。
    pub async fn refresh_conversations(
        &mut self,
        limit: u32,
    ) -> Result<Vec<db::Conversation>, CoreError> {
        let (client, limit) = self.begin_refresh_conversations(limit)?;
        let result = client.list_conversations(limit, None).await;
        self.finish_refresh_conversations(result)
    }

    /// `refresh_conversations` 的本地准备阶段（FLOW-PERF-01）：校验运行/limit，克隆
    /// `ApiClient`（共享 AuthSession）。**不等待网络、不改状态**；HTTP 由宿主在网络 runtime
    /// 的独立任务里跑，结果回 `finish_refresh_conversations` 在 core 线程应用。
    pub fn begin_refresh_conversations(&self, limit: u32) -> Result<(ApiClient, u32), CoreError> {
        self.ensure_running()?;
        validate_limit(limit)?;
        let client = self.api_client()?;
        Ok((client, limit))
    }

    /// 应用 `GET /conversations` 的响应（`refresh_conversations` 的 await 之后部分）。
    pub fn finish_refresh_conversations(
        &mut self,
        result: Result<ConversationListResponse, CoreError>,
    ) -> Result<Vec<db::Conversation>, CoreError> {
        let response = match result {
            Ok(response) => response,
            Err(error) => {
                self.note_net_error("net.conversations", &error);
                return Err(error);
            }
        };
        let now = db::now_ms();
        for conversation in &response.conversations {
            self.apply_server_conversation(&upsert_from_conversation(conversation))?;
            if conversation.read_seq > 0 {
                // 该 readSeq 来自服务端：只推游标，不用本地（可能不全的）消息重算 unread；
                // 下面 set_conversation_unread 才是本次的最终写入（服务端 unread 权威）。
                self.db.apply_server_read_seq(
                    &conversation.conversation_id,
                    conversation.read_seq,
                    now,
                )?;
            }
            self.db
                .set_conversation_unread(&conversation.conversation_id, conversation.unread)?;
        }
        self.emit(Event::ConversationsChanged {
            count: response.conversations.len(),
        });
        Ok(self.db.list_conversations(false, MAX_QUERY_LIMIT)?)
    }

    /// 拉取结构文档（`GET /sync?sinceRev=`）并应用到本地库（草案 §6）。
    ///
    /// - `unchanged:true` → 只返回当前 `rev`，不改任何结构；
    /// - `truncated:true` → 文档不完整：只做 upsert，**不删除**本地会话（草案 §6）；
    /// - `doc.rev < 本地 rev` → 忽略（core/02 §10.2 过期响应）。
    pub async fn refresh_sync(&mut self) -> Result<i64, CoreError> {
        let (local_rev, client) = self.begin_refresh_sync()?;
        let result = client.sync(Some(local_rev)).await;
        self.finish_refresh_sync(local_rev, result)
    }

    /// `refresh_sync` 的本地准备阶段（FLOW-PERF-01）：读本地 rev + 克隆 `ApiClient`，
    /// **不等待网络**。HTTP 跑在宿主网络 runtime 的独立任务里，结果回 `finish_refresh_sync`。
    /// CORE-06：`full_resync_needed=1` 时返回 `local_rev=0`，强制下一次 `/sync` 全量拉取。
    pub fn begin_refresh_sync(&self) -> Result<(i64, ApiClient), CoreError> {
        self.ensure_running()?;
        let state = self.db.sync_state()?;
        let local_rev = if state.full_resync_needed {
            0
        } else {
            state.rev
        };
        let client = self.api_client()?;
        Ok((local_rev, client))
    }

    /// 应用 `GET /sync` 的响应（`refresh_sync` 的 await 之后部分；含 `note_net_error`）。
    pub fn finish_refresh_sync(
        &mut self,
        local_rev: i64,
        result: Result<SyncResponse, CoreError>,
    ) -> Result<i64, CoreError> {
        let response = match result {
            Ok(response) => response,
            Err(error) => {
                self.note_net_error("net.sync", &error);
                return Err(error);
            }
        };
        if response.unchanged {
            return Ok(response.rev);
        }
        let Some(doc) = response.doc.as_ref() else {
            return Ok(response.rev);
        };
        // 仅当本次 /sync 是以 sinceRev=0 发出（local_rev=0）且 flag 仍为 1 时走全量恢复；
        // 这样可避免在途增量请求期间 flag 被置位时误把增量 doc 当成全量。
        let full_resync = local_rev == 0 && self.db.sync_state()?.full_resync_needed;
        if doc.rev < local_rev {
            tracing::warn!(doc_rev = doc.rev, local_rev, "sync 文档 rev 回退，忽略");
            return Ok(local_rev);
        }
        // 服务器在 PATCH /auth/me 成功时 bump rev 并在 /sync 带新 account（其它设备也可见）；
        // 只接受与当前会话 accountId 一致的快照，避免异常响应污染本地缓存。
        if let Some(account) = doc.account.as_ref()
            && !account.account_id.is_empty()
            && account.account_id == self.identity.account_id
            && self.account_profile.as_ref() != Some(account)
        {
            self.store_account_profile(account)?;
        }
        let now = db::now_ms();
        if full_resync {
            let cleared = self.db.reset_messages_for_full_resync()?;
            // I-06：full resync 时清 remote 缓存；新 doc 的会话随后重新 mark warm_pending。
            self.db.clear_window_remote(now)?;
            self.index.clear();
            self.reconcile_last_scan = None;
            self.reconcile_gap_emitted.clear();
            tracing::info!(
                cleared,
                "full_resync_needed：已清本地消息并按结构 doc 重新 warm 窗口（不再 0→last 全量回填）"
            );
        }
        for conversation in &doc.conversations {
            self.apply_server_conversation(&upsert_from_sync(conversation))?;
        }
        for cursor in &doc.cursors {
            if cursor.read_seq > 0 {
                // /sync 不带 unread：只推进服务端 readSeq，不用本地不全消息覆盖已有 unread。
                self.db
                    .apply_server_read_seq(&cursor.conversation_id, cursor.read_seq, now)?;
            }
        }
        // I-03：fresh 新会话的 warm_pending 已在 apply_server_conversation 的
        // upsert_conversation_seed_window 同一事务里 seed（不再依赖 prior_ids 列表）。
        // full resync 时 doc 里的会话往往早已存在，需全部重新登记 pending。
        if full_resync {
            for conversation in &doc.conversations {
                if conversation.last_seq > 0 {
                    self.db.mark_window_warm_pending(
                        &conversation.conversation_id,
                        conversation.last_seq,
                        now,
                    )?;
                }
            }
        }
        if response.truncated {
            tracing::warn!(
                count = doc.conversations.len(),
                "sync 文档被服务端截断：保留本地结构并用 /conversations 补齐（草案 §6）"
            );
        }
        self.db.set_rev(response.rev, now)?;
        if full_resync && !response.truncated {
            // 仅在完整 doc 成功应用后消费 flag；truncated / 中途错误保留 flag 以便下次重试。
            self.db.set_full_resync_needed(false, now)?;
        }
        self.emit(Event::ConversationsChanged {
            count: doc.conversations.len(),
        });
        Ok(response.rev)
    }

    // -----------------------------------------------------------------
    // 消息缺口补拉（Backfill；docs/pod-app-android/10-Backfill契约与记录.md §2/§3）
    // -----------------------------------------------------------------

    /// 补拉 `(after_seq, until_seq]` 的消息缺口（host 由 `Event::BackfillNeeded` 触发）。
    ///
    /// 仅调用方已登录、网络已配置时可用；**不主动触发/重启同步、不改已读游标、不新增
    /// `Event` 变体**（D-BF2/D-BF3/D-BF9/D-BF10）。
    ///
    /// # 校验顺序（固定；契约 §3 语义 1）
    ///
    /// 1. `after_seq < 0` → `Protocol{400, invalid_seq}`；`limit` 不在 1..=200 →
    ///    `Protocol{400, invalid_limit}`（按契约 §3 的 `invalid_limit`，**不**沿用
    ///    `validate_limit` 的 `invalid_request`；范围上限同为 [`MAX_QUERY_LIMIT`]）；
    /// 2. `until_seq <= after_seq` → **立即** `Ok({0, 0, after_seq, true})`（不要求运行中/
    ///    网络已配置/已登录，空 core 也返回 Ok）；
    /// 3. `ensure_running` → 网络已配置（`NotReady`）→ `session.require_token()`
    ///    （`AuthRequired{LoginRequired}`）——与 `send_message` 路径一致（先网络后 token）。
    ///
    /// # 循环与终止（D-BF4；最多 [`MAX_BACKFILL_PAGES`] 页）
    ///
    /// 每页 `client.list_messages(conversation_id, MessageAnchor::After(cursor), limit)`；页内按
    /// `seq` 升序：跳过 `seq <= after_seq`，遇 `seq > until_seq` 停止处理；每条消息走
    /// [`Core::apply_sync_event`]`(SyncEvent::MessageAppended{message, replay:true})`（DB 落库/
    /// 去重/未读/冲突诊断/事件全部复用既有路径；DB `recv_seq` 由 `apply_messages` 推进）。
    /// 每条应用后经 `sync.cursors().apply_backfilled_message(conv, seq)` 回填内存水位
    /// （`sync=None` 时跳过；`advance_contiguous` 会吞掉 pending 中已到的后续 seq）。
    ///
    /// - 覆盖 `until_seq`（`last_seq >= until_seq`）→ `complete=true`；
    /// - 空页 / `messages.len() < limit` / 页内已出现 `seq > until_seq`（升序 ⇒ 范围内无更多）
    ///   → `complete=true`；
    /// - 满页且 `last_seq > cursor` → 以 `cursor = last_seq` 拉下一页；无进展 → 防死循环
    ///   `complete=false`；10 页仍未覆盖 → `complete=false`（host 以 `after_seq=last_seq` 续调）。
    ///
    /// # 失败语义（D-BF5）
    ///
    /// - 401/`AuthRequired`（`list_messages` 的 `ErrorMode::Api` 映射）→
    ///   `note_net_error("net.backfill", &err)`（清 token/停同步/发 `Event::AuthRequired`）后返回 Err；
    /// - 其它错误（404 `conversation_not_found`、400、Transport、429/5xx）→ **直接返回 Err、
    ///   不调 `note_net_error`、不产生 `Event::Error`**（由 host 重试/提示；404 原样映射）。
    /// - `apply_sync_event` 自身失败（本地库错误）→ 直接 Err；已应用的消息保留（幂等可重试）。
    ///
    /// # 结果字段（[`BackfillOutcome`]）
    ///
    /// `fetched` = 各页 `messages.len()` 之和（raw 读取量，含已存在/重复与页内越过 `until_seq`
    /// 的条目）；`applied` = 实际落库/更新/结算条数（`MessageAppended`/`MessageUpdated` 路径，
    /// 含已存在幂等命中；`replay_conflict` 只出既有 `sync.message` 诊断、不计入）；`last_seq` =
    /// 本次处理到的最大 `seq`（无则 `after_seq`）；`complete` 见上。
    pub async fn backfill_conversation(
        &mut self,
        conversation_id: &str,
        after_seq: i64,
        until_seq: i64,
        limit: u32,
    ) -> Result<BackfillOutcome, CoreError> {
        // 1) 参数校验（固定顺序；均在 ensure_running/网络/登录之前）。
        if after_seq < 0 {
            return Err(CoreError::Protocol {
                status: 400,
                code: codes::INVALID_SEQ.to_owned(),
                message: "afterSeq 不能为负（after_seq ≥ 0）".to_owned(),
                retryable: false,
                details: None,
            });
        }
        if limit == 0 || limit > MAX_QUERY_LIMIT {
            return Err(CoreError::Protocol {
                status: 400,
                code: codes::INVALID_LIMIT.to_owned(),
                message: format!("limit 必须在 1..={MAX_QUERY_LIMIT}"),
                retryable: false,
                details: None,
            });
        }
        // 2) 无需补拉：立即 complete（不要求运行中/网络/登录；契约 §3 语义 1）。
        if until_seq <= after_seq {
            return Ok(BackfillOutcome {
                fetched: 0,
                applied: 0,
                last_seq: after_seq,
                complete: true,
            });
        }
        // 清空/裁剪过的区间（<= local_floor_seq）不再是可补缺口：把 after 抬到 floor；
        // 完全落在已清空区间的旧 BackfillNeeded 直接视为完成（不联网、不回填）。
        let floor_seq = self
            .db
            .get_conversation(conversation_id)?
            .map_or(0, |conversation| conversation.local_floor_seq);
        let after_seq = after_seq.max(floor_seq);
        if until_seq <= after_seq {
            return Ok(BackfillOutcome {
                fetched: 0,
                applied: 0,
                last_seq: after_seq,
                complete: true,
            });
        }
        // 3) 前置：运行中 → 网络已配置（NotReady）→ 已登录（AuthRequired{LoginRequired}），
        //    与 send_message 路径同序（先 api_client 后 require_token）。
        self.ensure_running()?;
        let client = self.api_client()?;
        self.session.require_token()?;

        let mut fetched: u32 = 0;
        let mut applied: u32 = 0;
        let mut last_seq: i64 = after_seq;
        let mut cursor: i64 = after_seq;
        let mut complete = false;

        for _page in 0..MAX_BACKFILL_PAGES {
            let page = match client
                .list_messages(conversation_id, MessageAnchor::After(cursor), limit)
                .await
            {
                Ok(page) => page,
                Err(error) => {
                    // 401 → 统一认证失效出口（清 token/停同步/发 AuthRequired）；
                    // 其它错误直接 Err，**不**发 Event::Error（host 重试，D-BF5）。
                    if matches!(error, CoreError::AuthRequired { .. }) {
                        self.note_net_error("net.backfill", &error);
                    }
                    return Err(error);
                }
            };
            if let Some(retained_from_seq) = page.retained_from_seq {
                self.db.note_server_retention(
                    conversation_id,
                    retained_from_seq,
                    // after 方向的 has_more 表示“后面还有新消息”，不是 remote 更早状态（I-05）。
                    None,
                    db::now_ms(),
                )?;
            }
            let page_len = page.messages.len();
            fetched = fetched.saturating_add(u32::try_from(page_len).unwrap_or(u32::MAX));
            let mut messages = page.messages;
            messages.sort_by_key(|message| message.seq);

            // 页内按 seq 升序：跳过 seq <= after_seq；遇 seq > until_seq 停止处理。
            let mut stopped_after_until = false;
            for message in messages {
                if message.seq <= after_seq {
                    continue;
                }
                if message.seq > until_seq {
                    stopped_after_until = true;
                    break;
                }
                let seq = message.seq;
                // 复用既有写路径：DB 落库/去重/未读/冲突诊断 + 内存索引 + 事件（replay:true）。
                let produced = self.apply_sync_event(SyncEvent::MessageAppended {
                    conversation_id: conversation_id.to_owned(),
                    message,
                    replay: true,
                })?;
                // 「实际落库/更新/结算」才计入 applied（含已存在幂等命中）；冲突只出既有诊断。
                if produced.iter().any(|event| {
                    matches!(
                        event,
                        Event::MessageAppended { .. } | Event::MessageUpdated { .. }
                    )
                }) {
                    applied = applied.saturating_add(1);
                }
                last_seq = last_seq.max(seq);
                // 回填内存同步水位（advance_contiguous 会吞掉 pending 中已到的后续 seq）；
                // DB recv_seq 已由 apply_messages 内的 advance_recv_seq 推进；sync=None 时跳过。
                if let Some(sync) = &self.sync {
                    let shared = sync.cursors();
                    if let Ok(mut cursors) = shared.lock() {
                        cursors.apply_backfilled_message(conversation_id, seq);
                    }
                }
            }

            // 4) 终止判定（契约 §3 语义 2「终止」）。
            if last_seq >= until_seq {
                // 已覆盖 until_seq。
                complete = true;
                break;
            }
            if page_len == 0 || page_len < limit as usize || stopped_after_until {
                // 空页 / 不满一页 / 页内已越过 until（升序 ⇒ 范围内服务端无更多）→ complete。
                complete = true;
                break;
            }
            if last_seq <= cursor {
                // 满页但无进展：防死循环；未覆盖 until → complete=false（host 续调/按失败处理）。
                break;
            }
            cursor = last_seq;
        }

        // C-01：server retainedFromSeq 已越过当前 recv（旧前缀被永久清理）时，不能把 recv 留在旧值，
        // 否则 30s reconcile 会重复同一 gap；转入窗口 reset（warm_pending），由 warm-start 按 current U 提交。
        let recv_now = self
            .db
            .cursor(conversation_id)?
            .map_or(0, |cursor| cursor.recv_seq);
        let server_cleaned_prefix = self.db.window_state(conversation_id)?.is_some_and(|state| {
            state.server_retained_from_seq > 0
                && state.server_retained_from_seq.saturating_sub(1) > recv_now
        });
        if server_cleaned_prefix {
            self.db
                .mark_window_warm_pending(conversation_id, until_seq, db::now_ms())?;
        }
        Ok(BackfillOutcome {
            fetched,
            applied,
            last_seq,
            complete,
        })
    }

    // -----------------------------------------------------------------
    // 本地缺口对账（D-BF10；docs/pod-app-android/14-M4契约.md §1）
    // -----------------------------------------------------------------

    /// task-4：读取待 warm-start 会话（core 是唯一窗口 state owner；host 只消费）。
    pub fn pending_warm_starts(&self) -> Result<Vec<WindowStateRow>, CoreError> {
        self.ensure_running()?;
        Ok(self.db.pending_warm_starts()?)
    }

    /// task-4：latest 一页 warm-start。仅处理 warm_pending；generation 不符的迟回包丢弃（不写）。
    /// 成功在一个 DB 事务里替换窗口并提交 R/S/F/pending；旧 messages < 实际 head 被删；
    /// R/S=max(old,U_current)、F=head-1；read_seq/unread 不被改。
    pub async fn warm_start_conversation(
        &mut self,
        conversation_id: &str,
    ) -> Result<WarmStartOutcome, CoreError> {
        self.ensure_running()?;
        let state = self
            .db
            .window_state(conversation_id)?
            .ok_or_else(|| not_ready("warm-start: 会话没有窗口状态"))?;
        if !state.is_warm_pending() {
            return Err(not_ready("warm-start: 会话不在 warm_pending"));
        }
        let expected_generation = state.generation;
        let client = self.api_client()?;
        self.session.require_token()?;
        let page = match client
            .list_messages(
                conversation_id,
                MessageAnchor::Latest,
                SYNC_WINDOW_MESSAGES as u32,
            )
            .await
        {
            Ok(page) => page,
            Err(error) => {
                if matches!(error, CoreError::AuthRequired { .. }) {
                    self.note_net_error("net.warmstart", &error);
                }
                return Err(error);
            }
        };
        // await 之后重读 state/generation：clear、full resync 或新一轮 pending 会使旧响应 stale。
        let Some(after) = self.db.window_state(conversation_id)? else {
            return Ok(WarmStartOutcome::stale(conversation_id));
        };
        if !after.is_warm_pending() || after.generation != expected_generation {
            return Ok(WarmStartOutcome::stale(conversation_id));
        }
        let mut messages = page.messages;
        messages.sort_by_key(|message| message.seq);
        let head_seq = messages.iter().map(|message| message.seq).min();
        let fetched = u32::try_from(messages.len()).unwrap_or(u32::MAX);
        let now = db::now_ms();
        let commit = match self.db.commit_warm_start(
            conversation_id,
            expected_generation,
            &messages,
            head_seq,
            page.retained_from_seq,
            page.has_more,
            &self.identity.account_id,
            now,
        ) {
            Ok(commit) => commit,
            Err(db::DbError::Invariant(message)) if message.contains("stale") => {
                return Ok(WarmStartOutcome::stale(conversation_id));
            }
            Err(error) => return Err(error.into()),
        };
        for message in &messages {
            self.index.record(message);
        }
        if let Some(sync) = &self.sync
            && let Ok(mut cursors) = sync.cursors().lock()
        {
            cursors.mark_cleared(conversation_id, commit.recv_seq);
        }
        for message in &messages {
            if let Some(row) = self.db.message_by_message_id(&message.message_id)? {
                self.emit(Event::MessageAppended {
                    message: Box::new(row),
                    replay: true,
                });
            }
        }
        self.emit(Event::ConversationsChanged {
            count: self.db.list_conversations(false, MAX_QUERY_LIMIT)?.len(),
        });
        Ok(WarmStartOutcome {
            conversation_id: conversation_id.to_owned(),
            fetched,
            applied: commit.applied,
            head_seq: commit.head_seq,
            last_seq: commit.last_seq,
            recv_seq: commit.recv_seq,
            synced_seq: commit.synced_seq,
            local_floor_seq: commit.local_floor_seq,
            stale: false,
        })
    }

    /// 历史引用只读上下文 begin（短锁）：校验参数、捕获 ApiClient/认证代次/账号与参数；
    /// 不写 DB、不发事件、不联网。fetch 由调用方在 Core 锁外执行。
    pub fn begin_message_context(
        &self,
        conversation_id: &str,
        target_message_id: &str,
        target_seq: i64,
        limit: u32,
    ) -> Result<MessageContextHandle, CoreError> {
        self.ensure_running()?;
        let target_id = target_message_id.trim();
        if target_id.is_empty() {
            return Err(invalid_request("target_message_id 不能为空"));
        }
        if target_seq < 1 {
            return Err(invalid_request("target_seq 必须 ≥ 1"));
        }
        if target_seq == i64::MAX {
            return Err(invalid_request("target_seq 过大（beforeSeq 溢出）"));
        }
        validate_limit(limit)?;
        let client = self.api_client()?;
        self.session.require_token()?;
        Ok(MessageContextHandle {
            client,
            auth_generation: self.session.generation(),
            account_id: self.identity.account_id.clone(),
            conversation_id: conversation_id.to_owned(),
            target_message_id: target_id.to_owned(),
            target_seq,
            limit,
        })
    }

    /// 历史引用只读上下文 finish（短锁）：generation gate、AuthRequired 统一出口、
    /// after 非 auth partial、transient 组装；不写 DB/不发普通事件（仅 AuthRequired 例外）。
    pub fn finish_message_context(
        &mut self,
        handle: &MessageContextHandle,
        outcome: MessageContextFetchOutcome,
    ) -> Result<MessageContextWindow, CoreError> {
        if handle.generation() != self.session.generation() {
            return Err(CoreError::Cancelled);
        }
        match outcome {
            MessageContextFetchOutcome::TargetMissing => Ok(empty_context_window()),
            MessageContextFetchOutcome::Complete { before, after } => {
                let messages = build_context_messages(before, after, handle.account_id());
                Ok(MessageContextWindow {
                    messages,
                    target_found: true,
                    after_loaded: true,
                    after_error_code: None,
                })
            }
            MessageContextFetchOutcome::AfterError { before, error } => {
                let messages = build_context_messages(before, Vec::new(), handle.account_id());
                Ok(MessageContextWindow {
                    messages,
                    target_found: true,
                    after_loaded: false,
                    after_error_code: Some(context_error_code(&error)),
                })
            }
            MessageContextFetchOutcome::BeforeError(error) => Err(error),
            MessageContextFetchOutcome::AuthFailure { phase: _, error } => {
                self.note_net_error("net.message_context", &error);
                Err(error)
            }
        }
    }

    /// task-4：显式按需“更早一页”网络回源（不是本地 messages_before，不产生 gap）。
    /// 成功只写历史消息并下调 local_floor_seq；不改变 recv/synced/read、不改 unread；server_has_more 独立返回。
    pub async fn load_older_messages(
        &mut self,
        conversation_id: &str,
        before_seq: i64,
        limit: u32,
    ) -> Result<OlderHistoryOutcome, CoreError> {
        if before_seq <= 0 {
            return Err(CoreError::Protocol {
                status: 400,
                code: codes::INVALID_REQUEST.to_owned(),
                message: "beforeSeq 必须 ≥ 1（草案 §4.5）".to_owned(),
                retryable: false,
                details: None,
            });
        }
        validate_limit(limit)?;
        self.ensure_running()?;
        let client = self.api_client()?;
        self.session.require_token()?;
        let page = match client
            .list_messages(conversation_id, MessageAnchor::Before(before_seq), limit)
            .await
        {
            Ok(page) => page,
            Err(error) => {
                if matches!(error, CoreError::AuthRequired { .. }) {
                    self.note_net_error("net.older", &error);
                }
                return Err(error);
            }
        };
        let mut messages = page.messages;
        messages.sort_by_key(|message| message.seq);
        let head_seq = messages.iter().map(|message| message.seq).min();
        let tail_seq = messages.iter().map(|message| message.seq).max();
        let fetched = u32::try_from(messages.len()).unwrap_or(u32::MAX);
        let now = db::now_ms();
        let old_floor = self
            .db
            .get_conversation(conversation_id)?
            .map_or(0, |c| c.local_floor_seq);
        let has_local_coverage = old_floor > 0 || self.db.message_count(conversation_id)? > 0;
        if let (Some(_head), Some(tail)) = (head_seq, tail_seq) {
            // I-04：只有本页确实接在本地连续窗口之前（tail == local_floor_seq）才能下调 floor；
            // 任意 beforeSeq/不邻接页不得把两层拼起来（messages_before 没有 floor filter）。
            // 本地尚无任何已确认行（首次显示历史/旧测试）时允许作为第一次远端历史页。
            if has_local_coverage && (old_floor <= 0 || tail != old_floor) {
                return Err(CoreError::Protocol {
                    status: 409,
                    code: "history_not_contiguous".to_owned(),
                    message: "更早一页与本地窗口不连续，拒绝下调 local_floor_seq".to_owned(),
                    retryable: false,
                    details: None,
                });
            }
        }
        let old_unread = self
            .db
            .get_conversation(conversation_id)?
            .map_or(0, |c| c.unread_count);
        // 本地分页/apply_incoming_message 的 floor 守卫：先把下界调到实际 head-1（只降），再写历史。
        if let Some(head) = head_seq {
            self.db
                .set_local_floor_seq_lower(conversation_id, (head - 1).max(0))?;
        }
        let mut applied: u32 = 0;
        for message in &messages {
            let produced = self.apply_sync_event(SyncEvent::MessageAppended {
                conversation_id: conversation_id.to_owned(),
                message: message.clone(),
                replay: true,
            })?;
            if produced.iter().any(|event| {
                matches!(
                    event,
                    Event::MessageAppended { .. } | Event::MessageUpdated { .. }
                )
            }) {
                applied = applied.saturating_add(1);
            }
        }
        // 拉历史不改未读：本调用恢复为调用前值（最终仍以 /conversations 为准）。
        self.db
            .set_conversation_unread(conversation_id, old_unread)?;
        if let Some(retained) = page.retained_from_seq {
            self.db
                .note_server_retention(conversation_id, retained, Some(page.has_more), now)?;
        }
        let local_floor_seq = self
            .db
            .get_conversation(conversation_id)?
            .map_or(0, |c| c.local_floor_seq);
        Ok(OlderHistoryOutcome {
            conversation_id: conversation_id.to_owned(),
            fetched,
            applied,
            head_seq,
            tail_seq,
            local_floor_seq,
            server_has_more: page.has_more,
            retained_from_seq: page.retained_from_seq,
        })
    }

    /// 本地缺口对账（强制扫描；D-BF10）：比较本地 `cursors.recv_seq` 与会话高水位
    /// `max(conversations.last_seq, 该会话 MAX(messages.seq))`，为每个缺口投递
    /// [`Event::BackfillNeeded`]`{ after_seq, until_seq, reason: Reconcile }`。
    ///
    /// - **纯本地**：只读本地库 + 投递 core 事件队列，**不发网络请求**（补拉仍由宿主收到
    ///   `BackfillNeeded` 后调用 [`Core::backfill_conversation`] 完成）；
    /// - **前置**：仅当运行中、已认证（内存会话持有 token）、同步监督器存在时执行；
    ///   否则直接返回 `Ok(0)`（不报错、不投递、不修改节流状态）；
    /// - **强制**：忽略 `if_due` 的 30s 全局扫描间隔与在线阶段门禁（`start_sync_authenticated`
    ///   成功后在尚未在线时调用，用于启动/登录/升级后立即自愈）；
    /// - **同缺口节流**：同一 `(conversation_id, after_seq, until_seq)` 缺口在
    ///   [`BACKFILL_RECONCILE_INTERVAL`]（30s）内最多投递一次——`if_due` 周期调用不会
    ///   重复刷屏；缺口变化（`after_seq`/`until_seq` 变化）视为新缺口立即投递。
    ///   补拉成功后 `recv_seq` 前移 → 该会话不再产生缺口（自然不再投递）。
    ///
    /// 返回本次**实际投递**的 `BackfillNeeded` 条数（被节流跳过的不计）。
    pub fn reconcile_backfill_gaps(&mut self) -> Result<usize, CoreError> {
        if !self.backfill_reconcile_gate_open() {
            return Ok(0);
        }
        let now = Instant::now();
        let emitted = self.emit_local_backfill_gaps(now)?;
        self.reconcile_last_scan = Some(now);
        Ok(emitted)
    }

    /// 本地缺口对账（内部节流；D-BF10）：宿主事件泵（FFI `pollEvents` / 桌面
    /// `pump_core_events`）在 `apply_pending_sync_events` 之后调用，充当轻量本地兜底定时器。
    ///
    /// 相比 [`Core::reconcile_backfill_gaps`] 多两道门禁：
    ///
    /// 1. **仅已同步在线**：已应用的连接阶段（`last_phase`）必须为 `CatchingUp`/`Online`
    ///    （[`ConnectionPhase::is_connected`]）；离线/退避/终态直接 `Ok(0)`，不制造重试噪声。
    ///    启动时的强制对账由 `start_sync_authenticated` 负责；其缺口事件由宿主的 Backfill
    ///    worker 处理（可重试/延迟到 online）。在线前 `if_due` 不消耗全局节流窗口，
    ///    一旦在线即可执行；
    /// 2. **全局 30s 节流**：距上次扫描（含刚成功的强制对账）不足
    ///    [`BACKFILL_RECONCILE_INTERVAL`] 时直接 `Ok(0)`，不查库。
    ///
    /// 扫描本身与强制版共用同一逻辑（同样的同缺口 30s 去重）。返回本次实际投递条数。
    pub fn reconcile_backfill_gaps_if_due(&mut self) -> Result<usize, CoreError> {
        if !self.backfill_reconcile_gate_open() {
            return Ok(0);
        }
        if !self.last_phase.is_connected() {
            return Ok(0);
        }
        let now = Instant::now();
        if let Some(last_scan) = self.reconcile_last_scan
            && now.saturating_duration_since(last_scan) < BACKFILL_RECONCILE_INTERVAL
        {
            return Ok(0);
        }
        let emitted = self.emit_local_backfill_gaps(now)?;
        self.reconcile_last_scan = Some(now);
        Ok(emitted)
    }

    /// 本地缺口对账前置（D-BF10）：运行中 + 已认证（内存会话有 token）+ 同步监督器存在。
    fn backfill_reconcile_gate_open(&self) -> bool {
        self.running && self.session.has_token() && self.sync.is_some()
    }

    /// 扫描本地缺口并按「同缺口 30s 最多投递一次」投递 `Event::BackfillNeeded`。
    ///
    /// 不修改 `reconcile_last_scan`（由调用方在完整成功后更新）；返回实际投递条数。
    fn emit_local_backfill_gaps(&mut self, now: Instant) -> Result<usize, CoreError> {
        let gaps = self.db.backfill_gaps()?;
        let mut emitted = 0;
        let mut next_marks: HashMap<(String, i64, i64), Instant> =
            HashMap::with_capacity(gaps.len());
        for gap in gaps {
            let state = self.db.window_state(&gap.conversation_id)?;
            if state.as_ref().is_some_and(|state| state.is_warm_pending()) {
                continue;
            }
            let window_policy_active = state
                .as_ref()
                .is_some_and(|state| state.is_windowed() || state.is_cleared());
            let recv = self
                .db
                .cursor(&gap.conversation_id)?
                .map_or(0, |cursor| cursor.recv_seq);
            let gap_len = gap.until_seq.saturating_sub(recv);
            let server_cleaned_prefix = state.as_ref().is_some_and(|state| {
                state.server_retained_from_seq > 0
                    && state.server_retained_from_seq.saturating_sub(1) > recv
            });
            // task-4 WindowPolicy：大 gap（仅已 windowed/cleared 状态）或 server 已清掉前缀（C-01）
            // 不走小 gap Backfill；只登记 warm_pending，warm-start 成功后按 current U 一次性提交。
            if server_cleaned_prefix || (window_policy_active && gap_len > SYNC_WINDOW_MESSAGES) {
                self.db.mark_window_warm_pending(
                    &gap.conversation_id,
                    gap.until_seq,
                    db::now_ms(),
                )?;
                continue;
            }
            let key = (gap.conversation_id.clone(), gap.after_seq, gap.until_seq);
            let previous = self.reconcile_gap_emitted.get(&key).copied();
            let throttled = previous.is_some_and(|emitted_at| {
                now.saturating_duration_since(emitted_at) < BACKFILL_RECONCILE_INTERVAL
            });
            if throttled {
                if let Some(emitted_at) = previous {
                    next_marks.insert(key, emitted_at);
                }
                continue;
            }
            next_marks.insert(key, now);
            emitted += 1;
            tracing::debug!(
                conversation_id = %gap.conversation_id,
                after_seq = gap.after_seq,
                until_seq = gap.until_seq,
                "本地对账发现消息缺口：投递 BackfillNeeded(gap_reconcile)"
            );
            self.emit(Event::BackfillNeeded(BackfillRequest {
                conversation_id: gap.conversation_id,
                after_seq: gap.after_seq,
                until_seq: gap.until_seq,
                reason: BackfillReason::Reconcile,
            }));
        }
        // 只保留当前仍存在的缺口标记（已闭合/变化的缺口自然清理，内存有界）。
        self.reconcile_gap_emitted = next_marks;
        Ok(emitted)
    }

    /// 自有 agent 只读列表（`GET /agents` + 本地 `dm_agent` 会话关联；1.0.0 联系人页）。
    ///
    /// - 只返回**自己 owner** 的 agent（服务端 `GET /agents` 语义，05 §3.2）；
    /// - `conversation_id` 来自本地结构（有没有会话不影响列表展示）；
    /// - 不发事件、不改本地库（纯只读 + 网络查询）；401 走统一 `AuthRequired` 出口。
    pub async fn list_agents(&mut self) -> Result<Vec<AgentSummary>, CoreError> {
        self.ensure_running()?;
        let client = self.api_client()?;
        let agents = match client.list_agents().await {
            Ok(agents) => agents,
            Err(error) => {
                self.note_net_error("net.agents", &error);
                return Err(error);
            }
        };
        let conversations = self.db.list_conversations(false, MAX_QUERY_LIMIT)?;
        Ok(agents
            .iter()
            .map(|agent| {
                let conversation_id =
                    agents::dm_agent_conversation(&conversations, &agent.agent_id)
                        .map(|conversation| conversation.conversation_id.clone());
                AgentSummary::from_dto(agent, conversation_id)
            })
            .collect())
    }

    /// 新建自有 agent（`POST /agents`，协议 05 §3.1；1.0.0-rc2 客户端入口）。
    ///
    /// - 名字先本地校验（[`agents::validate_agent_name`]：trim 后 1–32 码点、无控制字符）；
    /// - `visibility` 缺省 `private`，R1 其它取值本地拒绝（[`agents::validate_agent_visibility`]）；
    /// - 成功后返回新建 agent 的 [`AgentSummary`]（`attach=Detached`、无 `dm_agent` 会话：
    ///   新 agent 要等桥接 `POST /agents/{id}/attach` 后才有承载，协议 05 §4.2）；
    /// - 服务端业务错误原样透传（`agent_limit_reached`/`invalid_agent_name`…，UI 展示
    ///   `code`+`message`）；401 走统一 `AuthRequired`（清 token + 事件）。
    ///
    /// 内核不缓存 agent 列表：调用方（worker/UI）收到结果后按需再 `GET /agents`
    /// （[`Core::list_agents`]）刷新，避免本地缓存与服务端 attachment 状态不一致。
    pub async fn create_agent(
        &mut self,
        name: &str,
        visibility: Option<&str>,
    ) -> Result<AgentSummary, CoreError> {
        self.ensure_running()?;
        let name = agents::validate_agent_name(name)?;
        let visibility = agents::validate_agent_visibility(visibility)?;
        let client = self.api_client()?;
        let request = CreateAgentRequest {
            name: name.clone(),
            avatar: None,
            visibility: Some(visibility),
        };
        let agent = match client.create_agent(&request).await {
            Ok(agent) => agent,
            Err(error) => {
                self.note_net_error("net.agents.create", &error);
                return Err(error);
            }
        };
        // 新 agent 通常还没有 dm_agent 会话；本地若已存在（例如先建了会话）就带出来。
        let conversations = self.db.list_conversations(false, MAX_QUERY_LIMIT)?;
        let conversation_id = agents::dm_agent_conversation(&conversations, &agent.agent_id)
            .map(|conversation| conversation.conversation_id.clone());
        tracing::info!(
            agent_id = %agent.agent_id,
            name = %name,
            "agent 已创建（等待桥接 attach 后接入）"
        );
        Ok(AgentSummary::from_dto(&agent, conversation_id))
    }

    /// 编辑自有 agent（`PATCH /agents/{id}`，协议 05 §3.3；1.0.0-rc3 联系人行尾 ⚙）。
    ///
    /// - `agent_id` 必填（`a{n}`；空值本地 400 `invalid_request`，不发网络请求）；
    /// - `name` / `avatar` / `visibility` 至少给一个（`None` = 该字段不改）：名字走
    ///   [`agents::validate_agent_name`]，可见性走 [`agents::validate_agent_visibility`]
    ///   （R1 只允许 `private`：把旧数据收紧为唯一可用可见性）；avatar 原样上送（`Some("")`
    ///   清空），不本地 trim/限制长度，服务端按字节上限与 invalid_avatar 权威校验；
    /// - 返回更新后的 [`AgentSummary`]（`conversation_id` 仍从本地结构关联）；
    /// - 服务端业务错误原样透传（`forbidden_owner` / `agent_not_found` / `invalid_agent_name`…,
    ///   05 §3.3/§10）；401 走统一 `AuthRequired`（清 token + 事件）。
    ///
    /// 内核不缓存 agent 列表：调用方收到结果后按需再 `GET /agents`（[`Core::list_agents`]）。
    pub async fn update_agent(
        &mut self,
        agent_id: &str,
        name: Option<&str>,
        avatar: Option<&str>,
        visibility: Option<&str>,
    ) -> Result<AgentSummary, CoreError> {
        self.ensure_running()?;
        let agent_id = agent_id.trim();
        if agent_id.is_empty() {
            return Err(invalid_request("agentId 不能为空（协议 05 §3.3）"));
        }
        if name.is_none() && avatar.is_none() && visibility.is_none() {
            return Err(invalid_request(
                "至少提供一个要修改的字段（name / avatar / visibility，协议 05 §3.3）",
            ));
        }
        let name = name.map(agents::validate_agent_name).transpose()?;
        let visibility = visibility
            .map(|value| agents::validate_agent_visibility(Some(value)))
            .transpose()?;
        let client = self.api_client()?;
        let request = UpdateAgentRequest {
            name,
            avatar: avatar.map(str::to_owned),
            visibility,
        };
        let agent = match client.update_agent(agent_id, &request).await {
            Ok(agent) => agent,
            Err(error) => {
                self.note_net_error("net.agents.update", &error);
                return Err(error);
            }
        };
        let conversations = self.db.list_conversations(false, MAX_QUERY_LIMIT)?;
        let conversation_id = agents::dm_agent_conversation(&conversations, &agent.agent_id)
            .map(|conversation| conversation.conversation_id.clone());
        tracing::info!(
            agent_id = %agent.agent_id,
            name = %agent.name,
            visibility = %agent.visibility,
            "agent 已更新（名称/头像/可见性，协议 05 §3.3）"
        );
        Ok(AgentSummary::from_dto(&agent, conversation_id))
    }

    /// 删除自有联系人（`DELETE /agents/{id}`，M4 §3.2 修订口径）。
    ///
    /// 仅服务端软删该 agent：**不** detach、不改 `agent_attachments`、不通知 harness、
    /// 不动设备/凭证/桥接；**不删本地会话/消息**（历史 sender 快照保留）。
    /// 本方法不改本地库、成功**不发事件**：调用方成功后自行 `list_agents()`（及需要时
    /// 刷新会话）即可；本地会话保留，只读/输入限制由宿主按既有能力处理。
    ///
    /// - `agent_id` 先去首尾空白；空 → 协议 400 `invalid_request`（不联网）；非法字符由
    ///   `ApiClient` 路径段校验拒绝（同样 400）；
    /// - 错误统一经 [`Self::finish_net`] → `note_net_error("net.agents.delete", …)`：
    ///   401 清 token/停同步/发 `Event::AuthRequired`，其它非致命错误发
    ///   `Event::Error { scope: "net.agents.delete" }`；
    /// - 服务端业务错误原样透传（`forbidden_owner` / `agent_not_found` …）。
    pub async fn delete_agent(&mut self, agent_id: &str) -> Result<(), CoreError> {
        self.ensure_running()?;
        let agent_id = agent_id.trim();
        if agent_id.is_empty() {
            return Err(invalid_request("agentId 不能为空（M4 §3.2）"));
        }
        let result = match self.api_client() {
            Ok(client) => client.delete_agent(agent_id).await,
            Err(error) => Err(error),
        };
        self.finish_net("net.agents.delete", result)
    }

    /// 打开某 agent 的 `dm_agent` 会话：本地已有 → 直接返回；否则 `POST /conversations` 建会话并落库。
    ///
    /// 返回协议会话 id（`c{n}`）；建会话成功后发 [`Event::ConversationsChanged`]，宿主用
    /// [`Core::conversations`] 重查即可看到新会话（幂等：服务端 `created=false` 也走同一落库）。
    pub async fn ensure_dm_agent_conversation(
        &mut self,
        agent_id: &str,
    ) -> Result<String, CoreError> {
        self.ensure_running()?;
        let conversations = self.db.list_conversations(false, MAX_QUERY_LIMIT)?;
        if let Some(conversation) = agents::dm_agent_conversation(&conversations, agent_id) {
            return Ok(conversation.conversation_id.clone());
        }
        let client = self.api_client()?;
        let response = match client.create_conversation_dm_agent(agent_id).await {
            Ok(response) => response,
            Err(error) => {
                self.note_net_error("net.conversation", &error);
                return Err(error);
            }
        };
        self.apply_server_conversation(&upsert_from_conversation(&response.conversation))?;
        self.emit(Event::ConversationsChanged { count: 1 });
        tracing::info!(
            agent_id,
            conversation_id = %response.conversation.conversation_id,
            created = response.created,
            "dm_agent 会话已就绪（联系人页打开会话）"
        );
        Ok(response.conversation.conversation_id)
    }

    // -----------------------------------------------------------------
    // 群聊一期管理（group-chat-contract v1 §4；权限/校验在 server，core 只写 server 返回的单一 DTO）
    // -----------------------------------------------------------------

    /// 把服务端返回的 group Conversation 写回本地（members/settings/title 单一真源），并发既有事件。
    fn apply_group_conversation(
        &mut self,
        group: &crate::protocol::types::Conversation,
    ) -> Result<db::Conversation, CoreError> {
        self.apply_server_conversation(&upsert_from_conversation(group))?;
        self.emit_conversations_changed()?;
        self.db
            .get_conversation(&group.conversation_id)?
            .ok_or_else(|| {
                CoreError::Storage(format!(
                    "群聊响应已写入但本地会话缺失：{}",
                    group.conversation_id
                ))
            })
    }

    /// 建群（POST /groups）；请求者 account 自动为唯一 owner；成功写回返回 group + ConversationsChanged。
    pub async fn create_group(
        &mut self,
        name: &str,
        agent_ids: &[String],
        settings: Option<GroupSettingsPatch>,
    ) -> Result<db::Conversation, CoreError> {
        self.ensure_running()?;
        let request = CreateGroupRequest {
            name: name.to_owned(),
            agent_ids: agent_ids.to_vec(),
            settings,
        };
        let result = match self.api_client() {
            Ok(client) => client.create_group(&request).await,
            Err(error) => Err(error),
        };
        let group = self.finish_net("net.group.create", result)?;
        self.apply_group_conversation(&group)
    }

    /// 改群名（PATCH /groups/{gid}）；owner 判定在 server；成功用返回 group 覆盖本地 title。
    pub async fn rename_group(
        &mut self,
        group_id: &str,
        name: &str,
    ) -> Result<db::Conversation, CoreError> {
        self.ensure_running()?;
        let request = RenameGroupRequest {
            name: name.to_owned(),
        };
        let result = match self.api_client() {
            Ok(client) => client.rename_group(group_id, &request).await,
            Err(error) => Err(error),
        };
        let group = self.finish_net("net.group.rename", result)?;
        self.apply_group_conversation(&group)
    }

    /// 改群设置两项开关（PATCH /groups/{gid}/settings）；响应只有 settings，写本地 settings_json。
    pub async fn update_group_settings(
        &mut self,
        group_id: &str,
        patch: GroupSettingsPatch,
    ) -> Result<GroupSettings, CoreError> {
        self.ensure_running()?;
        let result = match self.api_client() {
            Ok(client) => client.update_group_settings(group_id, &patch).await,
            Err(error) => Err(error),
        };
        let settings = self.finish_net("net.group.settings", result)?;
        let value = serde_json::to_value(&settings).map_err(|error| CoreError::Internal {
            incident_id: format!("group-settings-serialize:{error}"),
        })?;
        self.db.set_conversation_settings(group_id, &value)?;
        self.emit_conversations_changed()?;
        Ok(settings)
    }

    /// 加自己的 agent（POST /groups/{gid}/members）；开关/上限/归属均由 server 判定。
    pub async fn add_group_agent(
        &mut self,
        group_id: &str,
        agent_id: &str,
    ) -> Result<db::Conversation, CoreError> {
        self.ensure_running()?;
        let request = AddGroupMemberRequest {
            agent_id: agent_id.to_owned(),
        };
        let result = match self.api_client() {
            Ok(client) => client.add_group_agent(group_id, &request).await,
            Err(error) => Err(error),
        };
        let group = self.finish_net("net.group.member.add", result)?;
        self.apply_group_conversation(&group)
    }

    /// 移除群成员（DELETE /groups/{gid}/members/{memberKind}/{memberId}；一期仅 agent）。
    pub async fn remove_group_member(
        &mut self,
        group_id: &str,
        member_kind: &str,
        member_id: &str,
    ) -> Result<db::Conversation, CoreError> {
        self.ensure_running()?;
        let result = match self.api_client() {
            Ok(client) => {
                client
                    .remove_group_member(group_id, member_kind, member_id)
                    .await
            }
            Err(error) => Err(error),
        };
        let group = self.finish_net("net.group.member.remove", result)?;
        self.apply_group_conversation(&group)
    }

    /// 解散群（POST /groups/{gid}/dissolve；owner）：成功隐藏本地群并清除 pending/remote，列表移除。
    pub async fn dissolve_group(&mut self, group_id: &str) -> Result<(), CoreError> {
        self.ensure_running()?;
        let result = match self.api_client() {
            Ok(client) => client.dissolve_group(group_id).await,
            Err(error) => Err(error),
        };
        self.finish_net("net.group.dissolve", result)?;
        let now = db::now_ms();
        if self.db.get_conversation(group_id)?.is_some() {
            self.db.set_conversation_hidden(group_id, Some(now))?;
            self.db.mark_window_cleared(group_id, now)?;
        }
        self.emit_conversations_changed()?;
        Ok(())
    }

    /// 上报已读（草案 §4.6：`POST /conversations/{id}/read`，`seq` 只进不退）。
    ///
    /// 先在本地推进游标（UI 立即清未读，不等网络），再尽力上报；网络失败不回滚本地游标，
    /// 401 走统一 `AuthRequired` 出口（清 token + 事件）。未配置网络/未认证时只做本地推进。
    pub async fn report_read(
        &mut self,
        conversation_id: &str,
        read_seq: i64,
    ) -> Result<(), CoreError> {
        self.ensure_running()?;
        if read_seq < 0 {
            return Err(not_ready("read.seq 不能为负（草案 §4.6）"));
        }
        self.mark_read(conversation_id, read_seq, db::now_ms())?;
        let Some(client) = self.begin_report_read(read_seq)? else {
            return Ok(());
        };
        let result = match client.mark_read(conversation_id, read_seq).await {
            Ok(_) => Ok(()),
            Err(error) => Err(error),
        };
        self.finish_report_read(result)
    }

    /// 已读上报的网络阶段准备（FLOW-PERF-01）：调用方已做本地 `mark_read`
    /// （`Command::MarkRead`）。返回 `Some(client)` 表示应发 `POST /conversations/{id}/read`；
    /// 无网络/未登录/无 token 时返回 `Ok(None)`（与 `report_read` 的短路语义一致）。
    pub fn begin_report_read(&self, read_seq: i64) -> Result<Option<ApiClient>, CoreError> {
        self.ensure_running()?;
        if read_seq < 0 {
            return Err(not_ready("read.seq 不能为负（草案 §4.6）"));
        }
        let Some(client) = self.net.as_ref().map(|network| network.client.clone()) else {
            return Ok(None);
        };
        if !self.session.has_token() {
            return Ok(None);
        }
        Ok(Some(client))
    }

    /// 应用已读上报的网络结果：与 `report_read` 的 await 之后一致，失败走 `note_net_error`。
    pub fn finish_report_read(&mut self, result: Result<(), CoreError>) -> Result<(), CoreError> {
        match result {
            Ok(()) => Ok(()),
            Err(error) => {
                self.note_net_error("net.read", &error);
                Err(error)
            }
        }
    }

    /// 发送输入状态（M2-b；`setTyping(conversationId, typing)`，草案 §4.7）。
    ///
    /// 尽力而为：未配置网络或未认证 → `Ok(())`（不发请求、不报错，与 Fake 的 `setTyping`
    /// 不抛一致）；有 token 时 `POST /conversations/{id}/typing`（body `{state:"start"|"stop"}`）；
    /// 失败经 `note_net_error("net.typing", …)` 后返回 Err（401 会清 token/停同步/发
    /// `Event::AuthRequired`；UI 把 typing 异常当非致命提示）。
    pub async fn send_typing(
        &mut self,
        conversation_id: &str,
        typing: bool,
    ) -> Result<(), CoreError> {
        self.ensure_running()?;
        let Some(client) = self.net.as_ref().map(|network| network.client.clone()) else {
            return Ok(());
        };
        if !self.session.has_token() {
            return Ok(());
        }
        match client.typing(conversation_id, typing).await {
            Ok(()) => Ok(()),
            Err(error) => {
                self.note_net_error("net.typing", &error);
                Err(error)
            }
        }
    }

    /// 附件磁盘缓存目录：`<data_dir>/cache/attachments`（task-89；宿主/worker 共用）。
    #[must_use]
    pub fn attachments_cache_dir(&self) -> std::path::PathBuf {
        attachments_cache_dir(&self.config.data_dir)
    }

    /// 下载聊天附件字节：`GET /attachments/{id}`（草案 §9.1；只有 `Authorization` 头、
    /// 无 Range/206）。
    ///
    /// token 由内存会话提供（[`ApiClient::download_attachment`] 内部展开，不缓存）；
    /// 401 走统一 `AuthRequired` 出口（清 token + 事件），其它错误映射为 `CoreError`。
    /// **非 401 失败**（404/Transport/5xx/…）经 `note_net_error("net.attachment", …)` 会同时
    /// 入队 `Event::Error{scope:"net.attachment"}`（既有统一错误面；host 应避免与命令异常双重提示）。
    /// 本方法**不落盘**：缓存与解码归宿主 `attachments` 层（core 只提供字节）。
    pub async fn download_attachment(&mut self, file_id: &str) -> Result<Vec<u8>, CoreError> {
        self.ensure_running()?;
        validate_attachment_file_id(file_id)?;
        let client = self.api_client()?;
        match client.download_attachment(file_id).await {
            Ok(bytes) => Ok(bytes),
            Err(error) => {
                self.note_net_error("net.attachment", &error);
                Err(error)
            }
        }
    }

    /// 准备一次**锁外**附件下载（M4 §2.2 异步下载基础设施；短锁调用）：校验 `file_id`
    /// 当前缓存的上传限制；未 refresh 时返回协议默认（from_server=false），不联网。
    #[must_use]
    pub fn attachment_limits(&self) -> AttachmentLimitsSnapshot {
        self.attachment_limits
            .as_ref()
            .map_or_else(AttachmentLimitsSnapshot::default, |limits| {
                AttachmentLimitsSnapshot::from_info(limits)
            })
    }

    /// 刷新 /info.limits 缓存（GET /info，公开端点）；成功 from_server=true。
    pub async fn refresh_attachment_limits(
        &mut self,
    ) -> Result<AttachmentLimitsSnapshot, CoreError> {
        self.ensure_running()?;
        let result = match self.api_client() {
            Ok(client) => client.get_info().await.map(|info| info.limits),
            Err(error) => Err(error),
        };
        let limits = self.finish_net("net.attachment.limits", result)?;
        self.attachment_limits = Some(limits);
        Ok(self.attachment_limits())
    }

    /// 缓存的上传统计（无缓存时为 0；不联网）。上传成功/GET usage 会更新。
    #[must_use]
    pub fn attachment_usage(&self) -> AttachmentUsage {
        self.attachment_usage.clone().unwrap_or_default()
    }

    /// GET /attachments/usage，并更新 core 缓存（服务端权威）。
    pub async fn get_attachment_usage(&mut self) -> Result<AttachmentUsage, CoreError> {
        self.ensure_running()?;
        let result = match self.api_client() {
            Ok(client) => client.get_attachment_usage().await,
            Err(error) => Err(error),
        };
        let usage = self.finish_net("net.attachment.usage", result)?;
        self.attachment_usage = Some(usage.clone());
        Ok(usage)
    }

    /// 与 get_attachment_usage 同义（FFI refresh_attachment_usage 使用）。
    pub async fn refresh_attachment_usage(&mut self) -> Result<AttachmentUsage, CoreError> {
        self.get_attachment_usage().await
    }

    /// 上传 200 / usage 响应回写缓存（调用方负责 generation 校验）。
    /// GET /attachments/cleanup-preview（无本地 preview cache；server 权威）。
    ///
    /// 成功将响应 usage 回写 attachment usage cache（与 upload / GET usage 同口径）；
    /// 不计算日期、不按本地数据推断资格。旧调用方/缓存语义不变。
    pub async fn attachment_cleanup_preview(
        &mut self,
    ) -> Result<AttachmentCleanupPreview, CoreError> {
        self.ensure_running()?;
        let result = match self.api_client() {
            Ok(client) => client.attachment_cleanup_preview().await,
            Err(error) => Err(error),
        };
        let preview = self.finish_net("net.attachment.cleanup.preview", result)?;
        self.note_attachment_usage(preview.usage.clone());
        Ok(preview)
    }

    /// POST /attachments/cleanup：scope 严格 token（older_than_7d / within_7d / all）。
    ///
    /// 本地先校验 scope（非法 → 400 invalid_request，零网络）；成功后以响应 usage 回写
    /// attachment usage cache。重复清理由 server 幂等返回 removed=0；不写任何本地消息状态。
    pub async fn cleanup_attachments(
        &mut self,
        scope: &str,
    ) -> Result<AttachmentCleanupResult, CoreError> {
        self.ensure_running()?;
        validate_attachment_cleanup_scope(scope)?;
        let result = match self.api_client() {
            Ok(client) => client.cleanup_attachments(scope).await,
            Err(error) => Err(error),
        };
        let cleanup = self.finish_net("net.attachment.cleanup", result)?;
        self.note_attachment_usage(cleanup.usage.clone());
        Ok(cleanup)
    }

    pub fn note_attachment_usage(&mut self, usage: AttachmentUsage) {
        self.attachment_usage = Some(usage);
    }

    /// 删除 pending 附件（DELETE /attachments/{id}）；attached → 409 attachment_in_use。
    pub async fn delete_attachment(&mut self, file_id: &str) -> Result<(), CoreError> {
        self.ensure_running()?;
        validate_attachment_file_id(file_id)?;
        let result = match self.api_client() {
            Ok(client) => client.delete_attachment(file_id).await,
            Err(error) => Err(error),
        };
        self.finish_net("net.attachment.delete", result)
    }

    /// 锁外流式上传句柄（短锁校验运行/网络/token + 克隆 ApiClient + 捕获认证代次）。
    pub fn attachment_upload_handle(&self) -> Result<AttachmentUploadHandle, CoreError> {
        self.ensure_running()?;
        let client = self.api_client()?;
        self.session.require_token()?;
        Ok(AttachmentUploadHandle {
            client,
            generation: self.session.generation(),
        })
    }

    /// Core 级流式上传便利入口（单线程调用；FFI 走 attachment_upload_handle 锁外网络）。
    /// 成功更新 usage 缓存；失败按既有 attachment generation 出口（401 清 token/AuthRequired）。
    #[allow(clippy::too_many_arguments)]
    pub async fn upload_attachment_file(
        &mut self,
        file_name: &str,
        source_path: &std::path::Path,
        upload_id: Option<&str>,
        progress: &(dyn Fn(u64, u64) + Send + Sync),
        cancel: &CancelToken,
    ) -> Result<UploadAttachmentResponse, CoreError> {
        let handle = self.attachment_upload_handle()?;
        let generation = handle.generation();
        let result = handle
            .upload_file(file_name, source_path, upload_id, progress, cancel)
            .await;
        match result {
            Ok(response) => {
                if self.attachment_generation_is_current(generation) {
                    self.note_attachment_usage(response.usage.clone());
                    Ok(response)
                } else {
                    Err(CoreError::Cancelled)
                }
            }
            Err(error) => {
                if self.finish_attachment_download_error(
                    generation,
                    "net.attachment.upload",
                    &error,
                ) {
                    Err(error)
                } else {
                    Err(CoreError::Cancelled)
                }
            }
        }
    }

    /// （32 位小写 hex，非法 → 协议 400 `invalid_request`）、运行中（`NotReady`）、网络已配置
    /// （`NotReady`）、已登录（`AuthRequired{LoginRequired}`），克隆 `ApiClient` 并捕获当前
    /// `AuthSession::generation()`。**不联网、不写盘**。
    ///
    /// 返回的 [`AttachmentDownloadHandle`] 不持 `Core` 锁，可在释放锁后于任意线程
    /// `download(file_id)`；失败/成功结果按 [`Self::finish_attachment_download_error`] 与
    /// [`Self::attachment_generation_is_current`] 做代次校验（登出/换服/重登后的旧结果丢弃）。
    pub fn begin_attachment_download(
        &mut self,
        file_id: &str,
    ) -> Result<AttachmentDownloadHandle, CoreError> {
        self.ensure_running()?;
        validate_attachment_file_id(file_id)?;
        self.attachment_download_handle()
    }

    /// 构造附件下载句柄（不校验 `file_id`）：校验运行中 + 网络已配置 + 已登录，克隆
    /// `ApiClient` 并捕获当前认证代次。校验口径与 [`Self::begin_attachment_download`] 一致
    /// （除 `file_id`）；**不联网、不写盘、不持锁跨 await**。
    pub fn attachment_download_handle(&self) -> Result<AttachmentDownloadHandle, CoreError> {
        self.ensure_running()?;
        let client = self.api_client()?;
        self.session.require_token()?;
        Ok(AttachmentDownloadHandle {
            client,
            generation: self.session.generation(),
        })
    }

    /// 当前认证代次是否仍等于句柄捕获的代次（`false` = 登出/换服/重登/401 后已过期）。
    ///
    /// 成功路径：写目标文件前调用；`false` 时丢弃已下载字节，不提交目标文件。
    #[must_use]
    pub fn attachment_generation_is_current(&self, generation: u64) -> bool {
        self.session.generation() == generation
    }

    /// 在认证代次仍等于 `generation` 时执行一次短提交（例如下载缓存 rename），
    /// 期间阻塞 `set`/`clear` 的同一把会话锁，避免 generation 检查与 commit 之间的窗口。
    ///
    /// 代次失效或操作失败返回 `None`（外层按 `Cancelled` 收尾）；`commit` 内不得重入 core。
    pub fn with_current_attachment_generation<R>(
        &self,
        generation: u64,
        commit: impl FnOnce() -> R,
    ) -> Option<R> {
        self.session.with_generation_if_current(generation, commit)
    }

    /// 附件下载失败回传（短锁调用）：**仅当认证代次未变时**走 [`Self::note_net_error`]。
    ///
    /// - 返回 `true`：代次相同，已按统一错误出口处理（401 清 token/停同步/发
    ///   `Event::AuthRequired`；非 401 发 `Event::Error { scope }`）；
    /// - 返回 `false`：代次已变（登出/换服/重登后的旧结果）→ **丢弃**，不写事件、不清 token、
    ///   不污染新会话。
    pub fn finish_attachment_download_error(
        &mut self,
        generation: u64,
        scope: &'static str,
        error: &CoreError,
    ) -> bool {
        if !self.attachment_generation_is_current(generation) {
            tracing::debug!(
                generation,
                current = self.session.generation(),
                "附件下载错误来自旧认证代次：丢弃"
            );
            return false;
        }
        self.note_net_error(scope, error);
        true
    }

    /// 用当前认证会话启动 SSE 同步监督器（补 token/role/device/游标注入）。
    ///
    /// 与 [`Core::start_sync`] 的区别：事件出口/分类器/游标/token 全部由内核提供，
    /// 宿主只需传 tokio 句柄；游标从本地库 `cursors` 表恢复（`since` 补拉水位取 `recv_seq`）。
    pub fn start_sync_authenticated(
        &mut self,
        runtime: &tokio::runtime::Handle,
    ) -> Result<(), CoreError> {
        self.ensure_running()?;
        self.api_client()?;
        let identity = self.session.identity().ok_or(CoreError::AuthRequired {
            reason: crate::error::AuthRequiredReason::LoginRequired,
        })?;
        let config = SseClientConfig::from_core_config(
            &self.config,
            identity.role.clone(),
            identity.account_id,
            identity.device_id,
        );
        let token: Arc<dyn TokenProvider> = Arc::new(self.session.clone());
        let cursors = self.restore_cursors()?;
        let mut deps = SyncDeps::new(
            config,
            Arc::clone(&self.sync_sink),
            Arc::new(self.index.clone()),
            token,
        );
        deps = deps.with_cursors(Arc::new(std::sync::Mutex::new(cursors)));
        self.start_sync(runtime, deps)?;
        // D-BF10：监督器启动成功后**强制**本地对账一次（启动/登录/升级后立即自愈，不等新帧）。
        // 此时通常尚未在线（ConnectionChanged 还没 apply），故用强制版而非 if_due；
        // 缺口事件由宿主的 Backfill worker 排队/延迟到 online 处理。对账失败（本地库错误）
        // 只告警：同步监督器已成功启动，不回滚、不把启动判为失败。
        if let Err(error) = self.reconcile_backfill_gaps() {
            tracing::warn!(%error, "启动后本地缺口对账失败（忽略）");
        }
        Ok(())
    }

    /// 本地会话列表（只读；`Query::Conversations` 的宿主便捷入口）。
    ///
    /// 顺序即 core 唯一排序（hidden → pinned_at DESC → last_message_at DESC → id ASC），
    /// host 直接消费、不得重排普通行（PodSystem 仅由 host 按设计单行插入）。
    ///
    /// 与 [`Core::query`] 的差异：本方法**直接返回**结果、不投递 `Event::QueryResult`，
    /// 供宿主主循环每帧重建视图（P2-B 桌面接线）；P2-C actor 化后统一走 Query/Event。
    pub fn conversations(
        &self,
        include_hidden: bool,
        limit: u32,
    ) -> Result<Vec<db::Conversation>, CoreError> {
        self.ensure_running()?;
        validate_limit(limit)?;
        Ok(self.db.list_conversations(include_hidden, limit)?)
    }

    /// 隐藏会话（仅本机列表软隐藏；保留历史、未读、游标与服务端消息）。
    pub fn hide_conversation(
        &mut self,
        conversation_id: &str,
        at_ms: i64,
    ) -> Result<(), CoreError> {
        self.ensure_running()?;
        self.db
            .set_conversation_hidden(conversation_id, Some(at_ms))?;
        self.emit_conversations_changed()?;
        Ok(())
    }

    /// 重新显示隐藏会话（从联系人再次打开等场景）。
    pub fn unhide_conversation(&mut self, conversation_id: &str) -> Result<(), CoreError> {
        self.ensure_running()?;
        self.db.set_conversation_hidden(conversation_id, None)?;
        self.emit_conversations_changed()?;
        Ok(())
    }

    /// 置顶/取消置顶（仅本地；PodSystem/不存在 → NotFound；成功含幂等 no-op 发 pref→changed）。
    pub fn set_conversation_pinned(
        &mut self,
        conversation_id: &str,
        pinned: bool,
        at_ms: i64,
    ) -> Result<(), CoreError> {
        self.ensure_running()?;
        self.db
            .set_conversation_pinned(conversation_id, pinned, at_ms)?;
        let conversation = self.db.get_conversation(conversation_id)?.ok_or_else(|| {
            crate::db::DbError::NotFound {
                entity: "conversations",
            }
        })?;
        self.emit(Event::ConversationPreferenceChanged {
            conversation_id: conversation.conversation_id.clone(),
            pinned_at: conversation.pinned_at,
            muted: conversation.muted,
        });
        self.emit_conversations_changed()?;
        Ok(())
    }

    /// 免打扰（仅本地；PodSystem/不存在 → NotFound；成功含幂等 no-op 发 pref→changed）。
    pub fn set_conversation_muted(
        &mut self,
        conversation_id: &str,
        muted: bool,
    ) -> Result<(), CoreError> {
        self.ensure_running()?;
        self.db.set_conversation_muted(conversation_id, muted)?;
        let conversation = self.db.get_conversation(conversation_id)?.ok_or_else(|| {
            crate::db::DbError::NotFound {
                entity: "conversations",
            }
        })?;
        self.emit(Event::ConversationPreferenceChanged {
            conversation_id: conversation.conversation_id.clone(),
            pinned_at: conversation.pinned_at,
            muted: conversation.muted,
        });
        self.emit_conversations_changed()?;
        Ok(())
    }

    /// 清空本机某会话消息（保留会话/游标/水位；服务端消息不动）。
    pub fn clear_conversation_messages(
        &mut self,
        conversation_id: &str,
    ) -> Result<usize, CoreError> {
        self.ensure_running()?;
        let deleted = self.db.clear_conversation_messages(conversation_id)?;
        self.index.forget_conversation(conversation_id);
        // DB 已把 recv_seq 推进到 last_seq；同一进程内的同步 Cursors 镜像也要同步，
        // 否则下一次 live 帧仍会按旧 recv_seq 报出已清空区间的 gap。
        let last_seq = self
            .db
            .get_conversation(conversation_id)?
            .map_or(0, |conversation| conversation.last_seq);
        if let Some(sync) = &self.sync
            && let Ok(mut cursors) = sync.cursors().lock()
        {
            cursors.mark_cleared(conversation_id, last_seq);
        }
        self.emit_conversations_changed()?;
        Ok(deleted)
    }

    /// 清空全部本机会话消息（保留会话/游标/水位；本机预览/未读清零；服务端不动）。
    pub fn clear_all_conversation_messages(&mut self) -> Result<usize, CoreError> {
        self.ensure_running()?;
        let deleted = self.db.clear_all_conversation_messages()?;
        self.index.clear();
        // 同步全部已跟踪会话的内存 Cursors（DB 已在 clear_all_messages 里推进 recv_seq）。
        if let Some(sync) = &self.sync
            && let Ok(mut cursors) = sync.cursors().lock()
        {
            for conversation in self.db.list_conversations(true, u32::MAX)? {
                cursors.mark_cleared(&conversation.conversation_id, conversation.last_seq);
            }
        }
        self.emit_conversations_changed()?;
        Ok(deleted)
    }

    /// 会话元数据变动后通知宿主刷新列表快照。
    fn emit_conversations_changed(&mut self) -> Result<(), CoreError> {
        let count = self.db.list_conversations(false, MAX_QUERY_LIMIT)?.len();
        self.emit(Event::ConversationsChanged { count });
        Ok(())
    }

    /// 某会话本机已读游标（M2-b；`ConversationSummary.readSeq` 的来源；只读本地库、不发网络）。
    ///
    /// 无游标记录（新会话/从未上报）返回 `0`；`markRead`/`report_read` 推进后可见新值。
    /// 未登记会话同样按 `0` 返回（不报错；宿主按本地会话列表调用）。
    pub fn conversation_read_seq(&self, conversation_id: &str) -> Result<i64, CoreError> {
        self.ensure_running()?;
        Ok(self
            .db
            .cursor(conversation_id)?
            .map_or(0, |cursor| cursor.read_seq))
    }

    /// 本地消息分页（只读；`Query::MessagesPage` 的宿主便捷入口，语义同 [`Core::query`]）。
    pub fn messages_page(
        &self,
        conversation_id: &str,
        anchor: db::MessageAnchor,
        limit: u32,
    ) -> Result<db::MessagePage, CoreError> {
        self.ensure_running()?;
        validate_limit(limit)?;
        Ok(self.db.page_messages(conversation_id, anchor, limit)?)
    }

    /// 取 `seq < before_seq` 的更早一页（上滑加载历史；P2-D）。
    ///
    /// 复用 [`Core::messages_page`]（`MessageAnchor::Before`）+ 本地 floor 收敛：
    /// - `before_seq` 传当前窗口最小已确认 `seq`（见 [`EarlierPage::head_seq`]）；
    /// - 返回 [`EarlierPage`]：`has_more=false` 表示本地已无更早连续消息（宿主显示「已到最早」）；
    /// - 只读本地库、不发网络；`before_seq <= 0` / `limit` 非法 → 协议 400 形态错误。
    pub fn messages_before(
        &self,
        conversation_id: &str,
        before_seq: i64,
        limit: u32,
    ) -> Result<EarlierPage, CoreError> {
        if before_seq <= 0 {
            return Err(CoreError::Protocol {
                status: 400,
                code: codes::INVALID_REQUEST.to_owned(),
                message: "beforeSeq 必须 ≥ 1（草案 §4.5）".to_owned(),
                retryable: false,
                details: None,
            });
        }
        let page = self.messages_page(
            conversation_id,
            db::MessageAnchor::Before(before_seq),
            limit,
        )?;
        Ok(EarlierPage::from_page(page))
    }

    /// 执行只读查询：返回 `request_id`，结果以 `Event::QueryResult` 投递。
    pub fn query(&mut self, query: Query) -> Result<u64, CoreError> {
        self.ensure_running()?;
        let result = self.execute_query(&query)?;
        self.request_seq = self.request_seq.wrapping_add(1);
        let request_id = self.request_seq;
        self.emit(Event::QueryResult { request_id, result });
        Ok(request_id)
    }

    /// 取出至多 `max` 条事件（FIFO；供 UI 每帧 drain / FFI poll）。
    pub fn poll_events(&mut self, max: usize) -> Vec<Event> {
        let count = max.min(self.events.len());
        self.events.drain(..count).collect()
    }

    /// 取出全部事件。
    pub fn drain_events(&mut self) -> Vec<Event> {
        self.events.drain(..).collect()
    }

    /// 事件队列当前深度（诊断）。
    #[must_use]
    pub fn event_queue_len(&self) -> usize {
        self.events.len()
    }

    /// 只读快照（小对象；消息正文不进快照，core/01 §6.2）。
    pub fn snapshot(&self) -> Result<Snapshot, CoreError> {
        let (outbox_pending, outbox_failed) = self.db.outbox_counts()?;
        let sync_phase = self.db.sync_state()?.phase;
        Ok(Snapshot {
            version: crate::VERSION,
            account_id: self.identity.account_id.clone(),
            device_id: self.identity.device_id.clone(),
            running: self.running,
            sync_phase,
            online: self.last_phase.is_connected(),
            outbox_pending,
            outbox_failed,
            indexed_messages: self.index.len(),
        })
    }

    // -----------------------------------------------------------------
    // 内部实现
    // -----------------------------------------------------------------

    fn execute_query(&self, query: &Query) -> Result<QueryOutcome, CoreError> {
        match query {
            Query::Conversations {
                include_hidden,
                limit,
            } => {
                validate_limit(*limit)?;
                Ok(QueryOutcome::Conversations(
                    self.db.list_conversations(*include_hidden, *limit)?,
                ))
            }
            Query::MessagesPage {
                conversation_id,
                anchor,
                limit,
            } => {
                validate_limit(*limit)?;
                Ok(QueryOutcome::MessagesPage(self.db.page_messages(
                    conversation_id,
                    *anchor,
                    *limit,
                )?))
            }
            Query::FileMeta { file_id } => Ok(QueryOutcome::FileMeta(self.db.get_file(file_id)?)),
            Query::SyncStatus => Ok(QueryOutcome::SyncStatus(self.sync_status())),
            Query::Diagnostics => {
                let (outbox_pending, outbox_failed) = self.db.outbox_counts()?;
                let sync_phase = self.db.sync_state()?.phase;
                Ok(QueryOutcome::Diagnostics(Diagnostics {
                    version: crate::VERSION,
                    indexed_messages: self.index.len(),
                    outbox_pending,
                    outbox_failed,
                    sync_phase,
                    event_queue_depth: self.events.len(),
                    running: self.running,
                }))
            }
        }
    }

    fn apply_incoming_message(
        &mut self,
        produced: &mut Vec<Event>,
        conversation_id: &str,
        message: &Message,
        replay: bool,
    ) -> Result<(), CoreError> {
        if message.conversation_id != conversation_id {
            tracing::warn!(
                expected = %conversation_id,
                actual = %message.conversation_id,
                "同步事件的会话 id 与消息不一致（按消息自身会话落库）"
            );
        }
        // 低于 local_floor_seq 的消息属于已清空/裁剪区间：即使事件在 clear 之前已入队或
        // host 仍按旧 BackfillNeeded 调用，也不能再写回本地。
        let floor_seq = self
            .db
            .get_conversation(&message.conversation_id)?
            .map_or(0, |conversation| conversation.local_floor_seq);
        if message.seq > 0 && message.seq <= floor_seq {
            tracing::debug!(
                conversation_id = %message.conversation_id,
                seq = message.seq,
                floor_seq,
                "消息 seq 已低于 local_floor_seq：丢弃已清空区间的旧消息"
            );
            return Ok(());
        }
        let summary = self.db.apply_messages(
            &self.identity.account_id,
            std::slice::from_ref(message),
            db::now_ms(),
        )?;
        // db 写事务提交后喂只读镜像（sync 分发线程按它判定 Append/Update）。
        self.index.record(message);
        if summary.conflicts > 0 {
            self.record(
                produced,
                Event::Error {
                    scope: "sync.message",
                    message: "replay_conflict：已置 full_resync_needed（core/02 §4.3）".to_owned(),
                },
            );
        }
        let Some(row) = self.db.message_by_message_id(&message.message_id)? else {
            return Ok(());
        };
        if summary.inserted > 0 {
            self.record(
                produced,
                Event::MessageAppended {
                    message: Box::new(row),
                    replay,
                },
            );
        } else if summary.settled > 0 || summary.updated > 0 {
            self.record(
                produced,
                Event::MessageUpdated {
                    message: Box::new(row),
                    replay,
                },
            );
        }
        Ok(())
    }

    fn mark_read(
        &mut self,
        conversation_id: &str,
        read_seq: i64,
        at_ms: i64,
    ) -> Result<(), CoreError> {
        let cursor = self.db.advance_read_seq(conversation_id, read_seq, at_ms)?;
        let unread = self
            .db
            .get_conversation(conversation_id)?
            .map_or(0, |conversation| conversation.unread_count);
        self.emit(Event::ReadUpdated {
            conversation_id: conversation_id.to_owned(),
            read_seq: cursor.read_seq,
            unread,
            peer: false,
        });
        Ok(())
    }

    // -----------------------------------------------------------------
    // 网络与登录内部实现
    // -----------------------------------------------------------------

    /// 取网络客户端克隆（`ApiClient` 内部是 `Arc`，克隆廉价且不持 `Core` 借用）。
    fn api_client(&self) -> Result<ApiClient, CoreError> {
        self.net
            .as_ref()
            .map(|network| network.client.clone())
            .ok_or_else(|| not_ready("网络层未配置：先 configure_server(baseUrl)"))
    }

    /// 设备密钥写入 `KeyStore`（core/03 §3：平台实现负责加密/隔离）。
    fn save_device_key(&self, key: &DeviceKey) -> Result<(), CoreError> {
        self.key_store
            .save(&key.to_record())
            .map_err(|error| CoreError::from(key_store_error(error)))
    }

    /// 生成并暂存设备密钥（register/recover 先落 `KeyStore` 再发请求，失败可回滚）。
    fn prepare_device_key(&self) -> Result<DeviceKey, CoreError> {
        let key = DeviceKey::generate();
        self.save_device_key(&key)?;
        Ok(key)
    }

    /// 删除暂存设备密钥（请求失败回滚；best-effort：失败只告警）。
    fn discard_device_key(&self, key: &DeviceKey) {
        match self.key_store.delete(key.key_id()) {
            Ok(_) => {}
            Err(error) => tracing::warn!(error = %error, "删除暂存设备密钥失败（忽略）"),
        }
    }

    /// 删除旧设备密钥（找回成功后的 best-effort 清理；孤儿密钥不会被 meta/token 引用）。
    fn discard_device_key_by_id(&self, key_id: &str) {
        let Ok(key_id) = KeyId::parse(key_id.to_owned()) else {
            return;
        };
        match self.key_store.delete(&key_id) {
            Ok(_) => {}
            Err(error) => tracing::warn!(error = %error, "删除旧设备密钥失败（忽略）"),
        }
    }

    /// 认证成功的**唯一提交路径**：身份 meta → token/内存会话/身份 → 事件。
    ///
    /// 顺序被测试锁定（meta 必须先于 token；事件必须最后）；三类认证入口
    /// （register/login/recover）只允许走这里，禁止各自再写一份身份落库代码。
    fn commit_auth(
        &mut self,
        session: &SessionInfo,
        key: &DeviceKey,
        token: String,
    ) -> Result<(), CoreError> {
        self.persist_identity_meta(session, key)?;
        self.store_account_profile(&session.account)?;
        self.accept_token(session, key, token)?;
        self.emit_session_state(true);
        Ok(())
    }

    /// 网络身份写入本地 `meta`（重启后挑战登录用；不含任何机密）。
    fn persist_identity_meta(
        &mut self,
        session: &SessionInfo,
        key: &DeviceKey,
    ) -> Result<(), CoreError> {
        let origin = self.config.server.base_url.trim_end_matches('/').to_owned();
        self.db.meta_set(META_SERVER_ORIGIN, &origin)?;
        self.db.meta_set(META_ACCOUNT_ID, &session.account_id)?;
        self.db.meta_set(META_DEVICE_ID, &session.device_id)?;
        self.db.meta_set(META_KEY_ID, key.key_id().as_str())?;
        Ok(())
    }

    /// 构造 `TokenRecord` → 写入 `SecretStore`（best-effort）→ 内存会话 + 身份更新。
    ///
    /// 明文 token 只在 `IssuedToken`（DTO）与本函数栈上出现一次；记录读取后由
    /// [`Sensitive`](crate::crypto::Sensitive) 持有并在 drop 时清零（core/03 §5.1）。
    fn accept_token(
        &mut self,
        session: &SessionInfo,
        key: &DeviceKey,
        token: String,
    ) -> Result<(), CoreError> {
        let origin = self.config.server.base_url.trim_end_matches('/').to_owned();
        let record = TokenRecord::new(
            origin,
            session.account_id.clone(),
            session.device_id.clone(),
            key.key_id().clone(),
            session.role.clone(),
            token,
            session.server_time,
        )?;
        if let Err(error) = save_token(self.secret_store.as_ref(), &record) {
            // 平台存储不可用不阻断本次登录：内存会话仍可用，重启后需重新登录。
            tracing::warn!(error = %error, "token 未能写入 SecretStore（仅内存会话有效）");
        }
        // 新会话不继承旧监督器尚未 apply 的同步事件（旧 AuthRequired/Terminal 等不得在
        // 重新登录/入网/找回成功后清掉新会话；旧队列已由 stop_sync/此处排空）。
        while self.sync_events.try_recv().is_ok() {}
        self.session.set(record);
        self.identity = CoreIdentity::new(session.account_id.clone(), session.device_id.clone());
        self.auth_invalidated = false;
        Ok(())
    }

    /// 发送失败处置：认证类保持 `pending`（可重试），其余置 `failed` 并发事件。
    fn fail_pending_send(
        &mut self,
        client_msg_id: &str,
        error: CoreError,
    ) -> Result<MessageRow, CoreError> {
        if matches!(
            &error,
            CoreError::AuthRequired { .. } | CoreError::NotReady { .. } | CoreError::Cancelled
        ) {
            self.note_net_error("net.send", &error);
            return Err(error);
        }
        let code = error.code().map(str::to_owned);
        let detail = error.to_string();
        let failed = self.db.fail_optimistic(
            client_msg_id,
            MessageState::Failed,
            code.as_deref(),
            Some(&detail),
        )?;
        self.emit(Event::MessageUpdated {
            message: Box::new(failed.clone()),
            replay: false,
        });
        self.emit(Event::Error {
            scope: "net.send",
            message: detail,
        });
        Err(error)
    }

    /// 统一网络出口：失败时经 [`Self::note_net_error`] 清 token/停同步/发事件，成功原样返回。
    ///
    /// M2 起设备管理 6 方法（`list_device_requests`/`approve`/`reject`/`list_devices`/
    /// `rename_device`/`revoke_device`）也走这里（D7/§3.3.1）；M4 的 `purge_device`
    /// （`net.devices.purge`）与 `delete_agent`（`net.agents.delete`）同样经此出口。
    fn finish_net<T>(
        &mut self,
        scope: &'static str,
        result: Result<T, CoreError>,
    ) -> Result<T, CoreError> {
        if let Err(error) = &result {
            self.note_net_error(scope, error);
        }
        result
    }

    /// 批准 pending 的内部实现（`&self` 读依赖；公开入口负责 `&mut self` + 统一错误出口）。
    async fn approve_device_request_inner(
        &self,
        request_id: &str,
    ) -> Result<DeviceRequestApproveResponse, CoreError> {
        let client = self.api_client()?;
        let requests = client.list_device_requests().await?.requests;
        let request = requests
            .into_iter()
            .find(|request| request.request_id == request_id)
            .ok_or_else(|| invalid_request("设备请求不存在或已过期"))?;
        let stored = load_stored_identity(&self.db)?
            .ok_or_else(|| invalid_request("本机没有可用设备身份"))?;
        let key_id = KeyId::parse(stored.key_id)?;
        let record = self
            .key_store
            .load(&key_id)
            .map_err(|error| CoreError::from(key_store_error(error)))?
            .ok_or_else(|| invalid_request("本机设备密钥缺失"))?;
        let key = DeviceKey::from_record(&record)?;
        let role_strings: Vec<String> = request
            .roles
            .iter()
            .map(|role| role.as_str().to_owned())
            .collect();
        let roles = canonical_roles(&role_strings)?;
        let at = db::now_ms();
        let canonical = build_approve_device_message(
            &stored.account_id,
            &request.request_id,
            &request.new_device_pubkey,
            &request.fingerprint,
            &roles,
            at,
        );
        let signature = key.sign(canonical.as_bytes()).to_base64url();
        client
            .approve_device_request(
                request_id,
                &crate::net::DeviceRequestApproveRequest { at, signature },
            )
            .await
    }

    /// 统一网络错误出口：401 清 token、停同步并发 [`Event::AuthRequired`]；其它非致命错误发
    /// [`Event::Error`]（core/01 §6.5：错误只通知，不弹窗）。
    ///
    /// M2（§3.3.2）：`AuthRequired` 分支同时 `stop_sync()`——token 已清但 SSE 监督器可能
    /// 仍在跑；停掉后由宿主在重新认证成功后重启（FFI 下次认证会 `stop_sync` 再启动，双保险）。
    fn note_net_error(&mut self, scope: &'static str, error: &CoreError) {
        match error {
            CoreError::AuthRequired { reason } => {
                self.session.clear();
                self.attachment_limits = None;
                self.attachment_usage = None;
                self.remove_persisted_token_best_effort();
                self.stop_sync();
                self.auth_invalidated = true;
                self.reset_sync_phase_to_offline();
                self.emit(Event::AuthRequired {
                    reason: reason.clone(),
                });
            }
            CoreError::NotReady { .. } | CoreError::Cancelled => {}
            other => self.emit(Event::Error {
                scope,
                message: other.to_string(),
            }),
        }
    }

    /// 尽力删除当前 origin/账号的持久化 token；失败只告警，不阻断失效收尾。
    fn remove_persisted_token_best_effort(&self) {
        let origin = self.config.server.base_url.trim_end_matches('/');
        self.remove_persisted_token_best_effort_for(origin);
    }

    /// 指定 origin 的持久化 token 清理（`configure_server` 换服时旧 origin 用）。
    ///
    /// 同址 `configure_server` 可把 `config.base_url` 归一为不同大小写的同一 origin，而 token 记录
    /// 按登录当时的 origin 命名；故同时尝试传入 origin 与 `meta.serverOrigin`（按原样去重；
    /// 大小写不同也各试一次），避免大小写漂移导致旧 token 记录清不掉。
    fn remove_persisted_token_best_effort_for(&self, origin: &str) {
        let Ok(Some(identity)) = load_stored_identity(&self.db) else {
            return;
        };
        let mut candidates = vec![origin.trim_end_matches('/').to_owned()];
        if let Ok(Some(stored)) = self.db.meta_get(META_SERVER_ORIGIN) {
            let stored = stored.trim_end_matches('/').to_owned();
            // 大小写不同也要都尝试：token 记录名按登录当时的 origin 原样生成（大小写敏感）。
            if !candidates.iter().any(|candidate| candidate == &stored) {
                candidates.push(stored);
            }
        }
        for candidate in candidates {
            if let Err(error) =
                remove_token(self.secret_store.as_ref(), &candidate, &identity.account_id)
            {
                tracing::warn!(error = %error, "删除 SecretStore token 失败（忽略）");
            }
        }
    }

    /// 换服用：丢弃所有入网 pending 记录，**只删 `completed.is_none()` 的暂存密钥**。
    ///
    /// `completed=Some` 记录的 `key_id` 已是正式设备密钥（`meta.keyId` 引用）；换服不删旧 origin
    /// 设备身份（切回旧服仍可设备密钥+密码登录），故必须保留；记录本身仍全部 drain。
    /// `wipe` 不走这里（见 [`Self::clear_pending_enrollments_for_wipe`]，需连正式 key 一并清）。
    fn clear_pending_enrollments(&mut self) {
        for pending in self.pending_enrollments.drain().map(|(_, pending)| pending) {
            if pending.completed.is_none() {
                let _ = self.key_store.delete(&pending.key_id);
            }
        }
    }

    /// `wipe` 用：丢弃全部入网记录并删除**所有**相关密钥（含 `completed` 的正式设备密钥；
    /// 另由 wipe 按 `meta.keyId` 删除当前正式 key，保持 wipe「清所有已知密钥」语义）。
    fn clear_pending_enrollments_for_wipe(&mut self) {
        for pending in self.pending_enrollments.drain().map(|(_, pending)| pending) {
            let _ = self.key_store.delete(&pending.key_id);
        }
    }

    /// `meta.serverOrigin` 是否存在且与当前 `config.server.base_url` 不同源。
    ///
    /// 比较：两侧 `trim_end_matches('/')` + `eq_ignore_ascii_case`（与 Kotlin `sameServerOrigin`
    /// 对齐）。`meta.serverOrigin` 缺失（未注册/旧格式/旧库）→ `false`（保持既有兼容：允许）。
    fn stored_origin_mismatch(&self) -> Result<bool, CoreError> {
        let Some(stored) = self.db.meta_get(META_SERVER_ORIGIN)? else {
            return Ok(false);
        };
        Ok(!same_server_origin(&stored, &self.config.server.base_url))
    }

    /// 认证失效/登出/换服后的阶段归零：内存 `Offline` + DB `sync_phase=Idle`（写失败只 warn）。
    fn reset_sync_phase_to_offline(&mut self) {
        self.last_phase = ConnectionPhase::Offline;
        if let Err(error) = self.db.set_sync_phase(DbSyncPhase::Idle) {
            tracing::warn!(error = %error, "写 sync_phase=Idle 失败（忽略）");
        }
    }

    /// 投递会话身份变化事件（`account_id`/`device_id` 取当前内存会话）。
    fn emit_session_state(&mut self, authenticated: bool) {
        let (account_id, device_id) = match self.session.identity() {
            Some(identity) if authenticated => {
                (Some(identity.account_id), Some(identity.device_id))
            }
            _ => (None, None),
        };
        self.emit(Event::SessionStateChanged {
            state: if authenticated {
                SessionState::Authenticated
            } else {
                SessionState::LoggedOut
            },
            account_id,
            device_id,
        });
    }

    /// 从本地 `cursors` 表恢复每会话 `since` 补拉水位（取 `recv_seq` 作为 `synced_seq`）。
    fn restore_cursors(&self) -> Result<Cursors, CoreError> {
        let mut cursors = Cursors::new();
        for conversation in self.db.list_conversations(true, MAX_QUERY_LIMIT)? {
            let Some(row) = self.db.cursor(&conversation.conversation_id)? else {
                continue;
            };
            cursors.seed_conversation(
                &conversation.conversation_id,
                ConversationCursors {
                    // task-4：synced_seq 已持久化；兼容旧行仍以 recv 兜底。
                    synced_seq: row.synced_seq.max(row.recv_seq),
                    recv_seq: row.recv_seq,
                    read_seq: row.read_seq,
                    reported_seq: row.reported_seq,
                    peer_read_seq: row.peer_read_seq,
                },
            );
        }
        Ok(cursors)
    }

    /// 把服务端轮询状态回填到 pending 记录（ffi-contract §2.5.2 E2 第 4 步）。
    ///
    /// `state` 原样保留（含未知串）；`device_id`/`device_name`/`fingerprint` 以服务端**非空**
    /// 值为准（`device_name` 是服务端按 `platform` 分配的默认名，仅作本地展示缓存；`begin`
    /// 后为空，`poll` 回填；服务端为空时保留原值）；`created_at`/`expires_at` 以服务端
    /// 非零值为准（缺省 0 时保留本地值，避免缺字段时清零）。
    fn update_enrollment_from_status(
        &mut self,
        request_id: &str,
        status: &DeviceRequestStatus,
    ) -> Result<DeviceEnrollmentInfo, CoreError> {
        let Some(pending) = self.pending_enrollments.get_mut(request_id) else {
            return Err(enrollment_not_found());
        };
        pending.state = status.state.clone();
        if status.expires_at > 0 {
            pending.expires_at = status.expires_at;
        }
        if status.created_at > 0 {
            pending.created_at = status.created_at;
        }
        if !status.device_id.is_empty() {
            pending.device_id = status.device_id.clone();
        }
        let server_name = status.device_name.trim();
        if !server_name.is_empty() {
            pending.device_name = server_name.to_owned();
        }
        if !status.fingerprint.is_empty() {
            pending.fingerprint = status.fingerprint.clone();
        }
        Ok(pending.info(request_id))
    }

    /// 清理过期/终态 pending 记录并删其暂存密钥。
    ///
    /// `completed` 记录的 `key_id` 已成为正式设备密钥（meta 引用），**不删**；`begin` 只在
    /// 同账号无未过期/未完成记录时走到这里（ffi-contract §2.5.2 E1 第 7 步）。
    fn prune_stale_enrollments(&mut self, now_ms: i64) {
        let stale: Vec<String> = self
            .pending_enrollments
            .iter()
            .filter(|(_, pending)| !pending.is_active(now_ms))
            .map(|(request_id, _)| request_id.clone())
            .collect();
        for request_id in stale {
            if let Some(pending) = self.pending_enrollments.remove(&request_id)
                && pending.completed.is_none()
            {
                self.discard_device_key_by_id(pending.key_id.as_str());
            }
        }
    }

    /// 移除 pending 记录并删其暂存密钥（`completed` 记录保留正式设备密钥）。
    fn discard_enrollment(&mut self, request_id: &str) {
        if let Some(pending) = self.pending_enrollments.remove(request_id)
            && pending.completed.is_none()
        {
            self.discard_device_key_by_id(pending.key_id.as_str());
        }
    }

    fn emit(&mut self, event: Event) {
        if self.events.len() >= EVENT_QUEUE_LIMIT {
            let _ = self.events.pop_front();
            tracing::warn!(
                limit = EVENT_QUEUE_LIMIT,
                "事件队列已满：丢弃最旧事件（宿主需更频繁 poll，core/01 §7 不变量 6）"
            );
        }
        self.events.push_back(event);
    }

    fn record(&mut self, produced: &mut Vec<Event>, event: Event) {
        produced.push(event.clone());
        self.emit(event);
    }

    fn ensure_running(&self) -> Result<(), CoreError> {
        if self.running {
            Ok(())
        } else {
            Err(not_ready("内核已停止"))
        }
    }
}

impl std::fmt::Debug for Core {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Core")
            .field("account_id", &self.identity.account_id)
            .field("device_id", &self.identity.device_id)
            .field("running", &self.running)
            .field("events", &self.events.len())
            .field("indexed_messages", &self.index.len())
            .field("network_configured", &self.net.is_some())
            .field("authenticated", &self.session.has_token())
            .finish_non_exhaustive()
    }
}

/// 构造 `NotReady` 错误。
fn not_ready(reason: impl Into<String>) -> CoreError {
    CoreError::NotReady {
        reason: reason.into(),
    }
}

/// 本地入参校验错误 → 协议 400 `invalid_request`（不联网；与附件/分页校验同一形态）。
fn invalid_request(message: impl Into<String>) -> CoreError {
    CoreError::Protocol {
        status: 400,
        code: codes::INVALID_REQUEST.to_owned(),
        message: message.into(),
        retryable: false,
        details: None,
    }
}

/// attachment-cleanup-contract §3：scope token 必须严格三选一（不去空格/不改大小写）。
fn validate_attachment_cleanup_scope(scope: &str) -> Result<(), CoreError> {
    if ATTACHMENT_CLEANUP_SCOPES.contains(&scope) {
        Ok(())
    } else {
        Err(invalid_request(
            "scope 必须是 older_than_7d / within_7d / all（严格匹配）",
        ))
    }
}

/// 附件 `fileId` 校验（与 [`Core::download_attachment`] 既有口径一致：32 位小写 hex）。
///
/// 非法 → 协议 400 `invalid_request`；`Core::download_attachment`、
/// `Core::begin_attachment_download` 与 [`AttachmentDownloadHandle::download`] 共用，
/// 保证锁外下载不改变既有 fileId 校验语义。
fn validate_attachment_file_id(file_id: &str) -> Result<(), CoreError> {
    if crate::files::is_valid_file_id(file_id) {
        Ok(())
    } else {
        Err(invalid_request(
            "附件 id 非法（应为 32 位小写 hex，草案 §9.1）",
        ))
    }
}

/// 引用消息非法 → 协议 400 `invalid_reply`（草案 §1.5/§4.2：不存在与非同会话不区分）。
fn invalid_reply(message: impl Into<String>) -> CoreError {
    CoreError::Protocol {
        status: 400,
        code: codes::INVALID_REPLY.to_owned(),
        message: message.into(),
        retryable: false,
        details: None,
    }
}

/// 入网协议错误（400/404/409；`retryable: false`，保留机读码）。
fn enrollment_error(code: &str, status: u16, message: impl Into<String>) -> CoreError {
    CoreError::Protocol {
        status,
        code: code.to_owned(),
        message: message.into(),
        retryable: false,
        details: None,
    }
}

/// 入网请求不存在/已过期/已取消 → `Protocol{404, device_request_not_found}`（ffi-contract §3.1.3）。
fn enrollment_not_found() -> CoreError {
    enrollment_error(
        codes::DEVICE_REQUEST_NOT_FOUND,
        404,
        "入网请求不存在或已过期",
    )
}

/// 老设备尚未批准 → `Protocol{409, request_not_pending}`（ffi-contract §2.5.2 E3 第 6 步）。
fn enrollment_not_pending() -> CoreError {
    enrollment_error(
        codes::REQUEST_NOT_PENDING,
        409,
        "老设备尚未批准，不能完成入网",
    )
}

/// 入网请求已终结（`rejected`/`expired`/`invalidated`）→
/// `Protocol{409, device_request_already_resolved, details.reason=state}`。
fn enrollment_already_resolved(state: &str) -> CoreError {
    CoreError::Protocol {
        status: 409,
        code: codes::DEVICE_REQUEST_ALREADY_RESOLVED.to_owned(),
        message: format!("入网请求已终结（{state}），请重新开始新设备入网"),
        retryable: false,
        details: Some(Box::new(ErrorDetails {
            reason: Some(state.to_owned()),
            ..ErrorDetails::default()
        })),
    }
}

/// 是否为「入网请求不存在」（404 `device_request_not_found`；预期终态，不 `note_net_error`）。
fn is_device_request_not_found(error: &CoreError) -> bool {
    matches!(error, CoreError::Protocol { status: 404, code, .. } if code == codes::DEVICE_REQUEST_NOT_FOUND)
}

/// 校验注入身份（S4 §2.1：13 字符 Crockford base32 accountId + `d{n}` deviceId）。
fn validate_identity(identity: &CoreIdentity) -> Result<(), CoreError> {
    if !crate::crypto::is_valid_account_id(&identity.account_id) {
        return Err(CoreError::Config(
            "accountId 格式非法（应为 13 字符 Crockford base32 小写）".to_owned(),
        ));
    }
    if !crate::crypto::is_valid_device_id(&identity.device_id) {
        return Err(CoreError::Config(format!(
            "deviceId 格式非法（应为 d{{n}}）：{}",
            identity.device_id
        )));
    }
    Ok(())
}

/// 分页 limit 校验（1..=200，草案 §4.5；客户端快速失败，服务端仍会校验）。
fn validate_limit(limit: u32) -> Result<(), CoreError> {
    if limit == 0 || limit > MAX_QUERY_LIMIT {
        return Err(CoreError::Protocol {
            status: 400,
            code: codes::INVALID_REQUEST.to_owned(),
            message: format!("limit 必须在 1..={MAX_QUERY_LIMIT}"),
            retryable: false,
            details: None,
        });
    }
    Ok(())
}

/// 本地发送校验错误 → 协议 400 形态（保留草案 §1.5 机读码；不生成中文用户文案）。
/// 附件引用本地预校验（attachment-send-contract §3.3/§5.2）：只允许 chat、32hex file id、
/// 不重复；总数由 validate_outgoing 统一（>10 → invalid_attachments）。
fn validate_chat_attachment_refs(attachments: &[MessageAttachment]) -> Result<(), CoreError> {
    let mut seen = std::collections::HashSet::new();
    for attachment in attachments {
        if attachment.kind != AttachmentKind::Chat {
            return Err(invalid_attachments(
                "本批只支持 kind=chat 的附件引用（attachment-send-contract §3.3）",
            ));
        }
        if attachment.duration_ms.is_some() {
            return Err(invalid_attachments(
                "本批聊天附件引用不带 durationMs（attachment-send-contract §3.3）",
            ));
        }
        if !crate::files::is_valid_file_id(&attachment.id) {
            return Err(invalid_attachments(
                "附件 id 非法（应为 32 位小写 hex，attachment-send-contract §3.3）",
            ));
        }
        if !seen.insert(attachment.id.as_str()) {
            return Err(invalid_attachments(
                "同一消息的附件 id 不能重复（attachment-send-contract §5.5）",
            ));
        }
    }
    Ok(())
}

fn invalid_attachments(message: impl Into<String>) -> CoreError {
    CoreError::Protocol {
        status: 400,
        code: codes::INVALID_ATTACHMENTS.to_owned(),
        message: message.into(),
        retryable: false,
        details: None,
    }
}

fn map_message_error(error: messages::MessageError) -> CoreError {
    let code = match &error {
        messages::MessageError::InvalidClientMsgId(_) => codes::INVALID_CLIENT_MSG_ID,
        messages::MessageError::EmptyMessage => codes::EMPTY_MESSAGE,
        messages::MessageError::TextTooLong { .. } => codes::TEXT_TOO_LONG,
        messages::MessageError::TooManyAttachments { .. } => codes::INVALID_ATTACHMENTS,
        messages::MessageError::TooManyMentions { .. } => codes::TOO_MANY_MENTIONS,
        _ => codes::INVALID_REQUEST,
    };
    CoreError::Protocol {
        status: 400,
        code: code.to_owned(),
        message: error.to_string(),
        retryable: false,
        details: None,
    }
}

/// 动态本地预校验错误 → 协议 400 形态。
///
/// 1.0.0 本地动态：校验发生在落库前（`invalid_request`），不占用 protocol/07 §2 预留的
/// 动态专用码（`moment_not_found` / `invalid_moment_text` 等）；P3 接服务端时再登记错误码矩阵。
fn map_moment_error(error: moments::MomentError) -> CoreError {
    CoreError::Protocol {
        status: 400,
        code: codes::INVALID_REQUEST.to_owned(),
        message: error.to_string(),
        retryable: false,
        details: None,
    }
}

/// `sync` 连接阶段 → `db` 持久化阶段（core/02 §9）。
fn map_phase(phase: ConnectionPhase) -> DbSyncPhase {
    match phase {
        ConnectionPhase::Offline => DbSyncPhase::Idle,
        ConnectionPhase::Connecting => DbSyncPhase::Connecting,
        ConnectionPhase::Handshaking => DbSyncPhase::Handshaking,
        ConnectionPhase::CatchingUp => DbSyncPhase::CatchingUp,
        ConnectionPhase::Online => DbSyncPhase::Online,
        ConnectionPhase::Backoff => DbSyncPhase::Backoff,
        ConnectionPhase::Degraded => DbSyncPhase::Degraded,
        ConnectionPhase::Terminal => DbSyncPhase::Terminal,
    }
}

/// 服务器 origin 比较：两侧 trim 尾 `/` 后忽略 ASCII 大小写（与 Kotlin `sameServerOrigin` 对齐）。
fn same_server_origin(a: &str, b: &str) -> bool {
    a.trim_end_matches('/')
        .eq_ignore_ascii_case(b.trim_end_matches('/'))
}

#[cfg(test)]
impl Core {
    /// H4 test-only: no production pin setter exists (sorting-only). Seeds pinned_at for order tests.
    #[cfg_attr(not(feature = "ffi"), allow(dead_code))]
    pub(crate) fn test_set_conversation_pinned(
        &mut self,
        conversation_id: &str,
        pinned_at: Option<i64>,
    ) -> Result<(), CoreError> {
        self.db.write(|conn| {
            let changed = conn.execute(
                "UPDATE conversations SET pinned_at = ?2 WHERE conversation_id = ?1",
                rusqlite::params![conversation_id, pinned_at],
            )?;
            if changed == 0 {
                return Err(crate::db::DbError::NotFound {
                    entity: "conversations",
                });
            }
            Ok(())
        })?;
        Ok(())
    }

    /// 测试辅助：删除一条已确认消息行（模拟本地 clear/裁剪引用目标）。
    pub(crate) fn test_delete_message_by_message_id(&mut self, message_id: &str) {
        self.db
            .write(|conn| {
                conn.execute(
                    "DELETE FROM messages WHERE message_id = ?1",
                    rusqlite::params![message_id],
                )?;
                Ok(())
            })
            .expect("test delete message");
    }

    /// 测试辅助：把一条待发送行的 reply_to_seq 置 NULL（模拟 v4 legacy 行）。
    pub(crate) fn test_clear_reply_seq(&mut self, client_msg_id: &str) {
        self.db
            .write(|conn| {
                conn.execute(
                    "UPDATE messages SET reply_to_seq = NULL WHERE client_msg_id = ?1",
                    rusqlite::params![client_msg_id],
                )?;
                Ok(())
            })
            .expect("test clear reply seq");
    }
}

#[cfg(test)]
mod backfill_tests;

#[cfg(test)]
mod group_tests;

#[cfg(test)]
mod attachment_send_tests;

#[cfg(test)]
mod reconcile_tests;

#[cfg(test)]
mod m4_tests;

#[cfg(test)]
mod lifecycle_tests;

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::ServerProfile;
    use crate::db::MessageAnchor;
    use crate::moments::{MomentAuthorKind, MomentVisibility};
    use crate::protocol::types::{ConversationType, MemberRef, MessageAttachment};
    use crate::sync::BackfillRequest;
    use std::path::PathBuf;

    fn config() -> CoreConfig {
        CoreConfig::new(
            ServerProfile::new("https://pod.example.com"),
            PathBuf::from("unused-in-memory"),
        )
    }

    fn identity() -> CoreIdentity {
        CoreIdentity::new("acc0000000001", "d1")
    }

    fn core() -> Core {
        Core::start_in_memory(config(), identity()).expect("启动内存内核")
    }

    fn register_conversation(core: &mut Core, conversation_id: &str, last_seq: i64) {
        let mut upsert = ConversationUpsert::new(conversation_id, ConversationType::DmUser);
        upsert.last_seq = last_seq;
        core.upsert_conversation(&upsert).expect("登记会话");
    }

    fn protocol_message(
        message_id: &str,
        conversation_id: &str,
        seq: i64,
        sender: &str,
        text: &str,
    ) -> Message {
        Message {
            message_id: message_id.to_owned(),
            conversation_id: conversation_id.to_owned(),
            seq,
            sender: Sender {
                kind: SenderKind::Account,
                id: Some(sender.to_owned()),
                name: None,
            },
            text: text.to_owned(),
            at: seq * 1_000,
            attachments: Vec::<MessageAttachment>::new(),
            mentions: Vec::<MemberRef>::new(),
            reply_to: None,
        }
    }

    fn last_query_result(events: &[Event]) -> &QueryOutcome {
        events
            .iter()
            .rev()
            .find_map(|event| match event {
                Event::QueryResult { result, .. } => Some(result),
                _ => None,
            })
            .expect("应有 QueryResult")
    }

    #[test]
    fn attachments_cache_dir_is_under_data_dir_cache() {
        let resolved = attachments_cache_dir(PathBuf::from("D:/pod/data"));
        assert_eq!(
            resolved,
            PathBuf::from("D:/pod/data")
                .join("cache")
                .join("attachments")
        );
        assert_eq!(ATTACHMENTS_CACHE_SUBDIR, "cache/attachments");
        // `Core` 便捷入口与自由函数同一结果（宿主/worker 不各写一份路径公式）。
        let core = core();
        assert_eq!(
            core.attachments_cache_dir(),
            attachments_cache_dir(PathBuf::from("unused-in-memory"))
        );
    }

    #[test]
    fn download_attachment_rejects_invalid_file_id_before_network() {
        // 未配置网络/未登录也应先 `ensure_running`；非法 id 直接 400，不发请求（core/02 §15）。
        let mut core = core();
        let error =
            futures_block_on(core.download_attachment("not-a-file-id")).expect_err("非法 id");
        assert!(matches!(
            error,
            CoreError::Protocol {
                status: 400,
                retryable: false,
                ..
            }
        ));
        // 合法 id 但未配置网络 → NotReady（不 panic、不联网）。
        let valid = "0123456789abcdef0123456789abcdef";
        assert!(matches!(
            futures_block_on(core.download_attachment(valid)),
            Err(CoreError::NotReady { .. })
        ));
    }

    fn futures_block_on<F: std::future::Future>(future: F) -> F::Output {
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("测试 runtime")
            .block_on(future)
    }

    #[test]
    fn start_and_stop_emit_session_events_and_are_idempotent() {
        let mut core = core();
        assert!(core.is_running());
        let events = core.drain_events();
        assert_eq!(events.len(), 1);
        assert!(matches!(
            &events[0],
            Event::SessionStarted { account_id, device_id }
                if account_id == "acc0000000001" && device_id == "d1"
        ));

        core.stop().expect("停止");
        assert!(!core.is_running());
        let events = core.drain_events();
        assert!(matches!(events.last(), Some(Event::Shutdown)));
        // 幂等：再次 stop 不报错、不重复发事件。
        core.stop().expect("重复停止");
        assert!(core.drain_events().is_empty());
        // 停止后命令一律 NotReady。
        assert!(matches!(
            core.send(Command::MarkRead {
                conversation_id: "c1".to_owned(),
                read_seq: 1,
                at_ms: 1,
            }),
            Err(CoreError::NotReady { .. })
        ));
        // Shutdown 命令在已停止时也返回 Ok。
        core.send(Command::Shutdown).expect("Shutdown 幂等");
    }

    #[test]
    fn messages_before_pages_earlier_window_and_converges() {
        let mut core = core();
        register_conversation(&mut core, "c1", 12);
        for seq in 1..=12 {
            let message = protocol_message(
                &format!("m{seq}"),
                "c1",
                seq,
                "acc0000000001",
                &format!("第 {seq} 条"),
            );
            core.apply_sync_event(SyncEvent::MessageAppended {
                conversation_id: "c1".to_owned(),
                message,
                replay: false,
            })
            .expect("应用消息");
        }
        core.drain_events();

        // 最新一页的最小 seq 就是更早一页的 beforeSeq 锚点。
        let latest = core
            .messages_page("c1", MessageAnchor::Latest, 5)
            .expect("最新页");
        let before = latest.head_seq.expect("最新页应有 head_seq");
        assert_eq!(before, 8);

        let page = core.messages_before("c1", before, 5).expect("更早一页");
        assert_eq!(
            page.messages.iter().map(|row| row.seq).collect::<Vec<_>>(),
            vec![3, 4, 5, 6, 7],
            "更早一页应为 seq<8 的最近 5 条（升序）"
        );
        assert!(page.has_more, "seq=1 之前应还有更早");
        assert_eq!(page.head_seq, Some(3));
        assert_eq!(page.tail_seq, Some(7));
        assert_eq!(
            page.last_seq, 12,
            "EarlierPage.last_seq 透传会话高水位（M2-b / D9）"
        );

        let first = core.messages_before("c1", 3, 5).expect("最早一页");
        assert_eq!(
            first.messages.iter().map(|row| row.seq).collect::<Vec<_>>(),
            vec![1, 2]
        );
        assert!(!first.has_more, "到 seq=1 后本地无更早连续段");
        assert_eq!(first.last_seq, 12, "每一页 last_seq 都是会话高水位");

        // 已到最早：空页、不 panic、has_more=false。
        let empty = core.messages_before("c1", 1, 5).expect("空页");
        assert!(empty.messages.is_empty());
        assert!(!empty.has_more);
        assert_eq!(empty.head_seq, None);
        assert_eq!(empty.tail_seq, None);
        assert_eq!(empty.last_seq, 12, "空页 last_seq 仍为会话高水位");

        // 参数校验：beforeSeq/limit 非法 → 协议 400 形态（不 panic）。
        assert!(matches!(
            core.messages_before("c1", 0, 50),
            Err(CoreError::Protocol { status: 400, .. })
        ));
        assert!(matches!(
            core.messages_before("c1", -1, 50),
            Err(CoreError::Protocol { status: 400, .. })
        ));
        assert!(matches!(
            core.messages_before("c1", 5, 0),
            Err(CoreError::Protocol { status: 400, .. })
        ));
        assert!(matches!(
            core.messages_before("c1", 5, MAX_QUERY_LIMIT + 1),
            Err(CoreError::Protocol { status: 400, .. })
        ));
        // 未登记会话：本地库错误（不 panic；宿主展示可读提示）。
        assert!(core.messages_before("c404", 5, 10).is_err());
    }

    #[test]
    fn messages_before_stops_at_local_floor() {
        let mut core = core();
        register_conversation(&mut core, "c1", 10);
        for seq in 5..=10 {
            let message = protocol_message(
                &format!("m{seq}"),
                "c1",
                seq,
                "acc0000000001",
                &format!("第 {seq} 条"),
            );
            core.apply_sync_event(SyncEvent::MessageAppended {
                conversation_id: "c1".to_owned(),
                message,
                replay: false,
            })
            .expect("应用消息");
        }
        core.drain_events();
        // 本地只承诺 seq ≥ 5 连续（更早需回源）。
        core.db.set_local_floor_seq("c1", 5).expect("推进 floor");

        let page = core.messages_before("c1", 6, 10).expect("更早一页");
        assert_eq!(
            page.messages.iter().map(|row| row.seq).collect::<Vec<_>>(),
            vec![5]
        );
        assert_eq!(page.local_floor_seq, 5);
        assert_eq!(page.head_seq, Some(5));
        assert!(
            !page.has_more,
            "head_seq=5 已到本地 floor：db 层 has_more=true 应收敛为 false"
        );
    }

    #[test]
    fn append_local_message_persists_pending_row_and_outbox() {
        let mut core = core();
        register_conversation(&mut core, "c1", 0);
        core.drain_events();

        core.send(Command::SendText {
            client_msg_id: "cm-1".to_owned(),
            conversation_id: "c1".to_owned(),
            text: "hello".to_owned(),
            attachments: Vec::new(),
            mentions: Vec::new(),
            reply_to_id: None,
            at_ms: 1_766_580_000_000,
        })
        .expect("发送命令");

        let events = core.drain_events();
        let message = events
            .iter()
            .find_map(|event| match event {
                Event::MessageAppended { message, replay } => {
                    assert!(!replay);
                    Some(message.as_ref().clone())
                }
                _ => None,
            })
            .expect("应有 MessageAppended");
        assert_eq!(message.conversation_id, "c1");
        assert_eq!(message.seq, 0);
        assert_eq!(message.state, MessageState::Pending);
        assert!(message.is_mine);
        assert_eq!(message.text, "hello");
        assert_eq!(message.client_msg_id.as_deref(), Some("cm-1"));

        // 落库可查。
        let request_id = core
            .query(Query::MessagesPage {
                conversation_id: "c1".to_owned(),
                anchor: MessageAnchor::Latest,
                limit: 50,
            })
            .expect("查询");
        let events = core.drain_events();
        match last_query_result(&events) {
            QueryOutcome::MessagesPage(page) => {
                assert_eq!(page.messages.len(), 1);
                assert_eq!(page.messages[0].id, message.id);
                assert_eq!(page.last_seq, 0);
            }
            other => panic!("期望 MessagesPage，实际 {other:?}"),
        }
        assert!(
            events.iter().any(|event| matches!(
                event,
                Event::QueryResult { request_id: id, .. } if *id == request_id
            )),
            "QueryResult 应回显 request_id"
        );
        // outbox 入队同事务。
        let outbox = core.db.outbox_entry("cm-1").expect("outbox").expect("条目");
        assert_eq!(outbox.state, db::OutboxState::Queued);
        // 校验失败：空消息 → 协议 400（不 panic）。
        assert!(matches!(
            core.send(Command::SendText {
                client_msg_id: "cm-2".to_owned(),
                conversation_id: "c1".to_owned(),
                text: String::new(),
                attachments: Vec::new(),
                mentions: Vec::new(),
                reply_to_id: None,
                at_ms: 0,
            }),
            Err(CoreError::Protocol { status: 400, .. })
        ));
        // 未登记会话 → NotReady（不猜测会话类型建行）。
        assert!(matches!(
            core.send(Command::SendText {
                client_msg_id: "cm-3".to_owned(),
                conversation_id: "c-unknown".to_owned(),
                text: "x".to_owned(),
                attachments: Vec::new(),
                mentions: Vec::new(),
                reply_to_id: None,
                at_ms: 0,
            }),
            Err(CoreError::NotReady { .. })
        ));
    }

    #[test]
    fn apply_sync_event_writes_db_and_feeds_message_index() {
        let mut core = core();
        register_conversation(&mut core, "c1", 0);
        core.drain_events();

        let peer = protocol_message("m1", "c1", 1, "acc0000000002", "hi");
        let produced = core
            .apply_sync_event(SyncEvent::MessageAppended {
                conversation_id: "c1".to_owned(),
                message: peer.clone(),
                replay: false,
            })
            .expect("应用事件");
        assert_eq!(produced.len(), 1);
        match &produced[0] {
            Event::MessageAppended { message, replay } => {
                assert_eq!(message.message_id.as_deref(), Some("m1"));
                assert_eq!(message.seq, 1);
                assert!(!message.is_mine);
                assert!(!replay);
            }
            other => panic!("期望 MessageAppended，实际 {other:?}"),
        }
        // db 落库 + 未读（对端本人消息 +1）。
        let conversation = core.db.get_conversation("c1").expect("读取").expect("存在");
        assert_eq!(conversation.unread_count, 1);
        assert_eq!(conversation.last_seq, 1);
        // 内存索引已喂（同一消息再分类为 Update，core/02 §4.3）。
        assert_eq!(
            crate::sync::MessageClassifier::classify(&core.index, &peer),
            crate::sync::MessageDisposition::Update
        );
        // 重复应用同一 messageId → 更新事件（幂等 UPDATE，不新增行）。
        let produced = core
            .apply_sync_event(SyncEvent::MessageUpdated {
                conversation_id: "c1".to_owned(),
                message: peer,
                replay: true,
            })
            .expect("应用事件");
        assert_eq!(produced.len(), 1);
        assert!(matches!(
            &produced[0],
            Event::MessageUpdated { replay: true, .. }
        ));
        assert_eq!(
            core.db.message_count("c1").expect("计数"),
            1,
            "messageId 命中应原地更新"
        );

        // 通过 sink 队列批量消费（宿主主循环路径）。
        core.sync_sink().emit(SyncEvent::MessageAppended {
            conversation_id: "c1".to_owned(),
            message: protocol_message("m2", "c1", 2, "acc0000000002", "second"),
            replay: false,
        });
        let produced = core.apply_pending_sync_events().expect("批量应用");
        assert_eq!(produced.len(), 1);
        assert_eq!(core.db.message_count("c1").expect("计数"), 2);
    }

    #[test]
    fn apply_sync_event_updates_cursors_phase_and_rev() {
        let mut core = core();
        register_conversation(&mut core, "c1", 5);
        core.drain_events();

        // 对端已读（仅展示，不改本设备 read_seq）。
        core.apply_sync_event(SyncEvent::ReadUpdated {
            conversation_id: "c1".to_owned(),
            read_seq: 3,
            device_id: "d2".to_owned(),
            peer: true,
            at: 10,
        })
        .expect("对端已读");
        let cursor = core.db.cursor("c1").expect("游标").expect("存在");
        assert_eq!(cursor.peer_read_seq, 3);
        assert_eq!(cursor.read_seq, 0);

        // 本机已读推进（夹取到 last_seq）。
        core.apply_sync_event(SyncEvent::ReadUpdated {
            conversation_id: "c1".to_owned(),
            read_seq: 2,
            device_id: "d1".to_owned(),
            peer: false,
            at: 10,
        })
        .expect("本机已读");
        let cursor = core.db.cursor("c1").expect("游标").expect("存在");
        assert_eq!(cursor.read_seq, 2);

        // 连接阶段持久化。
        let produced = core
            .apply_sync_event(SyncEvent::ConnectionChanged {
                phase: ConnectionPhase::Backoff,
                reconnect_attempt: 3,
            })
            .expect("阶段");
        assert!(matches!(
            &produced[0],
            Event::ConnectionChanged {
                phase: ConnectionPhase::Backoff,
                reconnect_attempt: 3
            }
        ));
        assert_eq!(
            core.db.sync_state().expect("状态").phase,
            DbSyncPhase::Backoff
        );

        // rev + 补发完成 → 在线 + 重算未读。
        let produced = core
            .apply_sync_event(SyncEvent::StateChanged {
                rev: 42,
                reason: StateReason::ReplayComplete,
            })
            .expect("state");
        assert!(matches!(
            &produced[0],
            Event::SyncStateChanged {
                rev: 42,
                reason: StateReason::ReplayComplete
            }
        ));
        let state = core.db.sync_state().expect("状态");
        assert_eq!(state.rev, 42);
        assert_eq!(state.phase, DbSyncPhase::Online);

        // 缺口事件原样透传。
        let request = BackfillRequest {
            conversation_id: "c1".to_owned(),
            after_seq: 2,
            until_seq: 4,
            reason: crate::sync::BackfillReason::GapOnLiveFrame,
        };
        let produced = core
            .apply_sync_event(SyncEvent::BackfillNeeded(request.clone()))
            .expect("缺口");
        assert!(matches!(&produced[0], Event::BackfillNeeded(item) if *item == request));

        // 未挂载监督器时 sync_status 为 offline。
        assert_eq!(core.sync_status().phase, ConnectionPhase::Offline);
    }

    #[test]
    fn send_failed_requeues_message_and_outbox() {
        let mut core = core();
        register_conversation(&mut core, "c1", 0);
        core.drain_events();
        core.send(Command::SendText {
            client_msg_id: "cm-fail".to_owned(),
            conversation_id: "c1".to_owned(),
            text: "retry me".to_owned(),
            attachments: Vec::new(),
            mentions: Vec::new(),
            reply_to_id: None,
            at_ms: 1_000,
        })
        .expect("发送");
        core.drain_events();

        // 模拟不可重试失败（网络层在 P2 接入后由失败分类器调用；这里直接落 failed）。
        let failed = core
            .db
            .fail_optimistic(
                "cm-fail",
                MessageState::Failed,
                Some("internal"),
                Some("发送失败"),
            )
            .expect("失败落库");
        assert_eq!(failed.state, MessageState::Failed);
        assert_eq!(
            core.db
                .outbox_entry("cm-fail")
                .expect("outbox")
                .expect("条目")
                .state,
            db::OutboxState::Failed
        );

        // 重试入口：failed → pending + outbox queued，并产生 MessageUpdated。
        core.send(Command::RetrySend {
            client_msg_id: "cm-fail".to_owned(),
        })
        .expect("重试");
        let events = core.drain_events();
        let updated = events
            .iter()
            .find_map(|event| match event {
                Event::MessageUpdated { message, .. } => Some(message.as_ref().clone()),
                _ => None,
            })
            .expect("应有 MessageUpdated");
        assert_eq!(updated.state, MessageState::Pending);
        assert_eq!(updated.id, failed.id, "重试不得新建行（I1）");
        let outbox = core
            .db
            .outbox_entry("cm-fail")
            .expect("outbox")
            .expect("条目");
        assert_eq!(outbox.state, db::OutboxState::Queued);
        assert_eq!(outbox.next_attempt_at, 0);

        // 幂等：已 pending 再重试不重复发事件。
        core.send(Command::RetrySend {
            client_msg_id: "cm-fail".to_owned(),
        })
        .expect("幂等重试");
        assert!(core.drain_events().is_empty());
        // 未知 clientMsgId → Storage 错误（db NotFound）。
        assert!(matches!(
            core.send(Command::RetrySend {
                client_msg_id: "cm-missing".to_owned()
            }),
            Err(CoreError::Storage(_))
        ));
    }

    #[test]
    fn query_and_snapshot_expose_small_state() {
        let mut core = core();
        register_conversation(&mut core, "c1", 0);
        core.drain_events();

        core.query(Query::Conversations {
            include_hidden: false,
            limit: 20,
        })
        .expect("会话列表");
        let events = core.drain_events();
        match last_query_result(&events) {
            QueryOutcome::Conversations(conversations) => {
                assert_eq!(conversations.len(), 1);
                assert_eq!(conversations[0].conversation_id, "c1");
            }
            other => panic!("期望 Conversations，实际 {other:?}"),
        }

        core.query(Query::Diagnostics).expect("诊断");
        let events = core.drain_events();
        match last_query_result(&events) {
            QueryOutcome::Diagnostics(diagnostics) => {
                assert_eq!(diagnostics.version, crate::VERSION);
                assert!(diagnostics.running);
                assert_eq!(diagnostics.outbox_pending, 0);
            }
            other => panic!("期望 Diagnostics，实际 {other:?}"),
        }

        // 非法 limit：协议 400 invalid_request。
        assert!(matches!(
            core.query(Query::Conversations {
                include_hidden: false,
                limit: 0
            }),
            Err(CoreError::Protocol { status: 400, .. })
        ));

        let snapshot = core.snapshot().expect("快照");
        assert_eq!(snapshot.account_id, "acc0000000001");
        assert_eq!(snapshot.device_id, "d1");
        assert!(snapshot.running);
        assert_eq!(snapshot.outbox_pending, 0);
        assert_eq!(snapshot.outbox_failed, 0);
    }

    #[test]
    fn start_on_disk_creates_database_and_restarts_as_idle() {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |delta| delta.as_nanos());
        let data_dir =
            std::env::temp_dir().join(format!("pod-core-runtime-{}-{nanos}", std::process::id()));
        let config = CoreConfig::new(ServerProfile::new("https://pod.example.com"), &data_dir);
        let mut core = Core::start(config.clone(), identity()).expect("启动磁盘内核");
        assert!(config.profile_db_path().is_file());
        assert!(config.files_cache_dir().is_dir());
        assert_eq!(core.identity().account_id, "acc0000000001");
        core.stop().expect("停止");
        // 重启：同一库可再次打开，阶段为 Idle（不假装在线）。
        let mut restarted = Core::start(config, identity()).expect("重启");
        assert_eq!(
            restarted.db.sync_state().expect("状态").phase,
            DbSyncPhase::Idle
        );
        restarted.stop().expect("停止");
        let _ = std::fs::remove_dir_all(&data_dir);
    }

    /// FLOW-PERF-04 回归：发送中崩溃/断电（无 stop）后重启，留下的 pending 消息要明确变成
    /// Failed（可重试），不能永久停在「发送中」且无人处理；outbox 同步置 failed。
    #[test]
    fn restart_fails_interrupted_pending_message_for_retry() {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |delta| delta.as_nanos());
        let data_dir =
            std::env::temp_dir().join(format!("pod-core-flow04-{}-{nanos}", std::process::id()));
        let config = CoreConfig::new(ServerProfile::new("https://pod.example.com"), &data_dir);
        {
            let mut core = Core::start(config.clone(), identity()).expect("启动磁盘内核");
            core.upsert_conversation(&ConversationUpsert::new("c1", ConversationType::DmAgent))
                .expect("登记会话");
            core.send(Command::SendText {
                client_msg_id: "cm-crash-1".to_owned(),
                conversation_id: "c1".to_owned(),
                text: "上一条还在发送中".to_owned(),
                attachments: Vec::new(),
                mentions: Vec::new(),
                reply_to_id: None,
                at_ms: 1_766_580_000_000,
            })
            .expect("乐观落库");
            let page = core
                .messages_page("c1", MessageAnchor::Latest, 50)
                .expect("读数");
            assert_eq!(page.messages.len(), 1);
            assert_eq!(
                page.messages[0].state,
                MessageState::Pending,
                "前置：应留下 pending 消息"
            );
            assert_eq!(
                core.db
                    .outbox_entry("cm-crash-1")
                    .expect("outbox")
                    .expect("条目")
                    .state,
                db::OutboxState::Queued
            );
            // 模拟进程崩溃/断电：不走 stop()，块结束时直接 drop（没有机会结算）。
        }

        let mut restarted = Core::start(config, identity()).expect("重启");
        let page = restarted
            .messages_page("c1", MessageAnchor::Latest, 50)
            .expect("重启读数");
        assert_eq!(page.messages.len(), 1);
        assert_eq!(
            page.messages[0].state,
            MessageState::Failed,
            "启动恢复应把中断的 pending 明确置 Failed（用户可重试）"
        );
        assert_eq!(
            restarted
                .db
                .outbox_entry("cm-crash-1")
                .expect("outbox")
                .expect("条目")
                .state,
            db::OutboxState::Failed
        );
        // 现有重试入口（同 clientMsgId 幂等）应可把它重新排队。
        restarted
            .send(Command::RetrySend {
                client_msg_id: "cm-crash-1".to_owned(),
            })
            .expect("重试入队");
        let page = restarted
            .messages_page("c1", MessageAnchor::Latest, 50)
            .expect("重试后读数");
        assert_eq!(page.messages[0].state, MessageState::Pending);
        assert_eq!(
            restarted
                .db
                .outbox_entry("cm-crash-1")
                .expect("outbox")
                .expect("条目")
                .state,
            db::OutboxState::Queued
        );
        restarted.stop().expect("停止");
        let _ = std::fs::remove_dir_all(&data_dir);
    }

    #[test]
    fn identity_is_validated_on_start() {
        let error =
            Core::start_in_memory(config(), CoreIdentity::new("u", "d1")).expect_err("非法账号");
        assert!(matches!(error, CoreError::Config(_)));
        let error = Core::start_in_memory(config(), CoreIdentity::new("acc0000000001", "x1"))
            .expect_err("非法设备");
        assert!(matches!(error, CoreError::Config(_)));
    }

    // -----------------------------------------------------------------
    // 本地动态（1.0.0「本地动态」；protocol/07 §5；不联网）
    // -----------------------------------------------------------------

    /// 固定本地时钟基准（1.0.0 本地动态由宿主传 `at_ms`，测试用固定值保证可重复）。
    const MOMENT_AT_MS: i64 = 1_766_580_000_000;

    fn moment_request(text: &str) -> CreateMomentRequest {
        CreateMomentRequest {
            text: text.to_owned(),
            attachments: Vec::new(),
            agent_id: None,
            client_moment_id: None,
            visibility: None,
        }
    }

    #[test]
    fn local_moments_start_empty_then_list_newest_first_with_cursor_pages() {
        let mut core = core();
        let page = core.list_moments(None, 10).expect("空动态空间");
        assert!(page.items.is_empty());
        assert!(!page.has_more);
        core.drain_events();

        let first = core
            .create_moment(moment_request("第一条本地动态"), MOMENT_AT_MS)
            .expect("发布");
        assert_eq!(first.id, "mo1");
        assert_eq!(first.author.kind, MomentAuthorKind::Account);
        assert_eq!(first.author.id, "acc0000000001");
        assert_eq!(first.author.name, moments::LOCAL_ACCOUNT_NAME);
        assert_eq!(first.visibility, MomentVisibility::Private);
        let events = core.drain_events();
        assert_eq!(events.len(), 1, "发布应只产出一条事件");
        assert!(matches!(&events[0], Event::MomentCreated { moment } if moment.id == "mo1"));

        let second = core
            .create_moment(moment_request("第二条本地动态"), MOMENT_AT_MS + 60_000)
            .expect("发布");
        core.drain_events();
        let page = core.list_moments(None, 1).expect("第一页");
        assert!(page.has_more);
        assert_eq!(page.items[0].id, second.id, "最新动态在前");
        let cursor = page.cursor.clone().expect("有下一页应有游标");
        let page = core.list_moments(Some(&cursor), 1).expect("第二页");
        assert!(!page.has_more);
        assert_eq!(page.items[0].id, first.id);
        assert_eq!(page.cursor, None);

        assert_eq!(
            core.get_moment("mo1")
                .expect("读取")
                .map(|moment| moment.text),
            Some("第一条本地动态".to_owned())
        );
        assert!(core.get_moment("mo404").expect("不存在").is_none());
    }

    #[test]
    fn local_moments_update_and_soft_delete_emit_events() {
        let mut core = core();
        let created = core
            .create_moment(moment_request("待编辑"), MOMENT_AT_MS)
            .expect("发布");
        core.drain_events();

        let updated = core
            .update_moment(&created.id, "已编辑正文", MOMENT_AT_MS + 1_000)
            .expect("编辑")
            .expect("存在");
        assert_eq!(updated.id, created.id, "编辑不换 id");
        assert_eq!(updated.text, "已编辑正文");
        assert_eq!(updated.author, created.author);
        assert_eq!(updated.created_at, created.created_at);
        let events = core.drain_events();
        assert_eq!(events.len(), 1);
        assert!(matches!(&events[0], Event::MomentUpdated { moment } if moment.id == created.id));

        assert!(
            core.delete_moment(&created.id, MOMENT_AT_MS + 2_000)
                .expect("软删")
        );
        let events = core.drain_events();
        assert_eq!(events.len(), 1);
        assert!(matches!(
            &events[0],
            Event::MomentDeleted { moment_id } if moment_id.as_str() == created.id
        ));
        assert!(core.get_moment(&created.id).expect("已删读取").is_none());
        assert!(core.list_moments(None, 10).expect("列表").items.is_empty());

        // 幂等：重复删除 / 已删编辑不产生事件、不改状态。
        assert!(
            !core
                .delete_moment(&created.id, MOMENT_AT_MS + 3_000)
                .expect("重复删除")
        );
        assert!(
            core.update_moment(&created.id, "已删不能改", MOMENT_AT_MS + 3_000)
                .expect("已删编辑")
                .is_none()
        );
        assert!(core.drain_events().is_empty());
    }

    #[test]
    fn local_moments_validate_inputs_and_agent_author_placeholder() {
        let mut core = core();
        // 发布校验：空白正文 / 超长正文 / 非法 agentId → 协议 400（不落行）。
        for request in [
            moment_request("   "),
            moment_request(&"字".repeat(moments::MAX_MOMENT_TEXT_CHARS + 1)),
        ] {
            assert!(matches!(
                core.create_moment(request, MOMENT_AT_MS),
                Err(CoreError::Protocol { status: 400, .. })
            ));
        }
        let mut bad_agent = moment_request("非法 agentId");
        bad_agent.agent_id = Some("x1".to_owned());
        assert!(matches!(
            core.create_moment(bad_agent, MOMENT_AT_MS),
            Err(CoreError::Protocol { status: 400, .. })
        ));
        assert!(core.list_moments(None, 10).expect("列表").items.is_empty());
        core.drain_events();

        // agent 作者占位（自己的 agent；1.0.0 无 agent 资料）。
        let mut as_agent = moment_request("以自己 agent 身份发布（占位）");
        as_agent.agent_id = Some("a1".to_owned());
        let moment = core
            .create_moment(as_agent, MOMENT_AT_MS)
            .expect("agent 发布");
        assert_eq!(moment.author.kind, MomentAuthorKind::Agent);
        assert_eq!(moment.author.id, "a1");
        assert_eq!(moment.author.name, moments::LOCAL_AGENT_NAME);

        // 编辑/读取/删除的 id 与正文校验 → 400。
        assert!(matches!(
            core.update_moment(&moment.id, "   ", MOMENT_AT_MS),
            Err(CoreError::Protocol { status: 400, .. })
        ));
        assert!(matches!(
            core.update_moment("m1", "x", MOMENT_AT_MS),
            Err(CoreError::Protocol { status: 400, .. })
        ));
        assert!(matches!(
            core.delete_moment("mo", MOMENT_AT_MS),
            Err(CoreError::Protocol { status: 400, .. })
        ));
        assert!(matches!(
            core.get_moment("mo1x"),
            Err(CoreError::Protocol { status: 400, .. })
        ));
        // 分页参数/游标校验。
        assert!(matches!(
            core.list_moments(None, 0),
            Err(CoreError::Protocol { status: 400, .. })
        ));
        assert!(matches!(
            core.list_moments(Some("not-a-cursor"), 10),
            Err(CoreError::Protocol { status: 400, .. })
        ));

        // 停止后所有动态命令 → NotReady（与真实命令同一生命周期语义）。
        core.stop().expect("停止");
        assert!(matches!(
            core.list_moments(None, 10),
            Err(CoreError::NotReady { .. })
        ));
        assert!(matches!(
            core.create_moment(moment_request("停止后发布"), MOMENT_AT_MS),
            Err(CoreError::NotReady { .. })
        ));
        assert!(matches!(
            core.update_moment("mo1", "x", MOMENT_AT_MS),
            Err(CoreError::NotReady { .. })
        ));
        assert!(matches!(
            core.delete_moment("mo1", MOMENT_AT_MS),
            Err(CoreError::NotReady { .. })
        ));
        assert!(matches!(
            core.get_moment("mo1"),
            Err(CoreError::NotReady { .. })
        ));
    }

    #[test]
    fn local_moments_persist_across_restart() {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |delta| delta.as_nanos());
        let data_dir =
            std::env::temp_dir().join(format!("pod-core-moments-{}-{nanos}", std::process::id()));
        let config = CoreConfig::new(ServerProfile::new("https://pod.example.com"), &data_dir);
        {
            let mut core = Core::start(config.clone(), identity()).expect("启动磁盘内核");
            let created = core
                .create_moment(moment_request("重启后仍在"), MOMENT_AT_MS)
                .expect("发布");
            assert_eq!(created.id, "mo1");
            core.stop().expect("停止");
        }
        let mut restarted = Core::start(config.clone(), identity()).expect("重启");
        let page = restarted.list_moments(None, 10).expect("重启后列表");
        assert_eq!(page.items.len(), 1, "本地动态应重启保留");
        assert_eq!(page.items[0].text, "重启后仍在");
        restarted
            .update_moment("mo1", "重启后已编辑", MOMENT_AT_MS + 1_000)
            .expect("编辑")
            .expect("存在");
        restarted
            .delete_moment("mo1", MOMENT_AT_MS + 2_000)
            .expect("删除");
        restarted.stop().expect("停止");

        let restarted = Core::start(config, identity()).expect("再次重启");
        assert!(
            restarted
                .list_moments(None, 10)
                .expect("列表")
                .items
                .is_empty(),
            "软删后重启不复活"
        );
        drop(restarted);
        let _ = std::fs::remove_dir_all(&data_dir);
    }

    #[test]
    fn server_last_seq_advance_unhides_hidden_conversation() {
        let mut core = core();
        register_conversation(&mut core, "c1", 1);
        core.hide_conversation("c1", 5_000).expect("隐藏");
        assert!(core.conversations(false, 10).expect("列会话").is_empty());

        // 离线期间有新消息：结构刷新先推进 last_seq → 恢复显示（消息体随后补拉）。
        let mut upsert = ConversationUpsert::new("c1", ConversationType::DmAgent);
        upsert.last_seq = 2;
        core.apply_server_conversation(&upsert)
            .expect("应用服务端会话");
        assert_eq!(
            core.conversations(false, 10).expect("列会话").len(),
            1,
            "last_seq 前进说明有新消息，应恢复隐藏会话"
        );

        // 没推进 last_seq 的重复结构刷新不触发恢复。
        core.hide_conversation("c1", 6_000).expect("再次隐藏");
        core.apply_server_conversation(&upsert).expect("重复应用");
        assert!(
            core.conversations(false, 10).expect("列会话").is_empty(),
            "last_seq 未前进不触发恢复"
        );
    }

    #[test]
    fn hide_unhide_and_clear_messages_runtime_flow() {
        let mut core = core();
        register_conversation(&mut core, "c1", 0);
        for seq in 1..=2 {
            let message = protocol_message(
                &format!("m{seq}"),
                "c1",
                seq,
                "acc0000000002",
                &format!("第 {seq} 条"),
            );
            core.apply_sync_event(SyncEvent::MessageAppended {
                conversation_id: "c1".to_owned(),
                message,
                replay: false,
            })
            .expect("应用消息");
        }
        core.drain_events();
        assert_eq!(core.conversations(false, 10).expect("列会话").len(), 1);

        core.hide_conversation("c1", 5_000).expect("隐藏");
        assert!(
            core.poll_events(100)
                .iter()
                .any(|event| matches!(event, Event::ConversationsChanged { .. }))
        );
        assert!(core.conversations(false, 10).expect("列会话").is_empty());
        assert_eq!(core.conversations(true, 10).expect("列全部").len(), 1);

        // 重建更早的历史（seq=2 已存在时补 seq=1 空洞）不触发恢复；这里直接测重新可见入口。
        core.unhide_conversation("c1").expect("恢复显示");
        assert_eq!(core.conversations(false, 10).expect("列会话").len(), 1);

        let deleted = core.clear_conversation_messages("c1").expect("清空");
        assert_eq!(deleted, 2);
        let conversation = core
            .conversations(true, 10)
            .expect("列全部")
            .into_iter()
            .next()
            .expect("会话仍在");
        assert_eq!(conversation.last_seq, 2, "清空保留水位");
        assert_eq!(conversation.local_floor_seq, 2, "清空推进 floor");
        assert_eq!(conversation.last_preview, None, "清空预览");
        assert_eq!(conversation.unread_count, 0, "清空未读");
        assert!(
            core.messages_page("c1", MessageAnchor::Latest, 10)
                .expect("消息页")
                .messages
                .is_empty()
        );

        // 新尾消息（seq > last_seq）重新出现；清空后的下一批新消息仍可落库。
        let message = protocol_message("m3", "c1", 3, "acc0000000002", "清空后的新消息");
        core.apply_sync_event(SyncEvent::MessageAppended {
            conversation_id: "c1".to_owned(),
            message,
            replay: false,
        })
        .expect("应用新消息");
        assert_eq!(core.conversations(false, 10).expect("列会话").len(), 1);
    }

    #[test]
    fn clear_all_messages_runtime_flow() {
        let mut core = core();
        register_conversation(&mut core, "c1", 0);
        register_conversation(&mut core, "c2", 0);
        for conversation_id in ["c1", "c2"] {
            let message = protocol_message(
                &format!("{conversation_id}-m1"),
                conversation_id,
                1,
                "acc0000000002",
                "x",
            );
            core.apply_sync_event(SyncEvent::MessageAppended {
                conversation_id: conversation_id.to_owned(),
                message,
                replay: false,
            })
            .expect("应用消息");
        }
        core.drain_events();
        core.hide_conversation("c2", 5_000).expect("隐藏 c2");
        let deleted = core.clear_all_conversation_messages().expect("清空全部");
        assert_eq!(deleted, 2);
        let rows = core.conversations(true, 10).expect("列全部");
        assert_eq!(rows.len(), 2);
        for conversation in rows {
            assert_eq!(conversation.last_preview, None);
            assert_eq!(conversation.unread_count, 0);
            assert_eq!(conversation.last_seq, 1);
            assert_eq!(conversation.local_floor_seq, 1);
            assert_eq!(
                conversation.is_hidden(),
                conversation.conversation_id == "c2",
                "清空不改隐藏状态"
            );
            assert!(
                core.messages_page(&conversation.conversation_id, MessageAnchor::Latest, 10)
                    .expect("消息页")
                    .messages
                    .is_empty()
            );
        }
    }

    #[test]
    fn clear_drops_derived_message_index_and_outbox() {
        let mut core = core();
        register_conversation(&mut core, "c1", 0);
        let peer = protocol_message("m1", "c1", 1, "acc0000000002", "hello");
        core.apply_sync_event(SyncEvent::MessageAppended {
            conversation_id: "c1".to_owned(),
            message: peer,
            replay: false,
        })
        .expect("应用消息");
        core.send(Command::SendText {
            client_msg_id: "cm-pending-1".to_owned(),
            conversation_id: "c1".to_owned(),
            text: "secret pending".to_owned(),
            attachments: Vec::new(),
            mentions: Vec::new(),
            reply_to_id: None,
            at_ms: 1_000,
        })
        .expect("乐观落库");
        core.drain_events();
        assert_eq!(core.index.len(), 1, "已确认消息进入分类索引");
        assert!(
            core.db
                .outbox_entry("cm-pending-1")
                .expect("读 outbox")
                .is_some(),
            "前置：outbox 有正文快照"
        );
        assert_eq!(core.snapshot().expect("快照").indexed_messages, 1);

        core.clear_conversation_messages("c1").expect("清空");
        assert_eq!(core.index.len(), 0, "清空单会话应忘记其 MessageIndex");
        assert!(
            core.db
                .outbox_entry("cm-pending-1")
                .expect("读 outbox")
                .is_none(),
            "清空消息应删除 outbox（含正文快照）"
        );
        let snapshot = core.snapshot().expect("快照");
        assert_eq!(snapshot.indexed_messages, 0);
        assert_eq!(snapshot.outbox_pending, 0);
        assert_eq!(snapshot.outbox_failed, 0);

        // clear_all 同样清掉所有会话的 index / outbox。
        register_conversation(&mut core, "c2", 0);
        let peer2 = protocol_message("c2-m1", "c2", 1, "acc0000000002", "hello2");
        core.apply_sync_event(SyncEvent::MessageAppended {
            conversation_id: "c2".to_owned(),
            message: peer2,
            replay: false,
        })
        .expect("应用 c2 消息");
        core.send(Command::SendText {
            client_msg_id: "cm-pending-2".to_owned(),
            conversation_id: "c2".to_owned(),
            text: "secret pending 2".to_owned(),
            attachments: Vec::new(),
            mentions: Vec::new(),
            reply_to_id: None,
            at_ms: 1_000,
        })
        .expect("乐观落库 c2");
        core.drain_events();
        assert_eq!(core.index.len(), 1);
        core.clear_all_conversation_messages().expect("清空全部");
        assert_eq!(core.index.len(), 0, "清空全部应 clear MessageIndex");
        assert!(
            core.db
                .outbox_entry("cm-pending-2")
                .expect("读 outbox")
                .is_none(),
            "清空全部应删除 outbox"
        );
    }

    #[test]
    fn clear_then_new_message_latest_has_more_is_false() {
        let mut core = core();
        register_conversation(&mut core, "c1", 10);
        core.clear_conversation_messages("c1").expect("清空");
        let next = protocol_message("m11", "c1", 11, "acc0000000002", "new");
        core.apply_sync_event(SyncEvent::MessageAppended {
            conversation_id: "c1".to_owned(),
            message: next,
            replay: false,
        })
        .expect("新消息");
        let page = core
            .messages_page("c1", MessageAnchor::Latest, 50)
            .expect("最新页");
        assert_eq!(page.messages.len(), 1);
        assert_eq!(page.head_seq, Some(11));
        assert_eq!(page.local_floor_seq, 10);
        assert!(
            !page.has_more,
            "clear floor=10 后 seq11 是本地最早，Latest 不应再报有更早"
        );
    }

    #[test]
    fn startup_rehydrates_message_index_from_db() {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |delta| delta.as_nanos());
        let data_dir =
            std::env::temp_dir().join(format!("pod-core-index-{}-{nanos}", std::process::id()));
        let config = CoreConfig::new(ServerProfile::new("https://pod.example.com"), &data_dir);
        {
            let mut core = Core::start(config.clone(), identity()).expect("启动磁盘内核");
            register_conversation(&mut core, "c1", 1);
            let peer = protocol_message("m1", "c1", 1, "acc0000000002", "hello");
            core.apply_sync_event(SyncEvent::MessageAppended {
                conversation_id: "c1".to_owned(),
                message: peer,
                replay: false,
            })
            .expect("应用消息");
            core.drain_events();
            assert_eq!(core.snapshot().expect("快照").indexed_messages, 1);
            core.stop().expect("停止");
        }
        let mut restarted = Core::start(config, identity()).expect("重启");
        assert_eq!(
            restarted.snapshot().expect("快照").indexed_messages,
            1,
            "启动应从本地库重建 MessageIndex"
        );
        let m1 = protocol_message("m1", "c1", 1, "acc0000000002", "hello");
        assert_eq!(
            crate::sync::MessageClassifier::classify(&restarted.index, &m1),
            crate::sync::MessageDisposition::Update
        );
        let same_seq_other_id = protocol_message("m-other", "c1", 1, "acc0000000002", "x");
        assert_eq!(
            crate::sync::MessageClassifier::classify(&restarted.index, &same_seq_other_id),
            crate::sync::MessageDisposition::Duplicate
        );
        restarted.stop().expect("停止");
        let _ = std::fs::remove_dir_all(&data_dir);
    }
    #[test]
    fn account_profile_persists_in_meta_and_rehydrates_on_restart() {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |delta| delta.as_nanos());
        let data_dir =
            std::env::temp_dir().join(format!("pod-core-profile-{}-{nanos}", std::process::id()));
        let config = CoreConfig::new(ServerProfile::new("https://pod.example.com"), &data_dir);
        let profile = AccountProfile {
            account_id: "acc0000000001".to_owned(),
            nickname: "头像用户".to_owned(),
            avatar: "data:image/png;base64,AAAA".to_owned(),
            created_at: 1_766_580_000_000,
        };
        {
            let mut core = Core::start(config.clone(), identity()).expect("启动磁盘内核");
            assert_eq!(core.account_profile(), None);
            core.store_account_profile(&profile)
                .expect("保存 AccountProfile");
            assert_eq!(core.account_profile(), Some(&profile));
            let raw: serde_json::Value = serde_json::from_str(
                &core
                    .db
                    .meta_get(META_ACCOUNT_PROFILE)
                    .expect("读取 profile meta")
                    .expect("meta 存在"),
            )
            .expect("profile JSON");
            assert_eq!(raw["accountId"], "acc0000000001");
            assert_eq!(raw["nickname"], "头像用户");
            assert_eq!(raw["avatar"], "data:image/png;base64,AAAA");
            assert_eq!(raw["createdAt"], 1_766_580_000_000_i64);
            core.stop().expect("停止");
        }
        let mut restarted = Core::start(config, identity()).expect("重启");
        assert_eq!(
            restarted.account_profile(),
            Some(&profile),
            "重启从 meta 恢复 AccountProfile"
        );
        restarted.wipe().expect("wipe");
        assert_eq!(
            restarted.account_profile(),
            None,
            "wipe 清空内存 AccountProfile"
        );
        restarted.stop().expect("停止");
        let _ = std::fs::remove_dir_all(&data_dir);
    }
}
