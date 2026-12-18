//! 后台 worker（P2-C 桌面异步化）：UI 线程只发 [`UiCommand`]、收 [`WorkerEvent`]。
//!
//! # 线程边界（core/01 §7 不变量 1：UI 线程零阻塞、零内核锁）
//!
//! ```text
//!  ┌───────────────────────┐   UiCommand（std::sync::mpsc）   ┌──────────────────────────┐
//!  │ UI 线程（eframe）      │ ───────────────────────────────▶ │ pod-worker 线程          │
//!  │ 每帧 try_recv 排空事件 │ ◀─────────────────────────────── │ 持有 Core + tokio runtime │
//!  │ 从不持有 Core          │   WorkerEvent（std::sync::mpsc）  │ + SSE 常驻 runtime        │
//!  └───────────────────────┘                                 └──────────────────────────┘
//!          ▲ 网络请求（/info、register/login、/sync、/conversations、发送、已读上报、
//!          │ logout）全部在 worker 线程的 multi-thread 网络 runtime 上 `block_on` 执行（同一 runtime 还 spawn 附件下载 task）；
//!          │ UI 线程只做 egui 绘制与命令入队。
//! ```
//!
//! - **命令方向**：[`UiCommand`]（登录/登出/结构刷新/装载消息/发送/重试/已读/动态/退出）；
//! - **事件方向**：[`WorkerEvent`]（状态机迁移、认证结果、会话与消息快照、内核事件子集、
//!   发送/重试/已读结算、动态快照、提示、致命错误）；
//! - **取消**：[`WorkerHandle::request_cancel`] 置原子标志；正在执行的登录/发送操作在
//!   `CANCEL_POLL_MILLIS` 内退出（不是 UI 线程等待，见 [`guard`]）；
//! - **超时**：每次网络操作总时限 `COMMAND_TIMEOUT_SECONDS`（10s，独立于 core 的 8s
//!   单请求超时，作为「卡在非 HTTP 阶段」的兜底）；
//! - **退出**：`Drop`/显式 [`WorkerHandle::shutdown`] 置退出标志 + 入队 `Shutdown`，
//!   `JOIN_TIMEOUT_MILLIS`（2s）内等线程收敛，超时则放弃 join（进程退出兜底）。
//!
//! # 事件泵
//!
//! worker 每轮：
//! 1. 排空命令并执行（网络命令会阻塞 worker 线程，最多 10s；此时 SSE 事件在 core 的有界
//!    队列里堆积，命令结束后统一排空）。**附件下载不在命令里等网络**：未命中缓存的
//!    `DownloadAttachment`/`SaveAttachment` 只投递成 `worker::downloads` 的异步 task（同一网络 runtime）；
//! 2. 非阻塞收附件下载结果（`poll_download_results`，最迟一个 tick = 40ms）；
//! 3. `Core::apply_pending_sync_events`（SSE → 本地库 → 事件）→
//!    `Core::reconcile_backfill_gaps_if_due`（D-BF10 本地缺口对账；纯本地、30s 节流）→
//!    `Core::poll_events`（对账合成的 `BackfillNeeded` 与同步事件同批取出）；
//! 4. 把事件分成三类：UI 渲染需要的事件子集（`MessageAppended`/`MessageUpdated`/
//!    `ReadUpdated`/`TypingChanged`，以及登录态下的 `DeviceRequest`）转发给 UI；结构/连接/
//!    认证类事件由 worker 自己消费并翻译成状态机迁移与会话快照；动态事件触发动态列表快照；
//! 5. 需要时（`state.rev` 变化 / 连接恢复在线）节流触发一次结构同步。
//!
//! # M4 修订（`docs/pod-app-android/14-M4契约.md`）
//!
//! - **D-BF10 本地对账**：`pump_core_events` 在 apply 之后、poll 之前调用
//!   `Core::reconcile_backfill_gaps_if_due`，合成缺口仍走既有 Backfill 流程（同批收集）；
//!   对账错误只发 `WorkerEvent::Notice`，不阻断同批事件。
//! - **附件异步下载**：下载 task 在 worker 的同一 multi-thread 网络 runtime 上 `spawn`，其
//!   `AttachmentDownloadHandle` 与普通网络共用同一 reqwest Client/连接池（连接不跨 runtime）；
//!   worker 只轮询结果，按认证代次/`download_epoch` 丢弃过期结果。
//! - **设备请求**：`Event::DeviceRequest`（created/resolved 全字段）在登录态经
//!   `WorkerEvent::Core` 原样转发给 UI；`Approve/RejectDeviceRequest` 成功后先发
//!   `WorkerEvent::DeviceRequestSettled` 再 Notice/刷新。
//! - **删除联系人 / 删除已吊销设备**：`UiCommand::DeleteAgent` / `UiCommand::PurgeDevice`。
//!
//! # 状态机（[`ConnState`]）
//!
//! ```text
//! Idle ──LoginRequested──▶ Connecting ──CredentialsSent──▶ Authenticating
//!                            │                                    │
//!                            └──────────失败/取消/超时──┐          ├─AuthAccepted─▶ Syncing
//!                                                        ▼          │                │
//!                                                       Idle ◀──────┴──失败──────────┤
//!                                                                    同步成功 ◀──────┘
//!                                                                       ▼
//!                                                                     Online ⇄ Reconnecting
//!                                                                       │
//!                                                                  LoggedOut/AuthRequired
//!                                                                       ▼
//!                                                                      Idle
//! ```
//!
//! 全部迁移由纯函数 [`ConnState::transition`] 决定（单测覆盖全表）；worker 只负责给它喂
//! [`StateSignal`] 并附带可读细节文案。
//!
//! # 与旧实现（P2-B1）的差异
//!
//! - P2-B1 在 UI 线程用临时 runtime `block_on` 登录/发送/刷新（最长 8s 卡界面）；
//!   P2-C 把这些操作全部移入 worker 线程，UI 帧耗时与网络无关；
//! - `Event` 消费从 UI 线程搬到 worker：UI 只收到已分类的事件子集 + 快照，不再直接
//!   调用 `Core` 的查询方法；
//! - `--demo`/`--perf-demo` 仍是进程内同步演示（[`crate::app::PodApp::send_draft`]
//!   的 demo 分支），不经过 worker 的网络路径。
//!
//! # 设备密钥持久化与自动登录（1.0.0 收尾 · task-91）
//!
//! worker 持有 [`RuntimeKeyStore`]（[`WorkerConfig::key_vault`] 注入：生产 = Windows DPAPI，
//! 测试 = 内存端口），并把它安装到 `Core` 作为 `KeyStore`：
//!
//! - `Core::stored_identity()`（本地库持久化的账号/设备/keyId）→ 启动时绑定账号，
//!   使重启后仍能用 DPAPI 里的设备密钥做挑战登录；
//! - [`UiCommand::AutoLogin`]：按 `settings.json` 会话记录 + DPAPI 探测结果走
//!   [`plan_auto_login`] 纯函数决策 —— 有密钥 → 无密码挑战登录（[`LoginMode::Auto`]）；
//!   无密钥/损坏 → 回登录页并提示（`clear_session` 由 UI 清掉过期记录）；
//!   DPAPI 不可用 → 降级内存并提示「本次登录不会持久化」；
//! - 登录/注册成功后把本次运行生成的密钥写入 DPAPI（[`RuntimeKeyStore::persist_unsaved`]），
//!   换账号删除旧账号密钥文件；登出/退出**保留**设备密钥（core/03 §5.3）；
//! - [`UiCommand::ForgetDeviceKey`]：设置页「忘记本机密钥」→ 删除 DPAPI 文件 + 解绑。
//!
//! # 新设备入网（M2 · 手机作为老设备批准桌面新设备）
//!
//! 手工登录（[`LoginMode::Manual`]）+ 密码非空时，若 `Core::login_password` 返回
//! `LoginOutcome::DeviceNotRegistered`（本机没有可用设备密钥），worker 自动进入
//! **新设备入网**（不要求用户注册新账号；老设备批准后成为本机正式设备）：
//!
//! ```text
//! login_password → DeviceNotRegistered
//!   → Core::begin_device_enrollment(accountId, password)
//!   → WorkerEvent::EnrollmentPending{requestId, deviceId, deviceName(服务端 poll 回填), fingerprint(16 位), accountId, expiresAt}
//!   → worker 每 ENROLLMENT_POLL_INTERVAL（约 2 秒）轮询 Core::poll_device_enrollment(requestId)
//!       ├─ pending  → 继续等（连续网络失败 ≤ ENROLLMENT_MAX_CONSECUTIVE_FAILURES 次；429 按 retryAfterMs 退避）
//!       ├─ approved → Core::complete_device_enrollment(requestId) → AuthOutcome → 既有 after_authenticated
//!       │              （落盘密钥/会话、SSE、首次同步、Authenticated；不重复 begin/不生成新 key）
//!       ├─ rejected / expired / invalidated → WorkerEvent::EnrollmentEnded{outcome, message}
//!       ├─ 404 device_request_not_found → 同上（按终态处理）
//!       └─ 取消等待 → UiCommand::CancelEnrollment（worker.request_cancel 可立即打断在途轮询）
//!                     → Core::cancel_device_enrollment(requestId)（仅本地）→ Ended{Cancelled} → 回登录页
//! ```
//!
//! - 自动登录（[`LoginMode::Auto`]）与密码为空的手工登录**不会**触发入网（保持原跳过/错误）；
//! - 注册/找回路径不变；`begin` 失败（错密码 401 / 限流 429 / 本机绑定其它账号 NotReady 等）
//!   走既有 `AuthFailed` 登录失败文案；
//! - 等待期间 worker 不阻塞在无限循环里：进度存 `Worker.enrollment`，由主循环 [`Worker::tick_enrollment`]
//!   到点轮询；UI 线程永远只发命令/收事件，保持可响应、可取消；
//! - `requestToken` 只在 core 内存（不落盘/不进事件/不写日志）；事件只带 `requestId`/`fingerprint`。
//!
//! # 消息缺口补拉（Backfill · 契约 10-Backfill §2 D-BF4/5/8、§6）
//!
//! `pump_core_events` 收到 `Event::BackfillNeeded(request)` 时不再只弹提示：先在事件循环里
//! **收集**，循环结束后统一走 [`Worker::process_backfill_requests`]（[`mod@backfill`]）：
//! 逐缺口调用 `Core::backfill_conversation(conv, after_seq, until_seq, limit=100)`；
//! `complete=false` 以 `(last_seq, until_seq)` 续调 ≤10 轮；可重试错误（Transport/5xx/429/
//! 单次超时）最多 3 次尝试（500ms/1s 退避）；401/AuthRequired 交既有认证失效路径（core 已
//! `note_net_error` → `Event::AuthRequired` 入队，下一轮 pump 走 `on_auth_required`，不重复
//! Notice）；404/最终失败 `WorkerEvent::Notice`；**成功静默**（补回消息由**下一轮** pump 的既有
//! `MessageAppended/Updated` 进入 UI 转发/会话快照——本模块不递归 pump）。
//! 全部在 worker 线程（`run_op`），UI 线程不参与、不阻塞；`BackfillNeeded` 事件本身语义不变。
//!
//! 安全：日志不含 seed/token；密钥明文只在内存/DPAPI 加解密边界内短暂存在。

use std::future::Future;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, Sender, TryRecvError};
use std::task::Poll;
use std::thread;
use std::time::{Duration, Instant};

use pod_core::config::{CoreConfig, HttpSettings, ServerProfile};
use pod_core::crypto::KeyStore;
use pod_core::db::{MessageAnchor, MessagePage, MessageRow};
use pod_core::error::{AuthRequiredReason, CoreError};
use pod_core::moments::{CreateMomentRequest, Moment};
use pod_core::net::{
    ApiClient, DeviceInfo, DeviceRequestStatus, HttpTransport, InfoResponse, ReqwestTransport,
};
use pod_core::protocol::errors::codes;
use pod_core::protocol::types::{MemberRef, MessageAttachment};
use pod_core::runtime::core::SendAttempt;
use pod_core::runtime::{
    AgentSummary, AuthOutcome, Command, Core, CoreIdentity, Event, LoginOutcome, SessionState,
};
use pod_core::sync::{BackfillRequest, SyncPhase};

use crate::app::{LOCAL_ACCOUNT_ID, LOCAL_DEVICE_ID};
use crate::demo::{Conversation, ConversationId};
use crate::keystore::{KeyAvailability, KeyVault, RuntimeKeyStore};
use crate::logging::mask_account_id;
use crate::net_runtime::SseRuntime;
use crate::session::{AutoLoginPlan, KeyProbe, SessionRecord, plan_auto_login};
use crate::view;

