//! eframe 应用与外壳布局（U1 · `desktop/01` §2/§4.1）+ P2-C 异步数据接线 + P2-F 平台接线。
//!
//! 三段式布局（`desktop/01` §4.1）：顶栏 → 左侧一级导航 → 列表面板 → 详情区 → 状态条。
//!
//! # 数据通道（P2-C：UI 线程只发命令、收事件）
//!
//! UI 线程**不再持有 `Core`**，所有网络/同步/本地库操作都在 [`crate::worker`] 的后台线程：
//!
//! - **命令**（[`UiCommand`]）：登录/登出/结构刷新/装载消息/发送/重试/已读/动态读写/重开内核；
//! - **事件**（[`WorkerEvent`]）：`State`（状态机）、`Authenticated`/`AuthFailed`/`LoggedOut`、
//!   `Synced`/`SyncFailed`、`Conversations`/`Messages` 快照、`Core`（消息/已读子集）、
//!   `SendSettled`/`RetrySettled`/`ReadReported`、`Moments`、`Notice`、`CoreReady`/
//!   `CoreUnavailable`、`Stopped`；
//! - **每帧**：[`PodApp::pump_worker_events`] 用 `try_recv` 非阻塞排空（上限
//!   [`worker::MAX_EVENTS_PER_FRAME`]），worker 发事件后通过注入的唤醒回调立即触发重绘；
//! - **登录流**：`/info` 协议闸门 → `configure_server` → register/login → 启动 SSE → 首次
//!   结构同步全部在 worker 内完成；UI 只把登录表单变成 [`LoginRequest`] 入队，按钮进入
//!   loading（可取消 / 10s 超时）；
//! - **发送**：UI 生成 `clientMsgId` 入队；worker 乐观落库（`MessageAppended` 立即回 UI）后
//!   在后台结算/标记失败；失败可点「重试失败消息」复用同幂等键；
//! - **动态**：读写仍只落本地 SQLite，但 Core 归 worker 所有，故经命令/快照异步完成；
//! - **`--demo`/`--perf-demo`**：进程内同步演示，不受异步路径影响。
//!
//! # 设备密钥与自动登录（1.0.0 收尾 · task-91；账号 v2 · task-102）
//!
//! - 设备私钥由 worker 通过 Windows DPAPI 加密保存（`%LOCALAPPDATA%\Pod\rust\keys\<account>.bin`），
//!   `settings.json` v2 的 `session` 记录账号/设备/服务器/昵称（**不含 token/私钥/username**）；
//! - 启动时若有 `session` → [`PodApp::start_auto_login`] 入队 `UiCommand::AutoLogin`，
//!   登录页显示「正在自动登录…」（可取消）；成功进主界面，失败/跳过回登录页并提示原因；
//! - 登录/注册/找回成功 → 保存会话记录；登出 → 清会话记录（设备密钥保留，core/03 §5.3）；
//!   设置页「忘记本机密钥」→ 删除 DPAPI 文件 + 清会话记录（下次需重新注册）；
//! - DPAPI 不可用（服务账户/受限环境）→ worker 降级内存 KeyStore 并提示
//!   「本次登录不会持久化」；关窗/退出**不删除**设备密钥。
//!
//! # 账号 v2（S4；task-102）
//!
//! - 账号只有 `accountId`（13 字符 Crockford base32）+ `nickname`：注册/登录表单**没有 username**，
//!   登录是设备密钥挑战签名（`Core::login()` 无参）；
//! - 注册/找回成功 → worker 在 `Authenticated.recovery_code` 带回**一次性找回码**，本模块弹
//!   [`RecoveryCodeModal`]：必须点「我已保存」才关闭，关闭后**不保留明文**（不落盘/不写日志）；
//! - 登录页「找回账号」→ [`RecoverForm`] → `UiCommand::Recover`（只调 core 明确 API，不复制找回逻辑）；
//! - core 的 register 守卫（本机已绑定账号 → `NotReady`，不发网络）→
//!   [`WorkerEvent::RegisterBlocked`]：登录页展示原因并引导「设置 → 账号与设备 → 清空本机数据」；
//! - **[`PodApp::confirm_clear_local_data`]**：6 位随机数字二次确认 → 停 worker →
//!   [`crate::platform::wipe::clear_local_data`]（删 `data_dir` + DPAPI 密钥）→ 清 `session` → 回登录页。
//!   删除逻辑集中在平台/存储层，本模块只做顺序与 UI 状态。
//!
//! # 平台接线（P2-F：托盘/单实例/窗口状态/通知/深链）
//!
//! 平台能力全部在 [`crate::platform`]（不依赖 `pod-core`），UI 线程每帧帧首
//! [`PodApp::pump_platform_events`] 排空 [`platform::PlatformEvent`]（托盘点击/菜单、第二实例
//! argv、通知点击），与 core `Event` 分开命名空间（`desktop/01` §7.6）：
//!
//! - `ToggleWindow`/`ShowWindow`/`HideWindow` → `egui::ViewportCommand`（显示/隐藏/置前）；
//! - `Quit` → 有序退出：停 worker → 存窗口状态 → 关窗（`desktop/01` §2.8）；
//! - `SecondInstance{argv}` → 还原置前 + [`platform::deep_link`] 解析 `pod://chat|c(onversation)/<c{n}>`；
//! - `ToastActivated{conversation_id}` → 登录后打开会话，未登录挂 `pending_route`（§3.4/§6.5）；
//! - 关窗按钮默认隐藏到托盘（保留 SSE 收消息），托盘不可用时降级「关窗即退出」（§2.4/§2.8）；
//! - 窗口位置/尺寸/最大化每帧跟踪，退出/关窗/隐藏时写 `%APPDATA%\Pod\rust\window.json`，
//!   首帧做多显示器边界保护（恢复的位置对应已断开显示器时移回主显示器，§2.3）；
//! - 新消息/设备请求通知：host 只传 flags/可见性/当前会话与 raw_title/muted/is_group；资格、去重、
//!   1s·3每秒节流、120 scalar 文案全部由 core `NotificationGate` 产出（H2）。A2：activeId 仅在
//!   Shell+会话 Tab 传当前会话，Settings/其他 Tab 不抑制；失败只记 `[platform]` 日志不崩 UI。
//!
//! # 线程与退出
//!
//! worker 线程持有 `Core` + tokio current-thread runtime + SSE 常驻 runtime；UI 线程零阻塞。
//! [`PodApp`] 的 `Drop` 调用 [`WorkerHandle::shutdown`]（置退出标志 + 2s join 上限）并补一次
//! 窗口状态落盘；单实例锁与托盘随字段 drop 释放（§2.8 顺序：停 worker → 存状态 → 移托盘 → 释放锁）。

