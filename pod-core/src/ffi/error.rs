//! 跨边界错误 `FfiError`（core/03 §6.3；android/05 §2）。
//!
//! 生成物：Kotlin `sealed class FfiException`，每个变体一个 `Exception` 子类，
//! `Result::Err` 在 Kotlin 侧**抛异常**（不是返回 `Result`，android/05 §2.1）。
//! （UniFFI 的 Kotlin 命名规则会把以 `Error` 结尾的类型名改写为 `…Exception`：
//! Rust 的 `FfiError` → Kotlin `FfiException`，变体名不变。）
//!
//! 映射原则：
//!
//! - 对 [`CoreError`] 做**穷尽匹配**：内核新增变体时编译期强制同步，不静默降级；
//! - 保留服务端 `code` / `status` / `retryable` / `details`（`details` 用 JSON 文本，
//!   避免 Kotlin 依赖深层 record 形状；android/05 §2.2）；
//! - **不翻译** `message`（中文文案由 UI 生成，core/01 §8）；
//! - `Internal` 只带 `incident_id`，不带堆栈/参数/panic 文本（core/03 §8）。
//!
//! 命名约束（Kotlin 生成物）：错误变体字段**不得叫 `message`**。uniffi 0.33 的非 flat
//! 错误模板会给每个变体生成 `override val message`（拼字段 Display 串），与同名字段
//! `val message: String` 在 Kotlin 侧冲突；因此服务端/本地文案字段改用
//! `server_message` / `detail`（语义不变，仍原样透传）。
//!
//! Kotlin 侧必须用 `when (e) { is FfiException.Protocol -> … }` 穷尽分支，
//! 禁止 `catch (e: Exception)` 后静默（android/05 §2.4）。

use crate::error::{AuthRequiredReason, CoreError, TransportKind};

/// 本地错误域（`Config`/`Storage`/`Crypto` 三类合并为 `Local { kind }`，core/03 §6.3）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, uniffi::Enum)]
pub enum FfiLocalErrorKind {
    /// 启动/配置非法（宿主修正配置后重试）。
    Config,
    /// 本地存储错误（库损坏/迁移失败等）。
    Storage,
    /// 设备密钥/加密错误（`Crypto` 时 UI 引导重新注册设备）。
    Crypto,
}

/// 跨边界唯一错误类型（Kotlin 生成 `FfiException` sealed class）。
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error, uniffi::Error)]
pub enum FfiError {
    /// 内核未就绪（未登录/切换中/已停止）。
    #[error("not ready: {reason}")]
    NotReady {
        /// 具体原因（非用户文案）。
        reason: String,
    },
    /// 操作被取消（静默收尾）。
    #[error("cancelled")]
    Cancelled,
    /// 队列满（退避后重试）。
    #[error("backpressure: {reason}")]
    Backpressure {
        /// 队列/背压说明（非用户文案）。
        reason: String,
    },
    /// 本地错误（`kind` 供 UI 分支；`detail` 只用于日志/诊断）。
    #[error("local error: {detail}")]
    Local {
        /// 本地错误域。
        kind: FfiLocalErrorKind,
        /// 可读说明（不含机密；不直接展示给用户）。
        detail: String,
    },
    /// 服务端失败信封（保留原始 `status`/`code`/`message`/`details`）。
    #[error("server error {status} {code}: {server_message}")]
    Protocol {
        /// 机读错误码（权威为协议草案 §1.5，原样透传）。
        code: String,
        /// HTTP 状态码。
        status: i32,
        /// 服务端文案（原样保留，UI 决定展示方式）。
        server_message: String,
        /// 是否值得退避重试。
        retryable: bool,
        /// `details` 白名单的 JSON 文本（可选；Kotlin 侧按需解析）。
        details: Option<String>,
    },
    /// 传输/网络错误（`kind` 为稳定标签，见 [`transport_kind_tag`]）。
    #[error("transport error ({kind}): {detail}")]
    Transport {
        /// 稳定标签：`connect` / `timeout` / `http` / `sse` / `decode` / `cancelled`。
        kind: String,
        /// 具体信息（不含敏感数据）。
        detail: String,
        /// 是否值得退避重试。
        retryable: bool,
    },
    /// 协议版本不匹配（拒绝登录，UI 提示升级）。
    #[error("version mismatch: expected {expected}, got {got}")]
    VersionMismatch {
        /// 期望协议版本（4）。
        expected: u32,
        /// 实际协议版本。
        got: u32,
    },
    /// 需要重新认证（`reason` 为稳定标签，见 [`auth_reason_tag`]）。
    #[error("auth required: {reason}")]
    AuthRequired {
        /// 稳定标签（`closed:<reason>` 形式表示服务端终态断开）。
        reason: String,
    },
    /// 内部错误（只给 incident id 供上报关联日志；不暴露堆栈/内部细节）。
    #[error("internal error (incident {incident_id})")]
    Internal {
        /// 事故 id（不含堆栈/参数）。
        incident_id: String,
    },
}

