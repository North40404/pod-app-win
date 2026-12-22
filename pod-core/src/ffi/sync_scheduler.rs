//! FFI interface 17: sync-maintenance scheduler DTOs and manager.
//!
//! The scheduler is a pure Rust state machine (runtime::sync_maintenance_scheduler). This module
//! only transports DTOs across UniFFI and owns the per-FfiCore Mutex sidecar. No retry/terminal
//! policy is decided here (classification is in the shared pure scheduler).

use std::sync::{Mutex, MutexGuard};

use crate::runtime::backfill::BackfillOutcome;
use crate::runtime::core::WarmStartOutcome;
use crate::runtime::sync_maintenance_scheduler::{
    BackfillDeferReason as CoreBackfillDeferReason, BackfillFailReason as CoreBackfillFailReason,
    SyncAction, SyncEffect, SyncFailureFacts, SyncFailureKind as CoreSyncFailureKind,
    SyncJobKind as CoreSyncJobKind, SyncMaintenanceScheduler, SyncPoll, SyncSchedulerConfig,
    SyncTrigger as CoreSyncTrigger, WarmCandidate,
};

use super::dto::{FfiBackfillResult, FfiPendingWarm, FfiWarmStartOutcome};

#[derive(Debug, Clone, Copy, PartialEq, Eq, uniffi::Enum)]
pub enum FfiSyncJobKind {
    Backfill,
    WarmStart,
}

#[derive(Debug, Clone, PartialEq, Eq, uniffi::Record)]
pub struct FfiSyncAction {
    pub job_id: u64,
    pub kind: FfiSyncJobKind,
    pub conversation_id: String,
    pub after_seq: i64,
    pub until_seq: i64,
    pub limit: u32,
    pub round: u32,
    pub attempt: u32,
    pub generation: Option<i64>,
}

#[derive(Debug, Clone, PartialEq, Eq, uniffi::Record)]
pub struct FfiSyncPoll {
    pub action: Option<FfiSyncAction>,
    pub wake_at_ms: Option<u64>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, uniffi::Enum)]
pub enum FfiSyncTrigger {
    Online,
    Offline,
    SyncStateChanged,
    RefreshSucceeded,
    AuthSucceeded,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, uniffi::Enum)]
pub enum FfiSyncFailureKind {
    Transport,
    Protocol,
    Backpressure,
    AuthRequired,
    NotReady,
    Cancelled,
    Other,
}

#[derive(Debug, Clone, PartialEq, Eq, uniffi::Record)]
pub struct FfiSyncFailure {
    pub kind: FfiSyncFailureKind,
    pub http_status: Option<u16>,
    pub retryable: Option<bool>,
    pub code: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, uniffi::Enum)]
pub enum FfiBackfillDeferReason {
    RetryExhausted,
    Incomplete,
    NoProgress,
    NotReady,
    Cancelled,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, uniffi::Enum)]
pub enum FfiBackfillFailReason {
    NotFound,
    Fatal,
}

#[derive(Debug, Clone, PartialEq, Eq, uniffi::Enum)]
pub enum FfiSyncEffect {
    BackfillCompleted {
        conversation_id: String,
        rounds: u32,
        fetched: u32,
        applied: u32,
        last_seq: i64,
    },
    BackfillDeferred {
        conversation_id: String,
        reason: FfiBackfillDeferReason,
        code: Option<String>,
    },
    BackfillFailed {
        conversation_id: String,
        reason: FfiBackfillFailReason,
        code: Option<String>,
    },
    WarmCompleted {
        conversation_id: String,
        fetched: u32,
        applied: u32,
        last_seq: i64,
    },
    WarmStale {
        conversation_id: String,
        generation: i64,
    },
    WarmFailed {
        conversation_id: String,
        generation: i64,
        attempt: u32,
        retry_after_ms: u64,
        code: Option<String>,
    },
    WarmTerminal {
        conversation_id: String,
        generation: i64,
        code: Option<String>,
    },
    AuthRequired {
        conversation_id: String,
    },
}

impl From<CoreSyncJobKind> for FfiSyncJobKind {
    fn from(value: CoreSyncJobKind) -> Self {
        match value {
            CoreSyncJobKind::Backfill => Self::Backfill,
            CoreSyncJobKind::WarmStart => Self::WarmStart,
        }
    }
}

