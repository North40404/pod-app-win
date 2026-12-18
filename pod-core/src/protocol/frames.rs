//! 协议 v4 §5：SSE 帧（7 类）与线格式辅助。
//!
//! 帧编码冻结为 `data: <单行 JSON>\n\n`，帧类型在 JSON 的 `kind` 字段；**禁止**
//! `event:` / `id:` / `retry:` 行，也不依赖 `Last-Event-ID`（草案 §5.1）。
//!
//! 解析策略（core/02 §6.2）：
//!
//! - [`Frame`] 用 `#[serde(tag = "kind", rename_all = "camelCase")]` 反序列化；
//! - 未知 `kind` 落到 [`Frame::Unknown`]，**记日志丢弃、不 panic、不中断流**；
//! - 未知 `closed.reason` / `friend.sub` 保留原始串（[`ClosedReason::Unknown`] 等）；
//! - JSON 语法错误才是 [`FrameParseError::Json`]。

use serde::{Deserialize, Serialize};

use super::tolerant_str_enum;
use super::types::{self, Message};

/// SSE `data:` 行前缀（冻结值）。
pub const SSE_DATA_PREFIX: &str = "data:";

/// SSE 注释/心跳行前缀（`:` 开头，如 `: keep-alive`）。
pub const SSE_HEARTBEAT_PREFIX: char = ':';

/// 帧分隔（空行）。
pub const SSE_FRAME_SEPARATOR: &str = "\n\n";

/// 协议禁止出现的 SSE 行前缀（草案 §5.1；出现只记 WARN、不依赖）。
pub const FORBIDDEN_SSE_LINE_PREFIXES: [&str; 3] = ["event:", "id:", "retry:"];

tolerant_str_enum! {
    /// `typing` 帧的输入状态（草案 §5.2）。
    pub enum TypingState {
        Start => "start",
        Stop => "stop",
    }
}

tolerant_str_enum! {
    /// `device_request` 帧事件（v0.4 §9.4）：created / resolved。
    pub enum DeviceRequestEvent {
        Created => "created",
        Resolved => "resolved",
    }
}

tolerant_str_enum! {
    /// `state` 帧原因（草案 §5.2）：结构变化 / 补发结束。
    pub enum StateReason {
        RevChanged => "rev_changed",
        ReplayComplete => "replay_complete",
    }
}

tolerant_str_enum! {
    /// `closed.reason` 统一枚举（草案 §5.5，13 项冻结）。
    ///
    /// 服务端实现不得新增取值；客户端遇到未知取值按 [`ClosedReason::reconnect_policy`]
    /// 的兜底策略处理（默认终态，不自动重连）。
    pub enum ClosedReason {
        Banned => "banned",
        AccountDeleted => "account_deleted",
        DeviceRevoked => "device_revoked",
        TokenRevoked => "token_revoked",
        TokenRotated => "token_rotated",
        TokenReplaced => "token_replaced",
        PasswordChanged => "password_changed",
        AccountRecovered => "account_recovered",
        Logout => "logout",
        SlowConsumer => "slow_consumer",
        ConnectionLimit => "connection_limit",
        ServerShutdown => "server_shutdown",
        HarnessDeleted => "harness_deleted",
    }
}

tolerant_str_enum! {
    /// `friend` 帧子类型（草案 §5.3，8 项；R2 社交面板使用，R1 仅容忍）。
    pub enum FriendSub {
        Request => "request",
        Accepted => "accepted",
        Rejected => "rejected",
        Cancelled => "cancelled",
        Removed => "removed",
        Blocked => "blocked",
        Unblocked => "unblocked",
        Privacy => "privacy",
    }
}

/// `closed` 帧之后的重连策略（core/02 §6.4 的 13 项冻结表）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ReconnectPolicy {
    /// 终态：停止重连、清凭据、回登录页。
    Terminal,
    /// 退避重连（必要时 `since` 补拉）。
    Backoff,
    /// 仅当已持有新 token 时立即重连，否则按终态处理。
    ReconnectIfNewToken,
}

impl ClosedReason {
    /// 按 core/02 §6.4 映射重连动作；未知 reason 按终态兜底（防无限重连）。
    #[must_use]
    pub fn reconnect_policy(&self) -> ReconnectPolicy {
        match self {
            Self::Banned
            | Self::AccountDeleted
            | Self::DeviceRevoked
            | Self::TokenRevoked
            | Self::PasswordChanged
            | Self::AccountRecovered
            | Self::Logout
            | Self::HarnessDeleted
            | Self::Unknown(_) => ReconnectPolicy::Terminal,
            Self::TokenRotated | Self::TokenReplaced => ReconnectPolicy::ReconnectIfNewToken,
            Self::SlowConsumer | Self::ConnectionLimit | Self::ServerShutdown => {
                ReconnectPolicy::Backoff
            }
        }
    }
}