//! # 模块布局
//!
//! `app` 目录按职责拆分（纯结构拆分，行为/文案不变；本文件只保留应用状态与装配）：
//!
//! - `state.rs`：启动选项、登录/找回表单、找回码/清空数据弹窗状态、浮层栈、通知 host 投影等
//!   纯状态类型与纯函数件（不依赖 eframe 帧）；
//! - `actions.rs`：命令入队与业务动作（登录/注销、会话/消息、动态、导航、按键动作分发）；
//! - `settings_actions.rs`：设置页动作（字号/主题/通知/自动登录/关窗行为、目录/缓存/复制）；
//! - `dialogs.rs`：危险操作二次确认与弹窗状态（找回码/清空本机数据/清空缓存/忘记密钥/
//!   新建·编辑 Agent）与浮层 Esc 关闭策略；
//! - `platform_events.rs`：托盘/单实例/窗口状态/原生通知/深链与 pending route；
//! - `worker_events.rs`：后台 worker 事件泵与快照应用；
//! - `shell.rs`：三段式外壳绘制（顶栏/状态条/列表面板/详情区）与附件查看器；
//! - `support.rs`：宿主辅助（HTTP 设置、数据目录、墙钟、缓存统计、资源管理器）；
//! - `tests/`：原内联单测按主题拆分（数量与语义不变）。

mod actions;
mod attachment_actions;
mod attachment_cleanup;
mod dialogs;
mod group_actions;
mod platform_events;
mod pod_system_actions;
mod profile_actions;
mod settings_actions;
mod shell;
mod state;
mod support;
#[cfg(test)]
mod tests;
mod worker_event_reducer;
mod worker_events;

use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::AtomicU64;
use std::time::Duration;

use eframe::egui::{self, Margin, RichText};

use pod_core::db::{MessageRow, MessageState};
use pod_core::moments::{MAX_MOMENT_TEXT_CHARS, Moment};
use pod_core::runtime::{
    AgentSummary, Event, NotificationAction, NotificationContent, NotificationConversation,
    NotificationGate, NotificationHost, NotificationInput, NotificationMessage,
};

use crate::attachments;
use crate::demo::{self, Conversation, ConversationId, ConversationKind, DeliveryState};
use crate::history::{self, HistoryPager};
use crate::input;
use crate::platform::{
    self, MonitorRect, PlatformEvent, PlatformEventSink, PlatformEvents, Primary, Toast,
    ToastError, WakeWatch, WindowState,
};
use crate::pod_system;
use crate::route::{NavSection, Screen};
use crate::session::{self, SessionRecord};
use crate::theme::{self, ThemeTokens};
use crate::ui::{
    chat, contacts, conversations, dialog, group, list, login, moments, nav, placeholders, profile,
    settings,
};
use crate::ui_prefs::{self, CloseBehavior, SettingsOutcome, UiSettings};
use crate::view;
use crate::worker::{
    self, AuthInfo, ConnState, ConversationSnapshot, ServerInfo, UiCommand, WorkerConfig,
    WorkerEvent, WorkerHandle,
};
use crate::{error, info, warn};

#[cfg(windows)]
use crate::platform::Tray;

pub use self::state::{
    AppOptions, AttachmentCleanupDialog, AttachmentCleanupPhase, AttachmentCleanupScope,
    ClearChatConfirm, ClearLocalDataDialog, DEFAULT_SERVER_URL, DEVICE_NAME_MAX_CHARS,
    DeviceRenameDialog, EnrollmentWait, HTTP_TIMEOUT_SECONDS, LOCAL_ACCOUNT_ID, LOCAL_DEVICE_ID,
    LoginMode, PRODUCT_VERSION, RecoveryCodeModal, RecoveryCodeSource,
    attachment_cleanup_usage_line, device_name_display, format_recovery_code,
};
use self::state::{
    AutoLoginStatus, CoreMeta, LoginForm, MomentEdit, NOTIFY_TEST_SECONDS, RecoverForm,
    TRAY_DIAG_SECONDS, smoke_exit_after_env,
};
pub use self::support::wall_now_ms;