// ======================================================================
// 子模块（按领域组织的 `impl Worker`；共享状态与公开 API 仍在 worker.rs）
// ======================================================================

mod agents;
mod attachments;
mod auth;
mod backfill;
mod conversations;
mod downloads;
mod enrollment;
mod messages;
mod moments;
mod net_jobs;
mod trust;

use self::downloads::{DownloadPurpose, Downloads};
use self::enrollment::EnrollmentProgress;
use self::net_jobs::{NetJobOutcome, SendJobKind};

#[cfg(test)]
mod tests;

/// 单次后台网络操作的总时限（秒；含排队/建连/多段请求）。任务要求：10s 后报错。
pub const COMMAND_TIMEOUT_SECONDS: u64 = 10;

/// worker 线程退出等待上限（毫秒；超时放弃 join，由进程退出兜底）。
pub const JOIN_TIMEOUT_MILLIS: u64 = 2_000;

/// 取消/退出标志轮询间隔（毫秒；决定「取消」生效的最大延迟）。
pub const CANCEL_POLL_MILLIS: u64 = 25;

/// worker 空闲心跳间隔（毫秒；无命令时驱动 SSE 事件泵）。
pub const EVENT_TICK_MILLIS: u64 = 40;

/// 每轮事件泵上限（防止单轮处理过多事件拖慢状态迁移；溢出留到下一轮）。
pub const MAX_EVENTS_PER_FRAME: usize = 512;

/// 会话列表拉取条数（本地库；≤ `MAX_QUERY_LIMIT` 200）。
pub const CONVERSATIONS_LIMIT: u32 = 100;

/// 聊天窗口每页消息条数（本地库分页；≤ `MAX_QUERY_LIMIT` 200）。
pub const MESSAGE_PAGE_LIMIT: u32 = 200;

/// 本地是否有更早一页（`Latest` 页 → 上滑入口；按本地 floor 收敛，与 core
/// [`EarlierPage::has_more`][pod_core::runtime::EarlierPage] 同语义）。
fn has_earlier(page: &MessagePage) -> bool {
    page.has_more
        && page
            .head_seq
            .is_some_and(|head| head > page.local_floor_seq)
}

/// 动态页每页条数（本地 SQLite 分页；≤ `MAX_QUERY_LIMIT` 200）。
pub const MOMENT_PAGE_LIMIT: u32 = 50;

/// 新设备入网轮询间隔（约 2 秒；M2：`poll_device_enrollment` 的节奏）。
pub const ENROLLMENT_POLL_INTERVAL: Duration = Duration::from_secs(2);

/// 新设备入网连续可重试失败上限（网络/5xx/超时/401 等；达到后结束等待、可回登录页重试）。
pub const ENROLLMENT_MAX_CONSECUTIVE_FAILURES: u32 = 3;

/// 新设备入网等待总上限（服务端 pending TTL 为 10 分钟；留 5 分钟余量后由本机按「过期」结束）。
pub const ENROLLMENT_MAX_WAIT: Duration = Duration::from_secs(15 * 60);

/// 事件驱动结构同步的最小间隔（避免 `state` 帧风暴打满服务端）。
const REFRESH_THROTTLE: Duration = Duration::from_secs(1);

/// 本地内核占位服务端（未登录时打开本地动态库用；登录后 `configure_server` 覆盖）。
const LOCAL_SERVER_URL: &str = "https://pod.local";

// ======================================================================
// 状态机
// ======================================================================

/// 连接/登录状态机（P2-C 交付项 2）。
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum ConnState {
    /// 空闲（启动/登出/登录失败后）。
    #[default]
    Idle,
    /// 正在连接服务器（`/info` 协议闸门）。
    Connecting,
    /// 认证中（注册或挑战登录）。
    Authenticating,
    /// 已认证，正在做首次/增量结构同步。
    Syncing,
    /// 在线（结构同步成功、SSE 在线）。
    Online,
    /// 重连中（SSE 退避/连接中断，监督器自动重连）。
    Reconnecting,
    /// 离线（明确失败/未登录）。
    Offline,
    /// 错误（已登录但最近一次同步失败；可重试）。
    Error,
}

impl ConnState {
    /// 状态条/顶栏文案。
    #[must_use]
    pub const fn label(self) -> &'static str {
        match self {
            Self::Idle => "未连接",
            Self::Connecting => "连接中…",
            Self::Authenticating => "认证中…",
            Self::Syncing => "同步中…",
            Self::Online => "在线",
            Self::Reconnecting => "重连中…",
            Self::Offline => "离线",
            Self::Error => "错误",
        }
    }

    /// 是否在线（顶栏绿点/状态条）。
    #[must_use]
    pub const fn is_online(self) -> bool {
        matches!(self, Self::Online)
    }

    /// 登录/注册进行中（登录按钮 loading + 可取消窗口）。
    #[must_use]
    pub const fn is_login_busy(self) -> bool {
        matches!(self, Self::Connecting | Self::Authenticating)
    }

    /// 纯迁移函数（worker 用它推进状态；单测覆盖全表）。
    #[must_use]
    pub fn transition(self, signal: StateSignal) -> Self {
        match signal {
            StateSignal::LoginRequested => Self::Connecting,
            StateSignal::CredentialsSent => Self::Authenticating,
            StateSignal::AuthAccepted | StateSignal::SyncStarted => Self::Syncing,
            StateSignal::SyncSucceeded => Self::Online,
            StateSignal::SyncFailed => {
                if matches!(
                    self,
                    Self::Idle | Self::Connecting | Self::Authenticating | Self::Offline
                ) {
                    Self::Offline
                } else {
                    Self::Error
                }
            }
            StateSignal::ConnectionPhase(phase) => match phase {
                SyncPhase::Online => Self::Online,
                SyncPhase::Connecting | SyncPhase::Handshaking | SyncPhase::CatchingUp => {
                    Self::Syncing
                }
                SyncPhase::Backoff | SyncPhase::Degraded => Self::Reconnecting,
                SyncPhase::Offline | SyncPhase::Terminal => Self::Offline,
            },
            StateSignal::Disconnected => Self::Reconnecting,
            StateSignal::LoggedOut | StateSignal::Reset => Self::Idle,
            StateSignal::Fatal => Self::Error,
        }
    }
}

/// 状态机迁移信号（与 worker 的各个迁移点一一对应）。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum StateSignal {
    /// 用户点了登录/注册（`/info` 闸门开始）。
    LoginRequested,
    /// `/info` 通过，开始注册/挑战登录。
    CredentialsSent,
    /// 认证成功（进入首次结构同步）。
    AuthAccepted,
    /// 结构同步开始。
    SyncStarted,
    /// 结构同步成功。
    SyncSucceeded,
    /// 结构同步失败。
    SyncFailed,
    /// SSE 连接阶段变化（`Event::ConnectionChanged`）。
    ConnectionPhase(SyncPhase),
    /// 连接中断（`Event::Closed`）。
    Disconnected,
    /// 登出/登录失效。
    LoggedOut,
    /// 显式复位（取消/退出）。
    Reset,
    /// 致命错误。
    Fatal,
}

/// 同步阶段 → 状态条文案（SSE `ConnectionChanged` 的可读细节）。
#[must_use]
pub fn sync_phase_label(phase: SyncPhase) -> String {
    match phase {
        SyncPhase::Offline => "离线",
        SyncPhase::Connecting => "连接中…",
        SyncPhase::Handshaking => "握手中…",
        SyncPhase::CatchingUp => "补发/补拉中…",
        SyncPhase::Online => "在线",
        SyncPhase::Backoff => "退避重连中…",
        SyncPhase::Degraded => "连接中断（退避中）",
        SyncPhase::Terminal => "已断开（终态）",
    }
    .to_owned()
}

// ======================================================================
// 命令 / 事件
// ======================================================================

/// 登录/注册请求（UI 表单快照；密码只在命令里出现一次，worker 用完即丢）。
///
/// 账号 v2（S4 §1/§3.1/§3.2）：账号只有 `accountId` + `nickname`，**没有 username**；
/// 手动登录上送 accountId + 密码 + 设备签名；自动登录仍只走设备挑战（无密码）。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LoginRequest {
    /// 服务器地址（`http(s)://host[:port]`）。
    pub server: String,
    /// 账号 ID（手动登录/注册/找回校验用；自动登录为空）。
    pub account_id: String,
    /// 密码（注册 / 手动登录上送；自动登录为空）。
    pub password: String,
    /// 昵称（注册可选；空 = 服务端默认 `Pod 用户`）。
    pub nickname: String,
    /// 注册邀请码（可选；worker trim 后空 → None，非空 → Some(trimmed)）。
    pub invite_code: String,
    /// `true` = 注册新账号；`false` = 用本机设备密钥登录。
    pub register: bool,
}

/// 找回账号请求（v0.4：恢复种子 + 新密码；accountId 由服务端按恢复公钥解析）。
///
/// 只把表单原样交给 `Core::recover`（归一化/校验/限流文案都由 core/服务端负责；
/// UI 不复制找回逻辑）。设备名不再上送：服务端按平台分配默认名。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RecoverRequest {
    /// 服务器地址。
    pub server: String,
    /// 一次性找回码（用户输入；可带 `-`/空格/小写，core 归一化）。
    pub recovery_seed: String,
    /// 新密码（仅本次请求内存）。
    pub new_password: String,
}

/// 自动登录请求（`settings.json` 会话记录 → worker；不含 token/私钥）。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AutoLoginRequest {
    /// 账号 id（13 字符；DPAPI 密钥文件名）。
    pub account_id: String,
    /// 设备 id（`d{n}`；仅日志/诊断）。
    pub device_id: String,
    /// 服务端地址。
    pub server_url: String,
}

impl AutoLoginRequest {
    /// 由会话记录构造（UI 启动时调用）。
    #[must_use]
    pub fn from_session(session: &SessionRecord) -> Self {
        Self {
            account_id: session.account_id.clone(),
            device_id: session.device_id.clone(),
            server_url: session.server_url.clone(),
        }
    }

    /// 还原为会话记录（供 [`plan_auto_login`] 复用同一套完备性校验）。
    #[must_use]
    pub fn session(&self) -> SessionRecord {
        SessionRecord::from_fields(&self.account_id, &self.device_id, &self.server_url, "")
    }
}

/// 登录模式（决定状态文案与失败前缀；网络流程完全一致）。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum LoginMode {
    /// 登录页手工提交。
    Manual,
    /// 启动自动登录（会话记录 + DPAPI 设备密钥）。
    Auto,
}

