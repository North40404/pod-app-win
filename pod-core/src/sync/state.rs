//! 连接状态机与 `hello` 校验（core/02 §6.3/§6.4/§9）。
//!
//! 状态集合是 core/02 §9 的 8 个阶段（`Idle` 在本模块命名为 `Offline`，与任务口径一致）：
//!
//! ```text
//! Offline → Connecting → Handshaking → CatchingUp → Online
//!                ↘            ↘             ↘
//!                 └────────────┴─────────────┴→ Backoff / Degraded → Connecting
//! 任何阶段 → Terminal（致命 closed / 401 / 协议版本不符 / 宿主登出）
//! ```
//!
//! 计数器语义：`reconnect_attempt` 每次失败/断流 +1、`hello` 成功归零（退避阶梯用它）；
//! `consecutive_failures` 与 `hello_failures` 分别驱动 `Degraded` 的两条阈值；
//! `first_failure_at` 用于「持续 >5min → Degraded」。

use std::time::Instant;

use crate::error::AuthRequiredReason;
use crate::protocol::PROTOCOL_VERSION;
use crate::protocol::frames::{ClosedReason, Frame, ReconnectPolicy};
use crate::protocol::types::Role;

use super::backoff::FailureKind;
use super::{DEGRADED_DURATION_LIMIT, DEGRADED_FAILURE_LIMIT, HELLO_FAILURE_LIMIT};

/// 同步连接阶段（core/02 §9；`Offline` 对应该文档的 `Idle`）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum SyncPhase {
    /// 未连接（启动/主动停止/登出）；「离线」，可写草稿入 outbox。
    Offline,
    /// 建连中（TCP/TLS/HTTP 请求）。
    Connecting,
    /// 等待首帧 `hello`。
    Handshaking,
    /// 补发/补拉中（`hello.replaying=true` 到 `state{replay_complete}`）。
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

impl SyncPhase {
    /// 线格式/诊断标签（snake_case）。
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Offline => "offline",
            Self::Connecting => "connecting",
            Self::Handshaking => "handshaking",
            Self::CatchingUp => "catching_up",
            Self::Online => "online",
            Self::Backoff => "backoff",
            Self::Degraded => "degraded",
            Self::Terminal => "terminal",
        }
    }

    /// 是否已连上（含补发中的 `CatchingUp`）。
    #[must_use]
    pub const fn is_connected(self) -> bool {
        matches!(self, Self::CatchingUp | Self::Online)
    }

    /// 是否处于「可实时收发」的 `Online`。
    #[must_use]
    pub const fn is_online(self) -> bool {
        matches!(self, Self::Online)
    }

    /// 是否终态（不再自动重连）。
    #[must_use]
    pub const fn is_terminal(self) -> bool {
        matches!(self, Self::Terminal)
    }
}

impl std::fmt::Display for SyncPhase {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

/// 连接状态机（纯逻辑，时间点由调用方注入，便于测试）。
///
/// 只维护**状态与计数**；实际的 socket/HTTP 生命周期在 [`SseClient`](super::SseClient)。
#[derive(Debug, Clone)]
pub struct SyncMachine {
    phase: SyncPhase,
    reconnect_attempt: u32,
    consecutive_failures: u32,
    hello_failures: u32,
    first_failure_at: Option<Instant>,
    last_hello_rev: Option<i64>,
    replaying: bool,
}

impl SyncMachine {
    /// 初始 `Offline`（重启后不假装在线，core/02 §9）。
    #[must_use]
    pub fn new() -> Self {
        Self {
            phase: SyncPhase::Offline,
            reconnect_attempt: 0,
            consecutive_failures: 0,
            hello_failures: 0,
            first_failure_at: None,
            last_hello_rev: None,
            replaying: false,
        }
    }

    /// 当前阶段。
    #[must_use]
    pub fn phase(&self) -> SyncPhase {
        self.phase
    }

    /// 当前重连尝试序号（退避阶梯输入；`hello` 成功归零）。
    #[must_use]
    pub fn reconnect_attempt(&self) -> u32 {
        self.reconnect_attempt
    }

