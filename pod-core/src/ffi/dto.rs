//! 跨边界 DTO：配置、启动自检、认证/设备/入网、会话/消息、联系人/动态与事件 v2
//! （Kotlin 生成 `data class` / `sealed class`；ffi-contract §4）。
//!
//! 设计约束（core/03 §6.2；android/05 §3.3/§5/§7.3；ffi-contract §4）：
//!
//! - **ID 一律 `String`**，时间一律 `i64` 毫秒，计数 `i64`/`u32`；不导出内部 newtype / `usize`；
//! - **可扩展的协议线上取值用 `String` 原样透传**（`state`/`kind`/`role`/`conversation_type`/
//!   `visibility`/`attach_state`），未知值不 panic；内核自有的封闭状态集用 `uniffi::Enum`
//!   （Kotlin `enum class`）；
//! - **事件带完整 `FfiMessage` / `FfiMoment`**（M2 定稿，ffi-contract D4/D19）：消息正文
//!   ≤4000 码点、附件仅元数据、mentions ≤32；单批上限 [`MAX_POLL_EVENTS`]；
//! - 命名：Rust `snake_case` → 生成 Kotlin `camelCase`；
//! - 错误变体字段不叫 `message`（见 `error.rs` 说明）。

/// 启动配置（`FfiCore.start` / `FfiCore.startWithStores` 的唯一入参；路径/服务端由宿主注入）。
///
/// 构造后可热更：`FfiCore.configureServer`；其余字段**重启生效**（core/01 §10）。
#[derive(Debug, Clone, PartialEq, Eq, uniffi::Record)]
pub struct FfiCoreConfig {
    /// 数据目录绝对路径（Android：`Context.filesDir` 根；内核在此建 `accounts/`、`cache/`）。
    pub data_dir: String,
    /// 服务端 base URL（如 `https://pod.example.com`；空串由 `startWithStores` 用占位
    /// `https://pod.invalid` 且不 configure；非空则 best-effort configure）。
    pub server_base_url: String,
    /// `tracing` 过滤表达式（subscriber 由宿主安装，内核不落日志文件）。`None` = 内核默认。
    pub log_filter: Option<String>,
    /// 工作线程数提示（`None` = 内核默认；Android 建议 2）。
    pub worker_threads: Option<u32>,
    /// 本地占位账号 id（未登录/首次启动用；`None` = 与桌面端一致的占位值）。
    pub account_id: Option<String>,
    /// 本地占位设备 id（`None` = 与桌面端一致的占位值）。
    pub device_id: Option<String>,
}

/// 启动自检信息（业务版本，不是 FFI 兼容开关；android/05 §4.5）。
#[derive(Debug, Clone, PartialEq, Eq, uniffi::Record)]
pub struct FfiAbiInfo {
    /// 内核 crate 版本（`pod-core` 的 `CARGO_PKG_VERSION`）。
    pub core_version: String,
    /// 协议版本（v4 = 4）。
    pub protocol_version: u32,
    /// 导出面版本（日志/诊断用；当前 19 = SessionEnhancements；版本历史见 export.rs 的 FFI_INTERFACE_VERSION 注释）。
    pub interface_version: u32,
}

/// 网络会话状态（内核自有的封闭两态；`Event::SessionStateChanged` 的负载）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, uniffi::Enum)]
pub enum FfiSessionState {
    /// 已认证（注册成功或挑战登录成功，token 在内存会话中）。
    Authenticated,
    /// 未认证（登出 / 401 清 token / 首次启动）。
    LoggedOut,
}

/// 同步连接阶段（core/02 §9 的 8 个阶段；`Event::ConnectionChanged` 的负载）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, uniffi::Enum)]
pub enum FfiSyncPhase {
    /// 未连接（启动/主动停止/登出）；可离线写草稿入 outbox。
    Offline,
    /// 建连中（TCP/TLS/HTTP）。
    Connecting,
    /// 等待首帧 `hello`。
    Handshaking,
    /// 补发/补拉中。
    CatchingUp,
    /// 已在线（实时帧）。
    Online,
    /// 退避等待中。
    Backoff,
    /// 连续失败过多（提示「连接中断」，继续指数退避）。
    Degraded,
    /// 终态（登录失效/账号受限）；停止重连，等宿主重新登录。
    Terminal,
}

// ---------------------------------------------------------------------------
// 认证 / 设备 / 入网（M2-a；ffi-contract §4.1）
// ---------------------------------------------------------------------------

/// 账号展示资料（`AccountProfile` 的边界投影；空头像归一为 `None`）。
#[derive(Debug, Clone, PartialEq, Eq, uniffi::Record)]
pub struct FfiAccountInfo {
    /// 13 字符 Crockford base32 accountId。
    pub account_id: String,
    /// 昵称（服务端缺省回填 `Pod 用户`）。
    pub nickname: String,
    /// 头像 URL/标识（空串 → `None`）。
    pub avatar: Option<String>,
}

