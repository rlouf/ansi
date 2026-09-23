//! Kani proofs of the runtime state machines and the retry policy.
//!
//! Replay trusts these tables to reject impossible histories, and attempt
//! failure trusts the policy to bound delays; a gap in either would let a
//! projection accept a history the runtime can never produce, or schedule a
//! retry at a time it cannot represent.

use super::{
    AttemptFailureCode, AttemptStatus, FailureClass, QueueItemStatus, RetryPolicy,
    RetryPolicyError, TransitionError, classify_attempt_failure_code,
};

fn any_queue_status() -> QueueItemStatus {
    let index: usize = kani::any();
    kani::assume(index < QueueItemStatus::ALL.len());
    QueueItemStatus::ALL[index]
}

fn any_attempt_status() -> AttemptStatus {
    let index: usize = kani::any();
    kani::assume(index < AttemptStatus::ALL.len());
    AttemptStatus::ALL[index]
}

fn any_failure_code() -> AttemptFailureCode {
    let index: usize = kani::any();
    kani::assume(index < AttemptFailureCode::ALL.len());
    AttemptFailureCode::ALL[index]
}

fn is_queue_terminal(status: QueueItemStatus) -> bool {
    matches!(
        status,
        QueueItemStatus::Completed
            | QueueItemStatus::Cancelled
            | QueueItemStatus::DeadLettered
            | QueueItemStatus::Unhandled
    )
}

/// `validate_transition` accepts exactly the edges `can_transition` names and
/// keeps both endpoints in its refusal.
#[kani::proof]
fn queue_validation_agrees_with_table() {
    let previous = if kani::any() {
        Some(any_queue_status())
    } else {
        None
    };
    let current = any_queue_status();
    match QueueItemStatus::validate_transition(previous, current) {
        Ok(()) => assert!(QueueItemStatus::can_transition(previous, current)),
        Err(error) => {
            assert!(!QueueItemStatus::can_transition(previous, current));
            assert_eq!(error, TransitionError::Queue { previous, current });
        }
    }
}

/// Completed, cancelled, dead-lettered, and unhandled items never move again,
/// and every other state has at least one way out.
#[kani::proof]
fn queue_terminal_states_are_exactly_the_absorbing_ones() {
    let status = any_queue_status();
    let next = any_queue_status();
    if is_queue_terminal(status) {
        assert!(!QueueItemStatus::can_transition(Some(status), next));
    } else {
        let exit = QueueItemStatus::ALL
            .iter()
            .any(|next| QueueItemStatus::can_transition(Some(status), *next));
        assert!(exit);
    }
}

/// A new item enters as pending, available, or unhandled, never already
/// claimed or finished.
#[kani::proof]
fn queue_items_enter_unclaimed() {
    let first = any_queue_status();
    if QueueItemStatus::can_transition(None, first) {
        assert!(matches!(
            first,
            QueueItemStatus::Pending | QueueItemStatus::Available | QueueItemStatus::Unhandled
        ));
    }
}

/// Only a claim finishes work: completion, failure, and dead-lettering are
/// entered from `claimed` alone, except that a recorded failure may still be
/// dead-lettered when no retry remains.
#[kani::proof]
fn only_claimed_work_finishes() {
    let previous = if kani::any() {
        Some(any_queue_status())
    } else {
        None
    };
    let current = any_queue_status();
    if QueueItemStatus::can_transition(previous, current) {
        match current {
            QueueItemStatus::Completed | QueueItemStatus::Failed => {
                assert_eq!(previous, Some(QueueItemStatus::Claimed));
            }
            QueueItemStatus::DeadLettered => assert!(matches!(
                previous,
                Some(QueueItemStatus::Claimed) | Some(QueueItemStatus::Failed)
            )),
            QueueItemStatus::RetryScheduled => {
                assert_eq!(previous, Some(QueueItemStatus::Failed));
            }
            _other => {}
        }
    }
}

/// From every state some legal path of at most three edges reaches a
/// terminal state, so no legal history is forced to run forever.
#[kani::proof]
fn every_queue_state_can_finish() {
    let start = any_queue_status();
    let mut frontier = [false; 9];
    frontier[QueueItemStatus::ALL
        .iter()
        .position(|s| *s == start)
        .unwrap()] = true;
    let mut finished = is_queue_terminal(start);
    for _step in 0..3 {
        let mut next = [false; 9];
        for (from, reached) in frontier.iter().enumerate() {
            if !reached {
                continue;
            }
            for (to, target) in QueueItemStatus::ALL.iter().enumerate() {
                if QueueItemStatus::can_transition(Some(QueueItemStatus::ALL[from]), *target) {
                    next[to] = true;
                    finished |= is_queue_terminal(*target);
                }
            }
        }
        frontier = next;
    }
    assert!(finished);
}

