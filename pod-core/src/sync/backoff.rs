//! 重连退避、失败分类与抖动（core/02 §6.3/§6.4）。
//!
//! 冻结口径：
//!
//! - 网络错误 / EOF / 超时：`1s → 2s → 4s → 8s → 16s → 30s` 上限，±20% 抖动；
//!   `hello` 成功**归零**（尝试序号由 [`SyncMachine`](super::SyncMachine) 维护）；
//! - HTTP 429：按 `Retry-After` 或 30s 退避（采纳上限 [`MAX_HONORED_RETRY_AFTER`]）；
//! - 连续失败 ≥10 / 持续 >5min → `Degraded`（继续指数退避，UI 提示「连接中断」）；
//! - 4xx 业务错误与配置错误不可重试 → `Terminal`（由会话层发 `AuthRequired`/错误事件）。
//!
//! 纯逻辑 + 注入抖动源：测试用 [`FixedJitter`]，生产用 [`SystemJitter`]（无全局 rand 依赖）。

use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use super::MAX_HONORED_RETRY_AFTER;
use super::state::SyncPhase;

/// 退避起始间隔（毫秒）。
pub const BASE_BACKOFF_MS: u64 = 1_000;

/// 退避上限（毫秒，core/02 §6.4 冻结）。
pub const MAX_BACKOFF_MS: u64 = 30_000;

/// 退避阶梯（毫秒）：1s→2s→4s→8s→16s→30s，之后恒为 30s。
const BACKOFF_STEPS_MS: [u64; 6] = [1_000, 2_000, 4_000, 8_000, 16_000, 30_000];

/// 429 无 `Retry-After` 时的默认退避（core/02 §6.4）。
const RATE_LIMIT_DEFAULT_MS: u64 = 30_000;

/// 失败种类（决定是否重试与退避方式）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FailureKind {
    /// 连接建立失败（DNS / 拒绝 / TLS）。
    Connect,
    /// 连接或读取超时。
    Timeout,
    /// SSE 流中断（EOF / 传输错误）。
    Stream,
    /// 45s 看门狗判定半开。
    Watchdog,
    /// 首帧 `hello` 15s 未到。
    HelloTimeout,
    /// 5xx（含 502/503/504）。
    HttpServer,
    /// 429 连接/请求限流。
    RateLimited,
    /// 其它 4xx（业务错误，不可重试）。
    HttpClient,
    /// 协议异常（非预期首帧 / 版本错误以外的结构破坏 / 非法 since 等）。
    Protocol,
    /// 本地配置错误（URL 非法等，不可重试）。
    Config,
}

impl FailureKind {
    /// 是否值得退避重试（4xx 业务与配置错误不重试）。
    #[must_use]
    pub const fn is_retryable(self) -> bool {
        !matches!(self, Self::HttpClient | Self::Config)
    }

    /// 诊断标签（不含用户文案）。
    #[must_use]
    pub const fn label(self) -> &'static str {
        match self {
            Self::Connect => "connect",
            Self::Timeout => "timeout",
            Self::Stream => "stream",
            Self::Watchdog => "watchdog",
            Self::HelloTimeout => "hello_timeout",
            Self::HttpServer => "http_server",
            Self::RateLimited => "rate_limited",
            Self::HttpClient => "http_client",
            Self::Protocol => "protocol",
            Self::Config => "config",
        }
    }
}

/// 失败后的动作（由 [`BackoffPolicy::decide`] 给出；监督器据此 sleep/退出）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FailureAction {
    /// 退避后重连（`Backoff`）。
    Retry {
        /// 等待时长（含抖动）。
        delay: Duration,
    },
    /// 继续退避重连，但进入 `Degraded`（提示「连接中断」）。
    Degraded {
        /// 等待时长（含抖动）。
        delay: Duration,
    },
    /// 停止重连（终态）。
    Terminal,
}

/// 抖动源：返回 `[0, 1)` 的均匀采样（映射到 ±20%）。
pub trait Jitter: Send + Sync + 'static {
    /// 采样一个 `[0, 1)` 区间值。
    fn next_unit(&self) -> f64;
}

/// 生产抖动源：无外部依赖的 splitmix64（种子取系统时钟纳秒）。
#[derive(Debug)]
pub struct SystemJitter {
    state: AtomicU64,
}

