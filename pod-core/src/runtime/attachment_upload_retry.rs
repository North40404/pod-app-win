//! Shared attachment-upload retry policy (H3).
//!
//! Pure policy + scheduler transition helper shared by Android\'s FFI UploadManager and the
//! Windows worker upload adapter. It owns the automatic-retry attempt budget, failure
//! classification, 429 delay/jitter, and the single release/requeue scheduler sequence.
//! No I/O, no clock reads, no events, no item state: callers verify epoch/state/attempt, then
//! apply the returned plan to their own item view and spawn all returned permits.
//!
//! Precondition for apply_upload_failure: the upload was created with an X-Upload-Id key
//! (production Android/Windows always do). The legacy unkeyed low-level handle path does not
//! call this helper and therefore never auto-retries.

use crate::error::CoreError;
use crate::runtime::attachment_scheduler::{UploadClass, UploadPermit, UploadScheduler};

/// Total attempts allowed inside an automatic-retry window (initial attempt = 1; at most two
/// automatic retries). The same budget is shared by 429 and retryable 5xx/transport failures.
pub const UPLOAD_MAX_ATTEMPTS: u32 = 3;

/// 429 fallback when the server did not provide details.retryAfterMs: preserve existing
/// cross-host behavior (fixed 1000ms; jitter is added by the policy).
const RATE_LIMIT_FALLBACK_MS: u64 = 1_000;
/// Deterministic per-upload jitter range: 0..=250ms (same formula as the pre-H3 implementations).
const RATE_LIMIT_JITTER_MOD: u64 = 251;
const RATE_LIMIT_JITTER_MULT: u64 = 1_103_515_245;

/// What the adapter should do after one failed upload attempt.
///
/// * RetryRateLimited: 429 with budget left; on_rate_limited already moved the job back to its
///   original FIFO order and set the global pause.
/// * StopAndPauseRateLimited: 429 with no budget left; the global pause is still set, and the
///   adapter must mark the item Failed.
/// * RetryTransientTail: retryable 5xx/transport; on_finished + enqueue_retry_tail already put
///   the job behind the class FIFO with attempt+1 and no extra sleep.
/// * Failed { retryable }: terminal; retryable is the value for the final error view (manual
///   Retry remains available when true).
/// * AuthRequired / Cancelled: existing auth/cancel handling paths; no automatic retry.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UploadRetryPlan {
    RetryRateLimited { delay_ms: u64, next_attempt: u32 },
    StopAndPauseRateLimited { delay_ms: u64 },
    RetryTransientTail { next_attempt: u32 },
    Failed { retryable: bool },
    AuthRequired,
    Cancelled,
}

/// Result of applying a failure to the scheduler. Every returned permit must be spawned by the
/// adapter (including permits produced before a queue-full fallback).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UploadFailureResult {
    pub plan: UploadRetryPlan,
    pub permits: Vec<UploadPermit>,
    /// scheduler.pause_until_ms() after the operation. On 429 the adapter should arrange its
    /// existing pause wake/tick using this; non-429 paths may simply ignore it.
    pub pause_until_ms: Option<u64>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum FailureClass {
    AuthRequired,
    Cancelled,
    RateLimited,
    RetryableTransient,
    Terminal,
}

fn classify_upload_failure(error: &CoreError) -> FailureClass {
    match error {
        CoreError::AuthRequired { .. } => FailureClass::AuthRequired,
        CoreError::Cancelled => FailureClass::Cancelled,
        CoreError::Protocol { status: 429, .. } => FailureClass::RateLimited,
        CoreError::Protocol {
            status: 500 | 502 | 503 | 504,
            retryable: true,
            ..
        } => FailureClass::RetryableTransient,
        CoreError::Transport {
            kind: crate::error::TransportKind::Cancelled,
            ..
        } => FailureClass::Cancelled,
        CoreError::Transport {
            retryable: true, ..
        } => FailureClass::RetryableTransient,
        _ => FailureClass::Terminal,
    }
}

