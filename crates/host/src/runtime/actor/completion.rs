//! An exited worker owns its slot until we persist its outcome or
//! interruption. A save retry reuses that outcome. Routing runs only
//! after releasing the claim, so failures there cannot change its outcome.
use super::*;
use workers::Workers;

struct Completion {
    claim: QueueClaim,
    execution: AgentExecution,
    retry_policy: RetryPolicy,
}

#[derive(Default)]
pub(super) struct Completions {
    pending: Vec<Completion>,
}

impl Completions {
    pub(super) fn accept(
        &mut self,
        workers: &Workers,
        claim: QueueClaim,
        execution: AgentExecution,
        retry_policy: RetryPolicy,
    ) {
        if workers.owns(&claim)
            && !self
                .pending
                .iter()
                .any(|entry| entry.claim.token() == claim.token())
        {
            self.pending.push(Completion {
                claim,
                execution,
                retry_policy,
            });
        }
    }

    /// Shutdown cannot wait for an operator to repair a failed store.
    pub(super) fn stop(&mut self, workers: &mut Workers, reason: &str) -> Option<String> {
        let mut shutdown_error = None;
        for Completion { claim, .. } in self.pending.drain(..) {
            if let Some(active) = workers.finish(&claim) {
                let _joined = active.thread.join();
                let outcome = match active.lease_failure {
                    Some(_reason) => "cancellation",
                    None => "completion",
                };
                shutdown_error = Some(format!(
                    "stopped with an unpersisted {outcome} for session {} (queue item {}): {}",
                    active.session,
                    claim.queue_item_id(),
                    reason,
                ));
            }
        }

        shutdown_error
    }
}

/// Keeps terminal proposals owned until persistence succeeds, without rerunning workers.
pub(super) fn finish_pending_agents(
    dispatch: &mut Dispatch,
    state: &mut ActorState,
    batch: &mut Batch,
) -> Result<(), RuntimeError> {
    if state.completions.pending.is_empty() {
        return Ok(());
    }
    let mut failure = None;
    for completion in std::mem::take(&mut state.completions.pending) {
        let Completion {
            claim,
            execution,
            retry_policy,
        } = &completion;
        match persist_agent_outcome(dispatch, claim, execution, *retry_policy) {
            Ok(changed) => {
                if let Some(active) = state.workers.finish(claim) {
                    let _joined = active.thread.join();
                }
                batch.refresh = true;
                batch.wake |= changed;
            }
            Err(error) => {
                if failure.is_none() {
                    failure = Some(error.context(&format!(
                        "persist agent outcome for queue item {}",
                        claim.queue_item_id(),
                    )));
                }
                state.completions.pending.push(completion);
            }
        }
    }
    match failure {
        Some(error) => Err(error),
        None => {
            batch.wake |= route_unrouted(dispatch, &state.project.routes)
                .map_err(|error| error.context("route completed agent events"))?
                > 0;
            batch.wake |= deliver_mail(dispatch, state)
                .map_err(|error| error.context("resume waits for completed agent events"))?;
            Ok(())
        }
    }
}

fn persist_agent_outcome(
    dispatch: &mut Dispatch,
    claim: &QueueClaim,
    execution: &AgentExecution,
    retry_policy: RetryPolicy,
) -> Result<bool, RuntimeError> {
    if !dispatch.claim_is_current(claim, current_time_ms()?)? {
        let item = dispatch.queue_item(claim.queue_item_id())?;
        if item.is_some_and(|item| item.cancellation_requested_event_id().is_some()) {
            return Ok(false);
        }
        // Renewal runs before the next retry. Never try to record either
        // success or fallback failure against an expired token.
        return Err(RuntimeError::new("worker claim expired before persistence"));
    }
    match commit_agent_execution(dispatch, claim, execution, retry_policy) {
        Ok(changed) => Ok(changed),
        Err(error) => match execution {
            AgentExecution::Failed(_failure) => Err(error),
            AgentExecution::Completed(_completion) => {
                fail_claimed_agent(dispatch, claim, retry_policy, error.to_string()).map_err(
                    |fallback| {
                        fallback.context(&format!(
                            "{error}; fallback failure persistence also failed",
                        ))
                    },
                )
            }
        },
    }
}
pub(in crate::runtime) fn commit_agent_execution(
    dispatch: &mut Dispatch,
    claim: &QueueClaim,
    execution: &AgentExecution,
    retry_policy: RetryPolicy,
) -> Result<bool, RuntimeError> {
    let now_ms = current_time_ms()?;
    match execution {
        AgentExecution::Completed(completion) => {
            let mut identities = Vec::with_capacity(completion.controls().len() + 2);
            for _ in 0..completion.controls().len() + 2 {
                identities.push(runtime_identity(now_ms));
            }
            let events =
                dispatch.complete_claimed_attempt(claim, now_ms, &identities, completion)?;
            Ok(!events.is_empty())
        }
        AgentExecution::Failed(error) => fail_claimed_agent_with_code(
            dispatch,
            claim,
            retry_policy,
            error.detail.clone(),
            error.code,
        ),
    }
}