/// Attempts start running, finish once, and never change after finishing.
#[kani::proof]
fn attempts_run_once() {
    let previous = if kani::any() {
        Some(any_attempt_status())
    } else {
        None
    };
    let current = any_attempt_status();
    let legal = AttemptStatus::can_transition(previous, current);
    assert_eq!(
        legal,
        AttemptStatus::validate_transition(previous, current).is_ok()
    );
    match previous {
        None => assert_eq!(legal, current == AttemptStatus::Running),
        Some(AttemptStatus::Running) => assert_eq!(legal, current != AttemptStatus::Running),
        Some(_finished) => assert!(!legal),
    }
}

/// The stored spelling of every state and failure code parses back to it.
#[kani::proof]
fn stored_spellings_round_trip() {
    let queue = any_queue_status();
    assert_eq!(queue.to_string().parse::<QueueItemStatus>(), Ok(queue));
    let attempt = any_attempt_status();
    assert_eq!(attempt.to_string().parse::<AttemptStatus>(), Ok(attempt));
    let code = any_failure_code();
    assert_eq!(code.to_string().parse::<AttemptFailureCode>(), Ok(code));
}

/// Stored spellings are distinct, so parsing never confuses two states.
#[kani::proof]
fn stored_spellings_are_distinct() {
    let left = any_queue_status();
    let right = any_queue_status();
    if left != right {
        assert_ne!(left.to_string(), right.to_string());
    }
    let left = any_failure_code();
    let right = any_failure_code();
    if left != right {
        assert_ne!(left.to_string(), right.to_string());
    }
}

/// Permanent failures are exactly the ones a retry cannot fix.
#[kani::proof]
fn permanent_failures_are_the_unretryable_ones() {
    let code = any_failure_code();
    let permanent = matches!(
        code,
        AttemptFailureCode::AgentSpecInvalid
            | AttemptFailureCode::MalformedEventPayload
            | AttemptFailureCode::UnsafeEffectAmbiguous
    );
    assert_eq!(
        classify_attempt_failure_code(code) == FailureClass::Permanent,
        permanent
    );
}

fn any_policy() -> RetryPolicy {
    let policy = RetryPolicy::new(kani::any(), kani::any(), kani::any(), kani::any());
    kani::assume(policy.is_ok());
    policy.unwrap()
}

/// A policy exists only for positive attempt counts and finite, non-negative
/// durations with a factor of at least one.
#[kani::proof]
fn policy_construction_checks_every_bound() {
    let max_attempts: u32 = kani::any();
    let base: f64 = kani::any();
    let factor: f64 = kani::any();
    let maximum: f64 = kani::any();
    let valid = max_attempts > 0
        && base.is_finite()
        && base >= 0.0
        && factor.is_finite()
        && factor >= 1.0
        && maximum.is_finite()
        && maximum >= 0.0;
    assert_eq!(
        RetryPolicy::new(max_attempts, base, factor, maximum).is_ok(),
        valid
    );
}

/// A failure at attempt `n` leaves another attempt exactly when `n` is below
/// the limit, so no item runs more than `max_attempts` times.
#[kani::proof]
fn retries_stop_at_the_limit() {
    let policy = any_policy();
    let attempt: u32 = kani::any();
    assert_eq!(
        policy.permits_retry_after(attempt),
        attempt < policy.max_attempts()
    );
    if attempt >= policy.max_attempts() {
        assert!(!policy.permits_retry_after(attempt));
    }
}

/// Every delay of a valid policy, for every attempt, is a number between zero
/// and the policy's maximum; attempt zero is refused.
#[kani::proof]
#[kani::stub(f64::powf, bounded_power)]
fn delays_are_bounded() {
    let policy = any_policy();
    let attempt: u32 = kani::any();
    match policy.delay_seconds(attempt) {
        Ok(delay) => {
            assert!(attempt > 0);
            assert!(!delay.is_nan());
            assert!(delay >= 0.0);
            assert!(delay <= policy.backoff_max_seconds);
        }
        Err(error) => {
            assert_eq!(attempt, 0);
            assert_eq!(error, RetryPolicyError::AttemptNumber);
        }
    }
}

/// Whole-millisecond delays never exceed the maximum they were cut from.
#[kani::proof]
#[kani::stub(f64::powf, bounded_power)]
fn millisecond_delays_are_bounded() {
    let policy = any_policy();
    let attempt: u32 = kani::any();
    kani::assume(attempt > 0);
    if let Ok(delay) = policy.delay_ms(attempt) {
        assert!((delay as f64) <= policy.backoff_max_seconds * 1_000.0);
    }
}

/// Models `powf` for a factor of at least one and a non-negative exponent:
/// any result at least one, possibly infinite, which is all the proofs
/// above assume of it.
fn bounded_power(factor: f64, exponent: f64) -> f64 {
    let _unused = (factor, exponent);
    let result: f64 = kani::any();
    kani::assume(result >= 1.0);
    result
}