/// 认证会话快照（登录/注册/找回/入网完成共用；Kotlin `AuthSession` 1:1）。
///
/// 不含 token（token 永不跨 FFI）；`recovery_seed` 仅 `register`/`recover` 非空，
/// 为 26 字符**小写** Crockford（Kotlin 映射层 `.uppercase()` 展示）。
#[derive(Debug, Clone, PartialEq, Eq, uniffi::Record)]
pub struct FfiAuthSession {
    /// 账号资料。
    pub account: FfiAccountInfo,
    /// 本机设备 id（`d{n}`）。
    pub device_id: String,
    /// 一次性恢复种子（26 字符小写；仅注册/找回返回，其余 `None`）。
    pub recovery_seed: Option<String>,
}

/// 登录结果（`loginPassword` / `autoLogin`；真实 core 永不产生 `PendingApproval`，D5）。
#[derive(Debug, Clone, PartialEq, Eq, uniffi::Enum)]
pub enum FfiLoginResult {
    /// 认证成功（token 已进内存会话；core 已发 `SessionStateChanged(Authenticated)`）。
    Authenticated {
        /// 会话快照。
        session: FfiAuthSession,
    },
    /// 本机无可用设备身份（未注册/密钥缺失/换服/密钥损坏）：引导注册/找回/入网。
    DeviceNotRegistered,
}

/// 设备条目（`GET /auth/devices`）。
#[derive(Debug, Clone, PartialEq, Eq, uniffi::Record)]
pub struct FfiDeviceInfo {
    /// 设备 id（`d{n}`）。
    pub device_id: String,
    /// 设备名。
    pub name: String,
    /// 平台标签（可空；M2 默认 `None`）。
    pub platform: Option<String>,
    /// 角色线上串（`app` / `harness`）。
    pub roles: Vec<String>,
    /// 16 位十六进制指纹。
    pub fingerprint: String,
    /// 创建时间（毫秒）。
    pub created_at: i64,
    /// 最近在线时间（毫秒，可空）。
    pub last_seen_at: Option<i64>,
    /// 吊销时间（毫秒，可空）。
    pub revoked_at: Option<i64>,
    /// 是否当前设备。
    pub current: bool,
}

/// 待批准的新设备请求（老设备视角；**不含** `new_device_pubkey`/`requestToken`）。
#[derive(Debug, Clone, PartialEq, Eq, uniffi::Record)]
pub struct FfiPendingRequest {
    /// 请求 id。
    pub request_id: String,
    /// 状态线上串（列表只含 `pending`）。
    pub state: String,
    /// 服务端预分配的新设备 id。
    pub device_id: String,
    /// 新设备名。
    pub device_name: String,
    /// 平台标签（可空）。
    pub platform: Option<String>,
    /// 16 位十六进制指纹（安全核对用）。
    pub fingerprint: String,
    /// 申请角色线上串。
    pub roles: Vec<String>,
    /// 创建时间（毫秒）。
    pub created_at: i64,
    /// 过期时间（毫秒）。
    pub expires_at: i64,
}

/// 新设备入网请求快照（`begin`/`poll` 返回；**不含** `requestToken`/设备密钥）。
#[derive(Debug, Clone, PartialEq, Eq, uniffi::Record)]
pub struct FfiNewDeviceEnrollment {
    /// 请求 id。
    pub request_id: String,
    /// 服务端预分配的新设备 id。
    pub device_id: String,
    /// 设备名。
    pub device_name: String,
    /// 16 位十六进制指纹（展示给用户与老设备核对）。
    pub fingerprint: String,
    /// 状态线上串（`pending`/`approved`/`rejected`/`expired`/`invalidated`，未知原样保留）。
    pub state: String,
    /// 创建时间（毫秒）。
    pub created_at: i64,
    /// 过期时间（毫秒）。
    pub expires_at: i64,
}

/// 本机已绑定身份（`storedIdentity`；供客户端换服短路/自动登录防误判/诊断）。
#[derive(Debug, Clone, PartialEq, Eq, uniffi::Record)]
pub struct FfiStoredIdentity {
    /// 已绑定账号 id。
    pub account_id: String,
    /// 已绑定设备 id。
    pub device_id: String,
    /// 设备密钥 `keyId`（公钥摘要，非机密）。
    pub key_id: String,
    /// 该身份所属服务器 origin（无尾斜杠；meta 缺失 → `None`）。
    pub server_origin: Option<String>,
}