/// Read details.retryAfterMs from a protocol error (non-negative milliseconds only).
#[must_use]
pub fn upload_retry_after_ms(error: &CoreError) -> Option<u64> {
    match error {
        CoreError::Protocol {
            details: Some(details),
            ..
        } => details
            .retry_after_ms
            .and_then(|millis| u64::try_from(millis).ok()),
        _ => None,
    }
}

fn rate_limit_jitter_ms(upload_id: u64) -> u64 {
    upload_id.wrapping_mul(RATE_LIMIT_JITTER_MULT) % RATE_LIMIT_JITTER_MOD
}

fn rate_limit_delay_ms(error: &CoreError, upload_id: u64) -> u64 {
    upload_retry_after_ms(error)
        .unwrap_or(RATE_LIMIT_FALLBACK_MS)
        .saturating_add(rate_limit_jitter_ms(upload_id))
}

/// Pure failure classification + attempt-budget plan. Does not touch the scheduler.
///
/// Attempts are 1-based cumulative logical-upload attempts. Automatic retry is allowed only
/// while current_attempt < UPLOAD_MAX_ATTEMPTS; 429 and retryable 5xx/transport share that
/// budget. Backpressure and all other retryable-looking errors are terminal for auto purposes
/// (Failed.retryable still lets the host offer manual Retry).
#[must_use]
pub fn plan_upload_failure(
    error: &CoreError,
    current_attempt: u32,
    upload_id: u64,
) -> UploadRetryPlan {
    match classify_upload_failure(error) {
        FailureClass::AuthRequired => UploadRetryPlan::AuthRequired,
        FailureClass::Cancelled => UploadRetryPlan::Cancelled,
        FailureClass::RateLimited => {
            let delay_ms = rate_limit_delay_ms(error, upload_id);
            if current_attempt < UPLOAD_MAX_ATTEMPTS {
                UploadRetryPlan::RetryRateLimited {
                    delay_ms,
                    next_attempt: current_attempt.saturating_add(1),
                }
            } else {
                UploadRetryPlan::StopAndPauseRateLimited { delay_ms }
            }
        }
        FailureClass::RetryableTransient => {
            if current_attempt < UPLOAD_MAX_ATTEMPTS {
                UploadRetryPlan::RetryTransientTail {
                    next_attempt: current_attempt.saturating_add(1),
                }
            } else {
                UploadRetryPlan::Failed { retryable: true }
            }
        }
        FailureClass::Terminal => UploadRetryPlan::Failed {
            retryable: error.is_retryable(),
        },
    }
}

