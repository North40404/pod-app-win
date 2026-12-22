//! H1 shared pure scheduler for backfill + warm-start.
//!
//! Design v0.1.1: project docs in tmp/pod-app-android/m4/post-release/backfill-warm-start-scheduler-design-v0.md.
//! Pure state machine: no I/O, no clock reads, no Core/DB/tokio references. Hosts pass monotonic now_ms
//! and execute the returned SyncAction through existing Core APIs. One shared single lane for both
//! backfill and warm-start. All policy (queue/merge/deferred/rounds/attempts/backoff/priority/
//! anti-starvation/warm terminal/NotReady timer/online gate/epoch/reset) lives here.

use std::collections::{HashMap, HashSet, VecDeque};

use crate::error::CoreError;

use super::backfill::BackfillOutcome;
use super::core::WarmStartOutcome;

/// Backfill page limit per Core::backfill_conversation call (D-BF4 constant).
pub const BACKFILL_LIMIT: u32 = 100;
/// Max successful continuation rounds per gap (D-BF4).
pub const BACKFILL_MAX_ROUNDS: u32 = 10;
/// Max attempts per round (initial + two retries).
pub const BACKFILL_MAX_ATTEMPTS: u32 = 3;
/// Default backfill retry delays for failed attempts 1, 2.
pub const BACKFILL_RETRY_MS: [u64; 2] = [500, 1_000];
/// Backfill exponential cap for attempts beyond the retry table.
pub const BACKFILL_RETRY_CAP_MS: u64 = 60_000;
/// Warm transient/NotReady first retry delay (doubles up to cap).
pub const WARM_RETRY_BASE_MS: u64 = 500;
/// Warm transient/NotReady retry cap.
pub const WARM_RETRY_CAP_MS: u64 = 30_000;
/// Max warm hints retained (most recent first).
pub const WARM_HINT_LIMIT: usize = 32;
/// Background warm burst before forcing one ready backfill (anti-starvation).
pub const WARM_BACKGROUND_BURST: u32 = 4;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SyncSchedulerConfig {
    pub backfill_limit: u32,
    pub backfill_max_rounds: u32,
    pub backfill_max_attempts: u32,
    pub backfill_retry_ms: [u64; 2],
    pub backfill_retry_cap_ms: u64,
    pub warm_retry_base_ms: u64,
    pub warm_retry_cap_ms: u64,
    pub warm_hint_limit: usize,
    pub warm_background_burst: u32,
}

impl Default for SyncSchedulerConfig {
    fn default() -> Self {
        Self {
            backfill_limit: BACKFILL_LIMIT,
            backfill_max_rounds: BACKFILL_MAX_ROUNDS,
            backfill_max_attempts: BACKFILL_MAX_ATTEMPTS,
            backfill_retry_ms: BACKFILL_RETRY_MS,
            backfill_retry_cap_ms: BACKFILL_RETRY_CAP_MS,
            warm_retry_base_ms: WARM_RETRY_BASE_MS,
            warm_retry_cap_ms: WARM_RETRY_CAP_MS,
            warm_hint_limit: WARM_HINT_LIMIT,
            warm_background_burst: WARM_BACKGROUND_BURST,
        }
    }
}

impl SyncSchedulerConfig {
    /// Backoff after a failed backfill attempt (1-based failed attempt number).
    #[must_use]
    pub fn backfill_backoff_ms(&self, failed_attempt: u32) -> u64 {
        let index = usize::try_from(failed_attempt.saturating_sub(1)).unwrap_or(usize::MAX);
        let last = self.backfill_retry_ms.len().saturating_sub(1);
        let base = self
            .backfill_retry_ms
            .get(index.min(last))
            .copied()
            .unwrap_or(0);
        let extra = index.saturating_sub(last).min(6) as u32;
        let scaled = base.saturating_mul(1_u64 << extra);
        scaled.min(self.backfill_retry_cap_ms)
    }