/// `hello`（harness 连接）里 `agents[]` 的元素：只保证 `agentId` 字段。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct HelloAgent {
    /// 当前 attached 到本 harness 的 agent id。
    pub agent_id: String,
}

/// SSE 帧（草案 §5.2 的 7 类 + 前向兼容兜底）。
///
/// 注意：`hello` 的 harness 扩展字段为 `Option`，app 连接不携带；
/// `friend` 的负载结构由协议 §5.3/分册 02 定义，这里只保留原始 JSON。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "camelCase")]
pub enum Frame {
    /// 建连首帧（S→C）：`protocol` 固定 4。
    Hello {
        /// 协议版本（必须等于 4，并与 `GET /info.protocol` 一致）。
        protocol: u32,
        /// 连接角色。
        role: types::Role,
        /// 账号 id。
        #[serde(rename = "accountId")]
        account_id: String,
        /// 设备 id。
        #[serde(rename = "deviceId")]
        device_id: String,
        /// 账号共享结构版本。
        rev: i64,
        /// 服务端时钟（毫秒）。
        #[serde(rename = "serverTime")]
        server_time: i64,
        /// 本次连接是否正在补发。
        replaying: bool,
        /// 每会话补发上限。
        #[serde(rename = "replayMax")]
        replay_max: u32,
        /// harness 连接才有：harness id。
        #[serde(rename = "harnessId", skip_serializing_if = "Option::is_none")]
        harness_id: Option<String>,
        /// harness 连接才有：当前 attached 的 agent 列表。
        #[serde(skip_serializing_if = "Option::is_none")]
        agents: Option<Vec<HelloAgent>>,
        /// harness 连接才有：心跳间隔（秒）。
        #[serde(
            rename = "heartbeatIntervalSec",
            skip_serializing_if = "Option::is_none"
        )]
        heartbeat_interval_sec: Option<u32>,
        /// harness 连接才有：离线判定时长（秒）。
        #[serde(rename = "offlineAfterSec", skip_serializing_if = "Option::is_none")]
        offline_after_sec: Option<u32>,
    },
    /// 新消息 / 补发（S→C）；客户端按 `(conversationId, seq)` 去重。
    Message {
        /// 会话 id。
        #[serde(rename = "conversationId")]
        conversation_id: String,
        /// 完整消息 DTO。
        message: Message,
    },
    /// 同账号其它设备的已读回执（仅 app 连接；不下发 harness）。
    Read {
        /// 会话 id。
        #[serde(rename = "conversationId")]
        conversation_id: String,
        /// 已读游标。
        #[serde(rename = "readSeq")]
        read_seq: i64,
        /// 产生回执的设备 id。
        #[serde(rename = "deviceId")]
        device_id: String,
        /// 服务端时间（毫秒）。
        at: i64,
    },
    /// 成员正在输入（同会话其它 app 连接；不含发送者）。
    Typing {
        /// 会话 id。
        #[serde(rename = "conversationId")]
        conversation_id: String,
        /// 正在输入的成员。
        member: types::MemberRef,
        /// `start` / `stop`。
        state: TypingState,
        /// 状态过期时间（毫秒）。
        #[serde(rename = "expiresAt")]
        expires_at: i64,
    },
    /// 结构变化 / 补发结束。
    State {
        /// 结构版本（`replay_complete` 不改变 rev 语义）。
        rev: i64,
        /// `rev_changed` / `replay_complete`。
        reason: StateReason,
    },
    /// 服务端主动断开（终态或退避由 `reason` 决定）。
    Closed {
        /// 冻结的 13 项枚举（未知值保留原始串）。
        reason: ClosedReason,
        /// 仅 429/503 语义：建议退避毫秒数。
        #[serde(rename = "retryAfterMs", skip_serializing_if = "Option::is_none")]
        retry_after_ms: Option<i64>,
    },
    /// 社交事件（R2；R1 解析器必须容忍并按未处理帧计数丢弃）。
    Friend {
        /// `friend.sub` 8 项枚举。
        sub: FriendSub,
        /// 事件时间（毫秒）。
        at: i64,
        /// `sub=request/accepted/...` 的申请对象（结构见协议 §5.3）。
        #[serde(skip_serializing_if = "Option::is_none")]
        request: Option<serde_json::Value>,
        /// `sub=removed/blocked/unblocked` 的账号 id。
        #[serde(rename = "accountId", skip_serializing_if = "Option::is_none")]
        account_id: Option<String>,
        /// `sub=accepted` 的好友对象（结构见协议 §5.3）。
        #[serde(skip_serializing_if = "Option::is_none")]
        friend: Option<serde_json::Value>,
        /// `sub=privacy` 的隐私设置（结构见协议 §5.3）。
        #[serde(skip_serializing_if = "Option::is_none")]
        privacy: Option<serde_json::Value>,
    },
    /// 新设备 pending 通知（v0.4 §9.4；只发 app 连接，不推 harness）。
    ///
    /// 未知字段按 serde 默认忽略（旧服务端多送的字段不影响解析）。
    #[serde(rename = "device_request")]
    DeviceRequest {
        /// created / resolved。
        event: DeviceRequestEvent,
        /// 请求 id（`dr{n}`）。
        #[serde(rename = "requestId")]
        request_id: String,
        /// pending 状态（pending/approved/rejected）。
        state: String,
        /// 预分配设备 id。
        #[serde(rename = "deviceId")]
        device_id: String,
        /// 新设备公钥（公开值）。
        #[serde(rename = "newDevicePubkey")]
        new_device_pubkey: String,
        /// 设备公钥指纹（16 hex）。
        fingerprint: String,
        /// 申请角色。
        #[serde(default)]
        roles: Vec<types::Role>,
        /// 过期时间（毫秒）。
        #[serde(rename = "expiresAt")]
        expires_at: i64,
        /// 服务端时间（毫秒）。
        #[serde(rename = "serverTime")]
        server_time: i64,
    },
    /// 未知 `kind`：向前兼容，记日志丢弃，不中断流。
    #[serde(other)]
    Unknown,
}

