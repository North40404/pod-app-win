//! 认证会话：内存 token（[`Sensitive<TokenRecord>`]）与身份快照。
//!
//! # 约束（core/03 §5、草案 §2.4）
//!
//! - token 明文**只**存在 [`Sensitive`] 里：`Debug` 输出 `<redacted>`、drop 清零、
//!   不实现 `Display`/`Serialize`，不进入事件/快照/诊断；
//! - 本类型只做「持有 + 短暂展开」，**不**负责落盘：持久化由 `runtime` 调
//!   [`crate::crypto::save_token`]（平台 `SecretStore`）完成；
//! - 实现 [`crate::sync::TokenProvider`]，供 SSE 监督器每次建连读取当前 token
//!   （轮换后由登录流程更新，下一次重连自动生效）。

use std::fmt;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};

use crate::crypto::{Sensitive, TokenRecord};
use crate::error::AuthRequiredReason;
use crate::protocol::types::Role;
use crate::sync::TokenProvider;

/// 当前会话身份（来自最近一次成功登录的 token 记录；不含 token 明文）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AuthIdentity {
    /// 账号 id（13 字符 Crockford base32）。
    pub account_id: String,
    /// 设备 id（`d{n}`）。
    pub device_id: String,
    /// token 角色（`app` / `harness`）。
    pub role: Role,
}

/// 认证会话（`Clone` 共享同一底层 `Arc`；token 更新对所有克隆可见）。
#[derive(Clone, Default)]
pub struct AuthSession {
    inner: Arc<Mutex<AuthInner>>,
    /// 认证代次：每次 `set`/`clear` 各 +1（所有克隆共享）。用于锁外附件下载等异步工作
    /// 在登出/换服/重登后判断结果是否过期（M4 §2；`docs/pod-app-android/14-M4契约.md`）。
    generation: Arc<AtomicU64>,
}

#[derive(Default)]
struct AuthInner {
    record: Option<Sensitive<TokenRecord>>,
}

impl AuthSession {
    /// 未登录会话。
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// 写入登录成功后的 token 记录（替换旧 token；旧记录的明文在 drop 时清零）。
    pub fn set(&self, record: TokenRecord) {
        let mut inner = lock(&self.inner);
        *inner = AuthInner {
            record: Some(Sensitive::new(record)),
        };
        self.generation.fetch_add(1, Ordering::SeqCst);
    }

    /// 清空 token（登出/401/切换服务器；幂等）。
    pub fn clear(&self) {
        let mut inner = lock(&self.inner);
        *inner = AuthInner::default();
        // 即使原本无 token 也递增：任何在途异步结果都必须视为旧代次（保守丢弃）。
        self.generation.fetch_add(1, Ordering::SeqCst);
    }

    /// 认证代次（单调递增；`new` 为 0，`set`/`clear` 各 +1；克隆共享同一计数）。
    ///
    /// 锁外异步工作（如附件下载）在开始时捕获该值，提交结果前比对：不相等说明期间发生
    /// 登出/换服/重新登录/401 清 token，旧结果必须丢弃，不得写目标或污染新会话。
    #[must_use]
    pub fn generation(&self) -> u64 {
        self.generation.load(Ordering::SeqCst)
    }

    /// 仅当代次仍等于 `generation` 时在 `inner` 锁内运行 `f`；不相等返回 `None`。
    ///
    /// `set`/`clear` 都需要同一把 `inner` 锁，因此调用方可以在 `f` 中完成最终提交，
    /// 使“代次校验 → commit”和会话切换线性化（附件下载原子 rename 等）。
    /// `f` 必须是短小的非阻塞操作，且不得再次进入本会话或 Core。
    pub(crate) fn with_generation_if_current<R>(
        &self,
        generation: u64,
        f: impl FnOnce() -> R,
    ) -> Option<R> {
        let _inner = lock(&self.inner);
        if self.generation.load(Ordering::SeqCst) != generation {
            return None;
        }
        Some(f())
    }

    /// 是否持有 token（不暴露值）。
    #[must_use]
    pub fn has_token(&self) -> bool {
        lock(&self.inner).record.is_some()
    }

    /// token 明文（**仅**构造 `Authorization` 头时短暂使用；勿存入事件/日志）。
    #[must_use]
    pub fn token(&self) -> Option<String> {
        lock(&self.inner)
            .record
            .as_ref()
            .map(|record| record.expose().token().to_owned())
    }

    /// 当前身份快照（无 token 返回 `None`）。
    #[must_use]
    pub fn identity(&self) -> Option<AuthIdentity> {
        lock(&self.inner).record.as_ref().map(|record| {
            let record = record.expose();
            AuthIdentity {
                account_id: record.account_id.clone(),
                device_id: record.device_id.clone(),
                role: record.role.clone(),
            }
        })
    }

    /// 无 token 时的统一错误（`AuthRequired{LoginRequired}`，草案 §2/§4）。
    pub fn require_token(&self) -> Result<(), crate::error::CoreError> {
        if self.has_token() {
            Ok(())
        } else {
            Err(crate::error::CoreError::AuthRequired {
                reason: AuthRequiredReason::LoginRequired,
            })
        }
    }
}

impl fmt::Debug for AuthSession {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let inner = lock(&self.inner);
        let identity = inner.record.as_ref().map(|record| {
            let record = record.expose();
            (
                record.account_id.as_str(),
                record.device_id.as_str(),
                record.role.as_str(),
            )
        });
        f.debug_struct("AuthSession")
            .field("has_token", &inner.record.is_some())
            .field("identity", &identity)
            .finish()
    }
}