/// UI → worker 命令（写意图 + 查询请求；全部非阻塞入队）。
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum UiCommand {
    /// 登录/注册（`/info` → `configure_server` → register/login → SSE → 首次同步）。
    Login(LoginRequest),
    /// 找回账号（S4 §3.3）：`/info` → `configure_server` → `Core::recover` →
    /// 新身份落库（旧 session/token/密钥由 core 处理）→ SSE → 首次同步。
    ///
    /// 成功后 worker 推 [`WorkerEvent::Authenticated`]（`AuthInfo.recovery_code` 带**新**找回码，
    /// UI 必须弹一次性模态展示，不落盘/不写日志）。
    Recover(RecoverRequest),
    /// 启动自动登录（`settings.json` 会话记录 + DPAPI 设备密钥 → 挑战签名登录）。
    ///
    /// worker 侧先探测 DPAPI 密钥再决定：可用 → [`LoginMode::Auto`] 登录；
    /// 否则回 [`WorkerEvent::AutoLoginSkipped`]（含原因与是否清会话记录）。
    AutoLogin(AutoLoginRequest),
    /// 忘记本机设备密钥（设置页二次确认后）：删除 DPAPI 文件 + 解绑 → `DeviceKeyForgotten`。
    ForgetDeviceKey,
    /// 登出（停同步、清 token、回登录页；设备密钥保留）。
    Logout,
    /// 结构刷新（`/sync` + `/conversations`）。
    RefreshSync,
    /// 装载某会话的最新消息窗口（本地库分页）。
    LoadMessages {
        /// 视图 id（UI 侧稳定 id）。
        view_id: ConversationId,
        /// 协议会话 id（`c{n}`/`g{n}`）。
        protocol_id: String,
    },
    /// 装载更早一页消息（上滑历史前插；本地库 `beforeSeq` 分页，不联网）。
    LoadEarlierMessages {
        /// 视图 id。
        view_id: ConversationId,
        /// 协议会话 id。
        protocol_id: String,
        /// 分页锚点：取 `seq < before_seq` 的一页。
        before_seq: i64,
        /// 每页条数（≤ `MAX_QUERY_LIMIT` 200）。
        limit: u32,
    },
    /// 发送文本（乐观落库 → 后台结算）。
    Send {
        /// 视图 id。
        view_id: ConversationId,
        /// 协议会话 id。
        protocol_id: String,
        /// 正文。
        text: String,
        /// 客户端幂等键（重试复用）。
        client_msg_id: String,
        /// 本地时钟（毫秒）。
        at_ms: i64,
    },
    /// 重试失败发送（复用同 `clientMsgId`）。
    RetrySend {
        /// 协议会话 id。
        protocol_id: String,
        /// 正文。
        text: String,
        /// 原幂等键。
        client_msg_id: String,
    },
    /// 已读上报（本地推进 + 服务端回执）。
    MarkRead {
        /// 视图 id。
        view_id: ConversationId,
        /// 协议会话 id。
        protocol_id: String,
        /// 已读 `seq`（只进不退）。
        read_seq: i64,
        /// 本地时钟（毫秒）。
        at_ms: i64,
    },
    /// 隐藏会话（本机列表软隐藏；保留历史/未读/游标/服务端消息）。
    HideConversation {
        /// 视图 id。
        view_id: ConversationId,
        /// 协议会话 id。
        protocol_id: String,
        /// 本地时钟（毫秒）。
        at_ms: i64,
    },
    /// 清空本机某会话的聊天记录（保留会话/游标/水位；服务端消息保留）。
    ClearConversationMessages {
        /// 视图 id。
        view_id: ConversationId,
        /// 协议会话 id。
        protocol_id: String,
    },
    /// 清空本机所有会话的聊天记录，并向服务端上报全部已读（不删服务端消息）。
    ClearAllConversationMessages,
    /// 重新载入动态第一页。
    RefreshMoments,
    /// 加载更早一页动态（游标由上一页返回）。
    LoadMoreMoments {
        /// 游标串。
        cursor: String,
    },
    /// 发布本地动态。
    CreateMoment {
        /// 正文。
        text: String,
        /// 幂等键。
        client_moment_id: String,
        /// 本地时钟（毫秒）。
        at_ms: i64,
    },
    /// 编辑本地动态。
    UpdateMoment {
        /// 动态 id（`mo{n}`）。
        moment_id: String,
        /// 新正文。
        text: String,
        /// 本地时钟（毫秒）。
        at_ms: i64,
    },
    /// 软删本地动态。
    DeleteMoment {
        /// 动态 id（`mo{n}`）。
        moment_id: String,
        /// 本地时钟（毫秒）。
        at_ms: i64,
    },
    /// 重试打开本地内核（动态页错误条）。
    RetryCore,
    /// 刷新自有 agent 列表（联系人页：`GET /agents` + 本地 dm_agent 关联）。
    RefreshAgents,
    /// 新建自有 agent（联系人页「＋ 新建 Agent」弹窗提交；`POST /agents`，协议 05 §3.1）。
    ///
    /// 成功后 worker 推 [`WorkerEvent::AgentCreated`] 并**立即再拉一次** `GET /agents`
    /// （`WorkerEvent::Agents` 快照刷新列表）；失败推 [`WorkerEvent::AgentCreateFailed`]
    /// （含服务端错误码/文案）。
    CreateAgent {
        /// 名字（UI 已 trim/长度校验；worker/core 仍会权威校验）。
        name: String,
        /// 可见性（R1 只允许 `private`；`None` = 缺省 private）。
        visibility: Option<String>,
    },
    /// 编辑自有 agent（联系人页行尾 ⚙：`PATCH /agents/{id}`，协议 05 §3.3；1.0.0-rc3）。
    ///
    /// 成功后 worker 推 [`WorkerEvent::AgentUpdated`] 并**立即再拉一次** `GET /agents`
    /// （`WorkerEvent::Agents` 快照刷新列表）；失败推 [`WorkerEvent::AgentUpdateFailed`]。
    UpdateAgent {
        /// `a{n}`。
        agent_id: String,
        /// 新名字（UI 已本地校验；core 仍会权威校验）。
        name: String,
        /// 可见性：`Some` 表示用户改动过（R1 只允许 `private`）；`None` = 不改。
        visibility: Option<String>,
    },
    /// 删除自有 agent（联系人页「删除联系人」，M4 §3.2 修订口径：`DELETE /agents/{id}`）。
    ///
    /// 只软删服务端 agent：**不 detach**、不删本地会话/历史消息、不动桥接；成功后 worker 推
    /// [`WorkerEvent::AgentDeleted`] 并立即再拉一次 `GET /agents`；失败推
    /// [`WorkerEvent::AgentDeleteFailed`]（含 `agent_id` 与可读错误）。
    DeleteAgent {
        /// `a{n}`。
        agent_id: String,
    },
    /// 打开某 agent 的 `dm_agent` 会话（本地不存在则服务端创建；成功后推会话快照）。
    OpenAgentConversation {
        /// `a{n}`。
        agent_id: String,
    },
    /// 下载/解码一张图片附件（`GET /attachments/{id}`；磁盘缓存命中不联网）→ `AttachmentReady`。
    DownloadAttachment {
        /// 协议文件 id（32 位小写 hex）。
        file_id: String,
    },
    /// 保存附件到 `Downloads\Pod`（未缓存则先下载；同名不覆盖）→ `AttachmentSaved` / `Notice`。
    SaveAttachment {
        /// 协议文件 id。
        file_id: String,
        /// 显示名（保存前净化，`desktop/03` §8）。
        name: String,
    },
    /// 文件卡片「下载」图标：保存到下载目录并回传进度（可取消）→ `AttachmentSaved` / 失败事件。
    DownloadFileAttachment {
        /// 协议文件 id。
        file_id: String,
        /// 显示名（保存前净化）。
        name: String,
    },
    /// 取消文件卡片下载（`||`）；不落盘、不发失败提示。
    CancelAttachmentDownload {
        /// 协议文件 id。
        file_id: String,
    },
    /// 主体点击预览：.txt/.md/.markdown 走阅读器；未缓存则下载到缓存（不写下载目录）。
    LoadAttachmentPreview {
        /// 协议文件 id。
        file_id: String,
        /// 显示名。
        name: String,
        /// MIME（用于可读判定）。
        mime: String,
        /// 协议声明的字节数（用于预检 2 MiB 上限）。
        size: i64,
    },
    /// 关闭阅读器/取消预览加载（未完成则中止下载，不落盘）。
    CancelAttachmentPreview {
        /// 协议文件 id。
        file_id: String,
    },
    /// 登出/换服/清缓存/清空本机数据时中止全部在途/排队附件下载。
    CancelAllDownloads,
    /// 更新附件下载目录（`None` = 恢复默认 `Downloads\Pod`）。
    SetDownloadDir {
        /// 用户选择的目录；`None` 恢复默认。
        dir: Option<String>,
    },
    /// 刷新信任设备与 pending 列表（设置页「账号与设备」）。
    RefreshTrust,
    /// 批准一条新设备 pending。
    ApproveDeviceRequest { request_id: String },
    /// 拒绝一条新设备 pending。
    RejectDeviceRequest { request_id: String },
    /// 吊销一台非当前设备。
    RevokeDevice { device_id: String },
    /// 删除一台已吊销设备（`POST /auth/devices/{id}/purge`，M4 §3.1；硬删，不可恢复）。
    ///
    /// 仅已吊销且非当前设备；成功后推 `Notice("已删除已吊销设备 {device_id}")` 并刷新信任快照；
    /// 失败推 [`WorkerEvent::TrustActionFailed`]（含业务错误映射）。
    PurgeDevice {
        /// `d{n}`（非当前设备，且须已吊销）。
        device_id: String,
    },
    /// 重命名**当前设备**（唯一改名渠道；仅 `device.current && 未吊销` 可发）。
    ///
    /// 成功后 worker 推 [`WorkerEvent::DeviceRenamed`]（含服务端返回的 `DeviceInfo`）并刷新
    /// 信任快照；失败推 [`WorkerEvent::DeviceRenameFailed`]（弹窗内错误条，保留输入）。
    RenameDevice {
        /// 当前设备 id（`d{n}`；仅传当前设备）。
        device_id: String,
        /// 新设备名（已 trim；1–32 码点、非空、禁控制字符；可重名）。
        name: String,
    },
    /// 取消等待老设备批准（新设备入网）：停止轮询并仅本地取消 pending → `EnrollmentEnded{Cancelled}`。
    ///
    /// UI 同时调用 [`WorkerHandle::request_cancel`] 以立即打断在途的那一次轮询请求。
    CancelEnrollment,
    /// 退出 worker（停同步 → 停内核 → 线程结束）。
    Shutdown,
}

/// 会话列表快照项（worker 查本地库后推给 UI；UI 只保留视图副本）。
#[derive(Clone, Debug)]
pub struct ConversationSnapshot {
    /// 视图 id（`view::view_id(protocol_id)`）。
    pub view_id: ConversationId,
    /// 协议会话 id。
    pub protocol_id: String,
    /// 本地/服务端高水位 `seq`。
    pub last_seq: i64,
    /// 列表视图（`messages` 为空，UI 保留自己的消息窗口）。
    pub view: Conversation,
}

/// 登录后的账号/设备快照（UI 展示用，不含 token）。
///
/// `recovery_seed` 是**客户端生成**的恢复种子（v0.4 §3）：
/// 只在内存里交给 UI 的一次性模态展示，**不落盘、不进日志**（`Debug` 脱敏）。
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct AuthInfo {
    /// 账号 id（13 字符 Crockford base32）。
    pub account_id: String,
    /// 设备 id（`d{n}`）。
    pub device_id: String,
    /// 昵称（服务端权威；缺省已由服务端回填 `Pod 用户`）。
    pub nickname: String,
    /// 恢复种子（`None` = 普通登录；`RecoverySeed` 的 `Debug` 已脱敏）。
    pub recovery_seed: Option<pod_core::crypto::RecoverySeed>,
}

/// 新设备入网「等待老设备批准」快照（`begin_device_enrollment` 成功 → [`WorkerEvent::EnrollmentPending`]）。
///
/// 只含可展示元数据：**不含** `requestToken`（仅 core 内存，永不跨事件/日志/落盘）。
/// `fingerprint` 是完整 16 位十六进制设备指纹，UI 必须原样、不截断展示供老设备逐位核对。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct EnrollmentPending {
    /// 服务端请求 id（`dr{n}`）。
    pub request_id: String,
    /// 服务端预分配的设备 id（`d{n}`）。
    pub device_id: String,
    /// 设备名（服务端回填：begin 返回时为空，首次 poll 后带服务端默认名/当前名）。
    pub device_name: String,
    /// 完整 16 位十六进制设备指纹（UI 原样展示，不截断）。
    pub fingerprint: String,
    /// 发起入网的账号 id（13 字符；展示用）。
    pub account_id: String,
    /// 请求过期时间（毫秒；0 = 服务端未给）。
    pub expires_at: i64,
}

/// 新设备入网等待的结束类别（[`WorkerEvent::EnrollmentEnded`]）。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum EnrollmentOutcome {
    /// 用户点「取消等待」：仅本地取消（服务端 pending 可能仍保留，直到老设备拒绝/过期）。
    Cancelled,
    /// 老设备拒绝（`rejected`）。
    Rejected,
    /// 请求过期（`expired`，含本机等待超过总上限）。
    Expired,
    /// 请求作废（`invalidated`，如账号被找回）。
    Invalidated,
    /// 404 `device_request_not_found`：请求已不存在（按终态处理）。
    NotFound,
    /// 网络失败 / 超时 / 其它错误（达到重试上限；可回登录页重新发起/重试）。
    Failed,
}

/// 服务端 `/info` 摘要（协议闸门通过后展示）。
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ServerInfo {
    /// 协议版本（必须 4）。
    pub protocol: u32,
    /// 服务端名。
    pub name: String,
    /// 服务端版本。
    pub version: String,
    /// 注册闸门模式（`open`/`code`/`closed`）。
    pub registration_mode: String,
}