impl Frame {
    /// 帧的 `kind` 线上字符串（未知帧返回 `"unknown"`）。
    #[must_use]
    pub fn kind(&self) -> &'static str {
        match self {
            Self::Hello { .. } => "hello",
            Self::Message { .. } => "message",
            Self::Read { .. } => "read",
            Self::Typing { .. } => "typing",
            Self::State { .. } => "state",
            Self::Closed { .. } => "closed",
            Self::Friend { .. } => "friend",
            Self::DeviceRequest { .. } => "device_request",
            Self::Unknown => "unknown",
        }
    }

    /// 是否为协议已定义的 7 类已知帧。
    #[must_use]
    pub fn is_known(&self) -> bool {
        !matches!(self, Self::Unknown)
    }
}

/// 帧解析错误：只有 JSON 语法/结构错误与「非 data 行」两类。
#[derive(Debug, thiserror::Error)]
pub enum FrameParseError {
    /// 该行不是 SSE `data:` 帧（空行 / 注释心跳 / 其它字段行）。
    #[error("SSE 行不是 data 帧：{line}")]
    NotDataLine {
        /// 原始行（截断前）。
        line: String,
    },
    /// 帧 JSON 不合法或字段结构不匹配。
    #[error("帧 JSON 解析失败：{0}")]
    Json(#[from] serde_json::Error),
}

/// 解析一帧 `data:` JSON。
///
/// 未知 `kind` 返回 [`Frame::Unknown`]（不是错误）；JSON 语法错误返回
/// [`FrameParseError::Json`]。
pub fn parse_frame(data: &str) -> Result<Frame, FrameParseError> {
    Ok(serde_json::from_str(data)?)
}

/// 解析一行 SSE 文本（自动剥离 `data:` 前缀与尾部 `\r`）。
///
/// 非 `data:` 行（心跳/空行/被禁止的 `event:` 等）返回
/// [`FrameParseError::NotDataLine`]，由调用方决定忽略。
pub fn parse_data_line(line: &str) -> Result<Frame, FrameParseError> {
    let without_cr = line.strip_suffix('\r').unwrap_or(line);
    let data = without_cr
        .strip_prefix(SSE_DATA_PREFIX)
        .ok_or_else(|| FrameParseError::NotDataLine {
            line: without_cr.to_owned(),
        })?
        .trim_start();
    parse_frame(data)
}

/// 是否为 SSE 注释/心跳行（以 `:` 开头，不做任何状态处理）。
#[must_use]
pub fn is_heartbeat_line(line: &str) -> bool {
    line.trim_start().starts_with(SSE_HEARTBEAT_PREFIX)
}