    /// 连续失败次数（`Degraded` 阈值）。
    #[must_use]
    pub fn consecutive_failures(&self) -> u32 {
        self.consecutive_failures
    }

    /// 连续「未收到 hello 即断流」次数。
    #[must_use]
    pub fn hello_failures(&self) -> u32 {
        self.hello_failures
    }

    /// 最近一次 `hello.rev`（与本地 `rev` 比较后决定是否拉 `/sync`）。
    #[must_use]
    pub fn last_hello_rev(&self) -> Option<i64> {
        self.last_hello_rev
    }

    /// 本连接是否处于补发阶段（`hello.replaying=true` 到 `replay_complete`）。
    #[must_use]
    pub fn is_replaying(&self) -> bool {
        self.replaying
    }

    /// 开始一次建连：`Offline`/`Backoff`/`Degraded` → `Connecting`；`Terminal` 不变。
    pub fn start(&mut self, _now: Instant) -> SyncPhase {
        if self.phase.is_terminal() {
            return self.phase;
        }
        self.phase = SyncPhase::Connecting;
        self.replaying = false;
        self.phase
    }

    /// TCP/TLS/HTTP 响应成功 → `Handshaking`（等待 `hello`）。
    pub fn handshake_ok(&mut self) -> SyncPhase {
        if matches!(self.phase, SyncPhase::Connecting) {
            self.phase = SyncPhase::Handshaking;
        }
        self.phase
    }

    /// 收到合法 `hello`：**退避阶梯与 hello 计数归零**（core/02 §6.4「hello 成功后归零」）；
    /// `replaying=true` → `CatchingUp`，否则直接 `Online`。
    ///
    /// 注意：`consecutive_failures`（连续失败 streak）**不**在此归零——连接刚建起就断的
    /// 抖动要靠它累计到 10 次进 `Degraded`；稳定在线一段时间后由
    /// [`Self::mark_stable`] 归零（监督器按 `STABLE_ONLINE_RESET` 调用）。
    pub fn hello(&mut self, _now: Instant, replaying: bool, rev: i64) -> SyncPhase {
        self.reconnect_attempt = 0;
        self.hello_failures = 0;
        self.last_hello_rev = Some(rev);
        self.replaying = replaying;
        self.phase = if replaying {
            SyncPhase::CatchingUp
        } else {
            SyncPhase::Online
        };
        self.phase
    }

    /// 收到 `state{reason:"replay_complete"}`：`CatchingUp` → `Online`。
    pub fn replay_complete(&mut self, _now: Instant) -> SyncPhase {
        if matches!(self.phase, SyncPhase::CatchingUp) {
            self.phase = SyncPhase::Online;
        }
        self.replaying = false;
        self.phase
    }

    /// 连接稳定在线（≥ `STABLE_ONLINE_RESET`）后调用：失败 streak 归零（core/02 §6.4）。
    pub fn mark_stable(&mut self) {
        self.consecutive_failures = 0;
        self.first_failure_at = None;
        self.hello_failures = 0;
    }

    /// 进入终态（不可重试失败 / 会话失效 / 401）：停止重连，等宿主重新登录。
    pub fn terminate(&mut self) -> SyncPhase {
        self.phase = SyncPhase::Terminal;
        self.replaying = false;
        self.phase
    }

    /// 失败/断流：累计计数并进 `Backoff`；达到 `Degraded` 阈值进 `Degraded`；
    /// 不可重试的失败 → `Terminal`。
    pub fn on_failure(&mut self, now: Instant, kind: FailureKind) -> SyncPhase {
        if !kind.is_retryable() {
            self.phase = SyncPhase::Terminal;
            self.replaying = false;
            return self.phase;
        }
        let was_handshaking = matches!(self.phase, SyncPhase::Connecting | SyncPhase::Handshaking);
        self.reconnect_attempt = self.reconnect_attempt.saturating_add(1);
        self.consecutive_failures = self.consecutive_failures.saturating_add(1);
        if was_handshaking {
            self.hello_failures = self.hello_failures.saturating_add(1);
        }
        let first_failure_at = *self.first_failure_at.get_or_insert(now);
        let lasted_too_long =
            now.saturating_duration_since(first_failure_at) > DEGRADED_DURATION_LIMIT;
        let degraded = self.consecutive_failures >= DEGRADED_FAILURE_LIMIT
            || self.hello_failures >= HELLO_FAILURE_LIMIT
            || lasted_too_long;
        self.replaying = false;
        self.phase = if degraded {
            SyncPhase::Degraded
        } else {
            SyncPhase::Backoff
        };
        self.phase
    }