// ---------------------------------------------------------------------------
// 会话 / 消息（M2-b；ffi-contract §4.2）
// ---------------------------------------------------------------------------

/// 消息发送者快照（`Sender` 的边界投影）。
#[derive(Debug, Clone, PartialEq, Eq, uniffi::Record)]
pub struct FfiMessageSender {
    /// 发送者类型线上串（`account` / `agent` / `system`）。
    pub kind: String,
    /// 发送者 id（`system` 可为 `None`）。
    pub id: Option<String>,
    /// 发送时昵称快照（可空）。
    pub name: Option<String>,
}

/// 成员/提及引用（`MemberRef` 的边界投影；消息 `mentions` 与 `TypingChanged` 共用）。
#[derive(Debug, Clone, PartialEq, Eq, uniffi::Record)]
pub struct FfiMemberRef {
    /// 成员类型线上串（`account` / `agent`）。
    pub kind: String,
    /// 成员 id（13 字符 accountId / `a{n}`）。
    pub id: String,
    /// 昵称快照（可空）。
    pub name: Option<String>,
}

/// 附件元数据（**不含字节**；`file_id` 供后续路径接口下载）。
#[derive(Debug, Clone, PartialEq, Eq, uniffi::Record)]
pub struct FfiAttachmentInfo {
    /// 协议文件 id（32 位小写 hex；= `MessageAttachment.id`）。
    pub file_id: String,
    /// 附件类型线上串（`chat` / `drive`）。
    pub kind: String,
    /// 文件名。
    pub name: String,
    /// MIME。
    pub mime: String,
    /// 字节数。
    pub size: i64,
    /// 语音时长（毫秒，可空）。
    pub duration_ms: Option<i64>,
}

/// 完整消息（事件 `MessageAppended/Updated`、`sendText/retrySend` 返回值、消息分页元素）。
#[derive(Debug, Clone, PartialEq, Eq, uniffi::Record)]
pub struct FfiMessage {
    /// 本地稳定行 id（`MessageRow.id`；乐观结算前后不变）。
    pub row_id: i64,
    /// 会话 id。
    pub conversation_id: String,
    /// 服务端不可变消息 id（`m{n}`；乐观未结算为 `None`）。
    pub message_id: Option<String>,
    /// 客户端幂等键（乐观行身份；结算后保留）。
    pub client_msg_id: Option<String>,
    /// 服务端序号（`0` = 未确认）。
    pub seq: i64,
    /// 服务端 `at`（毫秒；乐观行结算前为本地时钟）。
    pub at_ms: i64,
    /// 发送者快照。
    pub sender: FfiMessageSender,
    /// 正文。
    pub text: String,
    /// 本地状态线上串（`synced` / `pending` / `failed` / `abandoned`）。
    pub state: String,
    /// 是否本账号本人发出。
    pub is_mine: bool,
    /// 附件元数据（≤10）。
    pub attachments: Vec<FfiAttachmentInfo>,
    /// mention 快照（≤32）。
    pub mentions: Vec<FfiMemberRef>,
    /// 引用消息 `messageId`（`m{n}`，可空）。
    pub reply_to_id: Option<String>,
    /// 引用消息本地 seq（与 reply_to_id 成对；旧行可为 None）。
    pub reply_to_seq: Option<i64>,
}

/// 历史引用只读上下文窗口（transient；不是本地消息行，不可 send/retry/markRead）。
#[derive(Debug, Clone, PartialEq, Eq, uniffi::Record)]
pub struct FfiMessageContextWindow {
    /// before∪after 去重、seq 升序的只读消息。
    pub messages: Vec<FfiContextMessage>,
    /// 是否在 before 页找到目标（false 时 messages 为空、不发 after）。
    pub target_found: bool,
    /// after 是否成功加载（false 且 target_found=true 表示非 auth after 失败 partial）。
    pub after_loaded: bool,
    /// 仅非 auth after 失败的稳定错误码；成功/目标缺失为 None。
    pub after_error_code: Option<String>,
}

/// 只读上下文消息（无 row_id/client_msg_id/state；不得当作本地行）。
#[derive(Debug, Clone, PartialEq, Eq, uniffi::Record)]
pub struct FfiContextMessage {
    pub message_id: String,
    pub conversation_id: String,
    pub seq: i64,
    pub at_ms: i64,
    pub sender: FfiMessageSender,
    pub text: String,
    pub attachments: Vec<FfiAttachmentInfo>,
    pub mentions: Vec<FfiMemberRef>,
    pub is_mine: bool,
    pub reply_to_id: Option<String>,
    pub reply_to_seq: Option<i64>,
}