/// worker → UI 事件（每帧 `try_recv` 非阻塞排空）。
#[derive(Clone, Debug)]
pub enum WorkerEvent {
    /// 状态机迁移（`detail` 为可读细节：连接文案/同步计数）。
    State {
        /// 新状态。
        state: ConnState,
        /// 细节文案（UI 状态条直接展示）。
        detail: Option<String>,
    },
    /// `/info` 闸门通过。
    ServerInfo(ServerInfo),
    /// 认证成功（UI 进入主界面）。
    Authenticated(AuthInfo),
    /// 认证失败/取消/超时（登录页错误条）。
    AuthFailed(String),
    /// 新设备入网已创建 pending：**等待老设备批准**（UI 用等待面板替换登录表单）。
    ///
    /// 之后 worker 自动轮询；终态/取消/失败发 [`WorkerEvent::EnrollmentEnded`]；
    /// 老设备批准并 `complete` 成功后发 [`WorkerEvent::Authenticated`]。
    EnrollmentPending(EnrollmentPending),
    /// 新设备入网等待结束（未成功）：取消/拒绝/过期/作废/404/网络失败。
    ///
    /// UI 清等待态、回登录表单，并把 `message` 展示为错误/提示（可重新点「连接并登录」重试）。
    EnrollmentEnded {
        /// 结束类别。
        outcome: EnrollmentOutcome,
        /// 可读提示（已含下一步：重新发起/重试）。
        message: String,
    },
    /// 注册被 core 的本地绑定守卫拒绝（S4 §3.1 / core 设计 §3.2 裁决 B）：
    /// 本机已绑定账号时 `Core::register` 返回 `NotReady`（**不发网络**）。
    ///
    /// UI 在登录页展示原因并引导「设置 → 账号与设备 → 清空本机数据」后再注册。
    RegisterBlocked {
        /// 可读原因（含下一步引导）。
        reason: String,
    },
    /// 自动登录被跳过（无会话记录/无设备密钥/DPAPI 不可用/密钥损坏）。
    ///
    /// UI 回登录页并展示 `reason`；`clear_session=true` 时用户应清掉 `settings.json`
    /// 里的过期会话记录（无密钥/损坏 → 每次启动都会失败）。
    AutoLoginSkipped {
        /// 可读原因（登录页错误条/状态条）。
        reason: String,
        /// 是否清除已过期的会话记录。
        clear_session: bool,
    },
    /// 设备密钥持久化状态（登录/注册/忘记密钥后推送；UI 据此提示「本次登录不会持久化」）。
    KeyStorage {
        /// 是否已加密持久化（DPAPI 可写；`false` = 仅内存）。
        persistent: bool,
        /// 一行说明（设置页/登录页展示）。
        detail: String,
    },
    /// 「忘记本机密钥」结果（删除 DPAPI 设备密钥文件 + 解绑）。
    DeviceKeyForgotten {
        /// 删除前密钥文件是否存在。
        deleted: bool,
        /// 失败原因（`None` = 成功）。
        error: Option<String>,
    },
    /// 已登出 / 登录失效（UI 回登录页；`reason` 非空时作为提示）。
    LoggedOut {
        /// 失效原因（主动登出为 `None`）。
        reason: Option<String>,
    },
    /// 结构同步失败。
    SyncFailed(String),
    /// 会话列表快照（整体替换）。
    Conversations(Vec<ConversationSnapshot>),
    /// 隐藏会话结果（成功/失败）；成功后随后由 `ConversationsChanged` 推列表快照。
    ConversationHidden {
        /// 被隐藏的视图 id。
        view_id: ConversationId,
        /// 失败原因（`None` = 成功）。
        error: Option<String>,
    },
    /// 本机聊天记录清理结果（`view_id = None` 表示全部普通会话）。
    ConversationCleared {
        /// `Some(view_id)` = 单会话；`None` = 全部普通会话（不含 Pod系统）。
        view_id: Option<ConversationId>,
        /// 清掉的本机消息条数。
        deleted: usize,
        /// 清空失败原因（`None` = 成功）。
        error: Option<String>,
        /// 全部清空时已读上报失败（`None` = 成功/无需上报）。
        read_error: Option<String>,
    },
    /// 某会话的最新消息窗口（整体替换）。
    Messages {
        /// 视图 id。
        view_id: ConversationId,
        /// 本地消息行（`seq` 升序、乐观行末尾）。
        rows: Vec<MessageRow>,
        /// 本页高水位 `seq`。
        last_seq: i64,
        /// 本地是否还有更早一页（上滑加载入口是否可用）。
        has_more: bool,
    },
    /// 更早一页消息（`beforeSeq` 前插；UI 按 `before_seq` 丢弃陈旧结果）。
    EarlierMessages {
        /// 视图 id。
        view_id: ConversationId,
        /// 请求锚点（`seq < before_seq`）。
        before_seq: i64,
        /// 本页消息（`seq` 升序；空页 = 本地已无更早）。
        rows: Vec<MessageRow>,
        /// 本地是否还有更早一页（core 已按 floor 收敛）。
        has_more: bool,
        /// 本页最小已确认 `seq`（空页为 `None`；下一轮锚点）。
        head_seq: Option<i64>,
    },
    /// 更早一页读取失败（UI 清在途 + 提示，可再次上滑重试）。
    EarlierMessagesFailed {
        /// 视图 id。
        view_id: ConversationId,
        /// 请求锚点（UI 用来清对应在途状态）。
        before_seq: i64,
        /// 可读错误文案。
        error: String,
    },
    /// 转发的内核事件子集（消息/已读/typing；顺序与 core 全序一致）。
    Core(Vec<Event>),
    /// 发送结算：成功为服务端 `seq`，失败为可读文案。
    SendSettled {
        /// 客户端幂等键（UI 用来计数在途发送）。
        client_msg_id: String,
        /// 结算结果。
        result: Result<i64, String>,
        /// 失败时的机读错误码（来自 CoreError.code；成功/本地失败为 None，用于结构化 UI 分支）。
        error_code: Option<String>,
    },
    /// 重试结算。
    RetrySettled(Result<(), String>),
    /// 动态列表快照（`append=true` 追加更早一页，否则整体替换）。
    Moments {
        /// 本页动态（倒序）。
        items: Vec<Moment>,
        /// 是否还有更早一页。
        has_more: bool,
        /// 下一页游标。
        cursor: Option<String>,
        /// 是否追加。
        append: bool,
    },
    /// 动态读取错误（页内错误条）。
    MomentsError(String),
    /// 已读上报结果（`error` 为可读文案；本地游标已推进）。
    ReadReported {
        /// 视图 id。
        view_id: ConversationId,
        /// 上报的 `seq`。
        read_seq: i64,
        /// 网络错误（`None` = 成功或无需上报）。
        error: Option<String>,
    },
    /// 一次性提示（状态条）。
    Notice(String),
    /// 信任状态快照（设置页「账号与设备」：设备列表 + pending 列表）。
    TrustState {
        /// 设备列表（含 roles/fingerprint）。
        devices: Vec<DeviceInfo>,
        /// 待批准设备。
        requests: Vec<DeviceRequestStatus>,
    },
    /// 信任操作失败（设置页错误条）。
    TrustActionFailed(String),
    /// 当前设备重命名成功（含服务端返回的权威 `DeviceInfo`；随后自动刷新信任快照）。
    DeviceRenamed {
        /// 服务端返回的重命名后设备（`name` 为权威新名；`current` 为真）。
        device: DeviceInfo,
    },
    /// 当前设备重命名失败（保留重命名弹窗并显示映射后的错误文案）。
    DeviceRenameFailed {
        /// 可读错误文案（映射 `invalid_device_name` / `forbidden_device` / `device_not_found` 等）。
        error: String,
    },
    /// 一条新设备请求已批准/拒绝（M4 §4.2：供弹窗与「Pod系统」会话更新状态）。
    ///
    /// 在成功 `Notice` 与 `TrustState` 刷新**之前**发出；失败不产生本事件。
    DeviceRequestSettled {
        /// 服务端请求 id（`dr{n}`）。
        request_id: String,
        /// `"approved"` 或 `"rejected"`。
        state: String,
    },
    /// 自有 agent 列表快照（联系人页；整体替换）。
    Agents(Vec<AgentSummary>),
    /// 自有 agent 列表读取失败（联系人页错误条 + 可重试）。
    AgentsFailed(String),
    /// 新建 agent 成功（联系人页弹窗关闭 + 提示「已创建，等待桥接接入后收发消息」）。
    AgentCreated(AgentSummary),
    /// 新建 agent 失败（弹窗内错误条；`error` 已含服务端错误码/文案）。
    AgentCreateFailed(String),
    /// 编辑 agent 成功（联系人页弹窗关闭 + 列表行就地刷新；随后自动推新 `Agents` 快照）。
    AgentUpdated(AgentSummary),
    /// 编辑 agent 失败（弹窗内错误条；`error` 已含服务端错误码/文案，如 `forbidden_owner`）。
    AgentUpdateFailed {
        /// `a{n}`（UI 用来只在对应弹窗内展示错误）。
        agent_id: String,
        /// 可读错误文案（保留服务端 `code`/`message`）。
        error: String,
    },
    /// 删除 agent 成功（联系人页关闭确认/编辑弹窗；随后自动推新 `Agents` 快照）。
    AgentDeleted {
        /// `a{n}`。
        agent_id: String,
    },
    /// 删除 agent 失败（`agent_id` 用于只在对应弹窗/行内展示错误）。
    AgentDeleteFailed {
        /// `a{n}`。
        agent_id: String,
        /// 可读错误文案（含服务端错误码，如 `forbidden_owner` / `agent_not_found`）。
        error: String,
    },
    /// agent 的 `dm_agent` 会话已就绪（`conversation_id` 为 `Ok` 时 UI 切到会话页并选中）。
    AgentConversation {
        /// `a{n}`（UI 用来清 loading/提示）。
        agent_id: String,
        /// 协议会话 id（`c{n}`）或可读错误。
        result: Result<String, String>,
    },
    /// 本地内核不可用（动态页错误条 + 重试）。
    CoreUnavailable(String),
    /// 本地内核已就绪（动态页恢复）。
    CoreReady,
    /// 图片附件已解码（UI 下一帧首上传纹理并回填行高，`desktop/03` §6.1/D-11）。
    AttachmentReady {
        /// 协议文件 id。
        file_id: String,
        /// 解码后的 RGBA 图像。
        image: crate::attachments::DecodedImage,
    },
    /// 附件下载/解码失败（UI 占位 + 点击重试）。
    AttachmentFailed {
        /// 协议文件 id。
        file_id: String,
        /// 可读错误文案（不含 token）。
        error: String,
    },
    /// 附件已保存到本地（`path` 为净化后的目标路径）。
    AttachmentSaved {
        /// 协议文件 id。
        file_id: String,
        /// 落盘绝对路径（UI 一次性提示展示）。
        path: String,
        /// 发起该下载/保存命令的全局 request id（D-06：结束回执只清匹配的进度；0 = 无命令上下文）。
        request_id: u64,
    },
    /// 文件卡片下载进度（仅下载图标用途；预览加载不混用）。
    AttachmentProgress {
        /// 协议文件 id。
        file_id: String,
        /// 已收字节。
        received: u64,
        /// 总字节（Content-Length；未知为 None）。
        total: Option<u64>,
        /// 发起该下载的命令 request id（D-06 进度回执匹配）。
        request_id: u64,
    },
    /// 文件卡片下载已取消（不落盘、不提示错误）。
    AttachmentDownloadCancelled {
        /// 协议文件 id。
        file_id: String,
        /// 发起该文件卡片下载命令的全局 request id（D-06：结束回执只清匹配的进度）。
        request_id: u64,
    },
    /// 文件卡片下载失败（UI 清除进度并显示错误）。
    AttachmentDownloadFailed {
        /// 协议文件 id。
        file_id: String,
        /// 可读错误文案。
        error: String,
        /// 发起该文件卡片下载命令的全局 request id（D-06：结束回执只清匹配的进度）。
        request_id: u64,
    },
    /// 文本附件预览内容已就绪（UTF-8 文本；`.txt/.md/.markdown` 由阅读器统一按 Markdown 渲染）。
    AttachmentPreviewReady {
        /// 协议文件 id。
        file_id: String,
        /// 完整文本（预览上限 2 MiB）。
        text: String,
    },
    /// 文本附件预览加载失败（阅读器内展示错误）。
    AttachmentPreviewFailed {
        /// 协议文件 id。
        file_id: String,
        /// 可读错误文案。
        error: String,
    },
    /// 预览加载已取消（关闭阅读器/取消全部下载）。
    AttachmentPreviewCancelled {
        /// 协议文件 id。
        file_id: String,
    },
    /// worker 已停止（线程即将结束）。
    Stopped,
}

impl WorkerEvent {
    /// 进程级（不依赖登录会话）的生命周期事件：不受 SessionEpoch 过滤，避免登录提交 bump 后丢掉
    /// 启动期的 CoreReady/CoreUnavailable/Stopped。
    fn is_epoch_independent(&self) -> bool {
        matches!(
            self,
            WorkerEvent::CoreReady | WorkerEvent::CoreUnavailable(_) | WorkerEvent::Stopped
        )
    }
}

// ======================================================================
// 配置 / 句柄
// ======================================================================