    /// Warm transient / NotReady backoff after the given number of consecutive attempts.
    #[must_use]
    pub fn warm_backoff_ms(&self, attempts: u32) -> u64 {
        if attempts == 0 {
            return 0;
        }
        let extra = attempts.saturating_sub(1).min(16);
        self.warm_retry_base_ms
            .saturating_mul(1_u64 << extra)
            .min(self.warm_retry_cap_ms)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SyncJobKind {
    Backfill,
    WarmStart,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SyncAction {
    pub job_id: u64,
    pub kind: SyncJobKind,
    pub conversation_id: String,
    pub after_seq: i64,
    pub until_seq: i64,
    pub limit: u32,
    pub round: u32,
    pub attempt: u32,
    pub generation: Option<i64>,
}

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct SyncPoll {
    pub action: Option<SyncAction>,
    pub wake_at_ms: Option<u64>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SyncTrigger {
    Online,
    Offline,
    SyncStateChanged,
    RefreshSucceeded,
    AuthSucceeded,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SyncFailureKind {
    Transport,
    Protocol,
    Backpressure,
    AuthRequired,
    NotReady,
    Cancelled,
    Other,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SyncFailureFacts {
    pub kind: SyncFailureKind,
    pub http_status: Option<u16>,
    pub retryable: Option<bool>,
    pub code: Option<String>,
}

impl SyncFailureFacts {
    /// Normalize a host CoreError into pure facts; classification is decided by the scheduler.
    #[must_use]
    pub fn from_core_error(error: &CoreError) -> Self {
        match error {
            CoreError::NotReady { .. } => Self {
                kind: SyncFailureKind::NotReady,
                http_status: None,
                retryable: None,
                code: None,
            },
            CoreError::Cancelled => Self {
                kind: SyncFailureKind::Cancelled,
                http_status: None,
                retryable: None,
                code: Some("cancelled".to_owned()),
            },
            CoreError::Backpressure(_) => Self {
                kind: SyncFailureKind::Backpressure,
                http_status: None,
                retryable: Some(true),
                code: Some("backpressure".to_owned()),
            },
            CoreError::Protocol {
                status,
                code,
                retryable,
                ..
            } => Self {
                kind: SyncFailureKind::Protocol,
                http_status: Some(*status),
                retryable: Some(*retryable),
                code: Some(code.clone()),
            },
            CoreError::Transport { retryable, .. } => Self {
                kind: SyncFailureKind::Transport,
                http_status: None,
                retryable: Some(*retryable),
                code: None,
            },
            CoreError::AuthRequired { .. } => Self {
                kind: SyncFailureKind::AuthRequired,
                http_status: None,
                retryable: Some(false),
                code: Some("auth_required".to_owned()),
            },
            CoreError::Config(_)
            | CoreError::Storage(_)
            | CoreError::Crypto(_)
            | CoreError::VersionMismatch { .. }
            | CoreError::Internal { .. } => Self {
                kind: SyncFailureKind::Other,
                http_status: None,
                retryable: Some(false),
                code: None,
            },
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum FailureClass {
    Auth,
    NotReady,
    Cancelled,
    Transient,
    Terminal,
}

fn classify_failure(facts: &SyncFailureFacts) -> FailureClass {
    if facts.kind == SyncFailureKind::AuthRequired
        || (facts.kind == SyncFailureKind::Protocol && facts.http_status == Some(401))
    {
        return FailureClass::Auth;
    }
    if facts.kind == SyncFailureKind::NotReady {
        return FailureClass::NotReady;
    }
    if facts.kind == SyncFailureKind::Cancelled {
        return FailureClass::Cancelled;
    }
    let transient = facts.kind == SyncFailureKind::Transport
        || facts.kind == SyncFailureKind::Backpressure
        || (facts.kind == SyncFailureKind::Protocol
            && (facts.retryable == Some(true)
                || facts.http_status == Some(429)
                || facts.http_status.is_some_and(|s| (500..=599).contains(&s))));
    if transient {
        FailureClass::Transient
    } else {
        FailureClass::Terminal
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WarmCandidate {
    pub conversation_id: String,
    pub generation: i64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BackfillDeferReason {
    RetryExhausted,
    Incomplete,
    NoProgress,
    NotReady,
    Cancelled,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BackfillFailReason {
    NotFound,
    Fatal,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SyncEffect {
    BackfillCompleted {
        conversation_id: String,
        rounds: u32,
        fetched: u32,
        applied: u32,
        last_seq: i64,
    },
    BackfillDeferred {
        conversation_id: String,
        reason: BackfillDeferReason,
        code: Option<String>,
    },
    BackfillFailed {
        conversation_id: String,
        reason: BackfillFailReason,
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

#[derive(Debug, Clone)]
struct BackfillGap {
    conversation_id: String,
    after_seq: i64,
    until_seq: i64,
    rounds_done: u32,
    attempt: u32,
    retry_at_ms: Option<u64>,
    order: u64,
    fetched: u32,
    applied: u32,
}

impl BackfillGap {
    fn new(conversation_id: &str, after_seq: i64, until_seq: i64, order: u64) -> Self {
        Self {
            conversation_id: conversation_id.to_owned(),
            after_seq,
            until_seq,
            rounds_done: 0,
            attempt: 0,
            retry_at_ms: None,
            order,
            fetched: 0,
            applied: 0,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct WarmRetry {
    attempts: u32,
    retry_at_ms: u64,
    generation: i64,
}

#[derive(Debug, Clone)]
enum ActiveJob {
    Backfill {
        job_id: u64,
        gap: BackfillGap,
    },
    WarmStart {
        job_id: u64,
        conversation_id: String,
        generation: i64,
    },
}

#[derive(Debug)]
pub struct SyncMaintenanceScheduler {
    config: SyncSchedulerConfig,
    epoch: u64,
    next_job_id: u64,
    next_order: u64,
    active: Option<ActiveJob>,
    queue: VecDeque<BackfillGap>,
    deferred: VecDeque<BackfillGap>,
    candidates: Vec<WarmCandidate>,
    hints: VecDeque<String>,
    foreground: Option<String>,
    warm_failures: HashMap<String, WarmRetry>,
    warm_not_ready: HashMap<String, WarmRetry>,
    warm_suppressed: HashMap<String, i64>,
    warm_terminal: HashMap<String, i64>,
    warm_succeeded: HashMap<String, i64>,
    warm_background_streak: u32,
    online: bool,
}

impl SyncMaintenanceScheduler {
    #[must_use]
    pub fn new(config: SyncSchedulerConfig) -> Self {
        Self {
            config,
            epoch: 0,
            next_job_id: 1,
            next_order: 0,
            active: None,
            queue: VecDeque::new(),
            deferred: VecDeque::new(),
            candidates: Vec::new(),
            hints: VecDeque::new(),
            foreground: None,
            warm_failures: HashMap::new(),
            warm_not_ready: HashMap::new(),
            warm_suppressed: HashMap::new(),
            warm_terminal: HashMap::new(),
            warm_succeeded: HashMap::new(),
            warm_background_streak: 0,
            online: false,
        }
    }

    #[must_use]
    pub fn config(&self) -> &SyncSchedulerConfig {
        &self.config
    }

    #[must_use]
    pub fn epoch(&self) -> u64 {
        self.epoch
    }

    #[must_use]
    pub fn is_online(&self) -> bool {
        self.online
    }

    #[must_use]
    pub fn has_active(&self) -> bool {
        self.active.is_some()
    }

    #[must_use]
    pub fn queue_len(&self) -> usize {
        self.queue.len()
    }

    #[must_use]
    pub fn deferred_len(&self) -> usize {
        self.deferred.len()
    }

    #[must_use]
    pub fn warm_candidate_count(&self) -> usize {
        self.candidates.len()
    }

    #[must_use]
    pub fn warm_background_streak(&self) -> u32 {
        self.warm_background_streak
    }

    fn alloc_order(&mut self) -> u64 {
        let order = self.next_order;
        self.next_order = self.next_order.saturating_add(1);
        order
    }

    fn alloc_job_id(&mut self) -> u64 {
        let id = self.next_job_id;
        self.next_job_id = self.next_job_id.saturating_add(1);
        id
    }

    fn insert_queue_sorted(&mut self, gap: BackfillGap) {
        let position = self
            .queue
            .iter()
            .position(|queued| queued.order > gap.order)
            .unwrap_or(self.queue.len());
        self.queue.insert(position, gap);
    }

    fn take_queue_conv(&mut self, conversation_id: &str) -> Option<BackfillGap> {
        let position = self
            .queue
            .iter()
            .position(|gap| gap.conversation_id == conversation_id)?;
        self.queue.remove(position)
    }

    fn take_deferred_conv(&mut self, conversation_id: &str) -> Option<BackfillGap> {
        let position = self
            .deferred
            .iter()
            .position(|gap| gap.conversation_id == conversation_id)?;
        self.deferred.remove(position)
    }

    /// requeue_or_merge: only legal "can retry/continue" exits (plus new gap / normalize promote / warm crop).
    fn requeue_or_merge(&mut self, incoming: BackfillGap) {
        if let Some(position) = self
            .queue
            .iter()
            .position(|queued| queued.conversation_id == incoming.conversation_id)
        {
            let queued = self.queue.remove(position).expect("position from queue");
            let merged = Self::merge_queue_gaps(queued, incoming);
            self.insert_queue_sorted(merged);
        } else {
            self.insert_queue_sorted(incoming);
        }
    }

    fn merge_queue_gaps(queued: BackfillGap, incoming: BackfillGap) -> BackfillGap {
        debug_assert_eq!(queued.conversation_id, incoming.conversation_id);
        let retry_at_ms = match (queued.retry_at_ms, incoming.retry_at_ms) {
            (Some(left), Some(right)) => Some(left.min(right)),
            _ => None,
        };
        BackfillGap {
            conversation_id: queued.conversation_id,
            after_seq: queued.after_seq.min(incoming.after_seq),
            until_seq: queued.until_seq.max(incoming.until_seq),
            rounds_done: queued.rounds_done.max(incoming.rounds_done),
            attempt: queued.attempt.max(incoming.attempt),
            retry_at_ms,
            order: queued.order.max(incoming.order),
            fetched: queued.fetched.saturating_add(incoming.fetched),
            applied: queued.applied.saturating_add(incoming.applied),
        }
    }

    /// defer_or_merge: union active + same-conversation queue + same-conversation deferred.
    /// Counters are always normalized to zero; range/fetched diagnostics are unioned.
    fn defer_or_merge(&mut self, gap: BackfillGap) {
        let conversation_id = gap.conversation_id.clone();
        let mut after_seq = gap.after_seq;
        let mut until_seq = gap.until_seq;
        let mut order = gap.order;
        let mut fetched = gap.fetched;
        let mut applied = gap.applied;
        for extra in [
            self.take_queue_conv(&conversation_id),
            self.take_deferred_conv(&conversation_id),
        ]
        .into_iter()
        .flatten()
        {
            after_seq = after_seq.min(extra.after_seq);
            until_seq = until_seq.max(extra.until_seq);
            order = order.min(extra.order);
            fetched = fetched.saturating_add(extra.fetched);
            applied = applied.saturating_add(extra.applied);
        }
        self.deferred.push_back(BackfillGap {
            conversation_id,
            after_seq,
            until_seq,
            rounds_done: 0,
            attempt: 0,
            retry_at_ms: None,
            order,
            fetched,
            applied,
        });
    }

    fn promote_all_deferred(&mut self) {
        let entries: Vec<BackfillGap> = self.deferred.drain(..).collect();
        for mut gap in entries {
            gap.rounds_done = 0;
            gap.attempt = 0;
            gap.retry_at_ms = None;
            gap.fetched = 0;
            gap.applied = 0;
            gap.order = self.alloc_order();
            self.requeue_or_merge(gap);
        }
    }

    fn clear_warm_suppressed_and_not_ready(&mut self) {
        self.warm_suppressed.clear();
        self.warm_not_ready.clear();
    }

    fn is_suspended(&self, conversation_id: &str) -> bool {
        self.candidates
            .iter()
            .any(|candidate| candidate.conversation_id == conversation_id)
    }

    fn candidate_generation(&self, conversation_id: &str) -> Option<i64> {
        self.candidates
            .iter()
            .find(|candidate| candidate.conversation_id == conversation_id)
            .map(|candidate| candidate.generation)
    }

    fn normalize_gap_after_warm_success(gap: &mut BackfillGap, last_seq: i64) -> bool {
        if gap.until_seq <= last_seq {
            return false;
        }
        gap.after_seq = gap.after_seq.max(last_seq);
        if gap.after_seq >= gap.until_seq {
            return false;
        }
        gap.rounds_done = 0;
        gap.attempt = 0;
        gap.retry_at_ms = None;
        gap.fetched = 0;
        gap.applied = 0;
        true
    }

    /// New BackfillNeeded gap (v0.1.1 4.3.2). Range before enqueue only; active original range is
    /// never merged into queue early.
    pub fn enqueue_backfill(&mut self, conversation_id: &str, after_seq: i64, until_seq: i64) {
        if until_seq <= after_seq {
            return;
        }
        if let Some(ActiveJob::Backfill { gap, .. }) = self.active.as_ref()
            && gap.conversation_id == conversation_id
        {
            if after_seq >= gap.after_seq && until_seq <= gap.until_seq {
                return;
            }
            let order = self.alloc_order();
            let new_gap = BackfillGap::new(conversation_id, after_seq, until_seq, order);
            self.requeue_or_merge(new_gap);
            return;
        }
        let has_deferred = self
            .deferred
            .iter()
            .any(|gap| gap.conversation_id == conversation_id);
        if has_deferred {
            let mut lo = after_seq;
            let mut hi = until_seq;
            if let Some(existing) = self.take_deferred_conv(conversation_id) {
                lo = lo.min(existing.after_seq);
                hi = hi.max(existing.until_seq);
            }
            if let Some(existing) = self.take_queue_conv(conversation_id) {
                lo = lo.min(existing.after_seq);
                hi = hi.max(existing.until_seq);
            }
            let order = self.alloc_order();
            let fresh = BackfillGap::new(conversation_id, lo, hi, order);
            self.requeue_or_merge(fresh);
            return;
        }
        let order = self.alloc_order();
        let new_gap = BackfillGap::new(conversation_id, after_seq, until_seq, order);
        self.requeue_or_merge(new_gap);
    }

    /// Replace the warm candidate snapshot (core PendingWarm order). Generation changes reset
    /// candidate retry/terminal/suppressed state; same generation preserves it; absent clears it.
    pub fn update_warm_candidates(&mut self, candidates: &[WarmCandidate]) {
        let mut seen = HashSet::new();
        let mut new_candidates = Vec::with_capacity(candidates.len());
        for candidate in candidates {
            if seen.insert(candidate.conversation_id.clone()) {
                new_candidates.push(candidate.clone());
            }
        }
        let new_ids: HashSet<String> = new_candidates
            .iter()
            .map(|candidate| candidate.conversation_id.clone())
            .collect();

        // Candidate absent from the *new snapshot*: clear all per-conversation warm state.
        self.warm_failures.retain(|id, _| new_ids.contains(id));
        self.warm_not_ready.retain(|id, _| new_ids.contains(id));
        self.warm_suppressed.retain(|id, _| new_ids.contains(id));
        self.warm_terminal.retain(|id, _| new_ids.contains(id));
        self.warm_succeeded.retain(|id, _| new_ids.contains(id));

        let old_generations: HashMap<String, i64> = self
            .candidates
            .iter()
            .map(|candidate| (candidate.conversation_id.clone(), candidate.generation))
            .collect();

        let mut output = Vec::with_capacity(new_candidates.len());
        for candidate in new_candidates {
            let conversation_id = candidate.conversation_id.clone();
            let generation = candidate.generation;
            if self.warm_succeeded.get(&conversation_id).copied() == Some(generation) {
                // Just-succeeded same-generation candidate: ignore stale snapshot; do not re-suspend gap.
                continue;
            }
            let generation_changed = old_generations
                .get(&conversation_id)
                .is_some_and(|old| *old != generation)
                || self
                    .warm_succeeded
                    .get(&conversation_id)
                    .is_some_and(|old| *old != generation)
                || self
                    .warm_terminal
                    .get(&conversation_id)
                    .is_some_and(|old| *old != generation)
                || self
                    .warm_failures
                    .get(&conversation_id)
                    .is_some_and(|retry| retry.generation != generation)
                || self
                    .warm_not_ready
                    .get(&conversation_id)
                    .is_some_and(|retry| retry.generation != generation)
                || self
                    .warm_suppressed
                    .get(&conversation_id)
                    .is_some_and(|old| *old != generation);
            if generation_changed {
                self.warm_failures.remove(&conversation_id);
                self.warm_not_ready.remove(&conversation_id);
                self.warm_suppressed.remove(&conversation_id);
                self.warm_terminal.remove(&conversation_id);
                self.warm_succeeded.remove(&conversation_id);
            }
            output.push(candidate);
        }
        self.candidates = output;
    }

    /// Update warm hints / foreground. Empty id + foreground=true clears foreground; empty id
    /// non-foreground is a no-op. Hints are most-recent-first, deduped, capped.
    pub fn hint_warm_start(&mut self, conversation_id: &str, foreground: bool) {
        if foreground {
            if conversation_id.is_empty() {
                self.foreground = None;
                return;
            }
            self.foreground = Some(conversation_id.to_owned());
        }
        if conversation_id.is_empty() {
            return;
        }
        self.hints.retain(|hint| hint != conversation_id);
        self.hints.push_front(conversation_id.to_owned());
        while self.hints.len() > self.config.warm_hint_limit {
            self.hints.pop_back();
        }
    }

    pub fn on_trigger(&mut self, trigger: SyncTrigger) {
        match trigger {
            SyncTrigger::Online => {
                self.online = true;
                self.promote_all_deferred();
                self.clear_warm_suppressed_and_not_ready();
            }
            SyncTrigger::Offline => {
                self.online = false;
            }
            SyncTrigger::SyncStateChanged | SyncTrigger::RefreshSucceeded => {
                if self.online {
                    self.promote_all_deferred();
                    self.clear_warm_suppressed_and_not_ready();
                }
            }
            SyncTrigger::AuthSucceeded => {
                self.clear_warm_suppressed_and_not_ready();
            }
        }
    }

    /// Full lifecycle reset: clears all transient state, increments epoch, online=false.
    /// next_job_id / next_order are intentionally not reset (no old job reuse).
    pub fn reset(&mut self) {
        self.epoch = self.epoch.wrapping_add(1);
        self.active = None;
        self.queue.clear();
        self.deferred.clear();
        self.candidates.clear();
        self.hints.clear();
        self.foreground = None;
        self.warm_failures.clear();
        self.warm_not_ready.clear();
        self.warm_suppressed.clear();
        self.warm_terminal.clear();
        self.warm_succeeded.clear();
        self.warm_background_streak = 0;
        self.online = false;
    }
}

impl SyncMaintenanceScheduler {
    fn candidate_ready(&self, candidate: &WarmCandidate, now_ms: u64) -> bool {
        let conversation_id = &candidate.conversation_id;
        let generation = candidate.generation;
        if self.warm_succeeded.get(conversation_id).copied() == Some(generation) {
            return false;
        }
        if self.warm_terminal.get(conversation_id).copied() == Some(generation) {
            return false;
        }
        if self.warm_suppressed.get(conversation_id).copied() == Some(generation) {
            return false;
        }
        if let Some(retry) = self.warm_failures.get(conversation_id)
            && retry.generation == generation
            && now_ms < retry.retry_at_ms
        {
            return false;
        }
        if let Some(retry) = self.warm_not_ready.get(conversation_id)
            && retry.generation == generation
            && now_ms < retry.retry_at_ms
        {
            return false;
        }
        true
    }

    fn backfill_ready(gap: &BackfillGap, now_ms: u64) -> bool {
        gap.retry_at_ms.is_none_or(|at| now_ms >= at)
    }

    fn ready_backfill_index(&self, now_ms: u64) -> Option<usize> {
        self.queue
            .iter()
            .enumerate()
            .find(|(_, gap)| {
                !self.is_suspended(&gap.conversation_id) && Self::backfill_ready(gap, now_ms)
            })
            .map(|(index, _)| index)
    }

    fn ready_backfill_index_for(&self, conversation_id: &str, now_ms: u64) -> Option<usize> {
        self.queue
            .iter()
            .enumerate()
            .find(|(_, gap)| {
                gap.conversation_id == conversation_id
                    && !self.is_suspended(&gap.conversation_id)
                    && Self::backfill_ready(gap, now_ms)
            })
            .map(|(index, _)| index)
    }

    fn pick_other_warm_index(&self, now_ms: u64) -> Option<usize> {
        let hint_rank = |conversation_id: &str| -> usize {
            self.hints
                .iter()
                .position(|hint| hint == conversation_id)
                .unwrap_or(usize::MAX)
        };
        let mut ready: Vec<(usize, usize)> = self
            .candidates
            .iter()
            .enumerate()
            .filter(|(_, candidate)| self.candidate_ready(candidate, now_ms))
            .map(|(index, candidate)| (hint_rank(&candidate.conversation_id), index))
            .collect();
        ready.sort_unstable();
        ready.first().map(|(_, index)| *index)
    }

    fn start_warm_action(&mut self, candidate_index: usize) -> SyncPoll {
        let candidate = self.candidates[candidate_index].clone();
        let job_id = self.alloc_job_id();
        let was_foreground = self.foreground.as_deref() == Some(candidate.conversation_id.as_str());
        let action = SyncAction {
            job_id,
            kind: SyncJobKind::WarmStart,
            conversation_id: candidate.conversation_id.clone(),
            after_seq: 0,
            until_seq: 0,
            limit: 0,
            round: 0,
            attempt: 0,
            generation: Some(candidate.generation),
        };
        self.active = Some(ActiveJob::WarmStart {
            job_id,
            conversation_id: candidate.conversation_id,
            generation: candidate.generation,
        });
        if !was_foreground {
            self.warm_background_streak = self
                .warm_background_streak
                .saturating_add(1)
                .min(self.config.warm_background_burst);
        }
        SyncPoll {
            action: Some(action),
            wake_at_ms: None,
        }
    }

    fn start_backfill_action(&mut self, queue_index: usize) -> SyncPoll {
        let gap = self
            .queue
            .remove(queue_index)
            .expect("queue index from ready_backfill_index");
        debug_assert!(gap.rounds_done < self.config.backfill_max_rounds);
        debug_assert!(gap.attempt < self.config.backfill_max_attempts);
        let job_id = self.alloc_job_id();
        let action = SyncAction {
            job_id,
            kind: SyncJobKind::Backfill,
            conversation_id: gap.conversation_id.clone(),
            after_seq: gap.after_seq,
            until_seq: gap.until_seq,
            limit: self.config.backfill_limit,
            round: gap.rounds_done + 1,
            attempt: gap.attempt + 1,
            generation: None,
        };
        self.active = Some(ActiveJob::Backfill { job_id, gap });
        self.warm_background_streak = 0;
        SyncPoll {
            action: Some(action),
            wake_at_ms: None,
        }
    }

    fn compute_wake_at(&self, now_ms: u64) -> Option<u64> {
        let mut wake: Option<u64> = None;
        let mut consider = |at: u64| {
            if at > now_ms {
                wake = Some(wake.map_or(at, |current| current.min(at)));
            }
        };
        for candidate in &self.candidates {
            let conversation_id = &candidate.conversation_id;
            let generation = candidate.generation;
            if self.warm_succeeded.get(conversation_id).copied() == Some(generation)
                || self.warm_terminal.get(conversation_id).copied() == Some(generation)
                || self.warm_suppressed.get(conversation_id).copied() == Some(generation)
            {
                continue;
            }
            if let Some(retry) = self.warm_failures.get(conversation_id)
                && retry.generation == generation
            {
                consider(retry.retry_at_ms);
            }
            if let Some(retry) = self.warm_not_ready.get(conversation_id)
                && retry.generation == generation
            {
                consider(retry.retry_at_ms);
            }
        }
        for gap in &self.queue {
            if self.is_suspended(&gap.conversation_id) {
                continue;
            }
            if let Some(retry_at_ms) = gap.retry_at_ms {
                consider(retry_at_ms);
            }
        }
        wake
    }

    /// Select the next single-lane action. Mutates streak/active; returns action or earliest wake.
    pub fn next_action(&mut self, now_ms: u64) -> SyncPoll {
        if self.active.is_some() || !self.online {
            return SyncPoll::default();
        }

        // Tier 1: foreground warm.
        if let Some(foreground) = self.foreground.clone() {
            let foreground_warm = self.candidates.iter().position(|candidate| {
                candidate.conversation_id == foreground && self.candidate_ready(candidate, now_ms)
            });
            if let Some(index) = foreground_warm {
                return self.start_warm_action(index);
            }
            // Tier 2: foreground backfill (only if not suspended by an existing candidate).
            if let Some(index) = self.ready_backfill_index_for(&foreground, now_ms) {
                return self.start_backfill_action(index);
            }
        }

        // Tier 3: anti-starvation quota.
        if self.warm_background_streak >= self.config.warm_background_burst
            && let Some(index) = self.ready_backfill_index(now_ms)
        {
            return self.start_backfill_action(index);
        }

        // Tier 4: other warm candidates (hint recency, then core order).
        if let Some(index) = self.pick_other_warm_index(now_ms) {
            return self.start_warm_action(index);
        }

        // Tier 5: other ready backfills (queue order).
        if let Some(index) = self.ready_backfill_index(now_ms) {
            return self.start_backfill_action(index);
        }

        SyncPoll {
            action: None,
            wake_at_ms: self.compute_wake_at(now_ms),
        }
    }

    /// Report a backfill outcome. Wrong/duplicate/stale job id is a no-op (empty effects).
    pub fn report_backfill(
        &mut self,
        job_id: u64,
        now_ms: u64,
        result: Result<BackfillOutcome, SyncFailureFacts>,
    ) -> Vec<SyncEffect> {
        let matches = matches!(
            self.active.as_ref(),
            Some(ActiveJob::Backfill { job_id: active, .. }) if *active == job_id
        );
        if !matches {
            return Vec::new();
        }
        let Some(ActiveJob::Backfill { gap, .. }) = self.active.take() else {
            unreachable!("checked active backfill above");
        };
        match result {
            Ok(outcome) => self.finish_backfill_ok(gap, outcome),
            Err(facts) => self.finish_backfill_err(gap, now_ms, &facts),
        }
    }

    fn finish_backfill_ok(
        &mut self,
        mut gap: BackfillGap,
        outcome: BackfillOutcome,
    ) -> Vec<SyncEffect> {
        let conversation_id = gap.conversation_id.clone();
        let action_round = gap.rounds_done + 1;
        let action_after = gap.after_seq;
        let action_until = gap.until_seq;
        let total_fetched = gap.fetched.saturating_add(outcome.fetched);
        let total_applied = gap.applied.saturating_add(outcome.applied);
        gap.fetched = total_fetched;
        gap.applied = total_applied;

        if outcome.complete {
            self.queue.retain(|queued| {
                !(queued.conversation_id == conversation_id
                    && queued.after_seq >= action_after
                    && queued.until_seq <= action_until)
            });
            self.deferred.retain(|deferred| {
                !(deferred.conversation_id == conversation_id
                    && deferred.after_seq >= action_after
                    && deferred.until_seq <= action_until)
            });
            return vec![SyncEffect::BackfillCompleted {
                conversation_id,
                rounds: action_round,
                fetched: total_fetched,
                applied: total_applied,
                last_seq: outcome.last_seq,
            }];
        }

        if outcome.last_seq <= action_after {
            self.defer_or_merge(gap);
            return vec![SyncEffect::BackfillDeferred {
                conversation_id,
                reason: BackfillDeferReason::NoProgress,
                code: None,
            }];
        }

        gap.after_seq = outcome.last_seq;
        gap.rounds_done = gap.rounds_done.saturating_add(1);
        if gap.rounds_done >= self.config.backfill_max_rounds {
            self.defer_or_merge(gap);
            return vec![SyncEffect::BackfillDeferred {
                conversation_id,
                reason: BackfillDeferReason::Incomplete,
                code: None,
            }];
        }
        gap.attempt = 0;
        gap.retry_at_ms = None;
        self.requeue_or_merge(gap);
        Vec::new()
    }

    fn finish_backfill_err(
        &mut self,
        mut gap: BackfillGap,
        now_ms: u64,
        facts: &SyncFailureFacts,
    ) -> Vec<SyncEffect> {
        let conversation_id = gap.conversation_id.clone();
        let code = facts.code.clone();
        match classify_failure(facts) {
            FailureClass::Auth => {
                self.reset();
                vec![SyncEffect::AuthRequired { conversation_id }]
            }
            FailureClass::NotReady => {
                self.defer_or_merge(gap);
                vec![SyncEffect::BackfillDeferred {
                    conversation_id,
                    reason: BackfillDeferReason::NotReady,
                    code,
                }]
            }
            FailureClass::Cancelled => {
                self.defer_or_merge(gap);
                vec![SyncEffect::BackfillDeferred {
                    conversation_id,
                    reason: BackfillDeferReason::Cancelled,
                    code,
                }]
            }
            FailureClass::Transient => {
                gap.attempt = gap.attempt.saturating_add(1);
                if gap.attempt < self.config.backfill_max_attempts {
                    let delay = self.config.backfill_backoff_ms(gap.attempt);
                    gap.retry_at_ms = Some(now_ms.saturating_add(delay));
                    self.requeue_or_merge(gap);
                    Vec::new()
                } else {
                    self.defer_or_merge(gap);
                    vec![SyncEffect::BackfillDeferred {
                        conversation_id,
                        reason: BackfillDeferReason::RetryExhausted,
                        code,
                    }]
                }
            }
            FailureClass::Terminal => {
                let reason = if facts.http_status == Some(404) {
                    BackfillFailReason::NotFound
                } else {
                    BackfillFailReason::Fatal
                };
                vec![SyncEffect::BackfillFailed {
                    conversation_id,
                    reason,
                    code,
                }]
            }
        }
    }

    /// Report a warm-start outcome. Wrong/duplicate job id or mismatched conversation is a no-op.
    pub fn report_warm(
        &mut self,
        job_id: u64,
        now_ms: u64,
        result: Result<WarmStartOutcome, SyncFailureFacts>,
    ) -> Vec<SyncEffect> {
        let active = match self.active.as_ref() {
            Some(ActiveJob::WarmStart {
                job_id: active_job,
                conversation_id,
                generation,
            }) if *active_job == job_id => (conversation_id.clone(), *generation),
            _ => return Vec::new(),
        };
        if let Ok(outcome) = &result
            && outcome.conversation_id != active.0
        {
            return Vec::new();
        }
        let Some(ActiveJob::WarmStart {
            conversation_id,
            generation,
            ..
        }) = self.active.take()
        else {
            unreachable!("checked active warm above");
        };
        match result {
            Ok(outcome) => self.finish_warm_ok(&conversation_id, generation, outcome),
            Err(facts) => self.finish_warm_err(&conversation_id, generation, now_ms, &facts),
        }
    }

    fn finish_warm_ok(
        &mut self,
        conversation_id: &str,
        active_generation: i64,
        outcome: WarmStartOutcome,
    ) -> Vec<SyncEffect> {
        if outcome.stale {
            self.warm_suppressed
                .insert(conversation_id.to_owned(), active_generation);
            return vec![SyncEffect::WarmStale {
                conversation_id: conversation_id.to_owned(),
                generation: active_generation,
            }];
        }

        let current_generation = self.candidate_generation(conversation_id);
        let same_or_absent = current_generation.is_none_or(|g| g == active_generation);
        self.candidates.retain(|candidate| {
            !(candidate.conversation_id == conversation_id
                && candidate.generation == active_generation)
        });
        if same_or_absent {
            self.warm_failures.remove(conversation_id);
            self.warm_not_ready.remove(conversation_id);
            self.warm_suppressed.remove(conversation_id);
            self.warm_terminal.remove(conversation_id);
            self.warm_succeeded
                .insert(conversation_id.to_owned(), active_generation);
        }

        let last_seq = outcome.last_seq;
        let mut index = 0;
        while index < self.queue.len() {
            if self.queue[index].conversation_id != conversation_id {
                index += 1;
                continue;
            }
            let keep = Self::normalize_gap_after_warm_success(&mut self.queue[index], last_seq);
            if keep {
                index += 1;
            } else {
                self.queue.remove(index);
            }
        }

        let mut promote = Vec::new();
        let mut index = 0;
        while index < self.deferred.len() {
            if self.deferred[index].conversation_id != conversation_id {
                index += 1;
                continue;
            }
            let mut gap = self.deferred.remove(index).expect("deferred index");
            if Self::normalize_gap_after_warm_success(&mut gap, last_seq) {
                promote.push(gap);
            }
        }
        for mut gap in promote {
            gap.order = self.alloc_order();
            self.requeue_or_merge(gap);
        }

        vec![SyncEffect::WarmCompleted {
            conversation_id: conversation_id.to_owned(),
            fetched: outcome.fetched,
            applied: outcome.applied,
            last_seq,
        }]
    }

    fn finish_warm_err(
        &mut self,
        conversation_id: &str,
        active_generation: i64,
        now_ms: u64,
        facts: &SyncFailureFacts,
    ) -> Vec<SyncEffect> {
        let current_generation = self.candidate_generation(conversation_id);
        let candidate_matches = current_generation == Some(active_generation);
        let code = facts.code.clone();
        match classify_failure(facts) {
            FailureClass::Auth => {
                self.reset();
                vec![SyncEffect::AuthRequired {
                    conversation_id: conversation_id.to_owned(),
                }]
            }
            FailureClass::Cancelled => {
                self.warm_suppressed
                    .insert(conversation_id.to_owned(), active_generation);
                Vec::new()
            }
            FailureClass::NotReady => {
                if candidate_matches {
                    let attempts = self
                        .warm_not_ready
                        .get(conversation_id)
                        .filter(|retry| retry.generation == active_generation)
                        .map_or(0, |retry| retry.attempts)
                        .saturating_add(1);
                    let retry_at_ms = now_ms.saturating_add(self.config.warm_backoff_ms(attempts));
                    self.warm_not_ready.insert(
                        conversation_id.to_owned(),
                        WarmRetry {
                            attempts,
                            retry_at_ms,
                            generation: active_generation,
                        },
                    );
                }
                Vec::new()
            }
            FailureClass::Transient => {
                let attempts = self
                    .warm_failures
                    .get(conversation_id)
                    .filter(|retry| retry.generation == active_generation)
                    .map_or(0, |retry| retry.attempts)
                    .saturating_add(1);
                let retry_after_ms = self.config.warm_backoff_ms(attempts);
                if candidate_matches {
                    self.warm_failures.insert(
                        conversation_id.to_owned(),
                        WarmRetry {
                            attempts,
                            retry_at_ms: now_ms.saturating_add(retry_after_ms),
                            generation: active_generation,
                        },
                    );
                }
                vec![SyncEffect::WarmFailed {
                    conversation_id: conversation_id.to_owned(),
                    generation: active_generation,
                    attempt: attempts,
                    retry_after_ms,
                    code,
                }]
            }
            FailureClass::Terminal => {
                if candidate_matches {
                    self.warm_terminal
                        .insert(conversation_id.to_owned(), active_generation);
                    self.warm_failures.remove(conversation_id);
                    self.warm_not_ready.remove(conversation_id);
                }
                vec![SyncEffect::WarmTerminal {
                    conversation_id: conversation_id.to_owned(),
                    generation: active_generation,
                    code,
                }]
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn online_scheduler() -> SyncMaintenanceScheduler {
        let mut scheduler = SyncMaintenanceScheduler::new(SyncSchedulerConfig::default());
        scheduler.on_trigger(SyncTrigger::Online);
        scheduler
    }

    fn configured(mutate: impl FnOnce(&mut SyncSchedulerConfig)) -> SyncMaintenanceScheduler {
        let mut config = SyncSchedulerConfig::default();
        mutate(&mut config);
        let mut scheduler = SyncMaintenanceScheduler::new(config);
        scheduler.on_trigger(SyncTrigger::Online);
        scheduler
    }

    fn candidate(conversation_id: &str, generation: i64) -> WarmCandidate {
        WarmCandidate {
            conversation_id: conversation_id.to_owned(),
            generation,
        }
    }

    fn backfill_outcome(
        fetched: u32,
        applied: u32,
        last_seq: i64,
        complete: bool,
    ) -> BackfillOutcome {
        BackfillOutcome {
            fetched,
            applied,
            last_seq,
            complete,
        }
    }

    fn warm_outcome(conversation_id: &str, last_seq: i64, stale: bool) -> WarmStartOutcome {
        WarmStartOutcome {
            conversation_id: conversation_id.to_owned(),
            fetched: if stale { 0 } else { 3 },
            applied: if stale { 0 } else { 2 },
            head_seq: Some(last_seq),
            last_seq,
            recv_seq: last_seq,
            synced_seq: last_seq,
            local_floor_seq: 0,
            stale,
        }
    }

    fn facts(
        kind: SyncFailureKind,
        http_status: Option<u16>,
        retryable: Option<bool>,
        code: Option<&str>,
    ) -> SyncFailureFacts {
        SyncFailureFacts {
            kind,
            http_status,
            retryable,
            code: code.map(str::to_owned),
        }
    }

    fn transport_failure() -> SyncFailureFacts {
        facts(
            SyncFailureKind::Transport,
            None,
            Some(true),
            Some("timeout"),
        )
    }

    fn protocol_failure(status: u16, retryable: bool) -> SyncFailureFacts {
        facts(
            SyncFailureKind::Protocol,
            Some(status),
            Some(retryable),
            Some("protocol_code"),
        )
    }

    fn take_action(poll: SyncPoll) -> SyncAction {
        poll.action.expect("expected action")
    }

    fn queue_gap<'a>(
        scheduler: &'a SyncMaintenanceScheduler,
        conversation_id: &str,
    ) -> &'a BackfillGap {
        scheduler
            .queue
            .iter()
            .find(|gap| gap.conversation_id == conversation_id)
            .expect("queue gap")
    }

    fn deferred_gap<'a>(
        scheduler: &'a SyncMaintenanceScheduler,
        conversation_id: &str,
    ) -> &'a BackfillGap {
        scheduler
            .deferred
            .iter()
            .find(|gap| gap.conversation_id == conversation_id)
            .expect("deferred gap")
    }

    fn start_backfill(
        scheduler: &mut SyncMaintenanceScheduler,
        conv: &str,
        after: i64,
        until: i64,
    ) -> SyncAction {
        scheduler.enqueue_backfill(conv, after, until);
        take_action(scheduler.next_action(0))
    }

    #[test]
    fn enqueue_merges_same_conversation_and_order_max_moves_to_tail() {
        let mut scheduler = online_scheduler();
        scheduler.enqueue_backfill("a", 0, 10);
        scheduler.enqueue_backfill("b", 0, 10);
        scheduler.enqueue_backfill("a", 5, 20);
        assert_eq!(scheduler.queue_len(), 2);
        assert_eq!(scheduler.queue[0].conversation_id, "b");
        assert_eq!(scheduler.queue[1].conversation_id, "a");
        assert_eq!(scheduler.queue[1].after_seq, 0);
        assert_eq!(scheduler.queue[1].until_seq, 20);
        assert_eq!(scheduler.queue[1].order, 2);
        let first = take_action(scheduler.next_action(0));
        assert_eq!(first.conversation_id, "b");
        assert_eq!(first.after_seq, 0);
        assert_eq!(first.until_seq, 10);
        scheduler.report_backfill(first.job_id, 1, Ok(backfill_outcome(1, 1, 10, true)));
        let second = take_action(scheduler.next_action(1));
        assert_eq!(second.conversation_id, "a");
        assert_eq!(second.after_seq, 0);
        assert_eq!(second.until_seq, 20);
        assert_eq!(second.round, 1);
        assert_eq!(second.attempt, 1);
        assert_eq!(second.limit, 100);
    }

    #[test]
    fn active_covered_request_ignored_and_uncovered_request_only_enters_queue() {
        let mut scheduler = online_scheduler();
        let action = start_backfill(&mut scheduler, "a", 0, 100);
        scheduler.enqueue_backfill("a", 10, 90);
        assert_eq!(scheduler.queue_len(), 0);
        assert!(scheduler.active.is_some());
        scheduler.enqueue_backfill("a", 50, 150);
        assert_eq!(scheduler.queue_len(), 1);
        assert_eq!(queue_gap(&scheduler, "a").after_seq, 50);
        assert_eq!(scheduler.next_action(0).action, None);
        // Active range is never merged into queue early; a fully covered request is ignored.
        scheduler.enqueue_backfill("a", 20, 60);
        assert_eq!(scheduler.queue_len(), 1);
        assert_eq!(queue_gap(&scheduler, "a").after_seq, 50);
        assert_eq!(queue_gap(&scheduler, "a").until_seq, 150);
        let effects =
            scheduler.report_backfill(action.job_id, 1, Ok(backfill_outcome(1, 1, 100, true)));
        assert_eq!(effects.len(), 1);
        assert_eq!(scheduler.queue_len(), 1);
        assert_eq!(queue_gap(&scheduler, "a").after_seq, 50);
        let next = take_action(scheduler.next_action(1));
        assert_eq!(next.after_seq, 50);
        assert_eq!(next.until_seq, 150);
    }

    #[test]
    fn enqueue_same_conversation_deferred_promotes_with_union_and_fresh_budget() {
        let mut scheduler = online_scheduler();
        let action = start_backfill(&mut scheduler, "a", 0, 10);
        let effects =
            scheduler.report_backfill(action.job_id, 1, Ok(backfill_outcome(1, 1, 0, false)));
        assert!(matches!(
            effects[0],
            SyncEffect::BackfillDeferred {
                reason: BackfillDeferReason::NoProgress,
                ..
            }
        ));
        assert_eq!(scheduler.deferred_len(), 1);
        scheduler.enqueue_backfill("a", 20, 30);
        assert_eq!(scheduler.deferred_len(), 0);
        assert_eq!(scheduler.queue_len(), 1);
        let merged = queue_gap(&scheduler, "a");
        assert_eq!(merged.after_seq, 0);
        assert_eq!(merged.until_seq, 30);
        assert_eq!(merged.rounds_done, 0);
        assert_eq!(merged.attempt, 0);
        assert_eq!(merged.retry_at_ms, None);
        let next = take_action(scheduler.next_action(2));
        assert_eq!(next.round, 1);
        assert_eq!(next.attempt, 1);
        assert_eq!(next.after_seq, 0);
        assert_eq!(next.until_seq, 30);
    }

    #[test]
    fn g5a_no_progress_defers_and_absorbs_same_conversation_queue() {
        let mut scheduler = online_scheduler();
        let action = start_backfill(&mut scheduler, "a", 0, 100);
        scheduler.enqueue_backfill("a", 50, 150);
        let effects =
            scheduler.report_backfill(action.job_id, 10, Ok(backfill_outcome(0, 0, 0, false)));
        assert_eq!(effects.len(), 1);
        match &effects[0] {
            SyncEffect::BackfillDeferred {
                conversation_id,
                reason,
                code,
            } => {
                assert_eq!(conversation_id, "a");
                assert_eq!(*reason, BackfillDeferReason::NoProgress);
                assert_eq!(*code, None);
            }
            other => panic!("unexpected {other:?}"),
        }
        assert!(scheduler.active.is_none());
        assert_eq!(scheduler.queue_len(), 0);
        assert_eq!(scheduler.deferred_len(), 1);
        let deferred = deferred_gap(&scheduler, "a");
        assert_eq!(deferred.after_seq, 0);
        assert_eq!(deferred.until_seq, 150);
        assert_eq!(deferred.rounds_done, 0);
        assert_eq!(deferred.attempt, 0);
        assert_eq!(deferred.retry_at_ms, None);
        assert_eq!(scheduler.next_action(10), SyncPoll::default());
        scheduler.on_trigger(SyncTrigger::RefreshSucceeded);
        let next = take_action(scheduler.next_action(10));
        assert_eq!(next.after_seq, 0);
        assert_eq!(next.until_seq, 150);
        assert_eq!(next.round, 1);
        assert_eq!(next.attempt, 1);
        assert_eq!(scheduler.deferred_len(), 0);
    }

    #[test]
    fn g2_complete_false_progress_requeues_merges_and_resets_attempt() {
        let mut scheduler = online_scheduler();
        let action = start_backfill(&mut scheduler, "a", 0, 100);
        scheduler.enqueue_backfill("a", 50, 150);
        let effects =
            scheduler.report_backfill(action.job_id, 100, Ok(backfill_outcome(4, 3, 60, false)));
        assert!(effects.is_empty());
        assert!(scheduler.active.is_none());
        assert_eq!(scheduler.queue_len(), 1);
        let gap = queue_gap(&scheduler, "a");
        assert_eq!(gap.after_seq, 50);
        assert_eq!(gap.until_seq, 150);
        assert_eq!(gap.rounds_done, 1);
        assert_eq!(gap.attempt, 0);
        assert_eq!(gap.retry_at_ms, None);
        assert_eq!(gap.fetched, 4);
        assert_eq!(gap.applied, 3);
        let next = take_action(scheduler.next_action(100));
        assert_eq!(next.round, 2);
        assert_eq!(next.attempt, 1);
        assert_eq!(next.after_seq, 50);
        assert_eq!(next.until_seq, 150);
        assert_eq!(scheduler.warm_background_streak(), 0);
    }

    #[test]
    fn g1_complete_true_drops_covered_queue_and_keeps_uncovered() {
        let mut scheduler = online_scheduler();
        let action = start_backfill(&mut scheduler, "a", 0, 100);
        scheduler.enqueue_backfill("a", 20, 80);
        let effects =
            scheduler.report_backfill(action.job_id, 100, Ok(backfill_outcome(5, 4, 100, true)));
        assert_eq!(effects.len(), 1);
        match &effects[0] {
            SyncEffect::BackfillCompleted {
                rounds,
                fetched,
                applied,
                last_seq,
                ..
            } => {
                assert_eq!(*rounds, 1);
                assert_eq!(*fetched, 5);
                assert_eq!(*applied, 4);
                assert_eq!(*last_seq, 100);
            }
            other => panic!("unexpected {other:?}"),
        }
        assert_eq!(scheduler.queue_len(), 0);
        assert_eq!(scheduler.deferred_len(), 0);

        let mut scheduler = online_scheduler();
        let action = start_backfill(&mut scheduler, "a", 0, 100);
        scheduler.enqueue_backfill("a", 50, 150);
        let effects =
            scheduler.report_backfill(action.job_id, 100, Ok(backfill_outcome(1, 1, 100, true)));
        assert_eq!(effects.len(), 1);
        assert_eq!(scheduler.queue_len(), 1);
        let next = take_action(scheduler.next_action(100));
        assert_eq!(next.after_seq, 50);
        assert_eq!(next.until_seq, 150);
        assert_eq!(next.round, 1);
    }

    #[test]
    fn backfill_retry_backoff_attempt1_to_exhaustion_g3_g4() {
        let mut scheduler = online_scheduler();
        let first = start_backfill(&mut scheduler, "a", 0, 100);
        assert_eq!((first.round, first.attempt), (1, 1));
        let effects = scheduler.report_backfill(first.job_id, 1_000, Err(transport_failure()));
        assert!(effects.is_empty());
        let gap = queue_gap(&scheduler, "a");
        assert_eq!(gap.attempt, 1);
        assert_eq!(gap.retry_at_ms, Some(1_500));
        assert_eq!(scheduler.next_action(1_499).action, None);
        let poll = scheduler.next_action(1_499);
        assert_eq!(poll.wake_at_ms, Some(1_500));
        let second = take_action(scheduler.next_action(1_500));
        assert_eq!((second.round, second.attempt), (1, 2));
        let effects = scheduler.report_backfill(second.job_id, 2_000, Err(transport_failure()));
        assert!(effects.is_empty());
        assert_eq!(queue_gap(&scheduler, "a").attempt, 2);
        assert_eq!(queue_gap(&scheduler, "a").retry_at_ms, Some(3_000));
        let third = take_action(scheduler.next_action(3_000));
        assert_eq!((third.round, third.attempt), (1, 3));
        let effects = scheduler.report_backfill(third.job_id, 4_000, Err(transport_failure()));
        assert_eq!(effects.len(), 1);
        assert!(matches!(
            effects[0],
            SyncEffect::BackfillDeferred {
                reason: BackfillDeferReason::RetryExhausted,
                ..
            }
        ));
        assert_eq!(scheduler.queue_len(), 0);
        let deferred = deferred_gap(&scheduler, "a");
        assert_eq!((deferred.rounds_done, deferred.attempt), (0, 0));
        assert_eq!(deferred.retry_at_ms, None);
        assert_eq!(scheduler.next_action(4_000), SyncPoll::default());
    }

    #[test]
    fn retry_failure_with_queue_merges_attempt_max_and_never_dispatches_attempt4() {
        let mut scheduler = online_scheduler();
        let first = start_backfill(&mut scheduler, "a", 0, 100);
        scheduler.enqueue_backfill("a", 50, 150);
        let effects = scheduler.report_backfill(first.job_id, 1_000, Err(transport_failure()));
        assert!(effects.is_empty());
        let gap = queue_gap(&scheduler, "a");
        assert_eq!((gap.after_seq, gap.until_seq), (0, 150));
        assert_eq!((gap.rounds_done, gap.attempt), (0, 1));
        // The new queue gap is a fresh trigger, so "any None => ready" clears the old backoff.
        assert_eq!(gap.retry_at_ms, None);
        let second = take_action(scheduler.next_action(1_000));
        assert_eq!((second.round, second.attempt), (1, 2));
        assert!(
            scheduler
                .report_backfill(second.job_id, 2_000, Err(transport_failure()))
                .is_empty()
        );
        let gap = queue_gap(&scheduler, "a");
        assert_eq!(gap.attempt, 2);
        assert_eq!(gap.retry_at_ms, Some(3_000));
        let pre = scheduler.next_action(2_999);
        assert_eq!(pre.action, None);
        assert_eq!(pre.wake_at_ms, Some(3_000));
        let third = take_action(scheduler.next_action(3_000));
        assert_eq!((third.round, third.attempt), (1, 3));
        let effects = scheduler.report_backfill(third.job_id, 4_000, Err(transport_failure()));
        assert!(matches!(
            effects[0],
            SyncEffect::BackfillDeferred {
                reason: BackfillDeferReason::RetryExhausted,
                ..
            }
        ));
        assert_eq!(scheduler.queue_len(), 0);
        assert_eq!(scheduler.deferred_len(), 1);
        assert_eq!(scheduler.deferred[0].after_seq, 0);
        assert_eq!(scheduler.deferred[0].until_seq, 150);
        assert_eq!(
            (
                scheduler.deferred[0].rounds_done,
                scheduler.deferred[0].attempt
            ),
            (0, 0)
        );
        scheduler.on_trigger(SyncTrigger::Online);
        let next = take_action(scheduler.next_action(4_000));
        assert_eq!((next.round, next.attempt), (1, 1));
        assert_eq!((next.after_seq, next.until_seq), (0, 150));
        assert!(next.attempt <= 3);
    }

    #[test]
    fn g5b_incomplete_absorbs_queue_and_never_dispatches_round11() {
        let mut scheduler = configured(|config| config.backfill_max_rounds = 3);
        let first = start_backfill(&mut scheduler, "a", 0, 100);
        let mut last = 10;
        let first_effect =
            scheduler.report_backfill(first.job_id, 1, Ok(backfill_outcome(1, 1, last, false)));
        assert!(first_effect.is_empty());
        let second = take_action(scheduler.next_action(1));
        assert_eq!(second.round, 2);
        scheduler.report_backfill(
            second.job_id,
            2,
            Ok(backfill_outcome(1, 1, last + 10, false)),
        );
        last += 10;
        let third = take_action(scheduler.next_action(2));
        assert_eq!(third.round, 3);
        scheduler.enqueue_backfill("a", 50, 150);
        let effects = scheduler.report_backfill(
            third.job_id,
            3,
            Ok(backfill_outcome(1, 1, last + 10, false)),
        );
        assert!(matches!(
            effects[0],
            SyncEffect::BackfillDeferred {
                reason: BackfillDeferReason::Incomplete,
                ..
            }
        ));
        assert_eq!(scheduler.queue_len(), 0);
        assert_eq!(scheduler.deferred_len(), 1);
        let deferred = &scheduler.deferred[0];
        assert_eq!(deferred.after_seq, 30);
        assert_eq!(deferred.until_seq, 150);
        assert_eq!((deferred.rounds_done, deferred.attempt), (0, 0));
        scheduler.on_trigger(SyncTrigger::SyncStateChanged);
        let next = take_action(scheduler.next_action(10));
        assert_eq!((next.round, next.attempt), (1, 1));
        assert_eq!(next.after_seq, 30);
    }

    #[test]
    fn g5b_round10_table_shape_from_forced_round9_state() {
        let mut scheduler = online_scheduler();
        scheduler.enqueue_backfill("a", 0, 100);
        scheduler.queue.front_mut().unwrap().rounds_done = 9;
        let action = take_action(scheduler.next_action(0));
        assert_eq!((action.round, action.attempt), (10, 1));
        scheduler.enqueue_backfill("a", 50, 150);
        assert_eq!((action.after_seq, action.until_seq), (0, 100));
        let effects =
            scheduler.report_backfill(action.job_id, 1, Ok(backfill_outcome(2, 2, 60, false)));
        assert!(matches!(
            effects[0],
            SyncEffect::BackfillDeferred {
                reason: BackfillDeferReason::Incomplete,
                ..
            }
        ));
        assert_eq!(scheduler.queue_len(), 0);
        assert_eq!(scheduler.deferred_len(), 1);
        let deferred = &scheduler.deferred[0];
        assert_eq!((deferred.after_seq, deferred.until_seq), (50, 150));
        assert_eq!(
            (deferred.rounds_done, deferred.attempt, deferred.retry_at_ms),
            (0, 0, None)
        );
    }

    #[test]
    fn failure_classification_matrix() {
        use FailureClass::*;
        assert_eq!(
            classify_failure(&facts(SyncFailureKind::Transport, None, Some(false), None)),
            Transient
        );
        assert_eq!(
            classify_failure(&facts(SyncFailureKind::Backpressure, None, None, None)),
            Transient
        );
        assert_eq!(
            classify_failure(&facts(
                SyncFailureKind::Protocol,
                Some(429),
                Some(false),
                None
            )),
            Transient
        );
        assert_eq!(
            classify_failure(&facts(
                SyncFailureKind::Protocol,
                Some(500),
                Some(false),
                None
            )),
            Transient
        );
        assert_eq!(
            classify_failure(&facts(
                SyncFailureKind::Protocol,
                Some(400),
                Some(false),
                None
            )),
            Terminal
        );
        assert_eq!(
            classify_failure(&facts(
                SyncFailureKind::Protocol,
                Some(404),
                Some(false),
                None
            )),
            Terminal
        );
        assert_eq!(
            classify_failure(&facts(SyncFailureKind::Other, None, None, None)),
            Terminal
        );
        assert_eq!(
            classify_failure(&facts(SyncFailureKind::NotReady, None, None, None)),
            NotReady
        );
        assert_eq!(
            classify_failure(&facts(SyncFailureKind::Cancelled, None, None, None)),
            Cancelled
        );
        assert_eq!(
            classify_failure(&facts(SyncFailureKind::AuthRequired, None, None, None)),
            Auth
        );
        assert_eq!(
            classify_failure(&facts(
                SyncFailureKind::Protocol,
                Some(401),
                Some(true),
                None
            )),
            Auth
        );
    }

    #[test]
    fn not_ready_and_cancelled_defer_absorb_queue_without_timer() {
        for (kind, expected) in [
            (
                facts(SyncFailureKind::NotReady, None, None, Some("warming")),
                BackfillDeferReason::NotReady,
            ),
            (
                facts(SyncFailureKind::Cancelled, None, None, None),
                BackfillDeferReason::Cancelled,
            ),
        ] {
            let mut scheduler = online_scheduler();
            let action = start_backfill(&mut scheduler, "a", 0, 100);
            scheduler.enqueue_backfill("a", 50, 150);
            let effects = scheduler.report_backfill(action.job_id, 10, Err(kind.clone()));
            assert_eq!(effects.len(), 1);
            match &effects[0] {
                SyncEffect::BackfillDeferred {
                    conversation_id,
                    reason,
                    ..
                } => {
                    assert_eq!(conversation_id, "a");
                    assert_eq!(*reason, expected);
                }
                other => panic!("unexpected {other:?}"),
            }
            assert_eq!(scheduler.queue_len(), 0);
            assert_eq!(scheduler.deferred_len(), 1);
            let deferred = deferred_gap(&scheduler, "a");
            assert_eq!((deferred.after_seq, deferred.until_seq), (0, 150));
            assert_eq!(
                (deferred.rounds_done, deferred.attempt, deferred.retry_at_ms),
                (0, 0, None)
            );
            assert_eq!(scheduler.next_action(10), SyncPoll::default());
            scheduler.on_trigger(SyncTrigger::Online);
            let next = take_action(scheduler.next_action(10));
            assert_eq!((next.round, next.attempt), (1, 1));
        }
    }

    #[test]
    fn terminal_backfill_404_and_fatal_keep_other_queue_gap_but_auth_resets_all() {
        let mut scheduler = online_scheduler();
        let action = start_backfill(&mut scheduler, "a", 0, 100);
        scheduler.enqueue_backfill("a", 50, 150);
        let effects =
            scheduler.report_backfill(action.job_id, 10, Err(protocol_failure(404, false)));
        assert_eq!(effects.len(), 1);
        assert!(matches!(
            &effects[0],
            SyncEffect::BackfillFailed { conversation_id, reason: BackfillFailReason::NotFound, code: Some(code) }
                if conversation_id == "a" && code == "protocol_code"
        ));
        assert!(scheduler.active.is_none());
        assert_eq!(scheduler.queue_len(), 1);
        assert_eq!(scheduler.deferred_len(), 0);
        let next = take_action(scheduler.next_action(10));
        assert_eq!(next.conversation_id, "a");
        assert_eq!((next.after_seq, next.until_seq), (50, 150));

        let mut scheduler = online_scheduler();
        let action = start_backfill(&mut scheduler, "a", 0, 100);
        let effects =
            scheduler.report_backfill(action.job_id, 10, Err(protocol_failure(400, false)));
        assert!(matches!(
            &effects[0],
            SyncEffect::BackfillFailed {
                reason: BackfillFailReason::Fatal,
                ..
            }
        ));
        assert_eq!(scheduler.next_action(10), SyncPoll::default());

        let mut scheduler = online_scheduler();
        let action = start_backfill(&mut scheduler, "a", 0, 100);
        scheduler.update_warm_candidates(&[candidate("w", 1)]);
        scheduler.enqueue_backfill("a", 50, 150);
        scheduler.enqueue_backfill("other", 0, 10);
        let epoch_before = scheduler.epoch();
        let effects =
            scheduler.report_backfill(action.job_id, 10, Err(protocol_failure(401, true)));
        assert_eq!(
            effects,
            vec![SyncEffect::AuthRequired {
                conversation_id: "a".to_owned()
            }]
        );
        assert_eq!(scheduler.epoch(), epoch_before + 1);
        assert!(!scheduler.is_online());
        assert!(scheduler.active.is_none());
        assert_eq!(scheduler.queue_len(), 0);
        assert_eq!(scheduler.deferred_len(), 0);
        assert_eq!(scheduler.warm_candidate_count(), 0);
        assert_eq!(scheduler.next_action(10), SyncPoll::default());
    }

    #[test]
    fn online_gate_promotes_only_when_online_and_offline_preserves_retry() {
        let mut scheduler = SyncMaintenanceScheduler::new(SyncSchedulerConfig::default());
        scheduler.enqueue_backfill("a", 0, 100);
        assert_eq!(scheduler.next_action(0), SyncPoll::default());
        scheduler.on_trigger(SyncTrigger::Online);
        let action = take_action(scheduler.next_action(0));
        assert_eq!((action.round, action.attempt), (1, 1));
        let first = scheduler.report_backfill(action.job_id, 1_000, Err(transport_failure()));
        assert!(first.is_empty());
        assert_eq!(queue_gap(&scheduler, "a").retry_at_ms, Some(1_500));
        scheduler.on_trigger(SyncTrigger::Offline);
        assert_eq!(scheduler.next_action(1_500), SyncPoll::default());
        scheduler.on_trigger(SyncTrigger::SyncStateChanged);
        assert_eq!(scheduler.next_action(1_500), SyncPoll::default());
        scheduler.on_trigger(SyncTrigger::Online);
        let second = take_action(scheduler.next_action(1_500));
        assert_eq!((second.round, second.attempt), (1, 2));

        // Deferred only promotes on Online/SyncStateChanged/RefreshSucceeded while online.
        let mut scheduler = online_scheduler();
        let action = start_backfill(&mut scheduler, "d", 0, 10);
        scheduler.report_backfill(action.job_id, 1, Ok(backfill_outcome(0, 0, 0, false)));
        assert_eq!(scheduler.deferred_len(), 1);
        scheduler.on_trigger(SyncTrigger::Offline);
        scheduler.on_trigger(SyncTrigger::RefreshSucceeded);
        scheduler.on_trigger(SyncTrigger::AuthSucceeded);
        assert_eq!(scheduler.deferred_len(), 1);
        assert_eq!(scheduler.next_action(1), SyncPoll::default());
        scheduler.on_trigger(SyncTrigger::Online);
        assert_eq!(scheduler.deferred_len(), 0);
        assert_eq!(scheduler.queue_len(), 1);
        assert!(scheduler.next_action(1).action.is_some());
    }

    #[test]
    fn warm_priority_core_order_hints_foreground_and_hint_cap() {
        let mut scheduler = online_scheduler();
        scheduler.update_warm_candidates(&[
            candidate("a", 1),
            candidate("b", 1),
            candidate("c", 1),
        ]);
        let action = take_action(scheduler.next_action(0));
        assert_eq!(action.kind, SyncJobKind::WarmStart);
        assert_eq!(action.conversation_id, "a");
        assert_eq!(action.generation, Some(1));
        scheduler.report_warm(action.job_id, 0, Ok(warm_outcome("a", 0, true)));

        scheduler.hint_warm_start("c", false);
        scheduler.hint_warm_start("b", false);
        let action = take_action(scheduler.next_action(0));
        assert_eq!(action.conversation_id, "b");
        scheduler.report_warm(action.job_id, 0, Ok(warm_outcome("b", 0, true)));
        let action = take_action(scheduler.next_action(0));
        assert_eq!(action.conversation_id, "c");
        scheduler.report_warm(action.job_id, 0, Ok(warm_outcome("c", 0, true)));

        let mut scheduler = online_scheduler();
        scheduler.update_warm_candidates(&[candidate("a", 1), candidate("b", 1)]);
        scheduler.hint_warm_start("b", false);
        scheduler.hint_warm_start("a", true);
        assert_eq!(scheduler.foreground.as_deref(), Some("a"));
        let action = take_action(scheduler.next_action(0));
        assert_eq!(action.conversation_id, "a");
        scheduler.report_warm(action.job_id, 0, Ok(warm_outcome("a", 0, true)));
        let action = take_action(scheduler.next_action(0));
        assert_eq!(action.conversation_id, "b");
        scheduler.hint_warm_start("", true);
        assert_eq!(scheduler.foreground, None);

        let mut scheduler = online_scheduler();
        for index in 0..40 {
            scheduler.hint_warm_start(&format!("c{index}"), false);
        }
        assert_eq!(scheduler.hints.len(), 32);
        assert_eq!(scheduler.hints.front().unwrap(), "c39");
        assert_eq!(scheduler.hints.back().unwrap(), "c8");
        scheduler.hint_warm_start("c39", false);
        assert_eq!(scheduler.hints.len(), 32);
        assert_eq!(scheduler.hints.front().unwrap(), "c39");
        scheduler.update_warm_candidates(&[candidate("x", 1), candidate("y", 1)]);
        let action = take_action(scheduler.next_action(0));
        assert_eq!(action.conversation_id, "x");
        scheduler.report_warm(action.job_id, 0, Ok(warm_outcome("x", 0, true)));
        scheduler.hint_warm_start("y", false);
        let action = take_action(scheduler.next_action(0));
        assert_eq!(action.conversation_id, "y");
    }

    #[test]
    fn anti_starvation_streak4_and_foreground_exception() {
        let mut scheduler = online_scheduler();
        let mut candidates = Vec::new();
        for id in ["a", "b", "c", "d", "e"] {
            candidates.push(candidate(id, 1));
        }
        scheduler.update_warm_candidates(&candidates);
        scheduler.enqueue_backfill("bg", 0, 10);
        for expected in ["a", "b", "c", "d"] {
            let action = take_action(scheduler.next_action(0));
            assert_eq!(action.kind, SyncJobKind::WarmStart);
            assert_eq!(action.conversation_id, expected);
            scheduler.report_warm(action.job_id, 0, Ok(warm_outcome(expected, 0, true)));
        }
        assert_eq!(scheduler.warm_background_streak(), 4);
        // trigger/candidate refresh does not clear streak
        scheduler.on_trigger(SyncTrigger::RefreshSucceeded);
        scheduler.update_warm_candidates(&candidates);
        assert_eq!(scheduler.warm_background_streak(), 4);
        // foreground warm is always first even at quota; it does not change streak.
        scheduler.hint_warm_start("e", true);
        let foreground = take_action(scheduler.next_action(0));
        assert_eq!(foreground.kind, SyncJobKind::WarmStart);
        assert_eq!(foreground.conversation_id, "e");
        assert_eq!(scheduler.warm_background_streak(), 4);
        scheduler.report_warm(foreground.job_id, 0, Ok(warm_outcome("e", 0, true)));
        let backfill = take_action(scheduler.next_action(0));
        assert_eq!(backfill.kind, SyncJobKind::Backfill);
        assert_eq!(backfill.conversation_id, "bg");
        assert_eq!(scheduler.warm_background_streak(), 0);
        scheduler.report_backfill(backfill.job_id, 0, Ok(backfill_outcome(1, 1, 10, true)));
        assert_eq!(scheduler.warm_background_streak(), 0);
    }

    #[test]
    fn anti_starvation_continues_warm_without_ready_backfill_and_foreground_backfill_clears_streak()
    {
        let mut scheduler = online_scheduler();
        let mut candidates = Vec::new();
        for id in ["a", "b", "c", "d", "e"] {
            candidates.push(candidate(id, 1));
        }
        scheduler.update_warm_candidates(&candidates);
        scheduler.enqueue_backfill("bg", 0, 10);
        scheduler.queue.front_mut().unwrap().retry_at_ms = Some(500);
        for expected in ["a", "b", "c", "d"] {
            let action = take_action(scheduler.next_action(0));
            assert_eq!(action.kind, SyncJobKind::WarmStart);
            assert_eq!(action.conversation_id, expected);
            scheduler.report_warm(action.job_id, 0, Ok(warm_outcome(expected, 0, true)));
        }
        assert_eq!(scheduler.warm_background_streak(), 4);
        // No ready backfill: background warm still allowed, streak stays capped at 4.
        let action = take_action(scheduler.next_action(100));
        assert_eq!(action.kind, SyncJobKind::WarmStart);
        assert_eq!(action.conversation_id, "e");
        assert_eq!(scheduler.warm_background_streak(), 4);
        scheduler.report_warm(action.job_id, 100, Ok(warm_outcome("e", 0, true)));
        let poll = scheduler.next_action(100);
        assert_eq!(poll.action, None);
        assert_eq!(poll.wake_at_ms, Some(500));
        // Once backfill is ready, the next non-foreground selection is the quota backfill.
        let backfill = take_action(scheduler.next_action(500));
        assert_eq!(backfill.kind, SyncJobKind::Backfill);
        assert_eq!(backfill.conversation_id, "bg");
        assert_eq!(scheduler.warm_background_streak(), 0);

        let mut scheduler = online_scheduler();
        scheduler.update_warm_candidates(&[candidate("w", 1)]);
        scheduler.enqueue_backfill("fg", 0, 10);
        scheduler.hint_warm_start("fg", true);
        let action = take_action(scheduler.next_action(0));
        assert_eq!(action.kind, SyncJobKind::Backfill);
        assert_eq!(action.conversation_id, "fg");
        // no streak accumulated yet, but after a background warm a later foreground backfill resets
        scheduler.report_backfill(action.job_id, 0, Ok(backfill_outcome(1, 1, 10, true)));
    }

    #[test]
    fn warm_transient_backoff_effect_attempts_and_gen_reset() {
        let mut scheduler = online_scheduler();
        scheduler.update_warm_candidates(&[candidate("a", 1)]);
        let mut now = 0_u64;
        let mut delays = Vec::new();
        let mut attempts = Vec::new();
        for round in 1..=7_u32 {
            let action = take_action(scheduler.next_action(now));
            assert_eq!(action.generation, Some(1));
            let effects = scheduler.report_warm(action.job_id, now, Err(transport_failure()));
            assert_eq!(effects.len(), 1);
            match &effects[0] {
                SyncEffect::WarmFailed {
                    conversation_id,
                    generation,
                    attempt,
                    retry_after_ms,
                    code,
                } => {
                    assert_eq!(conversation_id, "a");
                    assert_eq!(*generation, 1);
                    assert_eq!(*attempt, round);
                    assert_eq!(*code, Some("timeout".to_owned()));
                    delays.push(*retry_after_ms);
                    attempts.push(*attempt);
                }
                other => panic!("unexpected {other:?}"),
            }
            now += delays.last().unwrap();
        }
        assert_eq!(
            delays,
            vec![500, 1_000, 2_000, 4_000, 8_000, 16_000, 30_000]
        );
        assert_eq!(attempts, vec![1, 2, 3, 4, 5, 6, 7]);
        assert_eq!(scheduler.warm_failures.get("a").unwrap().retry_at_ms, now);
        let before = scheduler.next_action(now - 1);
        assert_eq!(before.action, None);
        assert_eq!(before.wake_at_ms, Some(now));
        // A generation change resets everything and is immediately attemptable.
        scheduler.update_warm_candidates(&[candidate("a", 2)]);
        assert!(!scheduler.warm_failures.contains_key("a"));
        let action = take_action(scheduler.next_action(now));
        assert_eq!(action.generation, Some(2));
        let effects = scheduler.report_warm(action.job_id, now, Ok(warm_outcome("a", 100, false)));
        assert!(matches!(effects[0], SyncEffect::WarmCompleted { .. }));
        assert!(!scheduler.warm_failures.contains_key("a"));

        let mut scheduler = online_scheduler();
        scheduler.update_warm_candidates(&[candidate("a", 1)]);
        let action = take_action(scheduler.next_action(0));
        scheduler.report_warm(action.job_id, 0, Err(transport_failure()));
        // Other lane work is allowed during warm backoff.
        scheduler.enqueue_backfill("b", 0, 10);
        let backfill = take_action(scheduler.next_action(100));
        assert_eq!(backfill.kind, SyncJobKind::Backfill);
    }

    #[test]
    fn warm_not_ready_timer_clears_on_trigger_and_generation() {
        let mut scheduler = online_scheduler();
        scheduler.update_warm_candidates(&[candidate("a", 1)]);
        let action = take_action(scheduler.next_action(0));
        let effects = scheduler.report_warm(
            action.job_id,
            1_000,
            Err(facts(
                SyncFailureKind::NotReady,
                None,
                None,
                Some("warming"),
            )),
        );
        assert!(effects.is_empty());
        assert_eq!(scheduler.warm_not_ready.get("a").unwrap().attempts, 1);
        assert_eq!(
            scheduler.warm_not_ready.get("a").unwrap().retry_at_ms,
            1_500
        );
        assert!(!scheduler.warm_failures.contains_key("a"));
        let poll = scheduler.next_action(1_499);
        assert_eq!(poll.action, None);
        assert_eq!(poll.wake_at_ms, Some(1_500));
        let action = take_action(scheduler.next_action(1_500));
        assert_eq!(action.generation, Some(1));
        let effects = scheduler.report_warm(
            action.job_id,
            1_600,
            Err(facts(SyncFailureKind::NotReady, None, None, None)),
        );
        assert!(effects.is_empty());
        assert_eq!(scheduler.warm_not_ready.get("a").unwrap().attempts, 2);
        assert_eq!(
            scheduler.warm_not_ready.get("a").unwrap().retry_at_ms,
            2_600
        );
        scheduler.on_trigger(SyncTrigger::Online);
        assert!(!scheduler.warm_not_ready.contains_key("a"));
        let action = take_action(scheduler.next_action(1_600));
        assert_eq!(action.generation, Some(1));
        scheduler.report_warm(
            action.job_id,
            1_600,
            Err(facts(SyncFailureKind::NotReady, None, None, None)),
        );
        assert!(scheduler.warm_not_ready.contains_key("a"));
        scheduler.update_warm_candidates(&[candidate("a", 2)]);
        assert!(!scheduler.warm_not_ready.contains_key("a"));
        assert_eq!(
            take_action(scheduler.next_action(1_600)).generation,
            Some(2)
        );
    }

    #[test]
    fn warm_terminal_suppresses_same_generation_and_suspends_same_conversation_backfill() {
        let mut scheduler = online_scheduler();
        scheduler.update_warm_candidates(&[candidate("a", 1)]);
        let action = take_action(scheduler.next_action(0));
        let effects = scheduler.report_warm(action.job_id, 10, Err(protocol_failure(404, false)));
        assert_eq!(effects.len(), 1);
        assert!(matches!(
            &effects[0],
            SyncEffect::WarmTerminal { conversation_id, generation: 1, code: Some(code) }
                if conversation_id == "a" && code == "protocol_code"
        ));
        assert_eq!(scheduler.warm_candidate_count(), 1);
        assert_eq!(scheduler.next_action(10), SyncPoll::default());
        scheduler.on_trigger(SyncTrigger::Online);
        scheduler.on_trigger(SyncTrigger::RefreshSucceeded);
        scheduler.update_warm_candidates(&[candidate("a", 1)]);
        assert_eq!(scheduler.next_action(10), SyncPoll::default());
        // terminal candidate still suspends same-conversation backfill, but not other conversations.
        scheduler.enqueue_backfill("a", 0, 10);
        assert_eq!(scheduler.next_action(10), SyncPoll::default());
        scheduler.enqueue_backfill("b", 0, 10);
        let other = take_action(scheduler.next_action(10));
        assert_eq!(other.conversation_id, "b");
        scheduler.report_backfill(other.job_id, 11, Ok(backfill_outcome(1, 1, 10, true)));
        assert_eq!(scheduler.next_action(11), SyncPoll::default());
        // terminal stays for same generation; new generation allows an immediate attempt.
        scheduler.update_warm_candidates(&[candidate("a", 2)]);
        let action = take_action(scheduler.next_action(12));
        assert_eq!(action.kind, SyncJobKind::WarmStart);
        assert_eq!(action.generation, Some(2));
        // terminal for generation 2 suppresses again; disappearance + reappearance allows retry.
        scheduler.report_warm(action.job_id, 13, Err(protocol_failure(400, false)));
        assert_eq!(scheduler.next_action(13), SyncPoll::default());
        scheduler.update_warm_candidates(&[]);
        assert!(!scheduler.warm_terminal.contains_key("a"));
        // Candidate disappearance clears terminal and unsuspends the same-conversation queue gap.
        let backfill = take_action(scheduler.next_action(13));
        assert_eq!(backfill.kind, SyncJobKind::Backfill);
        assert_eq!(backfill.conversation_id, "a");
        scheduler.report_backfill(backfill.job_id, 13, Ok(backfill_outcome(1, 1, 10, true)));
        scheduler.update_warm_candidates(&[candidate("a", 2)]);
        let action = take_action(scheduler.next_action(13));
        assert_eq!(action.generation, Some(2));
    }

    #[test]
    fn warm_stale_suppresses_only_active_generation_and_new_generation_wins() {
        let mut scheduler = online_scheduler();
        scheduler.update_warm_candidates(&[candidate("a", 1)]);
        let action = take_action(scheduler.next_action(0));
        let effects = scheduler.report_warm(action.job_id, 0, Ok(warm_outcome("a", 0, true)));
        assert_eq!(
            effects,
            vec![SyncEffect::WarmStale {
                conversation_id: "a".to_owned(),
                generation: 1
            }]
        );
        assert!(!scheduler.warm_failures.contains_key("a"));
        assert_eq!(scheduler.next_action(0), SyncPoll::default());
        scheduler.update_warm_candidates(&[candidate("a", 1)]);
        assert_eq!(scheduler.next_action(0), SyncPoll::default());
        scheduler.update_warm_candidates(&[candidate("a", 2)]);
        let action = take_action(scheduler.next_action(0));
        assert_eq!(action.generation, Some(2));

        // Candidate generation changes while the old-generation warm action is active.
        let mut scheduler = online_scheduler();
        scheduler.update_warm_candidates(&[candidate("a", 1)]);
        let action = take_action(scheduler.next_action(0));
        scheduler.update_warm_candidates(&[candidate("a", 2)]);
        let effects = scheduler.report_warm(action.job_id, 0, Ok(warm_outcome("a", 0, true)));
        assert_eq!(
            effects[0],
            SyncEffect::WarmStale {
                conversation_id: "a".to_owned(),
                generation: 1
            }
        );
        let next = take_action(scheduler.next_action(0));
        assert_eq!(next.generation, Some(2));
    }

    #[test]
    fn warm_success_deferred_gap_is_cropped_promoted_and_immediately_actionable() {
        let mut scheduler = online_scheduler();
        scheduler.enqueue_backfill("a", 0, 100);
        let first = take_action(scheduler.next_action(0));
        scheduler.report_backfill(first.job_id, 1, Ok(backfill_outcome(0, 0, 0, false)));
        assert_eq!(scheduler.deferred_len(), 1);
        let old_order = scheduler.deferred[0].order;
        scheduler.update_warm_candidates(&[candidate("a", 1)]);
        let warm = take_action(scheduler.next_action(2));
        assert_eq!(warm.kind, SyncJobKind::WarmStart);
        let effects = scheduler.report_warm(warm.job_id, 3, Ok(warm_outcome("a", 50, false)));
        assert_eq!(effects.len(), 1);
        assert!(matches!(
            &effects[0],
            SyncEffect::WarmCompleted { conversation_id, fetched: 3, applied: 2, last_seq: 50 } if conversation_id == "a"
        ));
        assert_eq!(scheduler.deferred_len(), 0);
        assert_eq!(scheduler.queue_len(), 1);
        let gap = queue_gap(&scheduler, "a");
        assert_eq!((gap.after_seq, gap.until_seq), (50, 100));
        assert_eq!(
            (gap.rounds_done, gap.attempt, gap.retry_at_ms),
            (0, 0, None)
        );
        assert!(gap.order > old_order);
        assert_eq!(scheduler.warm_candidate_count(), 0);
        assert_eq!(scheduler.warm_succeeded.get("a"), Some(&1));
        // No trigger is required: warm success promotes the deferred gap to queue immediately.
        let next = take_action(scheduler.next_action(4));
        assert_eq!(next.kind, SyncJobKind::Backfill);
        assert_eq!(
            (next.after_seq, next.until_seq, next.round, next.attempt),
            (50, 100, 1, 1)
        );
    }

    #[test]
    fn warm_success_queue_gap_crops_keeps_order_and_drops_or_keeps_by_last_seq() {
        let mut scheduler = online_scheduler();
        scheduler.update_warm_candidates(&[candidate("a", 1)]);
        scheduler.enqueue_backfill("a", 0, 100);
        let order_before = scheduler.queue[0].order;
        let warm = take_action(scheduler.next_action(0));
        assert_eq!(warm.kind, SyncJobKind::WarmStart);
        let effects = scheduler.report_warm(warm.job_id, 1, Ok(warm_outcome("a", 50, false)));
        assert!(matches!(effects[0], SyncEffect::WarmCompleted { .. }));
        assert_eq!(scheduler.queue_len(), 1);
        let gap = queue_gap(&scheduler, "a");
        assert_eq!((gap.after_seq, gap.until_seq), (50, 100));
        assert_eq!(
            (gap.rounds_done, gap.attempt, gap.retry_at_ms),
            (0, 0, None)
        );
        assert_eq!(gap.order, order_before);
        assert_eq!(take_action(scheduler.next_action(1)).after_seq, 50);

        // last_seq below gap.after: original after is kept.
        let mut scheduler = online_scheduler();
        scheduler.update_warm_candidates(&[candidate("a", 1)]);
        scheduler.enqueue_backfill("a", 80, 100);
        let warm = take_action(scheduler.next_action(0));
        scheduler.report_warm(warm.job_id, 1, Ok(warm_outcome("a", 60, false)));
        assert_eq!(scheduler.queue_len(), 1);
        assert_eq!(
            (
                queue_gap(&scheduler, "a").after_seq,
                queue_gap(&scheduler, "a").until_seq
            ),
            (80, 100)
        );
        assert_eq!(take_action(scheduler.next_action(1)).after_seq, 80);

        // last_seq >= until: queue gap is dropped, no backfill remains.
        let mut scheduler = online_scheduler();
        scheduler.update_warm_candidates(&[candidate("a", 1)]);
        scheduler.enqueue_backfill("a", 0, 100);
        let warm = take_action(scheduler.next_action(0));
        scheduler.report_warm(warm.job_id, 1, Ok(warm_outcome("a", 100, false)));
        assert_eq!(scheduler.queue_len(), 0);
        assert_eq!(scheduler.next_action(1), SyncPoll::default());
    }

    #[test]
    fn warm_success_candidate_filter_same_gen_ignored_new_gen_clears_and_absent_clears() {
        let mut scheduler = online_scheduler();
        scheduler.update_warm_candidates(&[candidate("a", 1), candidate("a", 1)]);
        assert_eq!(scheduler.warm_candidate_count(), 1);
        let warm = take_action(scheduler.next_action(0));
        let effects = scheduler.report_warm(warm.job_id, 1, Ok(warm_outcome("a", 100, false)));
        assert!(matches!(effects[0], SyncEffect::WarmCompleted { .. }));
        assert_eq!(scheduler.warm_candidate_count(), 0);
        assert_eq!(scheduler.warm_succeeded.get("a"), Some(&1));

        // Host refresh failed / did not happen: no stale pre-report snapshot is reused; gap can run.
        scheduler.enqueue_backfill("a", 0, 100);
        let backfill = take_action(scheduler.next_action(2));
        assert_eq!(backfill.kind, SyncJobKind::Backfill);
        scheduler.report_backfill(backfill.job_id, 3, Ok(backfill_outcome(1, 1, 100, true)));

        // Fresh snapshot still has the succeeded same generation: ignored, not re-suspended.
        scheduler.update_warm_candidates(&[candidate("a", 1)]);
        scheduler.update_warm_candidates(&[candidate("a", 1)]);
        assert_eq!(scheduler.warm_candidate_count(), 0);
        let poll = scheduler.next_action(4);
        assert_eq!(poll.action, None);

        // New generation is real and clears succeeded.
        scheduler.update_warm_candidates(&[candidate("a", 2)]);
        assert_eq!(scheduler.warm_candidate_count(), 1);
        assert!(!scheduler.warm_succeeded.contains_key("a"));
        let action = take_action(scheduler.next_action(4));
        assert_eq!(action.kind, SyncJobKind::WarmStart);
        assert_eq!(action.generation, Some(2));

        // Snapshot absence clears succeeded; the same generation may then be attempted again.
        let mut scheduler = online_scheduler();
        scheduler.update_warm_candidates(&[candidate("a", 1)]);
        let warm = take_action(scheduler.next_action(0));
        scheduler.report_warm(warm.job_id, 1, Ok(warm_outcome("a", 0, false)));
        scheduler.update_warm_candidates(&[]);
        assert!(!scheduler.warm_succeeded.contains_key("a"));
        scheduler.update_warm_candidates(&[candidate("a", 1)]);
        assert_eq!(scheduler.warm_candidate_count(), 1);
        assert_eq!(take_action(scheduler.next_action(1)).generation, Some(1));
    }

    #[test]
    fn single_lane_and_wrong_or_duplicate_reports_are_no_ops() {
        let mut scheduler = online_scheduler();
        scheduler.enqueue_backfill("a", 0, 100);
        let action = take_action(scheduler.next_action(0));
        assert_eq!(scheduler.next_action(1), SyncPoll::default());
        // wrong job id / wrong kind / wrong result conversation leave the active untouched
        assert!(
            scheduler
                .report_backfill(action.job_id + 1, 1, Ok(backfill_outcome(1, 1, 100, true)))
                .is_empty()
        );
        assert!(
            !scheduler
                .report_backfill(action.job_id, 1, Ok(backfill_outcome(1, 1, 100, true)))
                .is_empty()
        );
        assert!(!scheduler.has_active());
        assert!(
            scheduler
                .report_backfill(action.job_id, 2, Ok(backfill_outcome(1, 1, 100, true)))
                .is_empty()
        );

        let mut scheduler = online_scheduler();
        scheduler.enqueue_backfill("a", 0, 100);
        let action = take_action(scheduler.next_action(0));
        assert!(
            scheduler
                .report_warm(action.job_id, 1, Ok(warm_outcome("a", 0, false)))
                .is_empty()
        );
        assert!(scheduler.has_active());
        assert!(
            scheduler
                .report_warm(action.job_id + 1, 1, Ok(warm_outcome("a", 0, false)))
                .is_empty()
        );
        assert!(scheduler.has_active());
        assert!(
            !scheduler
                .report_backfill(action.job_id, 1, Ok(backfill_outcome(1, 1, 100, true)))
                .is_empty()
        );
        assert!(!scheduler.has_active());

        let mut scheduler = online_scheduler();
        scheduler.update_warm_candidates(&[candidate("a", 1)]);
        let warm = take_action(scheduler.next_action(0));
        assert!(
            scheduler
                .report_warm(warm.job_id, 1, Ok(warm_outcome("other", 0, false)))
                .is_empty()
        );
        assert!(scheduler.has_active());
        assert!(
            scheduler
                .report_backfill(warm.job_id, 1, Ok(backfill_outcome(1, 1, 10, true)))
                .is_empty()
        );
        assert!(scheduler.has_active());
        let effects = scheduler.report_warm(warm.job_id, 1, Ok(warm_outcome("a", 0, true)));
        assert!(matches!(effects[0], SyncEffect::WarmStale { .. }));
        assert!(!scheduler.has_active());
        assert!(
            scheduler
                .report_warm(warm.job_id, 1, Ok(warm_outcome("a", 0, false)))
                .is_empty()
        );
    }

    #[test]
    fn reset_clears_all_state_but_preserves_job_and_order_counters() {
        let mut scheduler = online_scheduler();
        scheduler.enqueue_backfill("d", 0, 10);
        let deferred_action = take_action(scheduler.next_action(0));
        scheduler.report_backfill(
            deferred_action.job_id,
            1,
            Ok(backfill_outcome(0, 0, 0, false)),
        );
        scheduler.enqueue_backfill("q", 0, 10);
        let queued_action = take_action(scheduler.next_action(1));
        assert!(
            scheduler
                .report_backfill(queued_action.job_id, 100, Err(transport_failure()))
                .is_empty()
        );
        scheduler.update_warm_candidates(&[candidate("w", 1)]);
        scheduler.hint_warm_start("w", true);
        scheduler.hint_warm_start("old", false);
        let warm_action = take_action(scheduler.next_action(100));
        scheduler.report_warm(warm_action.job_id, 100, Err(protocol_failure(404, false)));
        scheduler.warm_background_streak = 3;
        scheduler.warm_succeeded.insert("old".to_owned(), 1);
        let epoch_before = scheduler.epoch();
        let next_order_before = scheduler.next_order;
        let next_job_before = scheduler.next_job_id;

        scheduler.reset();
        assert_eq!(scheduler.epoch(), epoch_before + 1);
        assert_eq!(scheduler.next_order, next_order_before);
        assert_eq!(scheduler.next_job_id, next_job_before);
        assert!(!scheduler.is_online());
        assert!(scheduler.active.is_none());
        assert_eq!(
            (
                scheduler.queue_len(),
                scheduler.deferred_len(),
                scheduler.warm_candidate_count()
            ),
            (0, 0, 0)
        );
        assert!(scheduler.hints.is_empty());
        assert_eq!(scheduler.foreground, None);
        assert!(scheduler.warm_failures.is_empty());
        assert!(scheduler.warm_not_ready.is_empty());
        assert!(scheduler.warm_suppressed.is_empty());
        assert!(scheduler.warm_terminal.is_empty());
        assert!(scheduler.warm_succeeded.is_empty());
        assert_eq!(scheduler.warm_background_streak(), 0);
        assert_eq!(scheduler.next_action(100), SyncPoll::default());
        assert!(
            scheduler
                .report_warm(warm_action.job_id, 100, Ok(warm_outcome("w", 0, false)))
                .is_empty()
        );

        scheduler.on_trigger(SyncTrigger::Online);
        scheduler.enqueue_backfill("new", 0, 10);
        assert!(scheduler.queue[0].order >= next_order_before);
        let new_action = take_action(scheduler.next_action(100));
        assert!(new_action.job_id > warm_action.job_id);
        assert!(new_action.job_id >= next_job_before);
        scheduler.update_warm_candidates(&[candidate("new", 1)]);
        assert_eq!(scheduler.warm_candidate_count(), 1);
    }

    #[test]
    fn wake_at_min_retry_and_excludes_suspended_or_terminal_candidates() {
        let mut scheduler = online_scheduler();
        scheduler.enqueue_backfill("a", 0, 10);
        let a = take_action(scheduler.next_action(0));
        scheduler.report_backfill(a.job_id, 100, Err(transport_failure()));
        scheduler.enqueue_backfill("b", 0, 10);
        let b = take_action(scheduler.next_action(100));
        scheduler.report_backfill(b.job_id, 200, Err(transport_failure()));
        let poll = scheduler.next_action(200);
        assert_eq!(poll.action, None);
        assert_eq!(poll.wake_at_ms, Some(600));
        let a_retry = take_action(scheduler.next_action(600));
        assert_eq!(a_retry.conversation_id, "a");
        scheduler.report_backfill(a_retry.job_id, 600, Ok(backfill_outcome(1, 1, 10, true)));
        assert_eq!(take_action(scheduler.next_action(700)).conversation_id, "b");

        let mut scheduler = online_scheduler();
        scheduler.update_warm_candidates(&[candidate("w", 1)]);
        scheduler.enqueue_backfill("w", 0, 10);
        let warm = take_action(scheduler.next_action(0));
        scheduler.report_warm(warm.job_id, 0, Err(protocol_failure(404, false)));
        scheduler.queue.front_mut().unwrap().retry_at_ms = Some(9_999);
        assert_eq!(scheduler.next_action(1), SyncPoll::default());
        scheduler.update_warm_candidates(&[]);
        let poll = scheduler.next_action(1);
        assert_eq!(poll.action, None);
        assert_eq!(poll.wake_at_ms, Some(9_999));
    }

    #[test]
    fn config_backoff_tables_and_caps_match_d_b_f() {
        let config = SyncSchedulerConfig::default();
        assert_eq!(
            (
                config.backfill_limit,
                config.backfill_max_rounds,
                config.backfill_max_attempts
            ),
            (100, 10, 3)
        );
        assert_eq!(
            [1, 2, 3, 4, 5, 6, 7, 8, 9].map(|n| config.backfill_backoff_ms(n)),
            [
                500, 1_000, 2_000, 4_000, 8_000, 16_000, 32_000, 60_000, 60_000
            ]
        );
        assert_eq!(
            [1, 2, 3, 4, 5, 6, 7, 8].map(|n| config.warm_backoff_ms(n)),
            [500, 1_000, 2_000, 4_000, 8_000, 16_000, 30_000, 30_000]
        );
        assert_eq!(config.warm_backoff_ms(0), 0);
    }

    fn assert_scheduler_invariants(scheduler: &SyncMaintenanceScheduler) {
        let mut queue_ids = std::collections::HashSet::new();
        let mut previous_order = 0_u64;
        for gap in &scheduler.queue {
            assert!(
                queue_ids.insert(gap.conversation_id.as_str()),
                "duplicate queue conversation"
            );
            assert!(gap.rounds_done < scheduler.config.backfill_max_rounds);
            assert!(gap.attempt < scheduler.config.backfill_max_attempts);
            assert!(gap.after_seq < gap.until_seq);
            if previous_order != 0 {
                assert!(gap.order >= previous_order, "queue is not order sorted");
            }
            previous_order = gap.order;
        }
        let mut deferred_ids = std::collections::HashSet::new();
        for gap in &scheduler.deferred {
            assert!(
                deferred_ids.insert(gap.conversation_id.as_str()),
                "duplicate deferred conversation"
            );
            assert!(
                !queue_ids.contains(gap.conversation_id.as_str()),
                "queue/deferred must be exclusive"
            );
            assert_eq!(
                (gap.rounds_done, gap.attempt, gap.retry_at_ms),
                (0, 0, None)
            );
            assert!(gap.after_seq < gap.until_seq);
        }
        let mut candidate_ids = std::collections::HashSet::new();
        for candidate in &scheduler.candidates {
            assert!(
                candidate_ids.insert(candidate.conversation_id.as_str()),
                "duplicate candidate"
            );
        }
        assert!(scheduler.warm_background_streak <= scheduler.config.warm_background_burst);
        if let Some(ActiveJob::Backfill { gap, .. }) = &scheduler.active {
            assert!(gap.rounds_done < scheduler.config.backfill_max_rounds);
            assert!(gap.attempt < scheduler.config.backfill_max_attempts);
        }
    }

    fn assert_action_consistent(
        scheduler: &SyncMaintenanceScheduler,
        action: &SyncAction,
        was_active: bool,
        was_online: bool,
    ) {
        assert!(was_online, "action must not be issued while offline");
        assert!(!was_active, "action must not be issued while active");
        assert!(action.round <= 10 && action.attempt <= 3);
        match action.kind {
            SyncJobKind::Backfill => {
                let Some(ActiveJob::Backfill { job_id, gap }) = scheduler.active.as_ref() else {
                    panic!("backfill action without active backfill");
                };
                assert_eq!(*job_id, action.job_id);
                assert_eq!(gap.conversation_id, action.conversation_id);
                assert_eq!(gap.after_seq, action.after_seq);
                assert_eq!(gap.until_seq, action.until_seq);
                assert_eq!(action.round, gap.rounds_done + 1);
                assert_eq!(action.attempt, gap.attempt + 1);
                assert_eq!(action.limit, 100);
                assert_eq!(action.generation, None);
                assert!(!scheduler.is_suspended(&action.conversation_id));
                assert!(
                    scheduler
                        .queue
                        .iter()
                        .all(|gap| gap.conversation_id != action.conversation_id)
                );
            }
            SyncJobKind::WarmStart => {
                let Some(ActiveJob::WarmStart {
                    job_id,
                    conversation_id,
                    generation,
                }) = scheduler.active.as_ref()
                else {
                    panic!("warm action without active warm");
                };
                assert_eq!(*job_id, action.job_id);
                assert_eq!(conversation_id, &action.conversation_id);
                assert_eq!(action.generation, Some(*generation));
                assert_eq!(
                    (
                        action.after_seq,
                        action.until_seq,
                        action.limit,
                        action.round,
                        action.attempt
                    ),
                    (0, 0, 0, 0, 0)
                );
                assert!(
                    scheduler
                        .candidates
                        .iter()
                        .any(|c| c.conversation_id == action.conversation_id
                            && c.generation == *generation)
                );
                assert!(
                    scheduler
                        .warm_terminal
                        .get(&action.conversation_id)
                        .copied()
                        != Some(*generation)
                );
                assert!(
                    scheduler
                        .warm_succeeded
                        .get(&action.conversation_id)
                        .copied()
                        != Some(*generation)
                );
            }
        }
    }

    fn random_facts(rng: &mut u64) -> SyncFailureFacts {
        let choice = (*rng >> 8) % 12;
        *rng = rng
            .wrapping_mul(6364136223846793005)
            .wrapping_add(1442695040888963407);
        match choice {
            0 => facts(
                SyncFailureKind::Transport,
                None,
                Some(true),
                Some("timeout"),
            ),
            1 => facts(SyncFailureKind::Backpressure, None, None, Some("busy")),
            2 => facts(
                SyncFailureKind::Protocol,
                Some(500),
                Some(false),
                Some("server"),
            ),
            3 => facts(
                SyncFailureKind::Protocol,
                Some(429),
                Some(true),
                Some("rate_limit"),
            ),
            4 => facts(SyncFailureKind::NotReady, None, None, Some("warming")),
            5 => facts(SyncFailureKind::Cancelled, None, None, None),
            6 => facts(
                SyncFailureKind::Protocol,
                Some(404),
                Some(false),
                Some("not_found"),
            ),
            7 => facts(
                SyncFailureKind::Protocol,
                Some(400),
                Some(false),
                Some("bad_request"),
            ),
            8 => facts(
                SyncFailureKind::Protocol,
                Some(401),
                Some(false),
                Some("unauthorized"),
            ),
            9 => facts(SyncFailureKind::Other, None, None, None),
            10 => facts(SyncFailureKind::AuthRequired, None, None, None),
            _ => facts(SyncFailureKind::Transport, None, Some(false), Some("tls")),
        }
    }

    fn random_report(
        scheduler: &mut SyncMaintenanceScheduler,
        now: u64,
        rng: &mut u64,
    ) -> Vec<SyncEffect> {
        use std::collections::hash_map::DefaultHasher;
        use std::hash::{Hash, Hasher};
        let mut hasher = DefaultHasher::new();
        now.hash(&mut hasher);
        (*rng).hash(&mut hasher);
        let seed = hasher.finish();
        *rng = rng
            .wrapping_mul(6364136223846793005)
            .wrapping_add(1442695040888963407);
        let choice = (seed >> 8) % 16;
        match scheduler.active.as_ref() {
            Some(ActiveJob::Backfill { job_id, gap }) => {
                let job_id = *job_id;
                let after = gap.after_seq;
                let until = gap.until_seq;
                match choice {
                    0 | 1 => scheduler.report_backfill(
                        job_id,
                        now,
                        Ok(backfill_outcome(7, 6, until, true)),
                    ),
                    2 | 3 => scheduler.report_backfill(
                        job_id,
                        now,
                        Ok(backfill_outcome(1, 1, after, false)),
                    ),
                    4..=8 => {
                        let last = if until > after + 1 {
                            after + 1 + (seed % (until - after - 1) as u64) as i64
                        } else {
                            after + 1
                        };
                        let complete = last >= until;
                        scheduler.report_backfill(
                            job_id,
                            now,
                            Ok(backfill_outcome(2, 2, last, complete)),
                        )
                    }
                    _ => scheduler.report_backfill(job_id, now, Err(random_facts(rng))),
                }
            }
            Some(ActiveJob::WarmStart {
                job_id,
                conversation_id,
                generation: _,
            }) => {
                let job_id = *job_id;
                let conv = conversation_id.clone();
                match choice {
                    0 | 1 => scheduler.report_warm(
                        job_id,
                        now,
                        Ok(warm_outcome(&conv, (seed % 130) as i64, false)),
                    ),
                    2 => scheduler.report_warm(job_id, now, Ok(warm_outcome(&conv, 0, true))),
                    3..=8 => scheduler.report_warm(job_id, now, Err(random_facts(rng))),
                    _ => scheduler.report_warm(job_id, now, Err(protocol_failure(404, false))),
                }
            }
            None => Vec::new(),
        }
    }

    #[test]
    fn property_random_sequences_hold_invariants() {
        let mut rng = 0x5eed_1234_9abc_def1_u64;
        for seed in 0..8_u64 {
            rng ^= seed.wrapping_add(1).wrapping_mul(0x9e37_79b9_7f4a_7c15);
            let mut scheduler = online_scheduler();
            let mut now = 0_u64;
            let mut issued_jobs = std::collections::HashSet::new();
            for _step in 0..1500 {
                rng = rng
                    .wrapping_mul(6364136223846793005)
                    .wrapping_add(1442695040888963407);
                now = now.saturating_add((rng >> 16) % 700);
                match (rng >> 8) % 20 {
                    0..=5 => {
                        let id = ["a", "b", "c", "d", "e", "f"][(rng as usize >> 12) % 6];
                        let after = (rng >> 20) as i64 % 100;
                        let width = 1 + ((rng >> 28) as i64 % 120);
                        scheduler.enqueue_backfill(id, after, after + width);
                    }
                    6..=10 => {
                        let mut list = Vec::new();
                        for id in ["a", "b", "c", "d", "e"] {
                            if (rng >> (id.as_bytes()[0] as u32 % 23)) & 1 == 0 {
                                let generation = 1 + ((rng >> 30) % 3) as i64;
                                list.push(candidate(id, generation));
                            }
                        }
                        scheduler.update_warm_candidates(&list);
                    }
                    11..=13 => {
                        let id = ["a", "b", "c", "d", "e", ""][(rng as usize >> 13) % 6];
                        scheduler.hint_warm_start(id, (rng >> 25) & 1 == 1);
                    }
                    14..=17 => match (rng >> 26) % 5 {
                        0 => scheduler.on_trigger(SyncTrigger::Online),
                        1 => scheduler.on_trigger(SyncTrigger::Offline),
                        2 => scheduler.on_trigger(SyncTrigger::SyncStateChanged),
                        3 => scheduler.on_trigger(SyncTrigger::RefreshSucceeded),
                        _ => scheduler.on_trigger(SyncTrigger::AuthSucceeded),
                    },
                    18 => scheduler.reset(),
                    _ => {}
                }
                if !scheduler.is_online() && (rng >> 40).is_multiple_of(2) {
                    scheduler.on_trigger(SyncTrigger::Online);
                }

                if scheduler.has_active() && !(rng >> 44).is_multiple_of(5) {
                    let effects = random_report(&mut scheduler, now, &mut rng);
                    assert!(effects.len() <= 1);
                }
                assert_scheduler_invariants(&scheduler);
                let was_active = scheduler.has_active();
                let was_online = scheduler.is_online();
                let was_streak = scheduler.warm_background_streak;
                let foreground = scheduler.foreground.clone();
                let had_ready_backfill = scheduler.queue.iter().any(|gap| {
                    !scheduler.is_suspended(&gap.conversation_id)
                        && gap.retry_at_ms.is_none_or(|at| now >= at)
                });
                let poll = scheduler.next_action(now);
                if let Some(action) = &poll.action {
                    assert!(issued_jobs.insert(action.job_id), "duplicate job id");
                    assert_action_consistent(&scheduler, action, was_active, was_online);
                    if action.kind == SyncJobKind::WarmStart
                        && foreground.as_deref() != Some(action.conversation_id.as_str())
                        && was_streak >= scheduler.config.warm_background_burst
                    {
                        assert!(
                            !had_ready_backfill,
                            "background warm issued at quota while a ready backfill existed"
                        );
                    }
                    if !(rng >> 52).is_multiple_of(5) {
                        let effects = random_report(&mut scheduler, now, &mut rng);
                        assert!(effects.len() <= 1);
                    }
                }
                assert_scheduler_invariants(&scheduler);
                if !scheduler.is_online() {
                    let offline_poll = scheduler.next_action(now);
                    assert!(offline_poll.action.is_none());
                    assert_eq!(offline_poll.wake_at_ms, None);
                }
            }
        }
    }

    #[test]
    fn from_core_error_maps_all_core_error_families_for_both_hosts() {
        use crate::error::{AuthRequiredReason, CoreError, TransportKind};
        let cases: Vec<(CoreError, SyncFailureKind, Option<u16>, Option<bool>)> = vec![
            (
                CoreError::NotReady {
                    reason: "r".to_owned(),
                },
                SyncFailureKind::NotReady,
                None,
                None,
            ),
            (CoreError::Cancelled, SyncFailureKind::Cancelled, None, None),
            (
                CoreError::Backpressure("q".to_owned()),
                SyncFailureKind::Backpressure,
                None,
                Some(true),
            ),
            (
                CoreError::Protocol {
                    status: 401,
                    code: "c".to_owned(),
                    message: "m".to_owned(),
                    retryable: false,
                    details: None,
                },
                SyncFailureKind::Protocol,
                Some(401),
                Some(false),
            ),
            (
                CoreError::Protocol {
                    status: 429,
                    code: "c".to_owned(),
                    message: "m".to_owned(),
                    retryable: true,
                    details: None,
                },
                SyncFailureKind::Protocol,
                Some(429),
                Some(true),
            ),
            (
                CoreError::Transport {
                    kind: TransportKind::Timeout,
                    message: "m".to_owned(),
                    retryable: true,
                },
                SyncFailureKind::Transport,
                None,
                Some(true),
            ),
            (
                CoreError::VersionMismatch {
                    expected: 4,
                    got: 3,
                },
                SyncFailureKind::Other,
                None,
                Some(false),
            ),
            (
                CoreError::AuthRequired {
                    reason: AuthRequiredReason::TokenRejected,
                },
                SyncFailureKind::AuthRequired,
                None,
                Some(false),
            ),
            (
                CoreError::Internal {
                    incident_id: "i".to_owned(),
                },
                SyncFailureKind::Other,
                None,
                Some(false),
            ),
        ];
        for (error, kind, status, retryable) in cases {
            let facts = SyncFailureFacts::from_core_error(&error);
            assert_eq!(
                (facts.kind, facts.http_status, facts.retryable),
                (kind, status, retryable)
            );
        }
        assert_eq!(
            classify_failure(&SyncFailureFacts::from_core_error(&CoreError::Cancelled)),
            FailureClass::Cancelled
        );
        assert_eq!(
            classify_failure(&SyncFailureFacts::from_core_error(&CoreError::NotReady {
                reason: "r".to_owned()
            })),
            FailureClass::NotReady
        );
        assert_eq!(
            classify_failure(&SyncFailureFacts::from_core_error(
                &CoreError::AuthRequired {
                    reason: AuthRequiredReason::TokenRejected
                }
            )),
            FailureClass::Auth
        );
        assert_eq!(
            classify_failure(&SyncFailureFacts::from_core_error(&CoreError::Transport {
                kind: TransportKind::Timeout,
                message: "m".to_owned(),
                retryable: true
            })),
            FailureClass::Transient
        );
        assert_eq!(
            classify_failure(&SyncFailureFacts::from_core_error(&CoreError::Protocol {
                status: 500,
                code: "c".to_owned(),
                message: "m".to_owned(),
                retryable: true,
                details: None
            })),
            FailureClass::Transient
        );
    }

    #[test]
    fn warm_not_ready_caps_delay_and_clears_on_candidate_disappearance() {
        let mut scheduler = online_scheduler();
        scheduler.update_warm_candidates(&[candidate("a", 1)]);
        let mut now = 0_u64;
        let mut delays = Vec::new();
        for round in 1..=7_u32 {
            let action = take_action(scheduler.next_action(now));
            let effects = scheduler.report_warm(
                action.job_id,
                now,
                Err(facts(SyncFailureKind::NotReady, None, None, None)),
            );
            assert!(effects.is_empty());
            let retry = scheduler.warm_not_ready.get("a").unwrap();
            assert_eq!(retry.attempts, round);
            let delay = retry.retry_at_ms - now;
            delays.push(delay);
            now = retry.retry_at_ms;
        }
        assert_eq!(
            delays,
            vec![500, 1_000, 2_000, 4_000, 8_000, 16_000, 30_000]
        );
        scheduler.update_warm_candidates(&[]);
        assert!(!scheduler.warm_not_ready.contains_key("a"));
        assert_eq!(scheduler.next_action(now), SyncPoll::default());
    }

    #[test]
    fn hint_survives_candidate_disappearance_and_foreground_backfill_clears_streak() {
        let mut scheduler = online_scheduler();
        scheduler.hint_warm_start("a", false);
        assert_eq!(scheduler.hints.len(), 1);
        scheduler.update_warm_candidates(&[candidate("a", 1)]);
        scheduler.update_warm_candidates(&[]);
        assert_eq!(
            scheduler.hints.len(),
            1,
            "hint is not deleted when candidate disappears"
        );
        scheduler.update_warm_candidates(&[candidate("b", 1)]);
        scheduler.hint_warm_start("b", false);
        let action = take_action(scheduler.next_action(0));
        assert_eq!(action.conversation_id, "b");
        scheduler.report_warm(action.job_id, 0, Ok(warm_outcome("b", 0, true)));

        let mut scheduler = online_scheduler();
        let mut candidates = Vec::new();
        for id in ["a", "b", "c", "d", "e"] {
            candidates.push(candidate(id, 1));
        }
        scheduler.update_warm_candidates(&candidates);
        scheduler.enqueue_backfill("bg", 0, 10);
        for expected in ["a", "b", "c", "d"] {
            let action = take_action(scheduler.next_action(0));
            scheduler.report_warm(action.job_id, 0, Ok(warm_outcome(expected, 0, true)));
        }
        assert_eq!(scheduler.warm_background_streak(), 4);
        scheduler.hint_warm_start("bg", true);
        let foreground_backfill = take_action(scheduler.next_action(0));
        assert_eq!(foreground_backfill.kind, SyncJobKind::Backfill);
        assert_eq!(foreground_backfill.conversation_id, "bg");
        assert_eq!(scheduler.warm_background_streak(), 0);
        scheduler.report_backfill(
            foreground_backfill.job_id,
            0,
            Ok(backfill_outcome(1, 1, 10, true)),
        );
    }

    #[test]
    fn auth_succeeded_clears_suppressed_not_ready_but_does_not_set_online() {
        let mut scheduler = online_scheduler();
        scheduler.update_warm_candidates(&[candidate("a", 1), candidate("b", 1)]);
        let warm = take_action(scheduler.next_action(0));
        scheduler.report_warm(
            warm.job_id,
            0,
            Ok(warm_outcome(&warm.conversation_id, 0, true)),
        );
        assert!(!scheduler.warm_suppressed.is_empty());
        scheduler.on_trigger(SyncTrigger::Offline);
        scheduler.on_trigger(SyncTrigger::AuthSucceeded);
        assert!(scheduler.warm_suppressed.is_empty());
        assert!(!scheduler.is_online());
        assert_eq!(scheduler.next_action(0), SyncPoll::default());
        scheduler.on_trigger(SyncTrigger::Online);
        assert!(scheduler.next_action(0).action.is_some());

        let mut scheduler = online_scheduler();
        scheduler.update_warm_candidates(&[candidate("a", 1)]);
        let warm = take_action(scheduler.next_action(0));
        scheduler.report_warm(
            warm.job_id,
            0,
            Err(facts(SyncFailureKind::NotReady, None, None, None)),
        );
        assert!(scheduler.warm_not_ready.contains_key("a"));
        scheduler.on_trigger(SyncTrigger::Offline);
        scheduler.on_trigger(SyncTrigger::AuthSucceeded);
        assert!(!scheduler.warm_not_ready.contains_key("a"));
        assert!(!scheduler.is_online());
    }

    #[test]
    fn saturation_on_retry_and_wake_and_merge_fetched_applied() {
        let mut scheduler = online_scheduler();
        let action = start_backfill(&mut scheduler, "a", 0, 10);
        scheduler.report_backfill(action.job_id, u64::MAX, Err(transport_failure()));
        assert_eq!(queue_gap(&scheduler, "a").retry_at_ms, Some(u64::MAX));
        assert_eq!(
            scheduler.next_action(u64::MAX - 1).wake_at_ms,
            Some(u64::MAX)
        );
        let second = take_action(scheduler.next_action(u64::MAX));
        assert_eq!(second.attempt, 2);
        scheduler.report_backfill(second.job_id, u64::MAX, Err(transport_failure()));
        assert_eq!(queue_gap(&scheduler, "a").retry_at_ms, Some(u64::MAX));
        let third = take_action(scheduler.next_action(u64::MAX));
        let effects = scheduler.report_backfill(third.job_id, u64::MAX, Err(transport_failure()));
        assert!(matches!(
            effects[0],
            SyncEffect::BackfillDeferred {
                reason: BackfillDeferReason::RetryExhausted,
                ..
            }
        ));

        let mut left = BackfillGap::new("x", 0, 10, 0);
        left.fetched = u32::MAX - 1;
        left.applied = 5;
        let mut right = BackfillGap::new("x", 5, 20, 4);
        right.fetched = 5;
        right.applied = u32::MAX - 1;
        let merged = SyncMaintenanceScheduler::merge_queue_gaps(left, right);
        assert_eq!((merged.fetched, merged.applied), (u32::MAX, u32::MAX));
        assert_eq!(
            (merged.after_seq, merged.until_seq, merged.order),
            (0, 20, 4)
        );
    }

    #[test]
    fn warm_success_resets_only_same_conversation_queue_gap_counters_and_order_stays() {
        let mut scheduler = online_scheduler();
        scheduler.update_warm_candidates(&[candidate("a", 1)]);
        scheduler.enqueue_backfill("a", 0, 100);
        scheduler.enqueue_backfill("b", 0, 100);
        scheduler.queue[0].rounds_done = 5;
        scheduler.queue[0].attempt = 2;
        scheduler.queue[0].retry_at_ms = Some(9_999);
        scheduler.queue[0].fetched = 9;
        scheduler.queue[0].applied = 8;
        let expected_order = scheduler.queue[0].order;
        let warm = take_action(scheduler.next_action(0));
        assert_eq!(warm.conversation_id, "a");
        scheduler.report_warm(warm.job_id, 0, Ok(warm_outcome("a", 50, false)));
        let gap = queue_gap(&scheduler, "a");
        assert_eq!((gap.after_seq, gap.until_seq), (50, 100));
        assert_eq!(
            (gap.rounds_done, gap.attempt, gap.retry_at_ms),
            (0, 0, None)
        );
        assert_eq!((gap.fetched, gap.applied), (0, 0));
        assert_eq!(gap.order, expected_order);
        assert_eq!(queue_gap(&scheduler, "b").rounds_done, 0);
    }
}