/// 消息分页（`messagesLatest` / `messagesBefore`）。
#[derive(Debug, Clone, PartialEq, Eq, uniffi::Record)]
pub struct FfiMessagePage {
    /// 本页消息（`seq` 升序、乐观行末尾）。
    pub messages: Vec<FfiMessage>,
    /// 本请求方向上是否还有更多。
    pub has_more: bool,
    /// 本页最小已确认 `seq`（空页 `None`）。
    pub head_seq: Option<i64>,
    /// 本页最大已确认 `seq`（空页 `None`）。
    pub tail_seq: Option<i64>,
    /// 会话本地高水位 `seq`。
    pub last_seq: i64,
    /// 本地可提供的最小连续 `seq`。
    pub local_floor_seq: i64,
}

/// 单次补拉结果（`backfillConversation`；`docs/pod-app-android/10-Backfill契约与记录.md` §4）。
///
/// `complete=false` 时 host 以 `(after_seq = last_seq, until_seq)` 续调；总计 ≤10 轮/缺口。
#[derive(Debug, Clone, PartialEq, Eq, uniffi::Record)]
pub struct FfiBackfillResult {
    /// 本次从服务端读到的消息条数（含已存在/重复）。
    pub fetched: u32,
    /// 实际落库/更新/结算的条数（含已存在幂等命中）。
    pub applied: u32,
    /// 本次处理到的最大 `seq`（无则 = `after_seq`）。
    pub last_seq: i64,
    /// 是否已覆盖 `until_seq` 或服务端已无更多（`false` → host 以 `after_seq=last_seq` 续调）。
    pub complete: bool,
}

/// 待 warm-start 的会话窗口状态（`WindowStateRow` 的 FFI 投影；列表内恒为 warm_pending）。
#[derive(Debug, Clone, PartialEq, Eq, uniffi::Record)]
pub struct FfiPendingWarm {
    /// 会话 id（`c{n}` / `g{n}`）。
    pub conversation_id: String,
    /// 进入 pending 时记录的 U = max(last_seq, MAX(seq))（host 只作提示，不自行重算）。
    pub target_seq: i64,
    /// 窗口 generation；迟到回包按它判 stale（host 不需要改它）。
    pub generation: i64,
    /// server retainedFromSeq（>0 才是服务端下界；0 → None）。
    pub server_retained_from_seq: Option<i64>,
    /// 服务端方向是否还有更早页：None = 未知（-1 哨兵）/ Some(false/true)。
    pub remote_has_more: Option<bool>,
    /// 该 window_state 行最近更新时间（毫秒）。
    pub updated_at: i64,
}

/// `warmStartConversation` 结果（`WarmStartOutcome` 逐字段投影）。
#[derive(Debug, Clone, PartialEq, Eq, uniffi::Record)]
pub struct FfiWarmStartOutcome {
    /// 会话 id。
    pub conversation_id: String,
    /// 最新页返回的消息条数。
    pub fetched: u32,
    /// 实际写入/应用条数。
    pub applied: u32,
    /// 本页最小已确认 seq（空页 None）。
    pub head_seq: Option<i64>,
    /// 会话本地高水位 last_seq。
    pub last_seq: i64,
    /// 已结清连续水位 recv_seq（成功后由 core 原子更新）。
    pub recv_seq: i64,
    /// 已同步水位 synced_seq。
    pub synced_seq: i64,
    /// 本地可提供的最小连续 seq（成功时 = 实际 head−1 或空页 U）。
    pub local_floor_seq: i64,
    /// true = await 后 window_state/generation 已变，迟回包未写入；其余字段为 0/None 占位。
    pub stale: bool,
}

/// `loadOlderMessages` 结果（`OlderHistoryOutcome` 逐字段投影；显式远端回源）。
#[derive(Debug, Clone, PartialEq, Eq, uniffi::Record)]
pub struct FfiOlderHistoryOutcome {
    /// 会话 id。
    pub conversation_id: String,
    /// 远端页返回的消息条数。
    pub fetched: u32,
    /// 实际写入/应用条数。
    pub applied: u32,
    /// 本页最小已确认 seq（空页 None）。
    pub head_seq: Option<i64>,
    /// 本页最大已确认 seq（空页 None）。
    pub tail_seq: Option<i64>,
    /// 成功下调后的本地可提供最小连续 seq。
    pub local_floor_seq: i64,
    /// 服务端 hasMore（远端独有的真值；不等于本地 MessagePage.has_more）。
    pub server_has_more: bool,
    /// 服务端 retainedFromSeq（服务端最小可取 seq；未知 None）。
    pub retained_from_seq: Option<i64>,
}

/// 附件下载进度快照（interface 9；`FfiAttachmentDownload::progress` 返回值）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, uniffi::Record)]
pub struct FfiAttachmentProgress {
    /// 已接收字节数（单调不减；下载成功时等于 `waitResult` 返回的写入字节数）。
    pub received: u64,
    /// 响应 `Content-Length`；未知（缺失/不可解析）为 `None`。
    pub total: Option<u64>,
}