impl From<CoreError> for FfiError {
    /// `CoreError` → `FfiError` 的**穷尽**映射（core/03 §6.3 映射表；android/05 §2.4）。
    fn from(error: CoreError) -> Self {
        match error {
            CoreError::NotReady { reason } => Self::NotReady { reason },
            CoreError::Cancelled => Self::Cancelled,
            CoreError::Backpressure(reason) => Self::Backpressure { reason },
            CoreError::Config(message) => Self::Local {
                kind: FfiLocalErrorKind::Config,
                detail: message,
            },
            CoreError::Storage(message) => Self::Local {
                kind: FfiLocalErrorKind::Storage,
                detail: message,
            },
            CoreError::Crypto(message) => Self::Local {
                kind: FfiLocalErrorKind::Crypto,
                detail: message,
            },
            CoreError::Protocol {
                status,
                code,
                message,
                retryable,
                details,
            } => Self::Protocol {
                code,
                status: i32::from(status),
                server_message: message,
                retryable,
                // `details` 是白名单结构（协议草案 §1.2）；序列化失败只可能是内部 bug，
                // 退化为空对象，不把错误本身再变成一个错误（避免错误处理递归）。
                details: details.map(|details| {
                    serde_json::to_string(&details).unwrap_or_else(|_| "{}".to_owned())
                }),
            },
            CoreError::Transport {
                kind,
                message,
                retryable,
            } => Self::Transport {
                kind: transport_kind_tag(&kind).to_owned(),
                detail: message,
                retryable,
            },
            CoreError::VersionMismatch { expected, got } => Self::VersionMismatch { expected, got },
            CoreError::AuthRequired { reason } => Self::AuthRequired {
                reason: auth_reason_tag(reason),
            },
            CoreError::Internal { incident_id } => Self::Internal { incident_id },
        }
    }
}

impl From<uniffi::UnexpectedUniFFICallbackError> for FfiError {
    /// foreign trait（`KeyStore`/`Paths` 等平台注入，后续 P4 追加）回调里的 Kotlin 异常会
    /// 被 UniFFI 转成该类型；**不实现 `From` 时生成代码会 panic**（android/05 §3.2 第 1 条）。
    ///
    /// 这里只保留稳定 incident 标签：回调文案可能含 Kotlin 异常细节，不跨边界回显
    /// （core/03 §8 脱敏），排障走宿主日志。
    fn from(_error: uniffi::UnexpectedUniFFICallbackError) -> Self {
        Self::Internal {
            incident_id: "ffi-callback-error".to_owned(),
        }
    }
}

/// `TransportKind` → 稳定标签（Kotlin 按标签分支，不依赖内核中文 `Display`）。
#[must_use]
pub fn transport_kind_tag(kind: &TransportKind) -> &'static str {
    match kind {
        TransportKind::Connect => "connect",
        TransportKind::Timeout => "timeout",
        TransportKind::Http => "http",
        TransportKind::Sse => "sse",
        TransportKind::Decode => "decode",
        TransportKind::Cancelled => "cancelled",
    }
}

/// `AuthRequiredReason` → 稳定标签；`Other(raw)` 原样透传（内核保留的机读串）。
///
/// 服务端终态断开（`Closed(reason)`）编码为 `closed:<reason>`，`reason` 取协议线上串
/// （草案 §5.5，13 项冻结；未知取值原样保留，core/02 §5 前向兼容）。
#[must_use]
pub fn auth_reason_tag(reason: AuthRequiredReason) -> String {
    match reason {
        AuthRequiredReason::TokenRejected => "token_rejected".to_owned(),
        AuthRequiredReason::DeviceRevoked => "device_revoked".to_owned(),
        AuthRequiredReason::AccountTerminated => "account_terminated".to_owned(),
        AuthRequiredReason::VersionMismatch => "version_mismatch".to_owned(),
        AuthRequiredReason::LoginRequired => "login_required".to_owned(),
        AuthRequiredReason::Closed(closed) => format!("closed:{}", closed.as_str()),
        AuthRequiredReason::Other(raw) => raw,
    }
}