impl From<SyncAction> for FfiSyncAction {
    fn from(action: SyncAction) -> Self {
        Self {
            job_id: action.job_id,
            kind: action.kind.into(),
            conversation_id: action.conversation_id,
            after_seq: action.after_seq,
            until_seq: action.until_seq,
            limit: action.limit,
            round: action.round,
            attempt: action.attempt,
            generation: action.generation,
        }
    }
}

impl From<SyncPoll> for FfiSyncPoll {
    fn from(poll: SyncPoll) -> Self {
        Self {
            action: poll.action.map(Into::into),
            wake_at_ms: poll.wake_at_ms,
        }
    }
}

impl From<FfiSyncTrigger> for CoreSyncTrigger {
    fn from(trigger: FfiSyncTrigger) -> Self {
        match trigger {
            FfiSyncTrigger::Online => Self::Online,
            FfiSyncTrigger::Offline => Self::Offline,
            FfiSyncTrigger::SyncStateChanged => Self::SyncStateChanged,
            FfiSyncTrigger::RefreshSucceeded => Self::RefreshSucceeded,
            FfiSyncTrigger::AuthSucceeded => Self::AuthSucceeded,
        }
    }
}

impl From<FfiSyncFailureKind> for CoreSyncFailureKind {
    fn from(kind: FfiSyncFailureKind) -> Self {
        match kind {
            FfiSyncFailureKind::Transport => Self::Transport,
            FfiSyncFailureKind::Protocol => Self::Protocol,
            FfiSyncFailureKind::Backpressure => Self::Backpressure,
            FfiSyncFailureKind::AuthRequired => Self::AuthRequired,
            FfiSyncFailureKind::NotReady => Self::NotReady,
            FfiSyncFailureKind::Cancelled => Self::Cancelled,
            FfiSyncFailureKind::Other => Self::Other,
        }
    }
}

impl From<FfiSyncFailure> for SyncFailureFacts {
    fn from(failure: FfiSyncFailure) -> Self {
        Self {
            kind: failure.kind.into(),
            http_status: failure.http_status,
            retryable: failure.retryable,
            code: failure.code,
        }
    }
}

impl From<CoreBackfillDeferReason> for FfiBackfillDeferReason {
    fn from(reason: CoreBackfillDeferReason) -> Self {
        match reason {
            CoreBackfillDeferReason::RetryExhausted => Self::RetryExhausted,
            CoreBackfillDeferReason::Incomplete => Self::Incomplete,
            CoreBackfillDeferReason::NoProgress => Self::NoProgress,
            CoreBackfillDeferReason::NotReady => Self::NotReady,
            CoreBackfillDeferReason::Cancelled => Self::Cancelled,
        }
    }
}

impl From<CoreBackfillFailReason> for FfiBackfillFailReason {
    fn from(reason: CoreBackfillFailReason) -> Self {
        match reason {
            CoreBackfillFailReason::NotFound => Self::NotFound,
            CoreBackfillFailReason::Fatal => Self::Fatal,
        }
    }
}

impl From<SyncEffect> for FfiSyncEffect {
    fn from(effect: SyncEffect) -> Self {
        match effect {
            SyncEffect::BackfillCompleted {
                conversation_id,
                rounds,
                fetched,
                applied,
                last_seq,
            } => Self::BackfillCompleted {
                conversation_id,
                rounds,
                fetched,
                applied,
                last_seq,
            },
            SyncEffect::BackfillDeferred {
                conversation_id,
                reason,
                code,
            } => Self::BackfillDeferred {
                conversation_id,
                reason: reason.into(),
                code,
            },
            SyncEffect::BackfillFailed {
                conversation_id,
                reason,
                code,
            } => Self::BackfillFailed {
                conversation_id,
                reason: reason.into(),
                code,
            },
            SyncEffect::WarmCompleted {
                conversation_id,
                fetched,
                applied,
                last_seq,
            } => Self::WarmCompleted {
                conversation_id,
                fetched,
                applied,
                last_seq,
            },
            SyncEffect::WarmStale {
                conversation_id,
                generation,
            } => Self::WarmStale {
                conversation_id,
                generation,
            },
            SyncEffect::WarmFailed {
                conversation_id,
                generation,
                attempt,
                retry_after_ms,
                code,
            } => Self::WarmFailed {
                conversation_id,
                generation,
                attempt,
                retry_after_ms,
                code,
            },
            SyncEffect::WarmTerminal {
                conversation_id,
                generation,
                code,
            } => Self::WarmTerminal {
                conversation_id,
                generation,
                code,
            },
            SyncEffect::AuthRequired { conversation_id } => Self::AuthRequired { conversation_id },
        }
    }
}