/// 会话成员（`ConversationMember` 的边界投影）。
#[derive(Debug, Clone, PartialEq, Eq, uniffi::Record)]
pub struct FfiConversationMember {
    /// 成员类型线上串（`account` / `agent`）。
    pub kind: String,
    /// 成员 id。
    pub id: String,
    /// 角色线上串（`owner` / `admin` / `member`）。
    pub role: String,
    /// 展示名。
    pub display_name: String,
    /// 头像（空串 → `None`）。
    pub avatar: Option<String>,
    /// 加入时间（毫秒；群契约 §3 `members[].joinedAt`，默认 0）。
    pub joined_at: i64,
}

/// 群设置完整快照（`Conversation.settings` 三字段；仅 group 的 `FfiConversationSummary.settings` 为 Some）。
#[derive(Debug, Clone, PartialEq, Eq, uniffi::Record)]
pub struct FfiGroupSettings {
    /// `owner_only` | `all_members`（一期只存）。
    pub user_invite_policy: String,
    /// 是否允许加自己的 agent。
    pub agent_invite_enabled: bool,
    /// 群级人数上限（一期固定 50；不是服务端硬上限）。
    pub max_members: i64,
}

/// 群设置 patch（`PATCH /groups/{gid}/settings`；None = 不改该字段，不发送）。
#[derive(Debug, Clone, Default, PartialEq, Eq, uniffi::Record)]
pub struct FfiGroupSettingsPatch {
    /// 新的 userInvitePolicy（None 不改）。
    pub user_invite_policy: Option<String>,
    /// 新的 agentInviteEnabled（None 不改）。
    pub agent_invite_enabled: Option<bool>,
}

/// 会话摘要（`conversations` / `refreshConversations`；`read_seq` 由 core 游标补齐）。
#[derive(Debug, Clone, PartialEq, Eq, uniffi::Record)]
pub struct FfiConversationSummary {
    /// 会话 id（`c{n}` / `g{n}`）。
    pub conversation_id: String,
    /// 会话类型线上串（`dm_user` / `dm_agent` / `group`）。
    pub conversation_type: String,
    /// 标题快照。
    pub title: String,
    /// 头像快照（空串 → `None`）。
    pub avatar: Option<String>,
    /// 已见服务端最大 `seq`。
    pub last_seq: i64,
    /// 本机已读游标（无游标 → 0）。
    pub read_seq: i64,
    /// 派生未读数（服务端为权威）。
    pub unread_count: i64,
    /// 最后消息预览（可空）。
    pub last_preview: Option<String>,
    /// 最后消息时间（毫秒）。
    pub last_message_at: i64,
    /// 草稿（仅本地）。
    pub draft_text: String,
    /// 免打扰（仅本地）。
    pub muted: bool,
    /// 置顶时间（可空）。
    pub pinned_at: Option<i64>,
    /// 本地行更新时间（毫秒）。
    pub updated_at: i64,
    /// 成员快照。
    pub members: Vec<FfiConversationMember>,
    /// 群设置快照（仅 group Some，来源 `Conversation.settings`；DM/Pod/system 为 None）。
    pub settings: Option<FfiGroupSettings>,
}

/// Agent 摘要（`AgentSummary` 的边界投影；`avatar` 空串归一为 `None`）。
#[derive(Debug, Clone, PartialEq, Eq, uniffi::Record)]
pub struct FfiAgentSummary {
    /// `a{n}`。
    pub agent_id: String,
    /// 展示名。
    pub name: String,
    /// 头像（空串 → `None`）。
    pub avatar: Option<String>,
    /// 可见性线上串（`private` / `friends` / `group`）。
    pub visibility: String,
    /// 承载状态稳定标签（`attached_online` / `attached_offline` / `detached`）。
    pub attach_state: String,
    /// 承载 harness `h{n}`（可空）。
    pub harness_id: Option<String>,
    /// 本地已知 `dm_agent` 会话（可空）。
    pub conversation_id: Option<String>,
}

/// 动态作者快照（`MomentAuthor` 的边界投影）。
#[derive(Debug, Clone, PartialEq, Eq, uniffi::Record)]
pub struct FfiMomentAuthor {
    /// 作者类型线上串（`account` / `agent`）。
    pub kind: String,
    /// 作者 id。
    pub id: String,
    /// 展示名快照。
    pub name: String,
    /// 头像快照（空串 → `None`）。
    pub avatar: Option<String>,
}