/// worker 启动配置（宿主注入；测试用 [`WorkerConfig::in_memory`] 注入内存库 + 假传输）。
#[derive(Clone)]
pub struct WorkerConfig {
    /// 本地数据目录（`CoreConfig::data_dir`）。
    pub data_dir: PathBuf,
    /// 初始服务端档案（占位；登录时 `configure_server` 覆盖）。
    pub server: String,
    /// HTTP 设置（连接/请求超时；UI 线程不再持有）。
    pub http: HttpSettings,
    /// 单次网络操作总时限。
    pub command_timeout: Duration,
    /// 取消/退出标志轮询间隔。
    pub cancel_poll: Duration,
    /// 空闲心跳间隔。
    pub tick: Duration,
    /// 新设备入网轮询间隔（默认约 2 秒；测试注入更短间隔）。
    pub enrollment_poll: Duration,
    /// 消息补拉（BackfillNeeded）每轮可重试错误最多尝试次数（含首次；默认
    /// [`backfill::BACKFILL_MAX_ATTEMPTS`] = 3 → 首次 + 2 次重试）。
    pub backfill_max_attempts: u32,
    /// 消息补拉重试退避（默认 `[500ms, 1s]`，见 [`backfill::BACKFILL_RETRY_BACKOFF`]）。
    pub backfill_backoff: [Duration; 2],
    /// 是否启动 SSE 常驻 runtime + 同步监督器（离线/单测注入 `false`）。
    pub start_sse: bool,
    /// 是否使用内存库（测试/临时会话；不落盘）。
    pub in_memory: bool,
    /// 注入 HTTP 传输（测试/离线回放；`None` = 每次用 `ReqwestTransport`）。
    pub transport: Option<Arc<dyn HttpTransport>>,
    /// UI 唤醒回调（worker 发事件后调用，触发 eframe 立即重绘）。
    pub wake: Option<Arc<dyn Fn() + Send + Sync>>,
    /// 附件保存目录（`SaveAttachment` 落点；`None` = `%USERPROFILE%\Downloads\Pod`，
    /// 测试注入临时目录，**不写真实 Downloads**）。
    pub attachment_save_dir: Option<PathBuf>,
    /// 附件缓存代次（M4 §2.2；`Arc` 共享）：UI 在清空附件缓存/登出/换服时递增；
    /// 后台下载任务提交时捕获，结果回来时若代次已变 → 静默丢弃（不写缓存、不发事件）。
    pub download_epoch: Arc<AtomicU64>,
    /// 设备密钥持久化端口（生产 = Windows DPAPI；测试注入内存/故障端口）。
    ///
    /// worker 用它构造 [`RuntimeKeyStore`] 并注入 `Core`：跨进程免密登录
    /// （`%LOCALAPPDATA%\Pod\rust\keys\<account>.bin`）与自动登录探测都走这里。
    pub key_vault: Arc<dyn KeyVault>,
}

impl WorkerConfig {
    /// 生产配置：按 `data_dir` 打开磁盘库 + reqwest 传输 + SSE + Windows DPAPI 密钥端口。
    ///
    /// HTTP 设置由宿主用 [`Self::with_http`] 注入（与 P2-B1 的 8s 单请求超时一致）。
    #[must_use]
    pub fn production(data_dir: PathBuf) -> Self {
        Self {
            data_dir,
            server: LOCAL_SERVER_URL.to_owned(),
            http: HttpSettings::default(),
            command_timeout: Duration::from_secs(COMMAND_TIMEOUT_SECONDS),
            cancel_poll: Duration::from_millis(CANCEL_POLL_MILLIS),
            tick: Duration::from_millis(EVENT_TICK_MILLIS),
            enrollment_poll: ENROLLMENT_POLL_INTERVAL,
            backfill_max_attempts: backfill::BACKFILL_MAX_ATTEMPTS,
            backfill_backoff: backfill::BACKFILL_RETRY_BACKOFF,
            start_sse: true,
            in_memory: false,
            transport: None,
            wake: None,
            attachment_save_dir: None,
            download_epoch: Arc::new(AtomicU64::new(0)),
            key_vault: Arc::new(crate::keystore::DpapiVault::new()),
        }
    }

    /// 覆盖 HTTP 设置（宿主统一 8s 请求超时）。
    #[must_use]
    pub fn with_http(mut self, http: HttpSettings) -> Self {
        self.http = http;
        self
    }

    /// 覆盖 UI 唤醒回调（发事件后立即重绘，无需固定帧率轮询）。
    #[must_use]
    pub fn with_wake(mut self, wake: Arc<dyn Fn() + Send + Sync>) -> Self {
        self.wake = Some(wake);
        self
    }

    /// 共享附件缓存代次（UI 在清空缓存/登出/换服时 `fetch_add(1)`；见 [`Self::download_epoch`]）。
    #[must_use]
    pub fn with_download_epoch(mut self, epoch: Arc<AtomicU64>) -> Self {
        self.download_epoch = epoch;
        self
    }

    /// 测试/离线回放配置：内存库 + 注入传输 + 不启动 SSE（全程不联网）+ 内存密钥端口。
    #[cfg(test)]
    #[must_use]
    pub fn in_memory(transport: Arc<dyn HttpTransport>) -> Self {
        Self {
            data_dir: std::env::temp_dir().join("pod-app-win-worker-test"),
            server: LOCAL_SERVER_URL.to_owned(),
            http: HttpSettings::default(),
            command_timeout: Duration::from_secs(COMMAND_TIMEOUT_SECONDS),
            cancel_poll: Duration::from_millis(CANCEL_POLL_MILLIS),
            tick: Duration::from_millis(EVENT_TICK_MILLIS),
            enrollment_poll: ENROLLMENT_POLL_INTERVAL,
            // 测试配置：退避缩短到毫秒级（生产 production() 保持契约的 500ms/1s）。
            backfill_max_attempts: backfill::BACKFILL_MAX_ATTEMPTS,
            backfill_backoff: [Duration::from_millis(1), Duration::from_millis(2)],
            start_sse: false,
            in_memory: true,
            transport: Some(transport),
            wake: None,
            attachment_save_dir: None,
            download_epoch: Arc::new(AtomicU64::new(0)),
            key_vault: Arc::new(crate::keystore::MemoryVault::new()),
        }
    }
}

/// 取消/退出共享标志（UI 线程写、worker 线程读；原子量，不持锁）。
#[derive(Debug, Default)]
struct WorkerSignal {
    cancel: AtomicBool,
    shutdown: AtomicBool,
    /// 会话代次（UI 与 worker 共享）：开始一次新认证/主动登出时由 UI `bump_session_epoch()`。
    /// worker 在每个命令的 dispatch 入口取一份快照，事件发回时带该 epoch；UI 在 `try_recv` 丢弃
    /// 与当前代次不符的旧会话事件（D-02）。
    session_epoch: AtomicU64,
}

impl WorkerSignal {
    fn cancelled(&self) -> bool {
        self.cancel.load(Ordering::Relaxed)
    }

    fn shutdown(&self) -> bool {
        self.shutdown.load(Ordering::Relaxed)
    }

    fn request_cancel(&self) {
        self.cancel.store(true, Ordering::Relaxed);
    }

    fn clear_cancel(&self) {
        self.cancel.store(false, Ordering::Relaxed);
    }

    fn request_shutdown(&self) {
        self.shutdown.store(true, Ordering::Relaxed);
    }

    fn session_epoch(&self) -> u64 {
        self.session_epoch.load(Ordering::Acquire)
    }

    /// UI 侧在开始认证/主动登出时调用；返回新代次。旧 epoch 的排队事件会被 UI 丢弃。
    fn bump_session_epoch(&self) -> u64 {
        self.session_epoch.fetch_add(1, Ordering::AcqRel) + 1
    }

    fn accepts_epoch(&self, epoch: u64) -> bool {
        self.session_epoch() == epoch
    }
}

/// worker → UI 的内部事件信封：`epoch` 是发出该事件时 worker 捕获的 SessionEpoch。
#[derive(Clone, Debug)]
pub struct WorkerEventEnvelope {
    pub epoch: u64,
    /// 产生该事件的 UI 命令请求号（`WorkerHandle::command_with_id` 分配；后台事件/生命周期=0）。
    pub request_id: u64,
    pub event: WorkerEvent,
}

/// UI → worker 的命令信封：入队时锁定 epoch；即便命令排队很久，其回执仍属于入队时的会话语义，
/// 不会被 UI 后来 bump 的新 epoch 误认领。
#[derive(Debug)]
struct QueuedCommand {
    epoch: u64,
    /// 命令请求号（与 WorkerEventEnvelope.request_id 对应；Shutdown 等内部命令=0）。
    request_id: u64,
    command: UiCommand,
}

/// UI 侧 worker 句柄（命令发送 + 事件接收 + 退出协调；`Drop` 时优雅停止）。
pub struct WorkerHandle {
    commands: Sender<QueuedCommand>,
    events: Receiver<WorkerEventEnvelope>,
    signal: Arc<WorkerSignal>,
    /// 单调命令请求号（全局 request id 的基础，不复用）。
    next_request_id: AtomicU64,
    thread: Option<thread::JoinHandle<()>>,
    done: Receiver<()>,
}

impl WorkerHandle {
    /// 启动后台 worker 线程（网络/同步/本地库全部在该线程内，UI 线程零阻塞）。
    ///
    /// 设备密钥端口由 [`WorkerConfig::key_vault`] 注入（生产 = DPAPI）。
    /// 返回 `Err` 仅表示线程创建失败；内核启动失败通过
    /// [`WorkerEvent::CoreUnavailable`] 投递（UI 显示错误条 + 可重试）。
    pub fn spawn(config: WorkerConfig) -> Result<Self, String> {
        let (command_tx, command_rx) = mpsc::channel::<QueuedCommand>();
        let (event_tx, event_rx) = mpsc::channel::<WorkerEventEnvelope>();
        let (done_tx, done_rx) = mpsc::channel::<()>();
        let signal = Arc::new(WorkerSignal::default());
        let thread_signal = Arc::clone(&signal);
        let start_epoch = signal.session_epoch();
        let start_events = event_tx.clone();
        let thread = thread::Builder::new()
            .name("pod-worker".to_owned())
            .spawn(move || {
                match Worker::new(config, event_tx, thread_signal) {
                    Ok(worker) => worker.run(command_rx),
                    // 连 runtime 都建不起来：报致命错误并退出（UI 显示可重试错误）。
                    Err(error) => {
                        let _ = start_events.send(WorkerEventEnvelope {
                            epoch: start_epoch,
                            request_id: 0,
                            event: WorkerEvent::CoreUnavailable(format!(
                                "后台 worker 启动失败：{error}"
                            )),
                        });
                    }
                }
                let _ = done_tx.send(());
            })
            .map_err(|error| format!("启动 worker 线程失败：{error}"))?;
        Ok(Self {
            commands: command_tx,
            events: event_rx,
            signal,
            next_request_id: AtomicU64::new(0),
            thread: Some(thread),
            done: done_rx,
        })
    }

    /// 入队一条命令（非阻塞；worker 已退出时返回 `Err`）。
    pub fn command(&self, command: UiCommand) -> Result<(), String> {
        self.command_with_id(command).map(|_| ())
    }

    /// 入队并返回全局 request id（单调；响应事件 envelope 会带同一 id）。
    pub fn command_with_id(&self, command: UiCommand) -> Result<u64, String> {
        let request_id = self.next_request_id.fetch_add(1, Ordering::Relaxed) + 1;
        self.commands
            .send(QueuedCommand {
                epoch: self.signal.session_epoch(),
                request_id,
                command,
            })
            .map_err(|_| "后台 worker 已退出".to_owned())?;
        Ok(request_id)
    }

    /// 非阻塞取一条**当前会话代次**的事件（UI 每帧排空）；旧 epoch 的排队事件直接丢弃。
    /// CoreReady/CoreUnavailable/Stopped 是进程级生命周期事件，不受会话代次过滤。
    #[cfg(test)]
    #[must_use]
    pub fn try_recv(&self) -> Option<WorkerEvent> {
        self.try_recv_with_id().map(|(_, event)| event)
    }

    /// 非阻塞取当前会话代次的事件 + 全局 request id（UI 用来校验回执归属）。
    #[must_use]
    pub fn try_recv_with_id(&self) -> Option<(u64, WorkerEvent)> {
        loop {
            match self.events.try_recv() {
                Ok(envelope)
                    if self.signal.accepts_epoch(envelope.epoch)
                        || envelope.event.is_epoch_independent() =>
                {
                    return Some((envelope.request_id, envelope.event));
                }
                Ok(_) => continue,
                Err(_) => return None,
            }
        }
    }