/// 应用状态（UI 侧；权威状态在 worker/`pod-core` 内）。
pub struct PodApp {
    pub screen: Screen,
    pub nav: NavSection,
    pub selected: Option<ConversationId>,
    pub conversations: Vec<Conversation>,
    /// 联系人页群聊栏：所有活跃 group（含本机隐藏），独立于可见会话列表。
    pub contact_groups: Vec<worker::ContactGroupSnapshot>,
    pub draft: String,
    /// 状态条上的一次性提示：(文案, 过期时间)
    pub notice: Option<(String, f64)>,
    pub theme: ThemeTokens,
    /// 统一按键动作层键位表（1.1：`input::KeyMap`，默认绑定；后续 settings v4 自定义键位）。
    ///
    /// 分发入口见 [`PodApp::dispatch_input_actions`]：所有键盘动作只在这里消费，控件不再散判按键。
    pub keymap: input::KeyMap,
    /// 中文字体来源说明（设置页「外观」展示）
    pub login: LoginForm,
    /// D-01：本次认证请求提交时的服务器快照（成功后写会话记录只用它，不读事件到达时可编辑的 `login.server`）。
    pending_auth_server: Option<String>,
    /// 新设备入网「等待老设备批准」状态（`Some` = 登录页用等待面板替换登录表单；M2）。
    pub enrollment_wait: Option<EnrollmentWait>,
    /// 一次性找回码模态（注册/找回成功；必须确认；确认后立即丢弃明文）。
    pub recovery_modal: Option<RecoveryCodeModal>,
    /// 清空本机数据确认态（6 位随机数字；`None` = 未请求）。
    pub clear_local_data: Option<ClearLocalDataDialog>,
    /// 注册被 core 本地绑定守卫拒绝（`NotReady`）的引导文案（登录页错误条）。
    pub register_blocked: Option<String>,
    /// 旧演示模式（`--demo`/`--perf-demo`）。
    pub demo_mode: bool,
    /// 动态内联编辑态。
    pub moment_edit: Option<MomentEdit>,
    // ------------------------------------------------------------------
    // P2-1 长列表虚拟化（U2）
    // ------------------------------------------------------------------
    /// 聊天消息虚拟列表状态（`HeightIndex` + 行高缓存 + 锚点/贴底 + 分页窗口）。
    pub chat_list: list::ChatListState,
    /// 聊天历史前插分页协调（真实模式：`beforeSeq` 去重 + 页合并；演示模式不参与）。
    pub history: HistoryPager,
    /// H5 引用：当前会话选中的引用目标（输入区预览/发送用；切换/清空/登出清）。
    pub quote_target: Option<crate::quote::QuoteTarget>,
    /// H5 引用：窗口外 jump 的临时只读视图（`None`=主窗口）。
    pub quote_jump: Option<crate::quote::QuoteJump>,
    /// H5 引用：host-only 原文缓存（jump 返回的 target；不落库/不进协议）。
    pub quote_cache: std::collections::HashMap<crate::quote::QuoteCacheKey, crate::demo::Message>,
    /// H5：本地 jump/普通 jump 目标高亮（目标 seq + 过期时间；短时约 2s）。
    pub highlight_message_seq: Option<i64>,
    pub highlight_until: f64,
    /// H5：pin/mute 命令在途（当前会话菜单禁用；Conversations/Notice 收敛）。
    pub preference_in_flight: bool,
    /// 全屏图片查看器状态（`desktop/03` §6.2：缩放/Esc/×；`None` = 关闭）。
    pub viewer: Option<attachments::ViewerState>,
    /// 文本附件预览阅读器（`None` = 关闭；`.txt/.md/.markdown`）。
    pub reader: Option<crate::ui::reader::ReaderState>,
    /// 是否性能演示模式（10,000 条合成会话；状态条展示用）。
    pub perf_demo: bool,
    // ------------------------------------------------------------------
    // 后台 worker（P2-C）
    // ------------------------------------------------------------------
    /// 后台 worker 句柄（`None` = 启动失败/已停止；`core_error` 含原因）。
    pub worker: Option<WorkerHandle>,
    /// 重绘唤醒（worker 线程调用 `request_repaint`，避免固定帧率轮询）。
    egui_ctx: egui::Context,
    /// 本地内核是否就绪（worker 已打开 `Core`；动态页/设置页据此显示）。
    pub core_available: bool,
    /// 本地内核启动/致命错误（动态页错误条；可重试）。
    pub core_error: Option<String>,
    /// 本地数据目录（`POD_DATA_DIR` / `%LOCALAPPDATA%\Pod\data` / `./pod-data`）。
    pub data_dir: PathBuf,
    /// 设备密钥持久化可用性（worker `KeyStorage` 事件；`None` = 尚未登录/未探测）。
    ///
    /// `Some(false)` = 本次登录不会持久化（DPAPI 不可用），登录页/设置页据此提示。
    pub key_persistent: Option<bool>,
    /// 设备密钥持久化状态说明（设置页「账号与设备」展示；不含密钥内容）。
    pub key_detail: String,
    /// 待确认「忘记本机密钥」（危险操作二次确认）。
    pub forget_key_pending: bool,
    /// 启动自动登录状态（`Some` = 正在自动登录；登录页显示可取消状态）。
    pub auto_login: Option<AutoLoginStatus>,
    /// 本次进程是否已尝试过自动登录（重试打开内核时不重复尝试）。
    auto_login_attempted: bool,
    // ------------------------------------------------------------------
    // 本地动态（1.0.0；读写经 worker 命令 + 快照异步完成）
    // ------------------------------------------------------------------
    /// 当前动态列表页（倒序；由 worker 快照推送）。
    pub moments: Vec<Moment>,
    /// 是否还有更早动态（下一页游标由 worker 给出）。
    pub moments_has_more: bool,
    /// 下一页游标串（不直接展示）。
    pub moments_cursor: Option<String>,
    /// D-05：动态「加载更早」在途 request id；防重复 cursor 页/过期分页回包。
    pub(super) moments_load_request: Option<u64>,
    /// 动态查询/命令错误（页内错误条；不阻塞其它页面）。
    pub moments_error: Option<String>,
    /// 新动态草稿。
    pub moment_draft: String,
    /// 待二次确认删除的动态 id。
    pub moment_delete_pending: Option<String>,
    /// 本地发布幂等序列（拼 `clientMomentId`；1.0.0 只做形态校验）。
    pub moment_client_seq: u64,
    // ------------------------------------------------------------------
    // 登录/连接（UI 镜像；权威在 worker 状态机）
    // ------------------------------------------------------------------
    /// 登录后的账号/设备快照。
    pub auth: Option<AuthInfo>,
    /// `/info` 摘要（协议闸门通过后展示；失败为 `None`）。
    pub server_info: Option<ServerInfo>,
    /// 会话视图 id → 宿主元数据（协议 id/高水位）。
    pub core_meta: HashMap<ConversationId, CoreMeta>,
    /// 连接/登录状态机（顶栏/状态条/按钮 loading）。
    pub conn_state: ConnState,
    /// 登录/注册进行中（UI 置灰 + 可取消）。
    pub busy: bool,
    /// 已请求取消登录（按钮显示「取消中…」，等 worker 回 `AuthFailed`）。
    pub login_cancelling: bool,
    /// 登录/注册错误（登录页错误条）。
    pub login_error: Option<String>,
    /// 连接状态文案（顶栏/状态条/设置页）。
    pub connection: String,
    /// 是否在线（同步阶段 `catching_up`/`online`）。
    pub connected: bool,
    /// 上次结构同步尝试时间（`ui.input.time` 秒；节流兜底轮询）。
    pub last_sync_at: f64,
    /// 上次同步错误（避免每次失败都刷提示；成功后清空）。
    pub sync_error: Option<String>,
    /// 已上报的每会话已读 `seq`（防重复上报）。
    pub reported_read: HashMap<ConversationId, i64>,
    /// 发送幂等序列（拼 `clientMsgId`）。
    pub send_seq: u64,
    /// 本次运行累计发送成功条数（状态条展示）。
    pub send_count: u32,
    /// 在途发送条数（发送按钮 loading；`SendSettled` 递减）。
    pub send_in_flight: u32,
    /// 聊天附件待发区快照（worker `AttachmentUploads` 整体替换；按会话过滤）。
    pub attachment_uploads: crate::attachment_send::AttachmentUploadState,
    /// 设置→文件与缓存→服务器附件：清理弹窗状态（仅内存；preview 不缓存持久化）。
    pub attachment_cleanup: Option<AttachmentCleanupDialog>,
    /// 异步多选文件选择器（`None` = 无等待中的对话框）。
    pub(super) attachment_picker: Option<attachment_actions::AttachmentPicker>,
    /// 剪贴板附件探测（Ctrl+V 触发；普通文本返回 None，不影响文本粘贴）。
    pub(super) attachment_clipboard_probe: Option<attachment_actions::AttachmentClipboardProbe>,
    /// 在途重试条数（重试按钮 loading；`RetrySettled` 递减）。
    pub retry_in_flight: u32,
    /// 当前帧时间（`ui.input.time` 秒；事件处理在无参上下文里也用它设置提示）。
    pub frame_time: f64,
    // ------------------------------------------------------------------
    // UI 偏好（settings.json v1；1.0.0 UI-A：字号/通知/关窗行为/主题预设）
    // ------------------------------------------------------------------
    /// 已生效的 UI 偏好（与 `settings.json` 同构；改动即时生效 + 原子写盘）。
    pub ui_settings: UiSettings,
    /// `settings.json` 路径（`%APPDATA%\Pod\rust\settings.json`；受限环境随 platform 回退）。
    pub settings_path: PathBuf,
    /// 启动时读取结果（设置页「关于」展示：已载入/缺失/坏文件回退）。
    pub settings_outcome: SettingsOutcome,
    /// 最近一次写盘错误（只读目录/磁盘满；内存设置继续生效）。
    pub settings_error: Option<String>,
    // ------------------------------------------------------------------
    // 联系人页（R1：自有 agent 列表；1.0.0 UI-A）
    // ------------------------------------------------------------------
    /// 自有 agent 列表（worker `GET /agents` 快照；空 = 未刷新/无 agent）。
    pub agents: Vec<AgentSummary>,
    /// agent 列表请求在途。
    pub agents_loading: bool,
    /// agent 列表错误（页内错误条 + 重试）。
    pub agents_error: Option<String>,
    /// 上次自动/手动刷新时间（`ui.input.time` 秒；避免每帧重复请求）。
    pub agents_requested_at: f64,
    /// 设置页「账号与设备」：设备列表（服务端权威快照）。
    pub trust_devices: Vec<pod_core::net::DeviceInfo>,
    /// 设置页「账号与设备」：待批准请求（`listDeviceRequests` 的 pending 快照）。
    pub trust_requests: Vec<pod_core::net::DeviceRequestStatus>,
    /// 信任状态是否正在刷新。
    pub trust_loading: bool,
    /// D-04：在途信任请求（全局 request id → 动作）；回执只清匹配 id 的在途项。
    pub(super) trust_inflight: HashMap<u64, TrustRequestKind>,
    /// 信任操作错误条。
    pub trust_error: Option<String>,
    /// 设置页「删除已吊销设备」的普通二次确认（待确认的 device_id；`None` = 未请求）。
    pub trust_purge_pending: Option<String>,
    /// 当前设备重命名弹窗（`None` = 关闭；仅当前设备可打开）。
    pub device_rename: Option<DeviceRenameDialog>,
    /// 登录成功后一次性「同步当前设备名到本地显示缓存」待办：下一次 `TrustState` 消费后清零；
    /// 普通/手动 trust 刷新不消费（避免覆盖用户本地手改的显示值）。
    pub device_name_sync_pending: bool,
    /// 已删除联系人的会话（保留历史；隐藏输入区 + 禁止发送，只读）。
    pub read_only_conversations: HashSet<ConversationId>,
    /// 「Pod系统」本地合成会话 / 新设备请求通知状态（仅本次进程内存；登出即清）。
    pub pod_system: pod_system::PodSystemState,
    /// 全局「新设备请求」弹窗（`None` = 关闭；不依赖当前页面，设置页外也可见）。
    pub device_request_popup: Option<pod_system::DeviceRequestPopup>,
    /// 弹窗/卡片上的「批准/拒绝」是否在途（区别于 `trust_loading` 的后台刷新加载：
    /// 刷新设备名不应把批准按钮置灰）。
    pub device_request_busy: bool,
    /// 「Pod系统」会话头像纹理（`assets/pod_system_avatar.png`，启动时解码一次）。
    pub pod_system_avatar: Option<egui::TextureHandle>,
    /// 附件异步下载缓存代次（与 `WorkerConfig.download_epoch` 共享；清缓存/登出/换服/清空
    /// 本机数据时 +1；worker 用它丢弃旧结果）。
    pub download_epoch: Arc<AtomicU64>,
    /// 「＋ 新建 Agent」弹窗状态（`None` = 关闭；1.0.0-rc2 客户端创建入口）。
    pub agent_create: Option<contacts::AgentCreateDialog>,
    /// 「编辑 Agent」弹窗状态（`None` = 关闭；1.0.0-rc3 行尾 ⚙ 改名/可见性入口）。
    pub agent_edit: Option<contacts::AgentEditDialog>,
    /// 用户资料页（设置页「用户资料」与联系人页「昵称（我）」共用；`None` = 未打开）。
    pub profile_page: Option<profile::ProfilePage>,
    /// 资料更新命令的 request_id（防过期回包覆盖新输入）。
    pub profile_update_request: Option<u64>,
    /// 头像裁剪弹窗（本人资料 / 自有 agent 编辑共用；不进纯 reducer 状态）。
    pub avatar_crop: Option<profile::AvatarCropDialog>,
    /// 「发起群聊」弹窗状态（会话列表入口；`None` = 关闭）。
    pub group_create: Option<group::GroupCreateDialog>,
    /// 群聊信息页状态（独立全屏子页；`None` = 未打开）。
    pub group_info_page: Option<group::GroupInfoPage>,
    /// 群聊解散的普通二次确认。
    pub group_dissolve_confirm: Option<group::GroupDissolveConfirm>,
    /// 群成员移除的普通 DangerConfirm（U-04；确认前不入队）。
    pub group_remove_confirm: Option<group::GroupRemoveMemberConfirm>,
    /// 待确认「清空本地缓存」（危险操作二次确认）。
    pub cache_clear_pending: bool,
    /// 待确认「清空聊天记录 / 清空所有聊天记录」（普通二次确认）。
    pub clear_chat_confirm: Option<ClearChatConfirm>,
    // ------------------------------------------------------------------
    // 平台接线（P2-F：托盘/单实例/窗口状态/通知/深链；见 `desktop/06-平台集成参考`）
    // ------------------------------------------------------------------
    /// 首实例守卫（`Option` 仅为在 `on_exit` 显式释放互斥量；正常生命周期一直 `Some`）。
    primary: Option<Arc<Primary>>,
    /// 单实例唤醒 watcher（每 250ms 消费第二实例投递；`stop` 后 join，先于释放实例锁）。
    wake_watch: Option<WakeWatch>,
    /// 平台事件接收端（托盘 handler/单实例 watcher/通知点击；每帧 `drain`）。
    platform_events: PlatformEvents,
    /// 平台事件投递器（托盘/单实例 watcher/通知点击线程共用；投递即 `request_repaint`）。
    platform_sink: PlatformEventSink,
    /// 托盘（`cfg(windows)`；`None` = 平台无托盘能力/创建失败 → 降级「关窗即退出」§2.4）。
    #[cfg(windows)]
    tray: Option<Tray>,
    /// 原生通知句柄（AUMID=`Pod.Desktop`；点击 → `PlatformEvent::ToastActivated` → pending route）。
    toast: Toast,
    /// 窗口状态（普通几何物理像素 + 保存 scale + 点尺寸 + maximized/fullscreen；§4.1）。
    window_state: WindowState,
    /// 设置页请求的窗口尺寸预设（下一帧带 winit 窗口时消费：居中 + 缩放 + 落盘）。
    pending_window_size_preset: Option<crate::layout::WindowSizePreset>,
    /// 恢复默认布局后下一次显示会话列表面板时清掉 egui 记住的旧 PanelState。
    reset_conversation_list_panel: bool,
    /// 会话列表宽度已热更新、待拖动结束写 settings.json（避免逐帧写盘）。
    conversation_list_width_dirty: bool,
    /// 当前帧窗口是否对用户可见（最小化/隐藏到托盘为 `false`；通知触发判定）。
    window_visible: bool,
    /// 是否已隐藏到托盘（`ViewportCommand::Visible(false)`；egui viewport 信息不反映该状态）。
    window_hidden: bool,
    /// 首帧恢复（物理像素定位 + 尺寸 clamp + 最大化/全屏）是否已执行（§4.1/§4.3）。
    window_restored: bool,
    /// 退出流程已开始（关窗事件不再拦截、平台事件停止处理）。
    quitting: bool,
    /// 挂起的深链/通知路由（协议会话 id `c{n}`；登录/会话快照到达后消费，§3.4/§6.5）。
    pending_route: Option<String>,
    /// 已为 pending route 触发过一次结构同步（避免重复刷新）。
    pending_route_sync: bool,
    /// H2 通知资格/去重/文案共享状态机（core NotificationGate；替代旧 ToastGate）。
    notification_gate: NotificationGate,
    /// 是否已进入 Online（首次同步完成）后才允许通知（避免登录首同步的历史消息刷屏）。
    notifications_ready: bool,
    /// 通知失败降级：下一帧请求任务栏闪烁（`RequestUserAttention`，Windows=FlashWindowEx）。
    attention_request: bool,
    /// 托盘 tooltip 缓存的未读汇总（变化才写，§5.5）。
    last_tooltip_unread: u32,
    /// 诊断：GUI 启动后到点自动走有序退出（`POD_SMOKE_EXIT_AFTER_MS` / `--notify-test` /
    /// `--tray-diag`；P2-G 冒烟统一出口）。
    auto_exit_after: Option<f64>,
    /// 静默启动（`--minimized`/`POD_MINIMIZED`）：0=未处理，1=已请求最小化，2=已隐藏到托盘。
    minimized_steps: u8,
}