/// 完整动态（事件 `MomentCreated/Updated`、`createMoment/updateMoment` 返回值、分页元素）。
#[derive(Debug, Clone, PartialEq, Eq, uniffi::Record)]
pub struct FfiMoment {
    /// 动态 id（`mo{n}`）。
    pub moment_id: String,
    /// 作者快照。
    pub author: FfiMomentAuthor,
    /// 正文（≤4000 码点，可为空串）。
    pub text: String,
    /// 创建时间（毫秒）。
    pub created_at: i64,
    /// 可见性线上串（`private` / `friends` / `group`）。
    pub visibility: String,
    /// 附件元数据（≤9；1.0 恒空）。
    pub attachments: Vec<FfiAttachmentInfo>,
}

/// 动态分页（倒序游标分页）。
#[derive(Debug, Clone, PartialEq, Eq, uniffi::Record)]
pub struct FfiMomentPage {
    /// 本页动态（倒序）。
    pub items: Vec<FfiMoment>,
    /// 是否还有下一页。
    pub has_more: bool,
    /// 下一页游标（`None` = 没有更多）。
    pub cursor: Option<String>,
}

// ---------------------------------------------------------------------------
// 事件 v2（ffi-contract §4.4；M2 破坏性变更：完整 FfiMessage/FfiMoment、TypingChanged.member）
// ---------------------------------------------------------------------------

/// 内核投递给宿主的事件（`FfiCore.pollEvents(max)` 的批量元素；Kotlin `sealed class`）。
///
/// 事件不变量由 core 保证（全序、`MessageAppended` 先于 `MessageUpdated`、
/// `Shutdown` 为最终事件）；FFI 层只做搬运与 DTO 映射，**不重排、不合并**。
#[derive(Debug, Clone, PartialEq, Eq, uniffi::Enum)]
pub enum FfiEvent {
    /// 会话已启动（`start` 之后事件队列里的第一条）。
    SessionStarted {
        /// 账号 id（占位身份时为占位值，登录后另有 `SessionStateChanged`）。
        account_id: String,
        /// 设备 id。
        device_id: String,
    },
    /// 网络会话身份变化（注册/登录成功、登出、401 清 token）。
    SessionStateChanged {
        /// 新状态。
        state: FfiSessionState,
        /// 当前账号 id（未认证为 `None`）。
        account_id: Option<String>,
        /// 当前设备 id（未认证为 `None`）。
        device_id: Option<String>,
    },
    /// 会话列表已刷新（UI 应重跑会话查询）。
    ConversationsChanged {
        /// 本次刷新覆盖的会话数。
        count: i64,
    },
    /// 本地会话偏好变化（pin/mute 成功；先于 ConversationsChanged 发）。
    ConversationPreferenceChanged {
        /// 协议会话 id。
        conversation_id: String,
        /// 置顶 token；None = 未置顶。
        pinned_at: Option<i64>,
        /// 免打扰标记。
        muted: bool,
    },
    /// 新消息（本地乐观落库或同步新增；**完整消息**，M2 事件 v2）。
    MessageAppended {
        /// 完整消息。
        message: FfiMessage,
        /// 是否补发帧（重连补发/回放）。
        replay: bool,
    },
    /// 已存在消息的更新（结算/字段修正；**完整消息**）。
    MessageUpdated {
        /// 更新后的完整消息。
        message: FfiMessage,
        /// 是否补发帧。
        replay: bool,
    },
    /// 已读游标更新（`peer=true` 为对端设备，仅展示）。
    ReadUpdated {
        /// 会话 id。
        conversation_id: String,
        /// 更新后的已读 `seq`。
        read_seq: i64,
        /// 更新后未读数（本地派生缓存；服务端为权威）。
        unread: i64,
        /// 是否对端设备。
        peer: bool,
    },
    /// 成员输入状态（宿主按 `expires_at` 节流合并）。
    TypingChanged {
        /// 会话 id。
        conversation_id: String,
        /// 输入成员（`FfiMemberRef`，与消息 mentions 共用形状）。
        member: FfiMemberRef,
        /// 是否正在输入（`state == "start"` 的便利布尔；未知线上值按 `false`）。
        typing: bool,
        /// 状态线上串（`start` / `stop`，未知值原样保留）。
        state: String,
        /// 过期时间（毫秒）。
        expires_at: i64,
    },
    /// 同步连接阶段变化。
    ConnectionChanged {
        /// 新阶段。
        phase: FfiSyncPhase,
        /// 当前重连尝试序号。
        reconnect_attempt: u32,
    },
    /// 结构版本/补发完成（`state` 帧）。
    SyncStateChanged {
        /// 结构版本（`rev`）。
        rev: i64,
        /// 原因线上串（`rev_changed` / `replay_complete`）。
        reason: String,
    },
    /// 新设备请求通知（`device_request` 帧；created / resolved；M4 §4.1 / interface 6）。
    DeviceRequest {
        /// 事件类型线上串：`created` / `resolved`（未知值原样保留）。
        event: String,
        /// 请求 id（`dr{n}`）。
        request_id: String,
        /// 状态线上串（`pending` / `approved` / `rejected`，未知值原样保留）。
        state: String,
        /// 预分配设备 id。
        device_id: String,
        /// 新设备公钥（公开值）。
        new_device_pubkey: String,
        /// 设备公钥指纹（16 hex）。
        fingerprint: String,
        /// 申请角色线上串（`app` / `harness`）。
        roles: Vec<String>,
        /// 过期时间（毫秒）。
        expires_at: i64,
        /// 服务端时间（毫秒）。
        server_time: i64,
    },
    /// 检测到消息缺口（宿主用 `afterSeq` 续补，core/02 §5；D-BF10 本地对账亦复用）。
    BackfillNeeded {
        /// 会话 id。
        conversation_id: String,
        /// 续补起点（**不含**该 `seq`，直接作为 `afterSeq`）。
        after_seq: i64,
        /// 续补目标（**含**该 `seq`）。
        until_seq: i64,
        /// 缺口来源线上串（`gap_live` / `gap_replay` / `gap_reconcile`）。
        reason: String,
    },
    /// 需要重新认证（UI 跳登录）。
    AuthRequired {
        /// 稳定标签（见 `FfiError::AuthRequired.reason` 的口径）。
        reason: String,
    },
    /// 服务端主动断开（13 项 `closed.reason`）。
    Closed {
        /// 断开原因线上串（未知值原样保留）。
        reason: String,
        /// 建议退避毫秒数（可选）。
        retry_after_ms: Option<i64>,
    },
    /// 只读查询结果（按 `request_id` 与请求关联；当前不导出 `query`，保留）。
    QueryResult {
        /// 请求序号（回显）。
        request_id: u64,
        /// 结果种类线上标签。
        kind: String,
    },
    /// 动态已创建（**完整动态**，M2 事件 v2）。
    MomentCreated {
        /// 完整动态。
        moment: FfiMoment,
    },
    /// 动态已编辑（**完整动态**）。
    MomentUpdated {
        /// 更新后的完整动态。
        moment: FfiMoment,
    },
    /// 动态已删除（1.0.0 本地为软删）。
    MomentDeleted {
        /// 被删除的动态 id（`mo{n}`）。
        moment_id: String,
    },
    /// 非致命错误（`scope` 为域标签；`message` 已脱敏，不含正文/token）。
    Error {
        /// 域标签（如 `sync.apply`）。
        scope: String,
        /// 可读错误文本（不含敏感数据；不直接展示给用户）。
        message: String,
    },
    /// 内核已停止（最终事件，之后不再投递；Kotlin 应结束轮询协程）。
    /// 附件上传状态/进度更新（attachment-send-contract §5.4；interface 14）。
    /// 状态切换必发；进度约 10Hz 节流；终态后不再发进度；失败后重试从 queued 重新开始。
    AttachmentUploadUpdated {
        /// 完整上传视图快照。
        upload: FfiAttachmentUploadView,
    },
    Shutdown,
}