    /// 开始一次新认证或主动登出：递增代次，使此前在途 worker 事件从 UI 队列中失效（D-02）。
    pub fn bump_session_epoch(&self) -> u64 {
        self.signal.bump_session_epoch()
    }

    /// 请求取消当前登录/发送操作（原子标志；worker 在 25ms 内退出）。
    pub fn request_cancel(&self) {
        self.signal.request_cancel();
    }

    /// 优雅停止：置退出标志 + 入队 `Shutdown` + 等线程收敛（有上限）。
    ///
    /// 返回 `true` 表示线程已在超时内结束并 join 成功；`false` 表示已放弃 join
    /// （进程退出兜底，不会阻塞 UI）。
    pub fn shutdown(&mut self) -> bool {
        self.signal.request_shutdown();
        let _ = self.commands.send(QueuedCommand {
            epoch: self.signal.session_epoch(),
            request_id: 0,
            command: UiCommand::Shutdown,
        });
        let done = self
            .done
            .recv_timeout(Duration::from_millis(JOIN_TIMEOUT_MILLIS))
            .is_ok();
        if done && let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
        done
    }
}

impl Drop for WorkerHandle {
    fn drop(&mut self) {
        let _ = self.shutdown();
    }
}

// ======================================================================
// worker 线程内部状态
// ======================================================================

/// 单次后台操作被打断的终态。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Interrupt {
    /// 超过 `command_timeout`。
    Timeout,
    /// UI 请求取消。
    Cancelled,
    /// 应用退出。
    Shutdown,
}

/// 在 worker 的 multi-thread 网络 runtime 上 `block_on` 一个未来：到期/取消/退出即返回。
///
/// 手写安全 `poll_fn`（`tokio` 未开 `macros` feature，不能用 `select!`；`Box::pin`
/// 避免手写 `unsafe` pin 投影）：每 `poll_every` 唤醒一次检查原子标志与截止时间。
async fn guard<T, F>(
    future: F,
    deadline: Instant,
    signal: &WorkerSignal,
    cancelable: bool,
    poll_every: Duration,
) -> Result<T, Interrupt>
where
    F: Future<Output = T>,
{
    let mut future = Box::pin(future);
    // 注意：不能用 `tokio::time::interval` 做这里的唤醒节拍——它的**第一个 tick 立即就绪**且不注册
    // waker：在没有任何其它 I/O 唤醒的等待里（例如脚本化/挂起的请求），取消/退出/超时标志要等到
    // future 自己完成才会被看到（旧实现下「取消等待」要等响应返回才生效）。每次 `Pending` 都重置
    // 并 poll 一个 `Sleep`，保证 `poll_every` 后必有唤醒（取消/退出/超时 ≤ poll_every）。
    let mut ticker = Box::pin(tokio::time::sleep(poll_every));
    std::future::poll_fn(move |cx| {
        if signal.shutdown() {
            return Poll::Ready(Err(Interrupt::Shutdown));
        }
        if cancelable && signal.cancelled() {
            return Poll::Ready(Err(Interrupt::Cancelled));
        }
        if Instant::now() >= deadline {
            return Poll::Ready(Err(Interrupt::Timeout));
        }
        match future.as_mut().poll(cx) {
            Poll::Ready(value) => Poll::Ready(Ok(value)),
            Poll::Pending => {
                // 25ms（测试 5ms）粒度唤醒：既保证取消/超时及时，也不浪费 CPU。
                ticker
                    .as_mut()
                    .reset(tokio::time::Instant::now() + poll_every);
                let _ = ticker.as_mut().poll(cx);
                Poll::Pending
            }
        }
    })
    .await
}

/// 在 runtime 上 `block_on` 一个带「超时 + 取消/退出」的网络未来。
fn run_op<T, F>(
    net: &tokio::runtime::Runtime,
    signal: &WorkerSignal,
    timeout: Duration,
    cancel_poll: Duration,
    cancelable: bool,
    future: F,
) -> Result<T, Interrupt>
where
    F: Future<Output = T>,
{
    let deadline = Instant::now() + timeout;
    net.block_on(guard(future, deadline, signal, cancelable, cancel_poll))
}

/// 打断终态 → 可读文案（错误映射统一出口）。
fn interrupt_text(interrupt: Interrupt, action: &str) -> String {
    match interrupt {
        Interrupt::Timeout => format!("{action}超时（{COMMAND_TIMEOUT_SECONDS}s）"),
        Interrupt::Cancelled => format!("{action}已取消"),
        Interrupt::Shutdown => format!("{action}已中止（应用退出）"),
    }
}

/// 429 details 的 retryAfterMs：缺省/负值视为无（调用方决定默认）。
fn retry_after_ms(details: Option<&pod_core::protocol::errors::ErrorDetails>) -> Option<i64> {
    details
        .and_then(|details| details.retry_after_ms)
        .filter(|millis| *millis >= 0)
}

/// 429 的等待提示文案：无有效 retryAfterMs 时“请稍后重试”，否则向上取整到秒。
fn retry_after_hint(details: Option<&pod_core::protocol::errors::ErrorDetails>) -> String {
    retry_after_ms(details).map_or_else(
        || "请稍后重试".to_owned(),
        |millis| format!("请等待约 {} 秒后重试", millis.saturating_add(999) / 1000),
    )
}

/// 新建 agent 失败文案（保留服务端机读码/文案；协议 05 §3.1/§10）。
///
/// UI 直接把本文案显示在创建弹窗里，所以这里集中把常见业务错误翻译成可操作提示，
/// 其余错误（网络/未知 code）保留 `CoreError` 的完整 Display。
fn create_agent_failure_text(error: &CoreError) -> String {
    match error.code() {
        Some(code) if code == codes::AGENT_LIMIT_REACHED => format!(
            "创建 agent 失败（{code}）：账号 agent 数量已达上限（协议 05 §3.1，默认每账号 ≤20）"
        ),
        Some(code) if code == codes::INVALID_AGENT_NAME => {
            format!("创建 agent 失败（{code}）：名字需为 1–32 个字符且不能为空")
        }
        Some(code) if code == codes::INVALID_VISIBILITY => {
            format!("创建 agent 失败（{code}）：R1 只支持「私有（private）」可见性")
        }
        _ => format!("创建 agent 失败：{error}"),
    }
}

/// 编辑 agent 失败文案（保留服务端机读码/文案；协议 05 §3.3/§10）。
///
/// 弹窗直接把本文案显示为错误条，所以集中把常见业务错误翻译成可操作提示；网络/未知 code
/// 保留 `CoreError` 的完整 Display。
fn update_agent_failure_text(error: &CoreError) -> String {
    match error.code() {
        Some(code) if code == codes::INVALID_AGENT_NAME => {
            format!("保存 agent 失败（{code}）：名字需为 1–32 个字符且不能为空")
        }
        Some(code) if code == codes::INVALID_VISIBILITY => {
            format!("保存 agent 失败（{code}）：R1 只支持「私有（private）」可见性")
        }
        Some(code) if code == codes::FORBIDDEN_OWNER => {
            format!("保存 agent 失败（{code}）：只有 owner 能修改该 agent")
        }
        Some(code) if code == codes::AGENT_NOT_FOUND => {
            format!(
                "保存 agent 失败（{code}）：agent 不存在或已删除（可在设置→诊断开启手动刷新后更新列表）"
            )
        }
        _ => format!("保存 agent 失败：{error}"),
    }
}

/// 删除 agent 失败文案（M4 §3.2；保留服务端机读码，常见业务错误翻译成可操作提示）。
///
/// - 403 `forbidden_owner` → 只有 owner 能删除；
/// - 404 `agent_not_found` → 联系人不存在或已删除（已删视为成功后的自然结果，提示刷新）；
/// - 其余保留 `CoreError` 完整 Display。
fn delete_agent_failure_text(error: &CoreError) -> String {
    match error.code() {
        Some(code) if code == codes::FORBIDDEN_OWNER => {
            format!("删除联系人失败（{code}）：只有 owner 能删除该联系人")
        }
        Some(code) if code == codes::AGENT_NOT_FOUND => {
            format!(
                "删除联系人失败（{code}）：联系人不存在或已删除（可在设置→诊断开启手动刷新后更新列表）"
            )
        }
        _ => format!("删除联系人失败：{error}"),
    }
}

/// 删除已吊销设备失败文案（M4 §3.1）。
///
/// 映射 409 `device_not_revoked` / 400 `cannot_purge_current_device` / 404 `device_not_found`
/// → 可读文案；其余保留 `CoreError` 完整 Display。
fn purge_device_failure_text(error: &CoreError) -> String {
    match error.code() {
        Some(code) if code == codes::DEVICE_NOT_REVOKED => {
            "删除设备失败（device_not_revoked）：只能删除已吊销的设备；请先吊销该设备再删除"
                .to_owned()
        }
        Some(code) if code == codes::CANNOT_PURGE_CURRENT_DEVICE => {
            "删除设备失败（cannot_purge_current_device）：不能删除当前正在使用的设备".to_owned()
        }
        Some(code) if code == codes::DEVICE_NOT_FOUND => {
            format!("删除设备失败（{code}）：设备不存在或已删除（可点「刷新」更新列表）")
        }
        _ => format!("删除设备失败：{error}"),
    }
}

/// 当前设备重命名失败文案（服务端权威校验；`invalid_device_name` 等映射为可操作文案）。
fn rename_device_failure_text(error: &CoreError) -> String {
    match error.code() {
        Some(code) if code == codes::INVALID_DEVICE_NAME => {
            "重命名失败（invalid_device_name）：设备名需为 1–32 个字符，不能为空或包含换行/控制字符"
                .to_owned()
        }
        Some(code) if code == codes::FORBIDDEN_DEVICE => {
            "重命名失败（forbidden_device）：仅当前设备可重命名".to_owned()
        }
        Some(code) if code == codes::DEVICE_NOT_FOUND => {
            format!("重命名失败（{code}）：设备不存在或已吊销（可点「刷新」更新列表）")
        }
        Some(code) if code == codes::FORBIDDEN_ROLE => {
            format!("重命名失败（{code}）：当前登录角色不能重命名设备")
        }
        _ => format!("重命名失败：{error}"),
    }
}

/// 发送/重试失败文案（1.0.0-rc2：区分「未接入」协议语义与真网络错误）。
///
/// 向未 attach 的 agent 发送时服务端返回 409 `agent_not_attached`（协议 05 §4.3）：
/// 这是**协议语义**（消息不会被消费）而不是网络故障，提示等待桥接接入；
/// 其它错误保留原始 `CoreError` Display（含服务端 code/message）。
fn send_failure_text(action: &str, error: &CoreError) -> String {
    if error.code() == Some(codes::AGENT_NOT_ATTACHED) {
        return format!(
            "{action}失败：该 agent 尚未接入（agent_not_attached）——等待桥接（podbridge）接入后才能收发消息，消息未发出"
        );
    }
    format!("{action}失败：{error}")
}

/// 账号 v2 默认昵称（S4 §3.1/§5：注册不填昵称时服务端回填 `Pod 用户`；登录响应缺昵称时同值兜底）。
pub const DEFAULT_NICKNAME: &str = "Pod 用户";

/// 桌面端平台标签（注册/找回/新设备入网上报 `device.platform`；服务端据此分配默认名
/// `Pod桌面端`）。平台是宿主能力，`wipe`/换服不重置（core 内保存）。
pub const DEVICE_PLATFORM: &str = "windows";

/// 由注册/找回结果构造 UI 账号快照（昵称缺省用 `Pod 用户`，不再回退 username——账号 v2 无此字段）。
fn auth_info(outcome: AuthOutcome) -> AuthInfo {
    let nickname = if outcome.session.account.nickname.trim().is_empty() {
        DEFAULT_NICKNAME.to_owned()
    } else {
        outcome.session.account.nickname.clone()
    };
    AuthInfo {
        account_id: outcome.session.account_id,
        device_id: outcome.session.device_id,
        nickname,
        recovery_seed: outcome.recovery_seed,
    }
}

/// 挑战登录结果（`LoginOutcome::Authenticated` 没有一次性找回码）→ UI 账号快照。
fn auth_info_from_session(session: pod_core::net::SessionInfo) -> AuthInfo {
    let nickname = if session.account.nickname.trim().is_empty() {
        DEFAULT_NICKNAME.to_owned()
    } else {
        session.account.nickname
    };
    AuthInfo {
        account_id: session.account_id,
        device_id: session.device_id,
        nickname,
        recovery_seed: None,
    }
}