/// D-04：信任域在途请求种类（用于 request-id 回执清理；不参与持久化）。
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) enum TrustRequestKind {
    Refresh,
    Approve(String),
    Reject(String),
    Revoke(String),
    Purge(String),
}

impl PodApp {
    /// eframe 启动回调：注入中文字体、展开主题 token、建平台组件（托盘/通知/单实例轮询）、
    /// 启动后台 worker，然后进入登录门禁。
    ///
    /// `primary` 是 `main.rs` 启动早期取得的单实例守卫（首实例持锁到进程退出，§2.5/§2.8）；
    /// `initial_route` 是本进程命令行自带的深链（协议注册启动：`pod-app-win.exe "pod://chat/c1"`），
    /// 与第二实例转交的 argv 统一走 pending route（§2.5/§6.4）。
    pub fn new(
        cc: &eframe::CreationContext<'_>,
        options: AppOptions,
        primary: platform::Primary,
        initial_route: Option<platform::deep_link::DeepLink>,
    ) -> Self {
        let _font_note = theme::install_cjk_font(&cc.egui_ctx);
        // UI 偏好（`settings.json` v1）：字号在主题展开**之前**读取，保证首帧即是用户字号；
        // 坏文件/未知版本回退默认并备份（不阻断启动，`desktop/10` §4.3）。
        let settings_path = ui_prefs::settings_path_in(&platform::app_state_dir());
        let (ui_settings, settings_outcome) = ui_prefs::load_from(&settings_path);
        // 会话记录（settings.json v2）：启动自动登录 + 登录表单回填的来源；不含 token/私钥。
        let saved_session = ui_settings.session.clone();
        info!(
            "app",
            "UI 偏好：{}（{}，font_scale={}，notifications={}，close_behavior={}，preset={}，session={}）",
            settings_outcome.note(),
            settings_path.display(),
            ui_settings.font_scale,
            ui_settings.notifications,
            ui_settings.close_behavior.key(),
            ui_settings.theme_preset,
            saved_session.as_ref().map_or_else(
                || "无（不自动登录）".to_owned(),
                |session| format!(
                    "account={} server={}",
                    session.account_id, session.server_url
                )
            )
        );
        let theme = ThemeTokens::with_font_scale(ui_settings.font_scale);
        theme.apply(&cc.egui_ctx);

        let conversations = if options.demo_mode {
            if options.perf_demo {
                demo::conversations_with_perf_demo()
            } else {
                demo::conversations()
            }
        } else {
            Vec::new()
        };

        // 平台通道：sink 内建 `request_repaint` 唤醒（托盘 handler/单实例 watcher/通知点击线程
        // 在「无帧」时也能立刻唤醒 UI，`desktop/06-平台集成参考` §2.2/§3.3/§7.1）。
        let wake_ctx = cc.egui_ctx.clone();
        let (platform_sink, platform_events) =
            platform::event_channel(move || wake_ctx.request_repaint());
        // 托盘必须在已有 winit 消息泵的 UI 线程创建（tray-icon 平台限制，§2.4）。
        #[cfg(windows)]
        let tray = platform_events::create_tray(&platform_sink);
        // 通知：构造时注册 HKCU AUMID（失败降级，见平台模块日志；§5.3）。
        let toast = Toast::new(Arc::clone(&platform_sink));
        // P2-G `--notify-test`：弹一条测试通知（标题 Pod、正文说明来源应为 Pod），4 秒有序退出。
        // 来源显示 PowerShell = AUMID 注册失败（受限/沙箱环境），现象与原因都会进日志。
        if options.notify_test {
            match toast.show(
                "Pod",
                "测试通知：如果你看到来源是 Pod（而不是 PowerShell），说明 AUMID / toast 正常。",
            ) {
                Ok(()) => info!(
                    "app",
                    "--notify-test：已弹出测试通知（标题 Pod；来源应显示 Pod）"
                ),
                Err(error) => warn!("app", "--notify-test：测试通知发送失败：{error}"),
            }
        }
        // 单实例 watcher：第二实例投递后无需 UI 帧也能唤醒（§3.3）。
        let primary = Arc::new(primary);
        let wake_watch = Some(primary.start_watch(Arc::clone(&platform_sink)));
        // P2-G `--tray-diag`：一行诊断（托盘/单实例/日志/状态目录/唤醒目录），4 秒有序退出。
        if options.tray_diag {
            #[cfg(windows)]
            let tray_state = if tray.is_some() {
                "created"
            } else {
                "unavailable"
            };
            #[cfg(not(windows))]
            let tray_state = "unsupported";
            let log_path = crate::logging::log_path().map_or_else(
                || "（无：仅 stderr）".to_owned(),
                |path| path.display().to_string(),
            );
            info!(
                "tray-diag",
                "tray={tray_state} instance=primary lock={} watcher={} log={log_path} state_dir={} wakeup_dir={} window_state={}",
                primary.has_lock(),
                wake_watch.as_ref().is_some_and(WakeWatch::is_running),
                platform::app_state_dir().display(),
                primary.wakeup_dir().display(),
                platform::window_state_path().display()
            );
        }
        let window_state = WindowState::load_default();
        // 诊断自动退出：环境变量冒烟 / `--notify-test` / `--tray-diag`（统一走有序退出）。
        let auto_exit_after = smoke_exit_after_env()
            .or(options.notify_test.then_some(NOTIFY_TEST_SECONDS))
            .or(options.tray_diag.then_some(TRAY_DIAG_SECONDS));
        // 隐藏/最小化后没有逐帧渲染，用一次性定时唤醒触发有序退出（§2.6）。
        if let Some(exit_after) = auto_exit_after {
            let wake = cc.egui_ctx.clone();
            let spawned = std::thread::Builder::new()
                .name("pod-auto-exit".to_owned())
                .spawn(move || {
                    std::thread::sleep(Duration::from_secs_f64(exit_after + 0.05));
                    crate::info!("app", "自动退出定时唤醒（{exit_after:.2}s）");
                    wake.request_repaint();
                });
            if let Err(error) = spawned {
                error!(
                    "app",
                    "自动退出定时唤醒线程创建失败（只影响自动化冒烟）：{error}"
                );
            }
        }
        // 本进程命令行深链 → pending route（与第二实例唤醒/通知点击同一消费路径）。
        let pending_route = initial_route.map(|link| match link {
            platform::deep_link::DeepLink::Chat { conversation_id } => conversation_id,
        });

        // M4：启动时解码一次「Pod系统」头像（内嵌 assets/pod_system_avatar.png；失败则回退
        // 圆形文字头像，不影响启动）；附件缓存代次与 worker 共享。
        let pod_system_avatar = crate::ui::pod_system::load_avatar_texture(&cc.egui_ctx);
        let download_epoch = Arc::new(AtomicU64::new(0));

        let mut app = Self {
            // 登录门禁（`desktop/01` §2.7 启动序列第 5 步：无可用 token → 登录页）。
            screen: Screen::Login,
            nav: NavSection::Conversations,
            selected: if options.demo_mode {
                conversations.first().map(|c| c.id)
            } else {
                None
            },
            conversations,
            contact_groups: Vec::new(),
            draft: String::new(),
            notice: None,
            theme,
            keymap: input::KeyMap::default(),
            login: LoginForm {
                server: saved_session.as_ref().map_or_else(
                    || DEFAULT_SERVER_URL.to_owned(),
                    |session| session.server_url.clone(),
                ),
                account_id: saved_session
                    .as_ref()
                    .map_or_else(String::new, |session| session.account_id.clone()),
                password: String::new(),
                nickname: saved_session
                    .as_ref()
                    .map_or_else(String::new, |session| session.nickname.clone()),
                invite_code: String::new(),
                mode: LoginMode::Login,
                recover: RecoverForm::default(),
            },
            pending_auth_server: None,
            enrollment_wait: None,
            recovery_modal: None,
            clear_local_data: None,
            register_blocked: None,
            demo_mode: options.demo_mode,
            moment_edit: None,
            chat_list: list::ChatListState::new(options.perf_demo),
            history: HistoryPager::new(),
            quote_target: None,
            quote_jump: None,
            quote_cache: std::collections::HashMap::new(),
            highlight_message_seq: None,
            highlight_until: 0.0,
            preference_in_flight: false,
            perf_demo: options.perf_demo,
            viewer: None,
            reader: None,
            worker: None,
            egui_ctx: cc.egui_ctx.clone(),
            core_available: false,
            core_error: None,
            data_dir: support::local_data_dir(),
            key_persistent: None,
            key_detail: String::new(),
            forget_key_pending: false,
            auto_login: None,
            auto_login_attempted: false,
            moments: Vec::new(),
            moments_has_more: false,
            moments_cursor: None,
            moments_load_request: None,
            moments_error: None,
            moment_draft: String::new(),
            moment_delete_pending: None,
            moment_client_seq: 0,
            auth: None,
            server_info: None,
            core_meta: HashMap::new(),
            conn_state: ConnState::Idle,
            busy: false,
            login_cancelling: false,
            login_error: None,
            connection: "未连接".to_owned(),
            connected: false,
            last_sync_at: 0.0,
            sync_error: None,
            reported_read: HashMap::new(),
            send_seq: 0,
            send_count: 0,
            send_in_flight: 0,
            attachment_uploads: Default::default(),
            attachment_cleanup: None,
            attachment_picker: None,
            attachment_clipboard_probe: None,
            retry_in_flight: 0,
            frame_time: 0.0,
            ui_settings,
            settings_path,
            settings_outcome,
            settings_error: None,
            agents: Vec::new(),
            agents_loading: false,
            trust_devices: Vec::new(),
            trust_requests: Vec::new(),
            trust_loading: false,
            trust_inflight: HashMap::new(),
            trust_error: None,
            trust_purge_pending: None,
            device_rename: None,
            device_name_sync_pending: false,
            read_only_conversations: HashSet::new(),
            pod_system: pod_system::PodSystemState::default(),
            device_request_popup: None,
            device_request_busy: false,
            pod_system_avatar,
            download_epoch,
            agents_error: None,
            agents_requested_at: 0.0,
            agent_create: None,
            agent_edit: None,
            profile_page: None,
            profile_update_request: None,
            avatar_crop: None,
            group_create: None,
            group_info_page: None,
            group_dissolve_confirm: None,
            group_remove_confirm: None,
            cache_clear_pending: false,
            clear_chat_confirm: None,
            primary: Some(primary),
            wake_watch,
            platform_events,
            platform_sink,
            #[cfg(windows)]
            tray,
            toast,
            window_state,
            pending_window_size_preset: None,
            reset_conversation_list_panel: false,
            conversation_list_width_dirty: false,
            // 首帧才会拿到真实 viewport 信息；静默启动时先按「不可见」记录（通知不打扰）。
            window_visible: !options.minimized,
            window_hidden: false,
            window_restored: false,
            quitting: false,
            pending_route,
            pending_route_sync: false,
            notification_gate: NotificationGate::default(),
            notifications_ready: false,
            attention_request: false,
            last_tooltip_unread: 0,
            auto_exit_after,
            minimized_steps: if options.minimized { 0 } else { 2 },
        };
        app.init_core();
        // 演示模式会话已在内存：启动参数深链可立即消费；真实模式要等登录 + 会话快照。
        app.consume_pending_route();
        app
    }