// ---------------------------------------------------------------------------
// 附件上传（attachment-send-contract §5.4；interface 14）
// ---------------------------------------------------------------------------

/// start_attachment_uploads 的单项请求：批量原子预检；source_path 仅本地读，不进 HTTP。
#[derive(Debug, Clone, PartialEq, Eq, uniffi::Record)]
pub struct FfiAttachmentUploadRequest {
    /// 所属会话 id（c1/g1）。
    pub conversation_id: String,
    /// 本地 staging/源文件路径（宿主已复制/授权可读）。
    pub source_path: String,
    /// 展示/上传文件名（X-File-Name 来源；空则用 source_path 文件名）。
    pub display_name: String,
    /// 宿主已经知道的声明大小（可选；用于预检提示，实际上传 Content-Length 以文件元数据为准）。
    pub declared_size: Option<u64>,
}

/// 上传项错误快照（映射服务端 code/本地 transport 错误；UI 按 code 分支）。
#[derive(Debug, Clone, PartialEq, Eq, uniffi::Record)]
pub struct FfiAttachmentUploadError {
    /// 稳定错误码（协议 code 或本地 upload_timeout/transport_read 等）。
    pub code: String,
    /// 可读说明（不直接展示给用户）。
    pub message: String,
    /// 是否可手动重试。
    pub retryable: bool,
    /// 429 全局暂停建议等待毫秒（其它错误 None）。
    pub retry_after_ms: Option<i64>,
}