    /// `closed` 帧后按重连策略迁移（core/02 §6.4，13 项冻结表）。
    ///
    /// `new_token_available` 仅对 [`ReconnectPolicy::ReconnectIfNewToken`] 有意义：
    /// 已持新 token → `Backoff`（立即重连），否则 `Terminal`。
    pub fn on_closed(&mut self, policy: ReconnectPolicy, new_token_available: bool) -> SyncPhase {
        self.replaying = false;
        self.phase = match policy {
            ReconnectPolicy::Terminal => SyncPhase::Terminal,
            ReconnectPolicy::Backoff => {
                self.reconnect_attempt = self.reconnect_attempt.saturating_add(1);
                SyncPhase::Backoff
            }
            ReconnectPolicy::ReconnectIfNewToken => {
                if new_token_available {
                    self.reconnect_attempt = self.reconnect_attempt.saturating_add(1);
                    SyncPhase::Backoff
                } else {
                    SyncPhase::Terminal
                }
            }
        };
        self.phase
    }

    /// 宿主主动停止（登出/换账号/关闭）：→ `Offline`。
    pub fn stop(&mut self) -> SyncPhase {
        self.phase = SyncPhase::Offline;
        self.replaying = false;
        self.phase
    }
}

impl Default for SyncMachine {
    fn default() -> Self {
        Self::new()
    }
}

/// `hello` 校验的期望值（来自本地会话：账号/设备/角色）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HelloExpectation {
    /// 期望账号。
    pub account_id: String,
    /// 期望设备（每设备游标归属）。
    pub device_id: String,
    /// 期望角色（app / harness）。
    pub role: Role,
}

impl HelloExpectation {
    /// 由本地会话信息构造。
    #[must_use]
    pub fn new(role: Role, account_id: impl Into<String>, device_id: impl Into<String>) -> Self {
        Self {
            account_id: account_id.into(),
            device_id: device_id.into(),
            role,
        }
    }
}

/// 校验通过的 `hello` 摘要。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HelloInfo {
    /// 协议版本（已校验 == 4）。
    pub protocol: u32,
    /// 连接角色。
    pub role: Role,
    /// 账号 id。
    pub account_id: String,
    /// 设备 id。
    pub device_id: String,
    /// 账号共享结构版本。
    pub rev: i64,
    /// 服务端时钟（毫秒）。
    pub server_time: i64,
    /// 本次连接是否在补发。
    pub replaying: bool,
    /// 每会话补发上限（默认 500）。
    pub replay_max: u32,
    /// harness 连接才有。
    pub harness_id: Option<String>,
}

/// `hello` 校验失败（core/02 §6.3）。
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum HelloError {
    /// 首帧不是 `hello`（服务端顺序契约破坏）。
    #[error("首帧不是 hello（实际 kind={0}）")]
    FirstFrameNotHello(String),
    /// `hello.protocol != 4`（须与 `GET /info.protocol` 一致）。
    #[error("协议版本不匹配：期望 {expected}，实际 {got}")]
    VersionMismatch {
        /// 期望版本（4）。
        expected: u32,
        /// 服务端声明版本。
        got: u32,
    },
    /// 账号不一致（本地会话失效）。
    #[error("hello 账号不一致：期望 {expected}，实际 {got}")]
    AccountMismatch {
        /// 本地账号。
        expected: String,
        /// 服务端账号。
        got: String,
    },
    /// 设备不一致（本地设备绑定失效）。
    #[error("hello 设备不一致：期望 {expected}，实际 {got}")]
    DeviceMismatch {
        /// 本地设备。
        expected: String,
        /// 服务端设备。
        got: String,
    },
    /// 角色不一致。
    #[error("hello 角色不一致：期望 {expected}，实际 {got}")]
    RoleMismatch {
        /// 本地角色。
        expected: Role,
        /// 服务端角色。
        got: Role,
    },
    /// harness 连接缺 `harnessId`。
    #[error("harness 的 hello 缺少 harnessId")]
    MissingHarnessId,
}