    /// 启动（或重试打开）后台 worker 与本地内核，并请求动态第一页。
    ///
    /// 失败不阻塞外壳：`core_error` 让动态页显示错误条 + 「重试」按钮。
    pub fn init_core(&mut self) {
        if let Some(worker) = &self.worker {
            // worker 还活着：让它重开内核（不入队新线程）。
            if let Err(error) = worker.command(UiCommand::RetryCore) {
                self.core_error = Some(format!("后台 worker 已退出：{error}"));
            } else {
                self.core_error = None;
            }
            return;
        }
        let ctx = self.egui_ctx.clone();
        let mut config = WorkerConfig::production(self.data_dir.clone());
        config.attachment_save_dir = self
            .ui_settings
            .download_dir
            .as_deref()
            .map(str::trim)
            .filter(|dir| !dir.is_empty())
            .map(PathBuf::from);
        let config = config
            .with_http(support::http_settings())
            .with_download_epoch(Arc::clone(&self.download_epoch))
            .with_wake(Arc::new(move || ctx.request_repaint()));
        match WorkerHandle::spawn(config) {
            Ok(worker) => {
                self.worker = Some(worker);
                self.core_error = None;
                self.refresh_moments();
                // 有 settings.json 会话记录时启动自动登录（worker 线程探测 DPAPI 后决策）。
                self.start_auto_login();
            }
            Err(error) => {
                self.core_error = Some(format!(
                    "后台 worker 启动失败（{}）：{error}",
                    self.data_dir.display()
                ));
            }
        }
    }

