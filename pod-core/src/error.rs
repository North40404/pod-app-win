//! 公共错误模型 `CoreError`（core/01 §8）。
//!
//! 公共 API 只暴露这一个枚举；模块内错误以 `#[from]` 收敛。分类语义：
//!
//! - 可重试：`Backpressure`、部分 `Protocol`/`Transport`；
//! - 需重新登录：`AuthRequired`；
//! - 终态/需提示：`VersionMismatch`、`Config`、`Storage`、`Crypto`、`Internal`。
//!
//! 内核**不生成中文用户文案**：服务端 `message` 原样保留由 UI 决定展示方式；
//! `code` 原样保留（权威为草案 §1.5），不翻译。

use std::fmt;

use crate::protocol::errors::{ErrorDetails, ServerError};
use crate::protocol::frames::ClosedReason;

/// 网络/传输错误种类（`Transport` 的细分，core/01 §8）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TransportKind {
    /// 连接建立失败（DNS/拒绝/池耗尽）。
    Connect,
    /// 连接/请求超时。
    Timeout,
    /// 响应不完整或非预期状态行/头。
    Http,
    /// SSE 流中断/半开/超限。
    Sse,
    /// 服务端返回非法 JSON/结构（协议破坏）。
    Decode,
    /// 被调用方取消。
    Cancelled,
}

impl fmt::Display for TransportKind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let label = match self {
            Self::Connect => "连接失败",
            Self::Timeout => "超时",
            Self::Http => "HTTP 错误",
            Self::Sse => "SSE 中断",
            Self::Decode => "解码失败",
            Self::Cancelled => "已取消",
        };
        f.write_str(label)
    }
}

/// 进入 `AuthRequired` 的原因（core/01 §11：token 吊销/版本不符/首次登录）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AuthRequiredReason {
    /// 服务端明确拒绝 token（401 `invalid_token` 等）。
    TokenRejected,
    /// 设备被吊销（`closed{device_revoked}` 或登录 403 `device_revoked`）。
    DeviceRevoked,
    /// 账号封禁/注销/找回等终态。
    AccountTerminated,
    /// 协议版本不匹配（`/info.protocol != 4`）。
    VersionMismatch,
    /// 首次使用/本地无凭据，需要登录。
    LoginRequired,
    /// 服务端 `closed` 帧给出的终态原因。
    Closed(ClosedReason),
    /// 其它原因（保留机读串）。
    Other(String),
}

impl fmt::Display for AuthRequiredReason {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::TokenRejected => f.write_str("token 被拒绝"),
            Self::DeviceRevoked => f.write_str("设备已被吊销"),
            Self::AccountTerminated => f.write_str("账号状态已终止"),
            Self::VersionMismatch => f.write_str("协议版本不匹配"),
            Self::LoginRequired => f.write_str("需要登录"),
            Self::Closed(reason) => write!(f, "服务端关闭连接：{reason}"),
            Self::Other(reason) => f.write_str(reason),
        }
    }
}

/// pod-core 公共错误（唯一对外枚举）。
#[derive(Debug, thiserror::Error)]
pub enum CoreError {
    /// 未登录/切换中调用命令（不可重试，UI 置灰或转登录）。
    #[error("内核尚未就绪：{reason}")]
    NotReady {
        /// 具体原因（非用户文案）。
        reason: String,
    },
    /// 取消任务（静默收尾）。
    #[error("操作已取消")]
    Cancelled,
    /// 队列满（退避后重试）。
    #[error("请求背压：{0}")]
    Backpressure(String),
    /// 配置非法（启动期）。
    #[error("配置错误：{0}")]
    Config(String),
    /// 本地存储错误（库损坏/迁移失败等）。
    #[error("本地存储错误：{0}")]
    Storage(String),
    /// 密钥/加密错误（不携带私钥等敏感数据）。
    #[error("密钥或加密错误：{0}")]
    Crypto(String),
    /// 服务端失败信封（保留原始 `status`/`code`/`message`/`details`）。
    #[error("服务端错误 {status} {code}：{message}")]
    Protocol {
        /// HTTP 状态码。
        status: u16,
        /// 机读错误码（草案 §1.5）。
        code: String,
        /// 服务端中文文案（原样保留，UI 决定展示）。
        message: String,
        /// 是否值得退避重试。
        retryable: bool,
        /// 可选 `details`（装箱以控制错误枚举体积）。
        details: Option<Box<ErrorDetails>>,
    },
    /// 传输/网络错误。
    #[error("网络错误（{kind}）：{message}")]
    Transport {
        /// 错误种类。
        kind: TransportKind,
        /// 具体信息（不含敏感数据）。
        message: String,
        /// 是否值得退避重试。
        retryable: bool,
    },
    /// 协议版本不匹配（拒绝登录，提示升级）。
    #[error("协议版本不匹配：期望 {expected}，实际 {got}")]
    VersionMismatch {
        /// 期望版本（4）。
        expected: u32,
        /// 实际版本。
        got: u32,
    },
    /// 需要重新认证（401/token 吊销/终态 closed）。
    #[error("需要重新认证：{reason}")]
    AuthRequired {
        /// 原因。
        reason: AuthRequiredReason,
    },
    /// 内部错误（不变量破坏/任务 panic；只给 incident_id 供上报）。
    #[error("内核内部错误（incident={incident_id}）")]
    Internal {
        /// 事故 id（日志关联用，不含堆栈）。
        incident_id: String,
    },
}

impl CoreError {
    /// 机读错误码：仅服务端失败信封有（`Protocol`），其它返回 `None`。
    #[must_use]
    pub fn code(&self) -> Option<&str> {
        match self {
            Self::Protocol { code, .. } => Some(code.as_str()),
            _ => None,
        }
    }

    /// 是否值得退避重试（core/01 §8）。
    #[must_use]
    pub fn is_retryable(&self) -> bool {
        match self {
            Self::Backpressure(_) => true,
            Self::Protocol { retryable, .. } | Self::Transport { retryable, .. } => *retryable,
            _ => false,
        }
    }

    /// 把「HTTP 状态码 + 失败信封」映射为 `CoreError`。
    ///
    /// - 401 → [`CoreError::AuthRequired`]（token 被拒绝，交给会话层单飞重登）；
    /// - 429/5xx → `Protocol { retryable: true }`；
    /// - 其它 4xx 业务错误 → `Protocol { retryable: false }`（保留 code 给 UI 分支）。
    #[must_use]
    pub fn from_server_error(status: u16, error: ServerError) -> Self {
        if status == 401 {
            return Self::AuthRequired {
                reason: AuthRequiredReason::TokenRejected,
            };
        }
        let retryable = matches!(status, 429 | 500 | 502 | 503 | 504);
        Self::Protocol {
            status,
            code: error.code,
            message: error.message,
            retryable,
            details: error.details.map(Box::new),
        }
    }
}

impl From<ServerError> for CoreError {
    fn from(error: ServerError) -> Self {
        Self::from_server_error(error.status, error)
    }
}