/// 认证失败分类：普通失败 / 注册守卫（需引导清空本机数据）/ 需进入新设备入网。
enum AuthFailure {
    /// 普通失败（登录页错误条）。
    Failed(String),
    /// 注册守卫：本机已绑定账号（引导清空本机数据）。
    RegisterBlocked(String),
    /// 手工登录 + 密码非空 + `DeviceNotRegistered`：转入新设备入网（begin→等待批准→complete）。
    NeedsEnrollment,
}

/// 注册被本地绑定守卫拒绝（`CoreError::NotReady`）时回 [`RegisterBlocked`]；其它错误照常。
///
/// 账号 v2（core 设计 §3.2 裁决 B）：`Core::register` 在本地 `meta` 已有账号绑定时直接
/// 返回 `NotReady`（不发网络），桌面必须引导用户「登录已有账号」或「清空本机数据」后再注册。
fn classify_register_failure(error: CoreError) -> AuthFailure {
    match error {
        CoreError::NotReady { reason } => AuthFailure::RegisterBlocked(format!(
            "本机已绑定账号，无法再次注册（{reason}）：请用已有账号登录；\
             若要注册新账号，请登录后到「设置 → 账号与设备 → 清空本机数据」清除本机数据再注册"
        )),
        other => AuthFailure::Failed(format!("注册失败：{other}")),
    }
}

/// 找回失败文案（S4 §3.3/§3.6：统一 `invalid_credentials`；429 带 `retryAfterMs`）。
///
/// - 401 `invalid_credentials` → 统一文案（不区分账号不存在/码错）；
/// - 429 `too_many_attempts` → 可读等待秒数（`details.retryAfterMs` 保留在 core 错误里）；
/// - 400 本地/服务端参数错误 → 保留服务端 code/message。
fn recover_failure_text(error: &CoreError) -> String {
    match error {
        CoreError::Protocol {
            status: 401, code, ..
        } if code == codes::INVALID_CREDENTIALS => {
            "找回失败：accountId 或找回码不正确（invalid_credentials）——\
             两者必须与注册时一致，找回码区分大小写以外的分隔符（- 与空格可忽略）；\
             丢失 accountId 或找回码均无法找回"
                .to_owned()
        }
        CoreError::Protocol {
            status: 429,
            code,
            details,
            ..
        } => {
            let wait = retry_after_hint(details.as_deref());
            format!("找回失败：尝试过于频繁（{code}），{wait}")
        }
        other => format!("找回失败：{other}"),
    }
}

/// 校验服务器 `/info`（协议闸门：`protocol == 4`）；不修改任何状态。
fn probe_server(
    net: &tokio::runtime::Runtime,
    signal: &WorkerSignal,
    config: &WorkerConfig,
    server: &str,
) -> Result<InfoResponse, String> {
    let transport: Arc<dyn HttpTransport> = match &config.transport {
        Some(transport) => Arc::clone(transport),
        None => Arc::new(
            ReqwestTransport::new(&config.http)
                .map_err(|error| format!("创建 HTTP 传输失败：{error}"))?,
        ),
    };
    let client =
        ApiClient::new(server, transport).map_err(|error| format!("服务器地址非法：{error}"))?;
    match run_op(
        net,
        signal,
        config.command_timeout,
        config.cancel_poll,
        true,
        client.get_info(),
    ) {
        Ok(Ok(info)) => Ok(info),
        Ok(Err(error)) => Err(format!(
            "GET /info 失败（需要 protocol=4 的 Pod 服务端）：{error}"
        )),
        Err(interrupt) => Err(interrupt_text(interrupt, "服务器校验")),
    }
}

/// 后台 worker 线程状态（持有 `Core`、网络 runtime、SSE runtime；只在本线程使用）。
struct Worker {
    config: WorkerConfig,
    core: Option<Core>,
    net: tokio::runtime::Runtime,
    sse: Option<SseRuntime>,
    /// 本次运行可见的设备密钥（内存镜像 + 按账号 DPAPI 持久化；注入 `Core` 作 `KeyStore`）。
    key_store: Arc<RuntimeKeyStore>,
    signal: Arc<WorkerSignal>,
    events: Sender<WorkerEventEnvelope>,
    /// 当前命令开始时捕获的 SessionEpoch；本命令/随后空闲泵出的 WorkerEvent 都用它。
    event_epoch: u64,
    /// 当前命令的全局 request id（dispatch 期间；其余时间为 0）。
    event_request_id: u64,
    state: ConnState,
    session_state: Option<SessionState>,
    logged_in: bool,
    last_sync: Option<Instant>,
    pending_refresh: bool,
    /// 「本次登录不会持久化」提示是否已发过（避免每次事件刷屏）。
    key_notice_sent: bool,
    /// 新设备入网等待进度（`None` = 未在等待；不持久化；`requestToken` 只在 core 内存）。
    enrollment: Option<EnrollmentProgress>,
    /// 附件异步下载器（同一 worker 网络 runtime 的 task + 结果通道；worker 主循环只做非阻塞轮询）。
    downloads: Downloads,
    /// 附件下载保存目录：`None` = 默认 `Downloads\Pod`；可在设置→文件与缓存修改。
    download_save_dir: Option<PathBuf>,
    /// FLOW-PERF-01：异步网络任务（RefreshSync/MarkRead/Send）完成回执的收发两端。
    /// `net_tx` 由网络 runtime 的 task 发送，worker 主循环非阻塞 poll（同附件下载）。
    net_tx: Sender<NetJobOutcome>,
    net_rx: Receiver<NetJobOutcome>,
    /// 刷新流水线（/sync → /conversations）在途标记。
    sync_in_flight: bool,
    /// 当前刷新流水线 token：被新流水线取代/旧 epoch 的回执按 token 丢弃。
    sync_token: u64,
    /// 当前刷新流水线开始时的会话 epoch（触发时快照）。
    sync_epoch: u64,
    /// 测试注入：下一次 `pump_core_events` 的对账返回该错误（验证 Notice 路径；生产不编译）。
    #[cfg(test)]
    test_reconcile_error: Option<CoreError>,
}

impl Worker {
    /// 构建 worker（创建网络 runtime + 密钥存储 + 打开本地内核；失败只影响 `core`）。
    fn new(
        config: WorkerConfig,
        events: Sender<WorkerEventEnvelope>,
        signal: Arc<WorkerSignal>,
    ) -> Result<Self, String> {
        let net = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(1)
            .thread_name("pod-net")
            .enable_all()
            .build()
            .map_err(|error| format!("创建后台网络 runtime 失败：{error}"))?;
        let key_store = Arc::new(RuntimeKeyStore::new(Arc::clone(&config.key_vault)));
        let downloads = Downloads::spawn(net.handle());
        let download_save_dir = config.attachment_save_dir.clone();
        let (net_tx, net_rx) = mpsc::channel::<NetJobOutcome>();
        let event_epoch = signal.session_epoch();
        let mut worker = Self {
            config,
            core: None,
            net,
            sse: None,
            key_store,
            signal,
            events,
            event_epoch,
            event_request_id: 0,
            state: ConnState::Idle,
            session_state: None,
            logged_in: false,
            last_sync: None,
            pending_refresh: false,
            key_notice_sent: false,
            enrollment: None,
            downloads,
            download_save_dir,
            net_tx,
            net_rx,
            sync_in_flight: false,
            sync_token: 0,
            sync_epoch: 0,
            #[cfg(test)]
            test_reconcile_error: None,
        };
        worker.start_core();
        Ok(worker)
    }

    /// 打开（或重试打开）本地内核并推送动态第一页。
    fn start_core(&mut self) {
        // 重开内核会丢失 core 内存里的 pending 入网记录：先本地取消（仅本地）。
        self.cancel_enrollment_silently();
        self.core = None;
        let mut config = CoreConfig::new(
            ServerProfile::new(self.config.server.clone()),
            self.config.data_dir.clone(),
        );
        config.http = self.config.http;
        let identity = CoreIdentity::new(LOCAL_ACCOUNT_ID, LOCAL_DEVICE_ID);
        let opened = if self.config.in_memory {
            Core::start_in_memory(config, identity)
        } else {
            Core::start(config, identity)
        };
        match opened {
            Ok(mut core) => {
                // 设备名权威在服务端：上报平台，让服务端分配默认名（`Pod桌面端`）及 pending
                // 展示 platform=windows；客户端不再上送设备名。
                core.set_device_platform(Some(DEVICE_PLATFORM));
                // 重启后挑战登录需要按账号找到 DPAPI 设备密钥：绑定本地库持久化的网络身份
                // （core/03 §5.3；未注册时无身份，等登录/注册成功后绑定）。
                match core.stored_identity() {
                    Ok(Some(identity)) => {
                        self.key_store.bind_account(&identity.account_id);
                        crate::info!(
                            "worker",
                            "本地网络身份：account={} device={}（设备密钥端口 {} 已绑定）",
                            mask_account_id(&identity.account_id),
                            identity.device_id,
                            self.key_store.vault_name()
                        );
                    }
                    Ok(None) => {}
                    Err(error) => crate::warn!(
                        "worker",
                        "读取本地网络身份失败（重启免密/自动登录可能不可用）：{error}"
                    ),
                }
                let store = Arc::clone(&self.key_store);
                let key_store: Arc<dyn KeyStore> = store;
                core.install_key_store(key_store);
                if let Some(transport) = &self.config.transport
                    && let Err(error) = core.install_transport(Arc::clone(transport))
                {
                    self.emit(WorkerEvent::CoreUnavailable(format!(
                        "注入 HTTP 传输失败：{error}"
                    )));
                    return;
                }
                self.core = Some(core);
                self.emit(WorkerEvent::CoreReady);
                self.broadcast_moments(None, false);
            }
            Err(error) => {
                self.emit(WorkerEvent::CoreUnavailable(format!(
                    "本地内核启动失败（{}）：{error}",
                    self.config.data_dir.display()
                )));
            }
        }
    }

    /// 主循环：排空命令 → 事件泵 → 心跳/等待命令。
    fn run(mut self, commands: Receiver<QueuedCommand>) {
        let mut stop = false;
        while !stop {
            // 1) 非阻塞排空已入队命令（连续点击不延后）。
            loop {
                match commands.try_recv() {
                    Ok(queued) => {
                        self.signal.clear_cancel();
                        self.dispatch(queued.command, queued.epoch, queued.request_id, &mut stop);
                        if stop {
                            break;
                        }
                    }
                    Err(TryRecvError::Empty) => break,
                    Err(TryRecvError::Disconnected) => {
                        stop = true;
                        break;
                    }
                }
            }
            if stop {
                break;
            }
            // 1.5) 附件后台下载结果：命令排空后、事件泵之前非阻塞收结果
            //      （最迟一个 tick 40ms 内被处理；worker 线程从不等待附件网络）。
            self.poll_download_results();
            // 1.6) FLOW-PERF-01：异步网络任务（RefreshSync/MarkRead/Send）的完成回执。
            self.poll_net_jobs();
            // 2) SSE → 本地库 → 事件 → UI（含结构快照与状态迁移）。
            self.pump_core_events();
            // 3) 事件驱动的结构同步（rev 变化/恢复在线；1s 节流）。
            self.flush_pending_refresh();
            // 3.5) 新设备入网：等待老设备批准期间按约 2 秒节奏轮询（未到点立即返回）。
            self.tick_enrollment();
            if self.signal.shutdown() {
                break;
            }
            // 4) 等命令或心跳（无命令时也要继续泵 SSE 事件）。
            match commands.recv_timeout(self.config.tick) {
                Ok(queued) => {
                    self.signal.clear_cancel();
                    self.dispatch(queued.command, queued.epoch, queued.request_id, &mut stop);
                }
                Err(RecvTimeoutError::Timeout) => {}
                Err(RecvTimeoutError::Disconnected) => stop = true,
            }
        }
        self.finish();
    }