/// 上传项视图（完整快照；AttachmentUploadUpdated 与 start/retry 返回同形）。
#[derive(Debug, Clone, PartialEq, Eq, uniffi::Record)]
pub struct FfiAttachmentUploadView {
    /// 本 FfiCore 进程内唯一 upload id（u64；重启/登出不复用）。
    pub upload_id: u64,
    /// 所属会话 id。
    pub conversation_id: String,
    /// queued / uploading / ready / failed / cancelled / expired。
    pub state: String,
    /// 已写出字节（0..=total_bytes；单调；取消后不再变）。
    pub bytes_sent: u64,
    /// 文件总字节数。
    pub total_bytes: u64,
    /// Ready 时上传 200 的 chat attachment 元信息快照（file_id/name/size/mime；duration None）。
    pub attachment: Option<FfiAttachmentInfo>,
    /// Ready 的 pending 过期时间（毫秒；可空）。
    pub expires_at_ms: Option<i64>,
    /// failed 的错误快照。
    pub error: Option<FfiAttachmentUploadError>,
    /// 当前/最近一次 attempt（queued=等待中的 attempt；2026 第一版=1）。
    pub attempt: u32,
}

/// 下载调度类别（interface 16；v0.1：Interactive / ChatAttach / DriveBulk）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, uniffi::Enum)]
pub enum FfiDownloadClass {
    /// 图片 Decode / 文本 Preview。
    Interactive,
    /// 聊天附件 Download / Save。
    ChatAttach,
    /// 网盘下载（1.1 预留）。
    DriveBulk,
}

/// 下载订阅来源（interface 16）：决定 auto 水位与 QueueFull 语义。
#[derive(Debug, Clone, Copy, PartialEq, Eq, uniffi::Enum)]
pub enum FfiDownloadOrigin {
    /// 点击 Download/Save/Preview 或旧 API：受总 waiting cap，满则 Backpressure。
    Explicit,
    /// 可见图片自动 ensure_loaded→Decode：best-effort，超限 deferred/skip，不报错。
    AutoPrefetch,
}

/// 上传限制快照（来自 /info.limits 或协议默认兜底）。
#[derive(Debug, Clone, PartialEq, Eq, uniffi::Record)]
pub struct FfiAttachmentLimits {
    /// 单文件上限（字节）。
    pub file_max_bytes: u64,
    /// 账号聊天附件配额（字节）。
    pub attachment_quota_bytes: u64,
    /// pending 附件 TTL（毫秒）。
    pub attachment_pending_ttl_ms: u64,
    /// 单条消息附件数上限。
    pub max_attachments_per_message: u32,
    /// false = 尚未从 /info 刷新，使用默认兜底；true = 服务端值。
    pub from_server: bool,
}

/// 账号聊天附件配额用量（GET /attachments/usage 或 upload 200 的 usage）。
#[derive(Debug, Clone, Default, PartialEq, Eq, uniffi::Record)]
pub struct FfiAttachmentUsage {
    /// 已用字节。
    pub used_bytes: i64,
    /// 配额字节。
    pub quota_bytes: i64,
    /// 文件数。
    pub file_count: i64,
}

/// 附件清理预览分桶（interface 15；scope = older_than_7d / within_7d / all）。
#[derive(Debug, Clone, PartialEq, Eq, uniffi::Record)]
pub struct FfiAttachmentCleanupBucket {
    /// older_than_7d / within_7d / all。
    pub scope: String,
    /// 该 bucket 可清理文件数（server 权威）。
    pub file_count: u64,
    /// 该 bucket 可清理字节数（server 权威）。
    pub bytes: u64,
}

/// GET /attachments/cleanup-preview 响应（interface 15）。
#[derive(Debug, Clone, PartialEq, Eq, uniffi::Record)]
pub struct FfiAttachmentCleanupPreview {
    /// serverNowMs - 7d；只透传，core/UI 不做日期计算。
    pub cutoff_at: i64,
    /// 固定顺序：older_than_7d, within_7d, all。
    pub buckets: Vec<FfiAttachmentCleanupBucket>,
    /// 最新 usage（与 attachmentUsage/refresh 同口径；随响应回写 core cache）。
    pub usage: FfiAttachmentUsage,
}

/// POST /attachments/cleanup 响应（interface 15）。
#[derive(Debug, Clone, PartialEq, Eq, uniffi::Record)]
pub struct FfiAttachmentCleanupResult {
    /// 本次实际执行的范围 token。
    pub scope: String,
    /// 本次标删文件数（重复清理为 0）。
    pub removed_files: u64,
    /// 本次释放字节（重复清理为 0）。
    pub removed_bytes: u64,
    /// 最新 usage（与 attachmentUsage/refresh 同口径；随响应回写 core cache）。
    pub usage: FfiAttachmentUsage,
}