impl From<FfiBackfillResult> for BackfillOutcome {
    fn from(result: FfiBackfillResult) -> Self {
        Self {
            fetched: result.fetched,
            applied: result.applied,
            last_seq: result.last_seq,
            complete: result.complete,
        }
    }
}

impl From<FfiWarmStartOutcome> for WarmStartOutcome {
    fn from(outcome: FfiWarmStartOutcome) -> Self {
        Self {
            conversation_id: outcome.conversation_id,
            fetched: outcome.fetched,
            applied: outcome.applied,
            head_seq: outcome.head_seq,
            last_seq: outcome.last_seq,
            recv_seq: outcome.recv_seq,
            synced_seq: outcome.synced_seq,
            local_floor_seq: outcome.local_floor_seq,
            stale: outcome.stale,
        }
    }
}

/// Per-FfiCore sidecar owning the shared pure scheduler (single lock; no I/O under lock).
pub(crate) struct SyncSchedulerManager {
    inner: Mutex<SyncMaintenanceScheduler>,
}

impl SyncSchedulerManager {
    pub(crate) fn new() -> Self {
        Self {
            inner: Mutex::new(SyncMaintenanceScheduler::new(SyncSchedulerConfig::default())),
        }
    }

    fn lock(&self) -> MutexGuard<'_, SyncMaintenanceScheduler> {
        self.inner
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    pub(crate) fn reset(&self) {
        self.lock().reset();
    }

    pub(crate) fn enqueue_backfill(&self, conversation_id: String, after_seq: i64, until_seq: i64) {
        self.lock()
            .enqueue_backfill(&conversation_id, after_seq, until_seq);
    }

    pub(crate) fn update_warm_candidates(&self, candidates: Vec<FfiPendingWarm>) {
        let candidates: Vec<WarmCandidate> = candidates
            .into_iter()
            .map(|pending| WarmCandidate {
                conversation_id: pending.conversation_id,
                generation: pending.generation,
            })
            .collect();
        self.lock().update_warm_candidates(&candidates);
    }

    pub(crate) fn hint_warm_start(&self, conversation_id: String, foreground: bool) {
        self.lock().hint_warm_start(&conversation_id, foreground);
    }

    pub(crate) fn on_trigger(&self, trigger: FfiSyncTrigger) {
        self.lock().on_trigger(trigger.into());
    }

    pub(crate) fn next(&self, now_ms: u64) -> FfiSyncPoll {
        self.lock().next_action(now_ms).into()
    }

    pub(crate) fn report_backfill(
        &self,
        job_id: u64,
        now_ms: u64,
        result: FfiBackfillResult,
    ) -> Vec<FfiSyncEffect> {
        self.lock()
            .report_backfill(job_id, now_ms, Ok(result.into()))
            .into_iter()
            .map(Into::into)
            .collect()
    }

    pub(crate) fn report_backfill_error(
        &self,
        job_id: u64,
        now_ms: u64,
        failure: FfiSyncFailure,
    ) -> Vec<FfiSyncEffect> {
        self.lock()
            .report_backfill(job_id, now_ms, Err(failure.into()))
            .into_iter()
            .map(Into::into)
            .collect()
    }

    pub(crate) fn report_warm(
        &self,
        job_id: u64,
        now_ms: u64,
        result: FfiWarmStartOutcome,
    ) -> Vec<FfiSyncEffect> {
        self.lock()
            .report_warm(job_id, now_ms, Ok(result.into()))
            .into_iter()
            .map(Into::into)
            .collect()
    }

    pub(crate) fn report_warm_error(
        &self,
        job_id: u64,
        now_ms: u64,
        failure: FfiSyncFailure,
    ) -> Vec<FfiSyncEffect> {
        self.lock()
            .report_warm(job_id, now_ms, Err(failure.into()))
            .into_iter()
            .map(Into::into)
            .collect()
    }
}

impl Default for SyncSchedulerManager {
    fn default() -> Self {
        Self::new()
    }
}