pub(in crate::runtime) fn fail_claimed_agent(
    dispatch: &mut Dispatch,
    claim: &QueueClaim,
    retry_policy: RetryPolicy,
    detail: String,
) -> Result<bool, RuntimeError> {
    fail_claimed_agent_with_code(
        dispatch,
        claim,
        retry_policy,
        detail,
        AttemptFailureCode::AgentExecutionFailed,
    )
}

pub(in crate::runtime) fn fail_claimed_agent_with_code(
    dispatch: &mut Dispatch,
    claim: &QueueClaim,
    retry_policy: RetryPolicy,
    detail: String,
    code: AttemptFailureCode,
) -> Result<bool, RuntimeError> {
    let now_ms = current_time_ms()?;
    let failure = AttemptFailure::new(format_timestamp(now_ms)?, detail, code, retry_policy);
    let events = dispatch.fail_claimed_attempt(
        claim,
        now_ms,
        [runtime_identity(now_ms), runtime_identity(now_ms)],
        &failure,
    )?;
    Ok(!events.is_empty())
}

pub(in crate::runtime) fn renew_due_agents(
    dispatch: &mut Dispatch,
    state: &mut ActorState,
) -> Result<bool, RuntimeError> {
    let now_ms = current_time_ms()?;
    let mut changed = false;
    let mut failure = None;
    for active in state.workers.due(now_ms) {
        match renew_agent(dispatch, active, now_ms, state.lanes.heartbeat_ms) {
            Ok(()) => changed = true,
            Err(error) => {
                if failure.is_none() {
                    failure = Some(error);
                }
            }
        }
    }
    match failure {
        Some(error) => Err(error),
        None => Ok(changed),
    }
}

fn renew_agent(
    dispatch: &mut Dispatch,
    active: &mut ActiveAgent,
    now_ms: i64,
    heartbeat_ms: i64,
) -> Result<(), RuntimeError> {
    if active.lease_failure.is_none() {
        match dispatch.renew_claim(&active.claim, AGENT_LEASE_MS, now_ms) {
            Ok(true) => {
                active.heartbeat_at_ms = now_ms.saturating_add(heartbeat_ms);
                return Ok(());
            }
            Ok(false) => {
                active.lease_failure =
                    Some("runtime lease expired; inspect before continuing".to_owned());
            }
            Err(error) => {
                active.lease_failure = Some(format!("runtime lease renewal failed: {error}"));
                let _cancelled = active
                    .cancellation
                    .cancel(ansi_agent::AbortReason::Cancelled);
                return Err(RuntimeError::from(error).context(&format!(
                    "session {} (queue item {})",
                    active.session,
                    active.claim.queue_item_id(),
                )));
            }
        }
    }
    let _cancelled = active
        .cancellation
        .cancel(ansi_agent::AbortReason::Cancelled);
    persist_lease_cancellation(dispatch, active, now_ms)?;
    active.heartbeat_at_ms = now_ms.saturating_add(heartbeat_ms);
    Ok(())
}

fn persist_lease_cancellation(
    dispatch: &mut Dispatch,
    active: &mut ActiveAgent,
    now_ms: i64,
) -> Result<(), RuntimeError> {
    let Some(reason) = active.lease_failure.as_deref() else {
        return Ok(());
    };
    append_child_fact(
        dispatch,
        "interrupted",
        &active.session,
        &active.session,
        serde_json::json!({"run": active.run, "reason": reason}),
        Some(format!("job-interrupted:{}", active.run)),
    )?;
    dispatch.cancel_queue_item(
        active.claim.queue_item_id(),
        Some(&active.session),
        Some(reason),
        ansi_dispatch::CancellationIdentities::new(
            runtime_identity(now_ms),
            runtime_identity(now_ms),
        ),
    )?;
    active.lease_failure = None;
    Ok(())
}
