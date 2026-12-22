//! Event（通知）最小集（core/01 §6.5）。
//!
//! 事件不变量（core/01 §6.5/§7）：
//!
//! - 同一消费者内**全序**（本模块用单队列 + 同步执行保证）；
//! - `MessageAppended` 先于其派生的 `MessageUpdated`（本地乐观落库先于结算）；
//! - 负载只含 `Clone + Send` 的领域数据，不含 egui/Compose/rusqlite/tokio 类型
//!   （`MessageRow` 的 `attachments` 为协议同形快照，可跨 FFI）；
//! - 错误以 `Error{scope,message}` 投递，**不带**堆栈/正文（core/03 §8 脱敏）；
//! - `Shutdown` 是最终事件，之后不再投递。

use std::time::Duration;

use crate::db::MessageRow;
use crate::error::AuthRequiredReason;
use crate::moments::Moment;
use crate::protocol::frames::ClosedReason;
use crate::protocol::frames::{DeviceRequestEvent, StateReason, TypingState};
use crate::protocol::types::{MemberRef, Role};
use crate::sync::{BackfillRequest, SyncPhase as ConnectionPhase};

use super::query::QueryOutcome;

/// 网络会话状态（P2：登录/登出/切服务器后由 `runtime` 投递）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SessionState {
    /// 已认证（首设备注册成功或挑战登录成功，token 在内存会话中）。
    Authenticated,
    /// 未认证（登出/401 清 token/首次启动）。
    LoggedOut,
}

/// Event：内核投递给宿主的通知（UI 只读消费，不回传内核）。
#[derive(Debug, Clone, PartialEq)]
pub enum Event {
    /// 会话已启动（`Core::start` 之后、事件队列为空时投递的第一条）。
    SessionStarted {
        /// 账号 id。
        account_id: String,
        /// 设备 id。
        device_id: String,
    },
    /// 网络会话身份变化（P2：`register`/`login` 成功、`logout`、401 清 token）。
    SessionStateChanged {
        /// 新状态。
        state: SessionState,
        /// 当前账号 id（未认证为 `None`）。
        account_id: Option<String>,
        /// 当前设备 id（未认证为 `None`）。
        device_id: Option<String>,
    },
    /// 会话列表已刷新（`Core::refresh_conversations`/`refresh_sync` 应用完成；UI 重跑 Query）。
    ConversationsChanged {
        /// 本次刷新覆盖的会话数。
        count: usize,
    },
    /// 本地会话偏好变化（pin/mute setter 成功；先于 ConversationsChanged 发）。
    ConversationPreferenceChanged {
        /// 协议会话 id。
        conversation_id: String,
        /// 置顶 token；`None`=未置顶。
        pinned_at: Option<i64>,
        /// 免打扰标记。
        muted: bool,
    },
    /// 新消息（本地乐观落库或同步新增；`replay=true` 表示补发帧）。
    MessageAppended {
        /// 落库后的消息行。
        message: Box<MessageRow>,
        /// 是否补发。
        replay: bool,
    },
    /// 已存在消息的更新（结算/字段修正）。
    MessageUpdated {
        /// 更新后的消息行。
        message: Box<MessageRow>,
        /// 是否补发。
        replay: bool,
    },
    /// 已读游标更新：`peer=true` 为对端设备（仅展示）；`peer=false` 为本机推进。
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
    /// 成员输入状态（宿主按 `expiresAt` 节流合并）。
    TypingChanged {
        /// 会话 id。
        conversation_id: String,
        /// 正在输入的成员。
        member: MemberRef,
        /// `start` / `stop`。
        state: TypingState,
        /// 过期时间（毫秒）。
        expires_at: i64,
    },
    /// 新设备请求通知（`device_request` 帧；M4 §4.1）：created / resolved 全字段透传。
    ///
    /// 不写本地库、不改游标/统计；宿主据此弹窗/托盘/系统会话更新（批准仍走既有流程）。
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
    /// 同步连接阶段变化（`reconnect_attempt` 为当前重连序号）。
    ConnectionChanged {
        /// 新阶段。
        phase: ConnectionPhase,
        /// 重连尝试序号。
        reconnect_attempt: u32,
    },
    /// 结构版本/补发完成（`state` 帧）。
    SyncStateChanged {
        /// 结构版本（`rev`；`replay_complete` 时为最近一次值）。
        rev: i64,
        /// `rev_changed` / `replay_complete`。
        reason: StateReason,
    },
    /// 检测到消息缺口，宿主用 `afterSeq` 续补（core/02 §5/§6.5）。
    ///
    /// `request.reason == Reconcile` 表示本地对账（D-BF10）合成，其余为帧跳跃/补发截断。
    BackfillNeeded(BackfillRequest),
    /// 需要重新认证（401/致命 closed/版本不符；单飞重登策略见 core/03 §5.3）。
    AuthRequired {
        /// 原因。
        reason: AuthRequiredReason,
    },
    /// 服务端主动断开（13 项 `closed.reason`）。
    Closed {
        /// 断开原因。
        reason: ClosedReason,
        /// 建议退避。
        retry_after: Option<Duration>,
    },
    /// Query 结果（按 `request_id` 与请求关联）。
    QueryResult {
        /// 请求序号（`Core::query` 返回值的回显）。
        request_id: u64,
        /// 结果负载。
        result: QueryOutcome,
    },
    /// 动态已创建（1.0.0 本地动态落库后投递；后续服务端同步直接复用该事件）。
    MomentCreated {
        /// 新建的动态（含作者快照）。
        moment: Box<Moment>,
    },
    /// 动态已编辑（1.0.0 本地动态：正文/更新时间变化后投递，`id` 不变）。
    MomentUpdated {
        /// 更新后的动态。
        moment: Box<Moment>,
    },
    /// 动态已删除（1.0.0 本地动态为软删；P3 服务端 SSE `action:"deleted"` 复用该事件）。
    MomentDeleted {
        /// 被软删的动态 `mo{n}`。
        moment_id: String,
    },
    /// 非致命错误（`scope` 为域标签；`message` 已脱敏、不含正文/token）。
    Error {
        /// 域标签（如 `sync.apply`）。
        scope: &'static str,
        /// 可读错误文本（不含敏感数据）。
        message: String,
    },
    /// 内核已停止（`stop`/`Shutdown` 之后的最终事件，之后不再投递）。
    Shutdown,
}