    /// 当前账号的设备密钥文件路径（DPAPI；设置页展示用；无账号时 `None`）。
    #[must_use]
    pub fn key_file_path(&self) -> Option<PathBuf> {
        let account = self
            .ui_settings
            .session
            .as_ref()
            .map(|session| session.account_id.clone())
            .or_else(|| self.auth.as_ref().map(|auth| auth.account_id.clone()))?;
        Some(crate::platform::dpapi::key_path(&account))
    }

    /// 本地内核是否可用（不可用时动态页只读/只显示错误）。
    #[must_use]
    pub fn core_ready(&self) -> bool {
        self.core_available
    }

    /// 当前是否已登录（默认模式的顶栏/状态条分支）。
    #[must_use]
    pub fn authenticated(&self) -> bool {
        self.auth.is_some()
    }
}

impl Drop for PodApp {
    fn drop(&mut self) {
        // 兜底（`on_exit` 正常路径已处理大部分）：停 worker → 存窗口状态 → 移除托盘 → 释放锁。
        // eframe 在异常退出/测试构造等路径不一定调 `on_exit`，这里保证幂等收尾。
        if let Some(mut worker) = self.worker.take() {
            let _ = worker.shutdown();
        }
        self.save_window_state();
        if let Some(mut watch) = self.wake_watch.take() {
            watch.stop();
        }
        // UI 偏好兜底落盘（正常路径每次修改已即时写；这里只保证退出时再 flush 一次）。
        self.persist_ui_settings();
        #[cfg(windows)]
        if let Some(mut tray) = self.tray.take() {
            tray.remove();
        }
        // Arc<Primary> drop → 命名互斥量释放（§2.8 最后一步）。
        self.primary = None;
    }
}