impl HelloError {
    /// 是否应直接触发 `AuthRequired`（会话失效/版本不符），而非重连。
    #[must_use]
    pub fn auth_required_reason(&self) -> Option<AuthRequiredReason> {
        match self {
            Self::VersionMismatch { .. } => Some(AuthRequiredReason::VersionMismatch),
            Self::AccountMismatch { .. }
            | Self::DeviceMismatch { .. }
            | Self::RoleMismatch { .. }
            | Self::MissingHarnessId => Some(AuthRequiredReason::TokenRejected),
            Self::FirstFrameNotHello(_) => None,
        }
    }
}

/// 校验首帧 `hello`（core/02 §6.3：协议版本、role/accountId/deviceId 与本地一致）。
pub fn validate_hello(frame: &Frame, expected: &HelloExpectation) -> Result<HelloInfo, HelloError> {
    let Frame::Hello {
        protocol,
        role,
        account_id,
        device_id,
        rev,
        server_time,
        replaying,
        replay_max,
        harness_id,
        ..
    } = frame
    else {
        return Err(HelloError::FirstFrameNotHello(frame.kind().to_owned()));
    };
    if *protocol != PROTOCOL_VERSION {
        return Err(HelloError::VersionMismatch {
            expected: PROTOCOL_VERSION,
            got: *protocol,
        });
    }
    if account_id != &expected.account_id {
        return Err(HelloError::AccountMismatch {
            expected: expected.account_id.clone(),
            got: account_id.clone(),
        });
    }
    if device_id != &expected.device_id {
        return Err(HelloError::DeviceMismatch {
            expected: expected.device_id.clone(),
            got: device_id.clone(),
        });
    }
    if role != &expected.role {
        return Err(HelloError::RoleMismatch {
            expected: expected.role.clone(),
            got: role.clone(),
        });
    }
    if expected.role == Role::Harness && harness_id.is_none() {
        return Err(HelloError::MissingHarnessId);
    }
    Ok(HelloInfo {
        protocol: *protocol,
        role: role.clone(),
        account_id: account_id.clone(),
        device_id: device_id.clone(),
        rev: *rev,
        server_time: *server_time,
        replaying: *replaying,
        replay_max: *replay_max,
        harness_id: harness_id.clone(),
    })
}