/// Apply a failed upload attempt to the shared scheduler and return the plan for the caller.
///
/// The caller must already have verified epoch, item.state == uploading, and
/// item.attempt == current_attempt (the permit attempt). This helper does not mutate item
/// state nor emit events. All returned permits must be spawned, even after a queue-full
/// fallback (the Failed plan keeps the permits that on_finished returned).
///
/// Scheduling rules (H3 design v0):
/// * 429: on_rate_limited (global pause, original FIFO order; retry only while attempt < 3;
///   still pauses on the exhausted attempt).
/// * retryable 5xx/transport: on_finished then enqueue_retry_tail (new class-tail order,
///   attempt+1, no extra sleep). Queue full => Failed { retryable: true } without incrementing
///   the attempt; any permits from on_finished are still returned.
/// * others/Auth/Cancel: on_finished only.
#[must_use]
pub fn apply_upload_failure(
    scheduler: &mut UploadScheduler,
    class: UploadClass,
    upload_id: u64,
    current_attempt: u32,
    error: &CoreError,
    now_ms: u64,
) -> UploadFailureResult {
    let plan = plan_upload_failure(error, current_attempt, upload_id);
    match plan {
        UploadRetryPlan::RetryRateLimited {
            delay_ms,
            next_attempt: _,
        } => {
            let permits = scheduler.on_rate_limited(upload_id, delay_ms, now_ms, true);
            UploadFailureResult {
                plan,
                permits,
                pause_until_ms: scheduler.pause_until_ms(),
            }
        }
        UploadRetryPlan::StopAndPauseRateLimited { delay_ms } => {
            let permits = scheduler.on_rate_limited(upload_id, delay_ms, now_ms, false);
            UploadFailureResult {
                plan,
                permits,
                pause_until_ms: scheduler.pause_until_ms(),
            }
        }
        UploadRetryPlan::RetryTransientTail { next_attempt } => {
            let mut permits = scheduler.on_finished(upload_id, now_ms);
            match scheduler.enqueue_retry_tail(upload_id, class, next_attempt, now_ms) {
                Ok(mut more) => {
                    permits.append(&mut more);
                    UploadFailureResult {
                        plan,
                        permits,
                        pause_until_ms: scheduler.pause_until_ms(),
                    }
                }
                Err(_) => UploadFailureResult {
                    // Queue full (or defensively duplicate): current attempt fails; manual
                    // Retry remains available; permits already released by on_finished stay valid.
                    plan: UploadRetryPlan::Failed { retryable: true },
                    permits,
                    pause_until_ms: scheduler.pause_until_ms(),
                },
            }
        }
        UploadRetryPlan::Failed { .. }
        | UploadRetryPlan::AuthRequired
        | UploadRetryPlan::Cancelled => {
            let permits = scheduler.on_finished(upload_id, now_ms);
            UploadFailureResult {
                plan,
                permits,
                pause_until_ms: scheduler.pause_until_ms(),
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::protocol::errors::ErrorDetails;

    fn protocol_error(
        status: u16,
        code: &str,
        retryable: bool,
        retry_after_ms: Option<i64>,
    ) -> CoreError {
        let details = retry_after_ms.map(|millis| {
            Box::new(ErrorDetails {
                retry_after_ms: Some(millis),
                ..ErrorDetails::default()
            })
        });
        CoreError::Protocol {
            status,
            code: code.to_owned(),
            message: "test".to_owned(),
            retryable,
            details,
        }
    }

    fn transport_error(kind: crate::error::TransportKind, retryable: bool) -> CoreError {
        CoreError::Transport {
            kind,
            message: "test".to_owned(),
            retryable,
        }
    }

    fn chat(id: u64) -> (u64, UploadClass) {
        (id, UploadClass::ChatSend)
    }

    fn enqueue_one(scheduler: &mut UploadScheduler, id: u64) -> UploadPermit {
        scheduler
            .enqueue_batch(&[chat(id)], 0)
            .expect("enqueue one")
            .into_iter()
            .next()
            .expect("initial permit")
    }

    fn permit_with_attempt(scheduler: &mut UploadScheduler, id: u64, attempt: u32) -> UploadPermit {
        scheduler
            .enqueue_retry_tail(id, UploadClass::ChatSend, attempt, 0)
            .expect("enqueue retry")
            .into_iter()
            .next()
            .expect("permit")
    }

    #[test]
    fn classifications_and_attempt_budget_matrix() {
        let rate = protocol_error(429, "rate_limited", false, None);
        assert!(matches!(
            plan_upload_failure(&rate, 1, 1),
            UploadRetryPlan::RetryRateLimited {
                next_attempt: 2,
                ..
            }
        ));
        assert!(matches!(
            plan_upload_failure(&rate, 3, 1),
            UploadRetryPlan::StopAndPauseRateLimited { .. }
        ));
        for status in [500_u16, 502, 503, 504] {
            let error = protocol_error(status, "server", true, None);
            assert!(matches!(
                plan_upload_failure(&error, 1, 1),
                UploadRetryPlan::RetryTransientTail { next_attempt: 2 }
            ));
            assert_eq!(
                plan_upload_failure(&error, 2, 1),
                UploadRetryPlan::RetryTransientTail { next_attempt: 3 }
            );
            assert_eq!(
                plan_upload_failure(&error, 3, 1),
                UploadRetryPlan::Failed { retryable: true }
            );
        }
        let timeout = transport_error(crate::error::TransportKind::Timeout, true);
        assert!(matches!(
            plan_upload_failure(&timeout, 2, 1),
            UploadRetryPlan::RetryTransientTail { next_attempt: 3 }
        ));
        assert_eq!(
            plan_upload_failure(&timeout, 3, 1),
            UploadRetryPlan::Failed { retryable: true }
        );
        // 501/505/507 and ordinary 4xx are never auto-retryable (even if a malformed envelope
        // claims retryable; 507 storage_full must not auto-retry).
        for (status, retryable) in [
            (501, true),
            (505, true),
            (507, true),
            (400, false),
            (404, false),
            (409, false),
            (413, false),
        ] {
            let error = protocol_error(status, "e", retryable, None);
            let plan = plan_upload_failure(&error, 1, 1);
            assert!(
                matches!(plan, UploadRetryPlan::Failed { .. }),
                "{status}: {plan:?}"
            );
            assert!(!matches!(plan, UploadRetryPlan::RetryTransientTail { .. }));
        }
        // Backpressure is is_retryable()=true but must NOT auto-retry: manual retry only.
        let backpressure = CoreError::Backpressure("q".to_owned());
        assert_eq!(
            plan_upload_failure(&backpressure, 1, 1),
            UploadRetryPlan::Failed { retryable: true }
        );
        assert_eq!(
            plan_upload_failure(
                &CoreError::NotReady {
                    reason: "x".to_owned()
                },
                1,
                1
            ),
            UploadRetryPlan::Failed { retryable: false }
        );
        assert_eq!(
            plan_upload_failure(
                &CoreError::AuthRequired {
                    reason: crate::error::AuthRequiredReason::TokenRejected
                },
                1,
                1
            ),
            UploadRetryPlan::AuthRequired
        );
        assert_eq!(
            plan_upload_failure(&CoreError::Cancelled, 1, 1),
            UploadRetryPlan::Cancelled
        );
        assert_eq!(
            plan_upload_failure(
                &transport_error(crate::error::TransportKind::Cancelled, true),
                1,
                1
            ),
            UploadRetryPlan::Cancelled,
            "TransportKind::Cancelled must not auto-retry even when retryable is true"
        );
    }

    #[test]
    fn retry_after_ms_and_jitter_are_deterministic() {
        assert_eq!(
            upload_retry_after_ms(&protocol_error(429, "rate_limited", true, Some(20))),
            Some(20)
        );
        assert_eq!(
            upload_retry_after_ms(&protocol_error(429, "rate_limited", true, None)),
            None
        );
        assert_eq!(
            upload_retry_after_ms(&transport_error(crate::error::TransportKind::Timeout, true)),
            None
        );
        let with_delay = protocol_error(429, "rate_limited", true, Some(20));
        let expected_delay = 20 + rate_limit_jitter_ms(7);
        assert!(matches!(
            plan_upload_failure(&with_delay, 1, 7),
            UploadRetryPlan::RetryRateLimited { delay_ms, .. } if delay_ms == expected_delay
        ));
        let no_delay = protocol_error(429, "rate_limited", true, None);
        let expected = 1000 + rate_limit_jitter_ms(7);
        assert!(matches!(
            plan_upload_failure(&no_delay, 1, 7),
            UploadRetryPlan::RetryRateLimited { delay_ms, .. } if delay_ms == expected
        ));
        assert!(rate_limit_jitter_ms(0) < RATE_LIMIT_JITTER_MOD);
        assert_ne!(rate_limit_jitter_ms(2), rate_limit_jitter_ms(3));
    }

    #[test]
    fn apply_429_retries_original_order_global_pause_and_attempt_two() {
        let mut scheduler = UploadScheduler::new();
        let permits = scheduler
            .enqueue_batch(&[chat(1), chat(2), chat(3)], 0)
            .expect("enqueue three");
        let first = permits
            .iter()
            .find(|permit| permit.upload_id == 1)
            .copied()
            .unwrap();
        let now = 100;
        let error = protocol_error(429, "rate_limited", true, Some(20));
        let delay = 20 + rate_limit_jitter_ms(1);
        let result = apply_upload_failure(&mut scheduler, UploadClass::ChatSend, 1, 1, &error, now);
        assert_eq!(
            result.plan,
            UploadRetryPlan::RetryRateLimited {
                delay_ms: delay,
                next_attempt: 2,
            }
        );
        assert_eq!(result.pause_until_ms, Some(now + delay));
        assert_eq!(scheduler.waiting_ids(UploadClass::ChatSend), vec![1, 3]);
        assert!(scheduler.is_paused(now));
        assert!(scheduler.dispatch(now).is_empty());
        assert_eq!(first.attempt, 1);
        let granted = scheduler.dispatch(now + delay);
        let retry = granted
            .iter()
            .find(|permit| permit.upload_id == 1)
            .expect("retry permit");
        assert_eq!(retry.attempt, 2);
        assert_eq!(scheduler.waiting_ids(UploadClass::ChatSend), vec![3]);
    }

    #[test]
    fn apply_429_third_attempt_still_sets_global_pause_then_fails() {
        let mut scheduler = UploadScheduler::new();
        let permit = permit_with_attempt(&mut scheduler, 9, 3);
        assert_eq!(permit.attempt, 3);
        let now = 500;
        let error = protocol_error(429, "rate_limited", true, Some(5));
        let delay = 5 + rate_limit_jitter_ms(9);
        let result = apply_upload_failure(&mut scheduler, UploadClass::ChatSend, 9, 3, &error, now);
        assert_eq!(
            result.plan,
            UploadRetryPlan::StopAndPauseRateLimited { delay_ms: delay }
        );
        assert!(result.permits.is_empty());
        assert_eq!(result.pause_until_ms, Some(now + delay));
        assert!(scheduler.waiting_ids(UploadClass::ChatSend).is_empty());
        assert!(scheduler.is_paused(now));
        assert!(scheduler.dispatch(now).is_empty());
        // Even after the pause expires the failed upload is not reinserted: no attempt 4.
        assert!(scheduler.dispatch(now + delay).is_empty());
        assert!(!scheduler.contains_upload_id(9));
    }

    #[test]
    fn apply_transient_requeues_to_tail_and_merges_on_finished_permits() {
        let mut scheduler = UploadScheduler::new();
        let permits = scheduler
            .enqueue_batch(&[chat(1), chat(2), chat(3)], 0)
            .expect("enqueue three");
        assert_eq!(permits.len(), 2);
        let now = 100;
        let error = protocol_error(500, "internal", true, None);
        let result = apply_upload_failure(&mut scheduler, UploadClass::ChatSend, 1, 1, &error, now);
        assert_eq!(
            result.plan,
            UploadRetryPlan::RetryTransientTail { next_attempt: 2 }
        );
        // on_finished granted id=3 before id=1 was requeued; the requeued id=1 waits at the tail.
        assert_eq!(
            result.permits,
            vec![UploadPermit {
                upload_id: 3,
                class: UploadClass::ChatSend,
                attempt: 1
            }]
        );
        assert_eq!(scheduler.waiting_ids(UploadClass::ChatSend), vec![1]);
        assert_eq!(scheduler.in_flight_ids(UploadClass::ChatSend), vec![2, 3]);
        assert_eq!(result.pause_until_ms, None);
        let next = scheduler.on_finished(2, now + 1);
        assert_eq!(
            next,
            vec![UploadPermit {
                upload_id: 1,
                class: UploadClass::ChatSend,
                attempt: 2
            }]
        );
    }

    #[test]
    fn apply_transient_third_attempt_fails_without_retry_or_extra_delay() {
        let mut scheduler = UploadScheduler::new();
        let permit = permit_with_attempt(&mut scheduler, 5, 3);
        assert_eq!(permit.attempt, 3);
        let error = protocol_error(503, "unavailable", true, None);
        let result = apply_upload_failure(&mut scheduler, UploadClass::ChatSend, 5, 3, &error, 10);
        assert_eq!(result.plan, UploadRetryPlan::Failed { retryable: true });
        assert!(result.permits.is_empty());
        assert!(scheduler.waiting_ids(UploadClass::ChatSend).is_empty());
        assert!(!scheduler.contains_upload_id(5));
        assert_eq!(result.pause_until_ms, None);
    }

    #[test]
    fn apply_queue_full_falls_back_failed_and_keeps_on_finished_permits() {
        let mut scheduler = UploadScheduler::new();
        let permits = scheduler
            .enqueue_batch(&[chat(1), chat(2)], 0)
            .expect("two in-flight");
        assert_eq!(permits.len(), 2);
        let waiting_jobs: Vec<(u64, UploadClass)> = (3..=22).map(chat).collect();
        assert!(
            scheduler
                .enqueue_batch(&waiting_jobs, 0)
                .expect("20 waiting")
                .is_empty()
        );
        assert_eq!(scheduler.waiting_len(UploadClass::ChatSend), 20);
        let paused = apply_upload_failure(
            &mut scheduler,
            UploadClass::ChatSend,
            permits[0].upload_id,
            1,
            &protocol_error(429, "rate_limited", true, Some(10_000)),
            0,
        );
        assert!(matches!(
            paused.plan,
            UploadRetryPlan::RetryRateLimited { .. }
        ));
        // Existing 429 reinsert puts id1 back in waiting even at cap (21 waiting: 3..22 + 1).
        assert_eq!(scheduler.waiting_len(UploadClass::ChatSend), 21);
        assert!(scheduler.is_paused(10));
        let failed = apply_upload_failure(
            &mut scheduler,
            UploadClass::ChatSend,
            permits[1].upload_id,
            1,
            &protocol_error(500, "internal", true, None),
            10,
        );
        assert_eq!(failed.plan, UploadRetryPlan::Failed { retryable: true });
        assert!(failed.permits.is_empty());
        assert_eq!(scheduler.waiting_len(UploadClass::ChatSend), 21);
        assert!(!scheduler.contains_upload_id(2));
    }

    #[test]
    fn apply_terminal_auth_and_cancel_release_the_permit() {
        let cases: Vec<(CoreError, UploadRetryPlan)> = vec![
            (
                protocol_error(400, "bad_request", false, None),
                UploadRetryPlan::Failed { retryable: false },
            ),
            (
                protocol_error(507, "storage_full", false, None),
                UploadRetryPlan::Failed { retryable: false },
            ),
            (
                CoreError::Backpressure("full".to_owned()),
                UploadRetryPlan::Failed { retryable: true },
            ),
            (
                CoreError::AuthRequired {
                    reason: crate::error::AuthRequiredReason::TokenRejected,
                },
                UploadRetryPlan::AuthRequired,
            ),
            (CoreError::Cancelled, UploadRetryPlan::Cancelled),
        ];
        for (index, (error, expected)) in cases.into_iter().enumerate() {
            let mut scheduler = UploadScheduler::new();
            let id = 100 + index as u64;
            enqueue_one(&mut scheduler, id);
            let result =
                apply_upload_failure(&mut scheduler, UploadClass::ChatSend, id, 1, &error, 0);
            assert_eq!(result.plan, expected, "case {index}");
            assert!(result.permits.is_empty());
            assert!(!scheduler.contains_upload_id(id));
            assert_eq!(scheduler.total_in_flight(), 0);
        }
    }

    #[test]
    fn missing_or_negative_retry_after_uses_fallback_and_jitter() {
        let negative = protocol_error(429, "rate_limited", true, Some(-1));
        assert_eq!(upload_retry_after_ms(&negative), None);
        let expected = 1000 + rate_limit_jitter_ms(4);
        assert!(matches!(
            plan_upload_failure(&negative, 1, 4),
            UploadRetryPlan::RetryRateLimited { delay_ms, .. } if delay_ms == expected
        ));
    }
}