impl eframe::App for PodApp {
    /// 窗口最小化/被完全遮挡时 eframe 不跑 egui 帧、只调 `logic`：平台/worker 事件仍需排空。
    /// 托盘 handler 与单实例 watcher 投递事件时会 `request_repaint` 唤醒本函数（§2.2/§3.3）。
    fn logic(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
        self.tick_platform(ctx);
    }

    fn ui(&mut self, ui: &mut egui::Ui, frame: &mut eframe::Frame) {
        let now = ui.input(|input| input.time);
        self.frame_time = now;

        // 设置页的窗口尺寸预设/恢复默认布局：本帧用当前窗口的显示器信息发出缩放/居中命令，
        // 并跳过旧几何回写（否则会立刻用旧尺寸覆盖 window_state）。
        if let Some(preset) = self.pending_window_size_preset.take() {
            self.apply_pending_window_size_preset(ui.ctx(), frame, preset);
        } else {
            // 每帧跟踪窗口几何（物理像素位置 + scale + 点尺寸；最大化/全屏只更新标志，§4.1）。
            self.track_geometry(ui.ctx(), frame);
        }
        // 首帧：尺寸 clamp + 物理像素定位 + 最大化/全屏（必须在窗口创建后，§4.1/§4.3）。
        if !self.window_restored {
            self.window_restored = true;
            self.restore_window_geometry(ui.ctx(), frame);
        }
        // 平台事件 + 可见性/托盘状态 + worker 事件（与 `logic` 共用；可能触发有序退出）。
        self.tick_platform(ui.ctx());
        if self.quitting {
            return;
        }
        // 附件纹理上传：只在帧首 drain（D-11），本帧绘制直接使用就绪纹理。
        attachments::install_textures(ui.ctx());

        // 一次性提示到期清理（无输入时也通过 request_repaint_after 触发重绘）。
        if self
            .notice
            .as_ref()
            .is_some_and(|(_, expires_at)| now > *expires_at)
        {
            self.notice = None;
        }
        if self.notice.is_some() {
            ui.ctx().request_repaint_after(Duration::from_millis(250));
        }
        // 等待老设备批准：已等待时长/有效期剩余每 0.5s 刷新一次（worker 轮询在后台进行，
        // 结果/终态由事件唤醒；这里只保证等待面板的计时文案不冻结）。
        if self.enrollment_wait.is_some() {
            ui.ctx().request_repaint_after(Duration::from_millis(500));
        }

        // 输入动作层（1.1）绘制前分发：弹窗上下文（Esc 关弹窗/查看器）优先、其次全局
        // （Alt+1..5）。必须在查看器/Modal 绘制前消费 Esc，保证「谁处理 Esc」唯一。
        if self.screen == Screen::Shell {
            self.dispatch_input_actions(ui.ctx(), input::DispatchPhase::BeforeUi);
        }

        // 查看器浮层先处理输入（缩放/背景关闭）；`Order::Foreground` 保证仍在所有页面之上，
        // 这样打开查看器时滚轮只缩放图片、不滚动背后的消息列表（D-12 内容区不建纵向滚动）。
        self.attachment_viewer(ui.ctx());

        match self.screen {
            Screen::Login => login::login_page(ui, self),
            Screen::Shell => self.shell(ui),
        }

        // 文本附件预览阅读器（全屏浮层；关闭即取消在途加载）。
        let close_reader = crate::ui::reader::reader_ui(ui.ctx(), &mut self.reader, &self.theme);
        if close_reader {
            self.close_reader();
        }

        // 浮层最后绘制（覆盖页面）：
        // - 一次性找回码模态：必须点「我已保存」（Esc/点遮罩无效，关闭即丢弃明文）；
        // - 清空本机数据确认：6 位随机数字二次确认（不可恢复）。
        crate::ui::recovery::recovery_code_modal(ui.ctx(), self);
        crate::ui::settings::clear_local_data_modal(ui.ctx(), self);
        // 「清理服务器附件」弹窗（preview loading → 选择范围 → 普通二次确认 → submitting/重试）。
        crate::ui::settings::attachment_cleanup_modal(ui.ctx(), self);
        // 「清空聊天记录 / 清空所有聊天记录」普通二次确认（仅本机消息/预览/未读）。
        crate::ui::chat::clear_chat_modal(ui.ctx(), self);
        // 群聊一期：发起群聊弹窗 + 解散群聊普通二次确认。
        crate::ui::group::group_create_modal(ui.ctx(), self);
        crate::ui::group::group_dissolve_modal(ui.ctx(), self);
        crate::ui::group::group_remove_member_modal(ui.ctx(), self);
        // 当前设备重命名弹窗（仅设置页入口，但全局绘制：切换页面/平台事件后仍可见，不被遮挡）。
        crate::ui::settings::rename_device_modal(ui.ctx(), self);
        // 头像裁剪弹窗（本人资料页 / 自有 agent 编辑共用；放在其它页面浮层之上、全局设备请求之下）。
        crate::ui::profile::avatar_crop_modal(ui.ctx(), self);
        // M4：新设备请求全局弹窗（不依赖当前页面；最后绘制 → 盖在页面/其它浮层之上）。
        crate::ui::pod_system::device_request_modal(ui.ctx(), self);

        // 输入动作层（1.1）绘制后分发：输入框上下文（Enter→SendMessage）。放在 TextEdit 之后，
        // 同帧输入的字符/Shift+Enter 换行/IME 组合态都已就绪（1.0.0-rc3 语义不变）。
        self.dispatch_input_actions(ui.ctx(), input::DispatchPhase::AfterUi);

        // 附件动作（图片查看/保存/失败重试在绘制期排队）绘制结束后统一转成 worker 命令。
        self.pump_attachment_actions();
    }