impl TokenProvider for AuthSession {
    fn current_token(&self) -> Option<String> {
        self.token()
    }
}

/// 取锁并忽略 poison（poison 只说明某次持锁线程 panic，数据仍可用）。
fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::crypto::DeviceKey;
    use std::sync::atomic::AtomicBool;
    use std::time::Duration;

    const TOKEN: &str = "AAECAwQFBgcICQoLDA0ODxAREhMUFRYXGBkaGxwdHh8";

    fn record() -> TokenRecord {
        let key = DeviceKey::from_seed([7_u8; 32]);
        TokenRecord::new(
            "https://pod.example.com",
            "acc0000000001",
            "d1",
            key.key_id().clone(),
            Role::App,
            TOKEN,
            1_766_580_000_000,
        )
        .expect("token 记录")
    }

    #[test]
    fn set_exposes_token_identity_and_provider() {
        let session = AuthSession::new();
        assert!(!session.has_token());
        assert!(session.identity().is_none());
        assert!(matches!(
            session.require_token(),
            Err(crate::error::CoreError::AuthRequired {
                reason: AuthRequiredReason::LoginRequired
            })
        ));

        session.set(record());
        assert!(session.has_token());
        assert_eq!(session.token().as_deref(), Some(TOKEN));
        assert_eq!(
            session.identity(),
            Some(AuthIdentity {
                account_id: "acc0000000001".to_owned(),
                device_id: "d1".to_owned(),
                role: Role::App,
            })
        );
        assert_eq!(
            TokenProvider::current_token(&session).as_deref(),
            Some(TOKEN)
        );
        session.require_token().expect("已登录");
    }

    #[test]
    fn clear_removes_token_and_debug_never_leaks() {
        let session = AuthSession::new();
        session.set(record());
        let debug = format!("{session:?}");
        assert!(!debug.contains(TOKEN), "Debug 不得泄露 token：{debug}");
        assert!(debug.contains("has_token: true"));

        let clone = session.clone();
        session.clear();
        assert!(!clone.has_token(), "克隆共享同一底层状态");
        assert!(session.token().is_none());
    }

    #[test]
    fn generation_advances_on_set_and_clear_and_is_shared_across_clones() {
        let session = AuthSession::new();
        assert_eq!(session.generation(), 0, "新会话代次 0");
        let clone = session.clone();
        session.set(record());
        assert_eq!(session.generation(), 1, "set +1");
        assert_eq!(clone.generation(), 1, "克隆共享代次");
        session.clear();
        assert_eq!(session.generation(), 2, "clear +1");
        assert_eq!(clone.generation(), 2);
        clone.set(record());
        assert_eq!(session.generation(), 3, "经克隆 set 同样对所有克隆可见");
        // 重复 clear 也递增（保守：在途结果一律视为旧代次）。
        clone.clear();
        assert_eq!(session.generation(), 4);
        clone.clear();
        assert_eq!(session.generation(), 5);
    }

    /// 回归（L-06）：commit 闭包持有会话 inner 锁期间，clear 必须等待；
    /// 否则 generation 校验与 mutation 之间存在可让旧文件提交的窗口。
    #[test]
    fn generation_commit_lock_blocks_clear_until_committed() {
        let session = AuthSession::new();
        session.set(record());
        let generation = session.generation();
        let (entered_tx, entered_rx) = std::sync::mpsc::channel();
        let (release_tx, release_rx) = std::sync::mpsc::channel::<()>();
        let in_commit = session.clone();
        let commit_thread = std::thread::spawn(move || {
            in_commit.with_generation_if_current(generation, || {
                entered_tx.send(()).expect("entered signal");
                release_rx.recv().expect("release commit");
                42_u64
            })
        });
        entered_rx
            .recv_timeout(Duration::from_secs(3))
            .expect("commit enters");

        let cleared = Arc::new(AtomicBool::new(false));
        let clear_started = Arc::new(AtomicBool::new(false));
        let closing = session.clone();
        let cleared_flag = Arc::clone(&cleared);
        let clear_started_flag = Arc::clone(&clear_started);
        let clear_thread = std::thread::spawn(move || {
            clear_started_flag.store(true, Ordering::SeqCst);
            closing.clear();
            cleared_flag.store(true, Ordering::SeqCst);
        });
        let deadline = std::time::Instant::now() + Duration::from_secs(3);
        while !clear_started.load(Ordering::SeqCst) && std::time::Instant::now() < deadline {
            std::thread::yield_now();
        }
        assert!(clear_started.load(Ordering::SeqCst), "clear thread started");
        std::thread::sleep(Duration::from_millis(100));
        assert!(
            !cleared.load(Ordering::SeqCst),
            "clear 必须等 commit 释放会话锁"
        );
        assert_eq!(
            session.generation(),
            generation,
            "commit 期间 generation 仍有效"
        );
        release_tx.send(()).expect("release commit");
        assert_eq!(commit_thread.join().expect("commit thread"), Some(42));
        clear_thread.join().expect("clear thread");
        assert!(cleared.load(Ordering::SeqCst));
        assert_eq!(session.generation(), generation + 1);
    }

    #[test]
    fn with_generation_if_current_rejects_stale_without_running_closure() {
        let session = AuthSession::new();
        session.set(record());
        let old = session.generation();
        session.clear();
        let mut ran = false;
        assert_eq!(
            session.with_generation_if_current(old, || {
                ran = true;
                1_u32
            }),
            None
        );
        assert!(!ran, "stale generation must not run commit closure");
        assert_eq!(
            session.with_generation_if_current(session.generation(), || 7_u32),
            Some(7)
        );
    }
}