impl SystemJitter {
    /// 以系统时钟种子构造。
    #[must_use]
    pub fn new() -> Self {
        let seed = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|elapsed| elapsed.as_nanos() as u64)
            .unwrap_or(0x9E37_79B9_7F4A_7C15)
            | 1;
        Self {
            state: AtomicU64::new(seed),
        }
    }

    fn next_u64(&self) -> u64 {
        // splitmix64：fetch_add 递增 + 最终化混合（无锁、无 unsafe）。
        let mut value = self
            .state
            .fetch_add(0x9E37_79B9_7F4A_7C15, Ordering::Relaxed)
            .wrapping_add(0x9E37_79B9_7F4A_7C15);
        value = (value ^ (value >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        value = (value ^ (value >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        value ^ (value >> 31)
    }
}

impl Default for SystemJitter {
    fn default() -> Self {
        Self::new()
    }
}

impl Jitter for SystemJitter {
    fn next_unit(&self) -> f64 {
        // 取高 53 位 → [0, 1)。
        (self.next_u64() >> 11) as f64 / (1_u64 << 53) as f64
    }
}

/// 确定性抖动源（测试/回放用）：固定返回同一 `[0, 1]` 采样。
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct FixedJitter(pub f64);

impl Jitter for FixedJitter {
    fn next_unit(&self) -> f64 {
        self.0.clamp(0.0, 1.0)
    }
}

/// 第 `attempt` 次失败的基础退避（未抖动；`attempt` 从 0 开始）。
#[must_use]
pub fn base_delay(attempt: u32) -> Duration {
    let index = usize::try_from(attempt)
        .unwrap_or(usize::MAX)
        .min(BACKOFF_STEPS_MS.len() - 1);
    Duration::from_millis(BACKOFF_STEPS_MS[index])
}

/// 对基础退避施加 ±20% 抖动：`unit=0` → 0.8×，`unit=0.5` → 1.0×，`unit=1` → 1.2×。
#[must_use]
pub fn apply_jitter(base: Duration, unit: f64) -> Duration {
    let factor = 0.8 + 0.4 * unit.clamp(0.0, 1.0);
    let millis = (base.as_millis() as f64 * factor).round().max(1.0);
    Duration::from_millis(millis as u64)
}

/// 退避策略：阶梯 + 抖动 + 失败分类（core/02 §6.4）。
pub struct BackoffPolicy {
    jitter: Box<dyn Jitter>,
}

impl std::fmt::Debug for BackoffPolicy {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("BackoffPolicy").finish_non_exhaustive()
    }
}

impl BackoffPolicy {
    /// 以注入的抖动源构造。
    #[must_use]
    pub fn new(jitter: impl Jitter) -> Self {
        Self {
            jitter: Box::new(jitter),
        }
    }

    /// 生产用（系统时钟种子的 splitmix64 抖动）。
    #[must_use]
    pub fn with_system_jitter() -> Self {
        Self::new(SystemJitter::new())
    }

    /// 确定性抖动（`unit=0.5` 即无抖动；测试/回放用）。
    #[must_use]
    pub fn with_fixed_jitter(unit: f64) -> Self {
        Self::new(FixedJitter(unit))
    }

    /// 第 `attempt` 次失败的退避时长（含抖动）。
    #[must_use]
    pub fn delay(&self, attempt: u32) -> Duration {
        apply_jitter(base_delay(attempt), self.jitter.next_unit())
    }

    /// 失败后动作：不可重试 → `Terminal`；`Degraded` 阶段 → `Degraded`；否则 `Retry`。
    ///
    /// `retry_after`（429/503 响应头或 `closed.retryAfterMs`）优先于指数阶梯，
    /// 并截断到 [`MAX_HONORED_RETRY_AFTER`]。
    #[must_use]
    pub fn decide(
        &self,
        kind: FailureKind,
        attempt: u32,
        retry_after: Option<Duration>,
        phase: SyncPhase,
    ) -> FailureAction {
        if !kind.is_retryable() || phase == SyncPhase::Terminal {
            return FailureAction::Terminal;
        }
        let delay = match (kind, retry_after) {
            (FailureKind::RateLimited, None) => apply_jitter(
                Duration::from_millis(RATE_LIMIT_DEFAULT_MS),
                self.jitter.next_unit(),
            ),
            (_, Some(retry_after)) => {
                let capped = retry_after.min(MAX_HONORED_RETRY_AFTER);
                // 明确给出 Retry-After 时不再抖动（服务端已表达节奏）。
                capped
            }
            (_, None) => self.delay(attempt),
        };
        if phase == SyncPhase::Degraded {
            FailureAction::Degraded { delay }
        } else {
            FailureAction::Retry { delay }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn base_delay_follows_frozen_ladder() {
        let expected_ms = [1_000, 2_000, 4_000, 8_000, 16_000, 30_000, 30_000, 30_000];
        for (attempt, expected) in expected_ms.iter().enumerate() {
            assert_eq!(
                base_delay(attempt as u32),
                Duration::from_millis(*expected),
                "attempt={attempt}"
            );
        }
        assert_eq!(base_delay(u32::MAX), Duration::from_millis(MAX_BACKOFF_MS));
    }

    #[test]
    fn jitter_bounds_are_plus_minus_twenty_percent() {
        let base = Duration::from_secs(10);
        assert_eq!(apply_jitter(base, 0.0), Duration::from_secs(8));
        assert_eq!(apply_jitter(base, 0.5), Duration::from_secs(10));
        assert_eq!(apply_jitter(base, 1.0), Duration::from_secs(12));
        // 越界采样被夹取，不会突破 ±20%。
        assert_eq!(apply_jitter(base, -1.0), Duration::from_secs(8));
        assert_eq!(apply_jitter(base, 2.0), Duration::from_secs(12));
        // 极短退避至少 1ms。
        assert_eq!(
            apply_jitter(Duration::from_millis(1), 0.0),
            Duration::from_millis(1)
        );
    }

    #[test]
    fn fixed_jitter_gives_deterministic_delays() {
        let policy = BackoffPolicy::with_fixed_jitter(0.5);
        assert_eq!(policy.delay(0), Duration::from_secs(1));
        assert_eq!(policy.delay(1), Duration::from_secs(2));
        assert_eq!(policy.delay(2), Duration::from_secs(4));
        assert_eq!(policy.delay(3), Duration::from_secs(8));
        assert_eq!(policy.delay(4), Duration::from_secs(16));
        assert_eq!(policy.delay(5), Duration::from_secs(30));
        assert_eq!(policy.delay(99), Duration::from_secs(30));
    }

    #[test]
    fn system_jitter_is_in_unit_interval() {
        let jitter = SystemJitter::new();
        for _ in 0..1_000 {
            let unit = jitter.next_unit();
            assert!((0.0..1.0).contains(&unit), "unit={unit}");
        }
    }

    #[test]
    fn rate_limit_prefers_retry_after_and_caps_it() {
        let policy = BackoffPolicy::with_fixed_jitter(0.5);
        assert_eq!(
            policy.decide(
                FailureKind::RateLimited,
                0,
                Some(Duration::from_secs(7)),
                SyncPhase::Backoff
            ),
            FailureAction::Retry {
                delay: Duration::from_secs(7)
            }
        );
        assert_eq!(
            policy.decide(FailureKind::RateLimited, 0, None, SyncPhase::Backoff),
            FailureAction::Retry {
                delay: Duration::from_secs(30)
            }
        );
        assert_eq!(
            policy.decide(
                FailureKind::RateLimited,
                0,
                Some(Duration::from_secs(10_000)),
                SyncPhase::Backoff
            ),
            FailureAction::Retry {
                delay: MAX_HONORED_RETRY_AFTER
            }
        );
    }

    #[test]
    fn non_retryable_kinds_are_terminal() {
        let policy = BackoffPolicy::with_fixed_jitter(0.5);
        assert_eq!(
            policy.decide(FailureKind::HttpClient, 0, None, SyncPhase::Backoff),
            FailureAction::Terminal
        );
        assert_eq!(
            policy.decide(FailureKind::Config, 0, None, SyncPhase::Backoff),
            FailureAction::Terminal
        );
        assert_eq!(
            policy.decide(FailureKind::Connect, 0, None, SyncPhase::Terminal),
            FailureAction::Terminal
        );
        assert!(!FailureKind::HttpClient.is_retryable());
        assert!(!FailureKind::Config.is_retryable());
        assert!(FailureKind::Stream.is_retryable());
    }

    #[test]
    fn degraded_phase_keeps_backing_off() {
        let policy = BackoffPolicy::with_fixed_jitter(0.5);
        assert_eq!(
            policy.decide(FailureKind::Stream, 2, None, SyncPhase::Degraded),
            FailureAction::Degraded {
                delay: Duration::from_secs(4)
            }
        );
        assert_eq!(
            policy.decide(FailureKind::Stream, 0, None, SyncPhase::Backoff),
            FailureAction::Retry {
                delay: Duration::from_secs(1)
            }
        );
    }
}