    /// 命令分发（同一条命令内的所有网络等待都发生在 worker 线程上）。
    fn dispatch(
        &mut self,
        command: UiCommand,
        command_epoch: u64,
        command_request_id: u64,
        stop: &mut bool,
    ) {
        // 用命令入队时锁定的 epoch，而不是 dispatch 时的当前共享值：排队中的旧 Logout 不能伪装成
        // 新登录代次（否则它的 LoggedOut 会清掉新登录的提交快照/busy）。
        self.event_epoch = command_epoch;
        self.event_request_id = command_request_id;
        match command {
            UiCommand::Login(request) => self.handle_login(request, LoginMode::Manual),
            UiCommand::Recover(request) => self.handle_recover(request),
            UiCommand::AutoLogin(request) => self.handle_auto_login(request),
            UiCommand::ForgetDeviceKey => self.handle_forget_device_key(),
            UiCommand::Logout => self.handle_logout(),
            UiCommand::RefreshSync => self.run_sync(true),
            UiCommand::LoadMessages {
                view_id,
                protocol_id,
            } => self.handle_load_messages(view_id, &protocol_id),
            UiCommand::LoadEarlierMessages {
                view_id,
                protocol_id,
                before_seq,
                limit,
            } => self.handle_load_earlier_messages(view_id, &protocol_id, before_seq, limit),
            UiCommand::Send {
                protocol_id,
                text,
                client_msg_id,
                at_ms,
                ..
            } => self.handle_send(protocol_id, text, client_msg_id, at_ms),
            UiCommand::RetrySend {
                protocol_id,
                text,
                client_msg_id,
            } => self.handle_retry_send(protocol_id, text, client_msg_id),
            UiCommand::MarkRead {
                view_id,
                protocol_id,
                read_seq,
                at_ms,
            } => self.handle_mark_read(view_id, protocol_id, read_seq, at_ms),
            UiCommand::HideConversation {
                view_id,
                protocol_id,
                at_ms,
            } => self.handle_hide_conversation(view_id, protocol_id, at_ms),
            UiCommand::ClearConversationMessages {
                view_id,
                protocol_id,
            } => self.handle_clear_conversation_messages(view_id, protocol_id),
            UiCommand::ClearAllConversationMessages => {
                self.handle_clear_all_conversation_messages();
            }
            UiCommand::RefreshMoments => self.broadcast_moments(None, false),
            UiCommand::LoadMoreMoments { cursor } => {
                self.broadcast_moments(Some(&cursor), true);
            }
            UiCommand::CreateMoment {
                text,
                client_moment_id,
                at_ms,
            } => self.handle_create_moment(text, client_moment_id, at_ms),
            UiCommand::UpdateMoment {
                moment_id,
                text,
                at_ms,
            } => self.handle_update_moment(&moment_id, &text, at_ms),
            UiCommand::DeleteMoment { moment_id, at_ms } => {
                self.handle_delete_moment(&moment_id, at_ms);
            }
            UiCommand::RetryCore => self.start_core(),
            UiCommand::RefreshAgents => self.handle_refresh_agents(),
            UiCommand::CreateAgent { name, visibility } => {
                self.handle_create_agent(name, visibility);
            }
            UiCommand::UpdateAgent {
                agent_id,
                name,
                visibility,
            } => self.handle_update_agent(agent_id, name, visibility),
            UiCommand::DeleteAgent { agent_id } => self.handle_delete_agent(agent_id),
            UiCommand::OpenAgentConversation { agent_id } => {
                self.handle_open_agent_conversation(&agent_id);
            }
            UiCommand::DownloadAttachment { file_id } => {
                self.handle_download_attachment(&file_id);
            }
            UiCommand::SaveAttachment { file_id, name } => {
                self.handle_save_attachment(&file_id, &name);
            }
            UiCommand::DownloadFileAttachment { file_id, name } => {
                self.handle_download_file_attachment(&file_id, &name);
            }
            UiCommand::CancelAttachmentDownload { file_id } => {
                self.handle_cancel_attachment_download(&file_id);
            }
            UiCommand::LoadAttachmentPreview {
                file_id,
                name,
                mime,
                size,
            } => self.handle_load_attachment_preview(&file_id, &name, &mime, size),
            UiCommand::CancelAttachmentPreview { file_id } => {
                self.handle_cancel_attachment_preview(&file_id);
            }
            UiCommand::CancelAllDownloads => self.handle_cancel_all_downloads(),
            UiCommand::SetDownloadDir { dir } => {
                self.download_save_dir = dir
                    .as_deref()
                    .map(str::trim)
                    .filter(|dir| !dir.is_empty())
                    .map(PathBuf::from);
            }
            UiCommand::RefreshTrust => self.handle_refresh_trust(),
            UiCommand::ApproveDeviceRequest { request_id } => {
                self.handle_approve_device_request(request_id);
            }
            UiCommand::RejectDeviceRequest { request_id } => {
                self.handle_reject_device_request(request_id);
            }
            UiCommand::RevokeDevice { device_id } => self.handle_revoke_device(device_id),
            UiCommand::PurgeDevice { device_id } => self.handle_purge_device(device_id),
            UiCommand::RenameDevice { device_id, name } => {
                self.handle_rename_device(device_id, name);
            }
            UiCommand::CancelEnrollment => self.handle_cancel_enrollment(),
            UiCommand::Shutdown => *stop = true,
        }
        // 命令可能产生内核事件（乐观行/结算/失败/已读）：立即排空再等下一帧。
        self.pump_core_events();
        self.event_request_id = 0;
    }

    /// 退出收尾：取消未完成的新设备入网 → 停 SSE → 停内核（发 `Shutdown`）→ 通知 UI。
    fn finish(&mut self) {
        // 关闭下载任务入口：取消在途 task，丢弃后续结果（下载 task 与 worker 共用网络 runtime）
        //（退出后的旧下载结果一律丢弃，不写缓存、不发事件）。
        self.downloads.close();
        self.cancel_enrollment_silently();
        self.stop_sse();
        if let Some(core) = self.core.as_mut() {
            let _ = core.stop();
        }
        self.emit(WorkerEvent::Stopped);
    }

    // ------------------------------------------------------------------
    // 事件发送 / 状态迁移
    // ------------------------------------------------------------------

    /// 发事件 + 唤醒 UI（无接收者时静默丢弃：UI 已退出）。
    fn emit(&self, event: WorkerEvent) {
        let _ = self.events.send(WorkerEventEnvelope {
            epoch: self.event_epoch,
            request_id: self.event_request_id,
            event,
        });
        self.wake();
    }

    /// 状态机迁移 + 投递事件。
    fn state_signal(&mut self, signal: StateSignal, detail: Option<String>) {
        let next = self.state.transition(signal);
        self.state = next;
        self.emit(WorkerEvent::State {
            state: next,
            detail,
        });
    }

    fn wake(&self) {
        if let Some(wake) = &self.config.wake {
            wake();
        }
    }

    // ------------------------------------------------------------------
    // 内核事件泵
    // ------------------------------------------------------------------

    /// 排空内核事件：UI 渲染子集转发、结构/连接/认证事件本地消费、动态刷新。
    fn pump_core_events(&mut self) {
        let test_reconcile_error = self.take_test_reconcile_error();
        let (events, apply_error, reconcile_error) = {
            let Some(core) = self.core.as_mut() else {
                return;
            };
            let apply_error = core
                .apply_pending_sync_events()
                .err()
                .map(|error| format!("应用同步事件失败：{error}"));
            // D-BF10：apply 之后、poll 之前做本地缺口对账（`if_due` 内部 30s 节流、仅在线；
            // 不触发网络）。对账合成的 `BackfillNeeded` 留在 core 事件队列，与同步事件**同一批**
            // 由 `poll_events` 取出 → 下面统一收集 → `process_backfill_requests`。即使本批没有
            // 任何同步事件也不能提前 return（故对账必须放在 `events.is_empty()` 判断之前）。
            let reconcile_error = match test_reconcile_error {
                Some(error) => Some(error),
                None => core.reconcile_backfill_gaps_if_due().err(),
            };
            (
                core.poll_events(MAX_EVENTS_PER_FRAME),
                apply_error,
                reconcile_error,
            )
        };
        if let Some(text) = apply_error {
            self.emit(WorkerEvent::Notice(text));
        }
        if let Some(error) = reconcile_error {
            self.emit(WorkerEvent::Notice(format!("本地缺口对账失败：{error}")));
        }
        if events.is_empty() {
            return;
        }
        let mut forward = Vec::new();
        let mut conversations_changed = false;
        let mut moments_changed = false;
        let mut refresh = false;
        // `BackfillNeeded` 只收集不在此循环内调用（不阻塞/不重入）；循环结束后统一补拉。
        let mut backfill_requests: Vec<BackfillRequest> = Vec::new();
        for event in events {
            match event {
                Event::MessageAppended { .. } | Event::MessageUpdated { .. } => {
                    conversations_changed = true;
                    forward.push(event);
                }
                Event::ReadUpdated { .. } | Event::TypingChanged { .. } => forward.push(event),
                Event::DeviceRequest { .. } => {
                    // M4 §4.1/§4.2：created/resolved 全字段透传给 UI（弹窗/托盘/Pod系统会话）；
                    // 登出瞬间残留的旧事件（`logged_in == false`）不转发。事件本身无 deviceName。
                    if self.logged_in {
                        forward.push(event);
                    }
                }
                Event::ConversationsChanged { .. } => conversations_changed = true,
                Event::MomentCreated { .. }
                | Event::MomentUpdated { .. }
                | Event::MomentDeleted { .. } => moments_changed = true,
                Event::ConnectionChanged { phase, .. } => {
                    self.on_connection_phase(phase);
                }
                Event::SyncStateChanged { rev, .. } => {
                    if self.logged_in {
                        self.state_signal(
                            StateSignal::SyncSucceeded,
                            Some(format!("在线（rev {rev}）")),
                        );
                    }
                    refresh = true;
                }
                Event::SessionStateChanged { state, .. } => self.on_session_state(state),
                Event::AuthRequired { reason } => self.on_auth_required(reason),
                Event::Closed { reason, .. } => {
                    self.state_signal(
                        StateSignal::Disconnected,
                        Some(format!("连接已断开（{reason}）")),
                    );
                }
                Event::Error { scope, message } => {
                    self.emit(WorkerEvent::Notice(format!("{scope}: {message}")));
                }
                Event::BackfillNeeded(request) => {
                    // 消息缺口：收集后经 `Core::backfill_conversation` 续补（见 `worker::backfill`）。
                    // 不在此处弹 Notice（成功静默；失败在补拉结束统一提示）；不递归 pump——
                    // 补回消息的 MessageAppended/Updated 由下一轮 `pump_core_events` 消费。
                    backfill_requests.push(request);
                }
                Event::SessionStarted { .. } | Event::Shutdown | Event::QueryResult { .. } => {}
            }
        }
        if !forward.is_empty() {
            self.emit(WorkerEvent::Core(forward));
        }
        if conversations_changed {
            self.send_conversations_snapshot();
        }
        if moments_changed {
            self.broadcast_moments(None, false);
        }
        if refresh && self.logged_in {
            self.pending_refresh = true;
        }
        // 4) 消息缺口补拉：事件循环结束后统一处理（每缺口续调/重试状态机见 `worker::backfill`）。
        //    不递归 pump；主循环下一轮（`recv_timeout(tick)` 后）会把补回消息的事件送入既有
        //    `MessageAppended/Updated` 转发与会话快照刷新。
        if !backfill_requests.is_empty() {
            self.process_backfill_requests(&backfill_requests);
        }
    }

    /// 测试缝：取出一次注入的对账错误（仅 `cfg(test)` 可注入；生产恒为 `None`）。
    #[cfg(test)]
    fn take_test_reconcile_error(&mut self) -> Option<CoreError> {
        self.test_reconcile_error.take()
    }

    /// 测试缝的生产替身：无注入错误。
    #[cfg(not(test))]
    fn take_test_reconcile_error(&mut self) -> Option<CoreError> {
        None
    }

    /// `ConnectionChanged` → 状态机（在线时同时排队一次结构刷新）。
    fn on_connection_phase(&mut self, phase: SyncPhase) {
        let detail = sync_phase_label(phase);
        self.state_signal(StateSignal::ConnectionPhase(phase), Some(detail));
        if phase.is_online() {
            self.pending_refresh = true;
        }
    }

    /// `SessionStateChanged` → 只在「已认证 → 未认证」迁移时判定登录失效。
    fn on_session_state(&mut self, state: SessionState) {
        let previous = self.session_state;
        self.session_state = Some(state);
        if state == SessionState::LoggedOut
            && previous == Some(SessionState::Authenticated)
            && self.logged_in
        {
            self.logged_in = false;
            self.stop_sse();
            self.emit(WorkerEvent::LoggedOut {
                reason: Some("登录状态失效：token 已清（请重新登录）".to_owned()),
            });
            self.state_signal(
                StateSignal::LoggedOut,
                Some(ConnState::Idle.label().to_owned()),
            );
        }
    }

    /// `AuthRequired`（401/致命 closed）→ 回登录页（token 已由内核清除）。
    fn on_auth_required(&mut self, reason: AuthRequiredReason) {
        self.logged_in = false;
        self.session_state = Some(SessionState::LoggedOut);
        self.stop_sse();
        self.emit(WorkerEvent::LoggedOut {
            reason: Some(format!("登录状态失效：{reason}（请重新登录）")),
        });
        self.state_signal(StateSignal::LoggedOut, Some(format!("离线（{reason}）")));
    }
}