    /// `desktop/01` §2.8 退出收尾（`ViewportCommand::Close` 之后、app drop 之前调用）：
    /// 停 worker（flush）→ 存窗口状态 → 停 watcher → 释放实例锁 → 移除托盘图标。
    fn on_exit(&mut self, _gl: Option<&eframe::glow::Context>) {
        info!(
            "app",
            "on_exit 开始：停 worker → 存窗口状态 → 释放实例锁 → 移除托盘"
        );
        // H2：进程退出也是会话生命周期 Reset 边界（内存态自然丢弃；显式清一次便于诊断/测试）。
        self.notification_gate.reset();
        if let Some(mut worker) = self.worker.take() {
            let joined = worker.shutdown();
            info!("app", "on_exit：后台 worker 已停止（join 成功={joined}）");
        } else {
            info!("app", "on_exit：后台 worker 已不存在（quit 阶段已停）");
        }
        self.save_window_state();
        // UI 偏好退出前 flush（每次修改已即时写盘；这里只兜底）。
        self.persist_ui_settings();
        if let Some(mut watch) = self.wake_watch.take() {
            watch.stop();
            info!("app", "on_exit：单实例 watcher 已停止");
        }
        #[cfg(windows)]
        if let Some(mut tray) = self.tray.take() {
            tray.remove();
            info!("app", "on_exit：托盘图标已移除");
        }
        // 显式释放命名互斥量（Arc 计数归零）；必须在 watcher 停止之后。
        self.primary = None;
        info!("app", "on_exit 完成：单实例锁已释放");
    }

    fn clear_color(&self, _visuals: &egui::Visuals) -> [f32; 4] {
        self.theme.colors.bg.to_normalized_gamma_f32()
    }
}