/// `closed.reason` → 需要转发的 `AuthRequired` 原因；退避类与 token 轮换类返回 `None`
/// （core/02 §6.4 13 项表）。
#[must_use]
pub fn auth_required_for_closed(reason: &ClosedReason) -> Option<AuthRequiredReason> {
    match reason {
        ClosedReason::Banned | ClosedReason::AccountDeleted | ClosedReason::AccountRecovered => {
            Some(AuthRequiredReason::AccountTerminated)
        }
        ClosedReason::DeviceRevoked => Some(AuthRequiredReason::DeviceRevoked),
        ClosedReason::TokenRotated | ClosedReason::TokenReplaced => None,
        ClosedReason::SlowConsumer
        | ClosedReason::ConnectionLimit
        | ClosedReason::ServerShutdown => None,
        ClosedReason::TokenRevoked
        | ClosedReason::PasswordChanged
        | ClosedReason::Logout
        | ClosedReason::HarnessDeleted
        | ClosedReason::Unknown(_) => Some(AuthRequiredReason::Closed(reason.clone())),
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use super::*;
    use crate::protocol::fixtures::Fixtures;
    use crate::protocol::frames::{ClosedReason, parse_frame};

    fn t0() -> Instant {
        Instant::now()
    }

    fn app_expectation() -> HelloExpectation {
        HelloExpectation::new(Role::App, "acc0000000001", "d1")
    }

    fn hello_with(
        protocol: u32,
        role: Role,
        account_id: &str,
        device_id: &str,
        replaying: bool,
    ) -> Frame {
        Frame::Hello {
            protocol,
            role,
            account_id: account_id.to_owned(),
            device_id: device_id.to_owned(),
            rev: 100,
            server_time: 1_766_580_000_000,
            replaying,
            replay_max: 500,
            harness_id: None,
            agents: None,
            heartbeat_interval_sec: None,
            offline_after_sec: None,
        }
    }

    fn hello_frame(replaying: bool) -> Frame {
        hello_with(
            PROTOCOL_VERSION,
            Role::App,
            "acc0000000001",
            "d1",
            replaying,
        )
    }

    #[test]
    fn happy_path_goes_online_without_replay() {
        let now = t0();
        let mut machine = SyncMachine::new();
        assert_eq!(machine.phase(), SyncPhase::Offline);
        assert_eq!(machine.start(now), SyncPhase::Connecting);
        assert_eq!(machine.handshake_ok(), SyncPhase::Handshaking);
        let info = validate_hello(&hello_frame(false), &app_expectation()).expect("合法 hello");
        assert!(!info.replaying);
        assert_eq!(
            machine.hello(now, info.replaying, info.rev),
            SyncPhase::Online
        );
        assert_eq!(machine.phase(), SyncPhase::Online);
        assert_eq!(machine.last_hello_rev(), Some(100));
    }

    #[test]
    fn replay_path_enters_catching_up_then_online() {
        let now = t0();
        let mut machine = SyncMachine::new();
        machine.start(now);
        machine.handshake_ok();
        let info = validate_hello(&hello_frame(true), &app_expectation()).expect("合法 hello");
        assert_eq!(
            machine.hello(now, info.replaying, info.rev),
            SyncPhase::CatchingUp
        );
        assert!(machine.is_replaying());
        assert_eq!(machine.replay_complete(now), SyncPhase::Online);
        assert!(!machine.is_replaying());
    }

    #[test]
    fn backoff_attempts_increment_then_reset_on_hello() {
        let t = t0();
        let mut machine = SyncMachine::new();
        assert_eq!(machine.start(t), SyncPhase::Connecting);
        assert_eq!(
            machine.on_failure(t, FailureKind::Connect),
            SyncPhase::Backoff
        );
        assert_eq!(machine.reconnect_attempt(), 1);
        assert_eq!(machine.start(t), SyncPhase::Connecting);
        assert_eq!(
            machine.on_failure(t, FailureKind::Timeout),
            SyncPhase::Backoff
        );
        assert_eq!(machine.reconnect_attempt(), 2);
        assert_eq!(machine.consecutive_failures(), 2);
        machine.start(t);
        machine.handshake_ok();
        machine.hello(t, false, 7);
        // hello 成功只归零退避阶梯；失败 streak 由 `mark_stable` 归零（防连接抖动）。
        assert_eq!(machine.reconnect_attempt(), 0);
        assert_eq!(machine.consecutive_failures(), 2);
        machine.mark_stable();
        assert_eq!(machine.consecutive_failures(), 0);
    }

    #[test]
    fn three_missing_hellos_enter_degraded() {
        let t = t0();
        let mut machine = SyncMachine::new();
        // 第 1、2 次无 hello 仍按普通退避；第 3 次达到阈值 → Degraded（core/02 §6.3）。
        for index in 1..HELLO_FAILURE_LIMIT {
            machine.start(t);
            assert_eq!(
                machine.on_failure(t, FailureKind::HelloTimeout),
                SyncPhase::Backoff,
                "index={index}"
            );
        }
        machine.start(t);
        assert_eq!(
            machine.on_failure(t, FailureKind::HelloTimeout),
            SyncPhase::Degraded
        );
        assert_eq!(machine.hello_failures(), HELLO_FAILURE_LIMIT);
        assert_eq!(machine.phase(), SyncPhase::Degraded);
    }

    #[test]
    fn ten_consecutive_failures_enter_degraded() {
        // 抖动场景：每次都能收到 hello 但流随即断开 → 失败 streak 累计到 10 进 Degraded
        // （hello 不重置 streak，只有稳定在线 `STABLE_ONLINE_RESET` 后才重置）。
        let t = t0();
        let mut machine = SyncMachine::new();
        for index in 1..=DEGRADED_FAILURE_LIMIT {
            machine.start(t);
            machine.handshake_ok();
            machine.hello(t, false, 1);
            let phase = machine.on_failure(t, FailureKind::Stream);
            if index < DEGRADED_FAILURE_LIMIT {
                assert_eq!(phase, SyncPhase::Backoff, "index={index}");
            } else {
                assert_eq!(phase, SyncPhase::Degraded, "index={index}");
            }
        }
    }

    #[test]
    fn mark_stable_resets_failure_streak() {
        let t = t0();
        let mut machine = SyncMachine::new();
        for _ in 0..3 {
            machine.start(t);
            machine.handshake_ok();
            machine.hello(t, false, 1);
            machine.on_failure(t, FailureKind::Stream);
        }
        assert_eq!(machine.consecutive_failures(), 3);
        machine.mark_stable();
        assert_eq!(machine.consecutive_failures(), 0);
        assert_eq!(machine.hello_failures(), 0);
    }

    #[test]
    fn long_failure_window_enters_degraded() {
        let t = t0();
        let mut machine = SyncMachine::new();
        machine.start(t);
        machine.on_failure(t, FailureKind::Stream);
        let later = t + DEGRADED_DURATION_LIMIT + Duration::from_secs(1);
        machine.start(later);
        assert_eq!(
            machine.on_failure(later, FailureKind::Stream),
            SyncPhase::Degraded
        );
    }

    #[test]
    fn non_retryable_failure_is_terminal() {
        let t = t0();
        let mut machine = SyncMachine::new();
        machine.start(t);
        assert_eq!(
            machine.on_failure(t, FailureKind::HttpClient),
            SyncPhase::Terminal
        );
        assert!(machine.phase().is_terminal());
    }

    #[test]
    fn hello_validation_rejects_mismatches() {
        let expected = app_expectation();
        let info = validate_hello(&hello_frame(false), &expected).expect("合法 hello");
        assert!(!info.replaying);
        assert_eq!(info.rev, 100);
        assert_eq!(info.role, Role::App);

        assert!(matches!(
            validate_hello(
                &hello_with(3, Role::App, "acc0000000001", "d1", false),
                &expected
            ),
            Err(HelloError::VersionMismatch {
                expected: 4,
                got: 3
            })
        ));
        assert!(matches!(
            validate_hello(
                &hello_with(
                    PROTOCOL_VERSION,
                    Role::Harness,
                    "acc0000000001",
                    "d1",
                    false
                ),
                &expected
            ),
            Err(HelloError::RoleMismatch { .. })
        ));
        assert!(matches!(
            validate_hello(
                &hello_with(PROTOCOL_VERSION, Role::App, "acc0000000002", "d1", false),
                &expected
            ),
            Err(HelloError::AccountMismatch { .. })
        ));
        assert!(matches!(
            validate_hello(
                &hello_with(PROTOCOL_VERSION, Role::App, "acc0000000001", "d9", false),
                &expected
            ),
            Err(HelloError::DeviceMismatch { .. })
        ));
        assert!(
            HelloError::VersionMismatch {
                expected: 4,
                got: 3
            }
            .auth_required_reason()
            .is_some()
        );

        let state_frame = parse_frame(r#"{"kind":"state","rev":100,"reason":"replay_complete"}"#)
            .expect("state 帧");
        assert!(matches!(
            validate_hello(&state_frame, &expected),
            Err(HelloError::FirstFrameNotHello(_))
        ));
    }

    #[test]
    fn harness_hello_requires_harness_id() {
        let harness_hello = hello_with(
            PROTOCOL_VERSION,
            Role::Harness,
            "acc0000000001",
            "d3",
            false,
        );
        let expected = HelloExpectation::new(Role::Harness, "acc0000000001", "d3");
        assert!(matches!(
            validate_hello(&harness_hello, &expected),
            Err(HelloError::MissingHarnessId)
        ));
    }

    /// 13 项 `closed.reason` → 重连策略（core/02 §6.4 冻结表），并抽查 `AuthRequired` 映射。
    #[test]
    fn closed_reason_table_maps_all_thirteen() {
        let fixtures = Fixtures::load().expect("共享 fixtures 应可加载");
        let pack = fixtures.pack("sse/01-frames").expect("sse/01-frames");
        let reasons = pack.raw_array("closedReasons");
        assert_eq!(reasons.len(), 13, "closed.reason 必须为 13 项");

        let mut terminal = 0;
        let mut backoff = 0;
        let mut rotate = 0;
        for value in reasons {
            let raw = value.as_str().expect("closed.reason 为字符串");
            let reason = ClosedReason::from_wire(raw);
            assert!(
                reason.is_known(),
                "fixtures 中的 reason 应为已知枚举：{raw}"
            );
            let mut machine = SyncMachine::new();
            match reason.reconnect_policy() {
                ReconnectPolicy::Terminal => {
                    terminal += 1;
                    assert_eq!(
                        machine.on_closed(ReconnectPolicy::Terminal, false),
                        SyncPhase::Terminal
                    );
                    assert!(
                        auth_required_for_closed(&reason).is_some(),
                        "终态 reason 应触发 AuthRequired：{raw}"
                    );
                }
                ReconnectPolicy::Backoff => {
                    backoff += 1;
                    assert_eq!(
                        machine.on_closed(ReconnectPolicy::Backoff, false),
                        SyncPhase::Backoff
                    );
                    assert!(
                        auth_required_for_closed(&reason).is_none(),
                        "退避 reason 不应触发 AuthRequired：{raw}"
                    );
                }
                ReconnectPolicy::ReconnectIfNewToken => {
                    rotate += 1;
                    assert_eq!(
                        machine.on_closed(ReconnectPolicy::ReconnectIfNewToken, true),
                        SyncPhase::Backoff
                    );
                    assert_eq!(
                        machine.on_closed(ReconnectPolicy::ReconnectIfNewToken, false),
                        SyncPhase::Terminal
                    );
                }
            }
        }
        assert_eq!((terminal, backoff, rotate), (8, 3, 2));
        assert_eq!(terminal + backoff + rotate, 13);
        assert_eq!(
            auth_required_for_closed(&ClosedReason::DeviceRevoked),
            Some(AuthRequiredReason::DeviceRevoked)
        );
        assert_eq!(
            auth_required_for_closed(&ClosedReason::Banned),
            Some(AuthRequiredReason::AccountTerminated)
        );
        assert_eq!(
            auth_required_for_closed(&ClosedReason::Unknown("internal".to_owned())),
            Some(AuthRequiredReason::Closed(ClosedReason::Unknown(
                "internal".to_owned()
            )))
        );
    }

    #[test]
    fn unknown_closed_reason_is_terminal() {
        let reason = ClosedReason::from_wire("internal");
        assert!(!reason.is_known());
        assert_eq!(reason.reconnect_policy(), ReconnectPolicy::Terminal);
        let mut machine = SyncMachine::new();
        assert_eq!(
            machine.on_closed(reason.reconnect_policy(), true),
            SyncPhase::Terminal
        );
    }

    #[test]
    fn stop_returns_offline_and_terminal_is_sticky() {
        let t = t0();
        let mut machine = SyncMachine::new();
        machine.start(t);
        machine.on_failure(t, FailureKind::HttpClient);
        assert_eq!(machine.stop(), SyncPhase::Offline);
        let mut terminal = SyncMachine::new();
        terminal.start(t);
        terminal.on_failure(t, FailureKind::Config);
        assert_eq!(terminal.start(t), SyncPhase::Terminal);
    }
}
