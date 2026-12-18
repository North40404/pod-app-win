//! 新设备入网（M2-a；ffi-contract §2.5/§3.1）：`DeviceEnrollmentInfo` 与 core 内存记录。
//!
//! # 语义（ffi-contract §2.5.1–§2.5.3）
//!
//! Android = 新设备（未登录）：`begin` 生成新设备密钥并创建服务端 pending → UI 展示
//! `fingerprint` 并轮询 `poll` → 老设备批准 → `complete` 轮询确认 `approved` 后走
//! 挑战登录（`pod-v4-login`，role=app）并 `commit_auth` 成为本机正式设备。
//!
//! # 安全约束
//!
//! - **`requestToken` 只在 core 内存**（[`PendingEnrollment::request_token`]，`Zeroizing`）：
//!   不落盘、不进日志/事件/**不跨 FFI**（[`DeviceEnrollmentInfo`] 无该字段）；
//! - 进程重启后 pending 记录丢失 → `poll`/`complete` 得 `device_request_not_found`（404，
//!   按终态处理），这是文档约定（不持久化 `requestToken`，核心安全约束优先）；
//! - 暂存设备密钥在 `begin` 时写入 `KeyStore`；`poll` 终态/`cancel`/`begin` 网络失败时删除；
//!   `complete` 成功后它成为正式设备密钥（保留），旧身份密钥 best-effort 删除。
//!
//! # 类型可见性
//!
//! - [`DeviceEnrollmentInfo`]：`pub`（`Core` 公开方法返回、FFI 映射；从 `crate::runtime` 导出）；
//! - [`PendingEnrollment`]：`pub(crate)`（`Core::pending_enrollments` 持有；字段 `pub(crate)`）。

use zeroize::Zeroizing;

use crate::crypto::KeyId;
use crate::net::SessionInfo;

/// 入网状态：等待老设备批准（服务端 `pending`）。
pub const STATE_PENDING: &str = "pending";
/// 入网状态：老设备已批准，可 `complete`。
pub const STATE_APPROVED: &str = "approved";
/// 入网状态（终态）：老设备拒绝。
pub const STATE_REJECTED: &str = "rejected";
/// 入网状态（终态）：超过 TTL 未批准。
pub const STATE_EXPIRED: &str = "expired";
/// 入网状态（终态）：被作废（如账号找回后）。
pub const STATE_INVALIDATED: &str = "invalidated";

/// `requestToken` 长度（128-bit → base64url 无填充 22 字符，服务端 v0.4 §6.1）。
pub const REQUEST_TOKEN_LEN: usize = 22;

/// 入网请求快照（跨 FFI 的 DTO 来源；**不含 `requestToken`**，ffi-contract §2.5.3）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DeviceEnrollmentInfo {
    /// 服务端请求 id（`dr{n}`）。
    pub request_id: String,
    /// 服务端预分配的设备 id（`d{n}`）。
    pub device_id: String,
    /// 设备名（服务端按 platform 分配的默认名；仅本地展示缓存；`begin` 时为空，`poll` 回填）。
    pub device_name: String,
    /// 16 位十六进制设备指纹（UI 展示，供老设备比对）。
    pub fingerprint: String,
    /// 线上状态串：`pending`/`approved`/`rejected`/`expired`/`invalidated`（未知原样保留）。
    pub state: String,
    /// 创建时间（毫秒；`begin` 用本地时钟，`poll` 用服务端 `createdAt`）。
    pub created_at: i64,
    /// 过期时间（毫秒；服务端下发）。
    pub expires_at: i64,
}

impl DeviceEnrollmentInfo {
    /// 是否终态（`rejected`/`expired`/`invalidated`；未知状态按非终态保留，供 UI 自行分支）。
    #[must_use]
    pub fn is_terminal(&self) -> bool {
        is_terminal_state(&self.state)
    }
}

/// 状态串是否服务端终态（`rejected`/`expired`/`invalidated`）。
#[must_use]
pub fn is_terminal_state(state: &str) -> bool {
    matches!(state, STATE_REJECTED | STATE_EXPIRED | STATE_INVALIDATED)
}

/// core 内存中的 pending 入网记录（**不持久化**；`Core::pending_enrollments` 持有）。
pub(crate) struct PendingEnrollment {
    /// 轮询凭证（22 字符；永不跨 FFI/日志；drop 清零）。
    pub(crate) request_token: Zeroizing<String>,
    /// 暂存/正式设备密钥的 `KeyStore` 查找键。
    pub(crate) key_id: KeyId,
    /// 发起入网的账号 id（13 字符 Crockford base32）。
    pub(crate) account_id: String,
    /// 服务端预分配的设备 id。
    pub(crate) device_id: String,
    /// 设备名（服务端默认名；仅展示缓存；`begin` 后为空，`poll` 回填）。
    pub(crate) device_name: String,
    /// 设备指纹（服务端下发）。
    pub(crate) fingerprint: String,
    /// 创建时间（毫秒）。
    pub(crate) created_at: i64,
    /// 过期时间（毫秒）。
    pub(crate) expires_at: i64,
    /// 线上状态串（初始 `pending`）。
    pub(crate) state: String,
    /// 仅 `complete` 成功后有值（幂等重入返回同一会话；`AuthOutcome.recovery_seed=None`）。
    pub(crate) completed: Option<SessionInfo>,
}

impl PendingEnrollment {
    /// 当前快照（不含 `requestToken`）；`request_id` 取 `HashMap` 键（记录内不重复存）。
    #[must_use]
    pub(crate) fn info(&self, request_id: &str) -> DeviceEnrollmentInfo {
        DeviceEnrollmentInfo {
            request_id: request_id.to_owned(),
            device_id: self.device_id.clone(),
            device_name: self.device_name.clone(),
            fingerprint: self.fingerprint.clone(),
            state: self.state.clone(),
            created_at: self.created_at,
            expires_at: self.expires_at,
        }
    }

    /// 是否已到终态（`rejected`/`expired`/`invalidated`）。
    #[must_use]
    pub(crate) fn is_terminal(&self) -> bool {
        is_terminal_state(&self.state)
    }

    /// 是否为「活跃 pending」（未完成、未终态/未知态、未过期）：`begin` 幂等判定与清理条件。
    #[must_use]
    pub(crate) fn is_active(&self, now_ms: i64) -> bool {
        self.completed.is_none()
            && (self.state == STATE_PENDING || self.state == STATE_APPROVED)
            && self.expires_at > now_ms
    }
}

impl std::fmt::Debug for PendingEnrollment {
    /// `Debug` 脱敏：`requestToken` 只输出存在性（不打印明文）。
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PendingEnrollment")
            .field("request_token", &"<redacted>")
            .field("key_id", &self.key_id)
            .field("account_id", &self.account_id)
            .field("device_id", &self.device_id)
            .field("device_name", &self.device_name)
            .field("fingerprint", &self.fingerprint)
            .field("created_at", &self.created_at)
            .field("expires_at", &self.expires_at)
            .field("state", &self.state)
            .field("completed", &self.completed.is_some())
            .finish()
    }
}

#[cfg(test)]
mod tests;
