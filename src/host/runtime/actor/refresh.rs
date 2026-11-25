//! The refresh pass: after each batch of commands the actor advances due
//! work, fills its lanes with claimable turns, starts agent runs, commits
//! or fails what they return, renews the leases of those still running,
//! routes what nothing claimed, and reports its status.

use super::*;

pub(in crate::host::runtime) fn refresh_actor_state(
    dispatch: &mut Dispatch,
    state: &mut ActorState,
    sender: &mpsc::Sender<RuntimeCommand>,
    agent_runner: Option<&Arc<AgentRunner>>,
) -> Result<bool, RuntimeError> {
    let renewed_agents = renew_due_agents(dispatch, state)?;
    let renewed_egress = renew_due_egress(dispatch, state)?;
    let recovered = recover_abandoned_attempts(dispatch, state)?;
    let joined = record_child_results(dispatch, state)?;
    if state.stopping.is_some() {
        return Ok(joined || renewed_agents || renewed_egress || recovered);
    }
    let advanced = advance_actor_state(dispatch, &state.project.routes)?;
    let planned = plan_pending_egress(dispatch, state)?;
    let claimed_agents = fill_agent_lane(dispatch, state, sender, agent_runner)?;
    let claimed_egress = fill_egress_lane(dispatch, state, sender)?;
    Ok(joined
        || renewed_agents
        || renewed_egress
        || recovered
        || advanced
        || planned
        || claimed_agents
        || claimed_egress)
}

pub(in crate::host::runtime) fn advance_actor_state(
    dispatch: &mut Dispatch,
    routes: &[Route],
) -> Result<bool, RuntimeError> {
    let now_ms = current_time_ms()?;
    let reconciled = dispatch.reconcile_expired_claims(now_ms)?;
    let reconciled_egress = dispatch.reconcile_expired_egress_delivery_claims(now_ms)?;
    let due = dispatch.advance_due(now_ms, DUE_ADVANCE_LIMIT, || Ok(runtime_identity(now_ms)))?;
    let routed = route_unrouted(dispatch, routes)?;
    Ok(reconciled > 0 || reconciled_egress > 0 || !due.is_empty() || routed > 0)
}

pub(in crate::host::runtime) fn fill_agent_lane(
    dispatch: &mut Dispatch,
    state: &mut ActorState,
    sender: &mpsc::Sender<RuntimeCommand>,
    agent_runner: Option<&Arc<AgentRunner>>,
) -> Result<bool, RuntimeError> {
    let Some(agent_runner) = agent_runner else {
        return Ok(false);
    };
    let mut claimed = false;
    let mut lane = QueueLane::Interactive;
    loop {
        let (active, capacity) = match lane {
            QueueLane::Interactive => (
                active_in_lane(state, QueueLane::Interactive),
                state.lanes.interactive,
            ),
            QueueLane::Delegated => (
                active_in_lane(state, QueueLane::Delegated),
                state.lanes.delegated,
            ),
            QueueLane::Background => (
                active_in_lane(state, QueueLane::Background),
                state.lanes.background,
            ),
            QueueLane::Any => (state.active_agents.len(), state.lanes.capacity()),
        };
        if active >= capacity {
            if lane == QueueLane::Interactive {
                lane = QueueLane::Delegated;
                continue;
            }
            if lane == QueueLane::Delegated {
                lane = QueueLane::Background;
                continue;
            }
            break;
        }
        let now_ms = current_time_ms()?;
        let token = ClaimToken::new(next_event_id("claim")).map_err(|error| {
            RuntimeError::new(format!("cannot create native agent claim: {error}"))
        })?;
        let Some(claim) = dispatch.claim_next_queue_item_in_lane(
            AGENT_WORKER_NAME,
            token,
            AGENT_LEASE_MS,
            now_ms,
            lane,
        )?
        else {
            if lane == QueueLane::Interactive {
                lane = QueueLane::Delegated;
                continue;
            }
            if lane == QueueLane::Delegated {
                lane = QueueLane::Background;
                continue;
            }
            break;
        };
        claimed = true;
        let started = match dispatch.start_claimed_attempt(
            &claim,
            now_ms,
            runtime_identity(now_ms),
            runtime_identity(now_ms),
            &format_timestamp(now_ms)?,
            None,
        ) {
            Ok(started) => started,
            Err(error) => {
                let _released = dispatch
                    .release_claim(&claim, now_ms)
                    .map_err(RuntimeError::from)?;
                return Err(RuntimeError::from(error));
            }
        };
        if exec::start(
            dispatch,
            state,
            sender,
            &claim,
            started.attempt(),
            lane,
            now_ms,
        )? {
            continue;
        }
        let mut task = match build_agent_task(dispatch, state, &claim, started.attempt()) {
            Ok(task) => task,
            Err(error) => {
                let _failed = fail_claimed_agent(
                    dispatch,
                    &claim,
                    RetryPolicy::default(),
                    error.to_string(),
                )?;
                continue;
            }
        };
        task.event_sink = Some(AgentEventSink {
            sender: sender.clone(),
        });
        task.plugins = Some(Arc::clone(&state.plugins));
        let cancellation = CancellationToken::new();
        let worker_cancellation = cancellation.clone();
        let worker_runner = Arc::clone(agent_runner);
        let worker_sender = sender.clone();
        let worker_claim = claim.clone();
        let retry_policy = task.retry_policy;
        let session = task.session_id.clone();
        let run = task.run_id.clone();
        let thread = match thread::Builder::new()
            .name(format!("ansi-agent-{}", task.agent.slug))
            .spawn(move || {
                let execution = match panic::catch_unwind(AssertUnwindSafe(|| {
                    worker_runner(task, worker_cancellation)
                })) {
                    Ok(execution) => execution,
                    Err(_panic) => AgentExecution::Failed(AgentExecutionError::new(
                        "the native agent executor panicked",
                        AttemptFailureCode::AgentExecutionFailed,
                    )),
                };
                let _sent = worker_sender.send(RuntimeCommand::AgentFinished {
                    claim: worker_claim,
                    execution,
                    retry_policy,
                });
            }) {
            Ok(thread) => thread,
            Err(error) => {
                let _failed = fail_claimed_agent(
                    dispatch,
                    &claim,
                    retry_policy,
                    format!("cannot start native agent worker: {error}"),
                )?;
                continue;
            }
        };
        state.active_agents.insert(
            claim.token().as_str().to_owned(),
            ActiveAgent {
                claim,
                cancellation,
                heartbeat_at_ms: now_ms.saturating_add(state.lanes.heartbeat_ms),
                thread,
                lane,
                session,
                run,
                paused: false,
            },
        );
    }
    Ok(claimed)
}

pub(in crate::host::runtime) fn active_in_lane(state: &ActorState, lane: QueueLane) -> usize {
    let mut count = 0;
    for active in state.active_agents.values() {
        if active.lane == lane && !active.paused {
            count += 1;
        }
    }
    count
}

pub(in crate::host::runtime) fn build_agent_task(
    dispatch: &Dispatch,
    state: &ActorState,
    claim: &QueueClaim,
    attempt: &ansi_dispatch::Attempt,
) -> Result<AgentTask, RuntimeError> {
    let queue_item = dispatch
        .queue_item(claim.queue_item_id())?
        .ok_or_else(|| RuntimeError::new("a claimed queue item is absent"))?;
    let revision_id = queue_item
        .project_revision()
        .ok_or_else(|| RuntimeError::new("a claimed queue item has no project revision"))?;
    let revision = if revision_id == state.project.revision.revision_id() {
        state.project.revision.clone()
    } else {
        state.project.archive.load(revision_id)?.ok_or_else(|| {
            RuntimeError::new(format!(
                "the queued project revision is unavailable: {revision_id}"
            ))
        })?
    };
    let agent = revision
        .agent(queue_item.target_agent())
        .cloned()
        .ok_or_else(|| {
            RuntimeError::new(format!(
                "the queued agent is absent from revision {revision_id}: {}",
                queue_item.target_agent()
            ))
        })?;
    let event = dispatch
        .get_event(queue_item.event_id())?
        .ok_or_else(|| RuntimeError::new("a claimed queue event is absent"))?;
    let session_id = attempt
        .session_id()
        .ok_or_else(|| RuntimeError::new("a claimed attempt has no session"))?
        .as_str()
        .to_owned();
    let run_id = attempt
        .run_id()
        .ok_or_else(|| RuntimeError::new("a claimed attempt has no run"))?
        .as_str()
        .to_owned();
    let retry_policy = retry_policy_for_agent(&agent.slug, &revision);
    let timeline = timeline::session_timeline(dispatch, &session_id, event.cursor)?;
    let context_state =
        crate::host::context_state::session_context_state(dispatch, &session_id, None)?;
    let invocation = InvocationContext::from_value(
        if event.event_type == ansi_dispatch::event_types::SESSION_MESSAGE_REQUESTED {
            event.payload.get("context")
        } else {
            None
        },
    )
    .map_err(RuntimeError::new)?
    .unwrap_or_else(|| InvocationContext::Standalone {
        cwd: agent_base_directory(&agent, revision.project_root()),
    });
    let mut event_schemas = BTreeMap::new();
    for event_type in &agent.publishes {
        let schema = revision
            .event_schemas()
            .schema(event_type)
            .flatten()
            .cloned();
        event_schemas.insert(event_type.clone(), schema);
    }
    let workspace_config =
        crate::host::project_config::ProjectConfig::load(revision.project_root())
            .map(|config| config.workspace)
            .unwrap_or_default();
    let agent_assets = revision
        .agent_assets(&agent.slug)
        .cloned()
        .unwrap_or_default();
    Ok(AgentTask {
        queue_item_id: claim.queue_item_id().as_str().to_owned(),
        project_root: revision.project_root().to_path_buf(),
        invocation,
        timeline,
        context_state,
        agent,
        agent_assets,
        event,
        session_id,
        run_id,
        retry_policy,
        event_schemas,
        workspace_config,
        event_sink: None,
        plugins: None,
    })
}

pub(in crate::host::runtime) fn commit_agent_execution(
    dispatch: &mut Dispatch,
    routes: &[Route],
    claim: &QueueClaim,
    execution: AgentExecution,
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
                dispatch.complete_claimed_attempt(claim, now_ms, &identities, &completion)?;
            let routed = route_unrouted(dispatch, routes)?;
            Ok(!events.is_empty() || routed > 0)
        }
        AgentExecution::Failed(error) => {
            let effective_policy = if error.non_retryable {
                RetryPolicy::new(1, 0.0, 1.0, 0.0).unwrap_or(retry_policy)
            } else {
                retry_policy
            };
            fail_claimed_agent_with_code(
                dispatch,
                claim,
                effective_policy,
                error.detail,
                error.code,
            )
        }
    }
}

pub(in crate::host::runtime) fn fail_claimed_agent(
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

pub(in crate::host::runtime) fn fail_claimed_agent_with_code(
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

pub(in crate::host::runtime) fn retry_policy_for_agent(
    agent_id: &str,
    revision: &ProjectRevision,
) -> RetryPolicy {
    if agent_id == crate::host::runtime::exec::TARGET {
        return crate::host::runtime::exec::lost_lease_retry();
    }
    let Some(retry) = revision
        .agent(agent_id)
        .and_then(|agent| agent.retry.as_ref())
    else {
        return RetryPolicy::default();
    };
    let defaults = RetryPolicy::default();
    let max_attempts = retry
        .max_attempts
        .and_then(|value| u32::try_from(value).ok())
        .unwrap_or_else(|| defaults.max_attempts());
    let backoff_seconds = retry.backoff_seconds.unwrap_or(5.0);
    RetryPolicy::new(max_attempts, backoff_seconds, 2.0, 300.0).unwrap_or(defaults)
}

/// Closes every attempt an expired claim left running, so its item can be
/// retried, dead-lettered, or cancelled instead of blocking its session,
/// then finishes every cancellation no claim or attempt is left to finish:
/// one requested while a claim that never started an attempt was expiring.
/// Runs after renewal, so a lease this runtime just lost is closed as the
/// cancellation renewal requested rather than retried.
pub(in crate::host::runtime) fn recover_abandoned_attempts(
    dispatch: &mut Dispatch,
    state: &ActorState,
) -> Result<bool, RuntimeError> {
    let mut recovered = false;
    loop {
        let now_ms = current_time_ms()?;
        let closed = dispatch.recover_next_abandoned_attempt(
            now_ms,
            [runtime_identity(now_ms), runtime_identity(now_ms)],
            &format_timestamp(now_ms)?,
            |agent| retry_policy_for_agent(agent, &state.project.revision),
        )?;
        if closed.is_none() {
            break;
        }
        recovered = true;
    }
    loop {
        let now_ms = current_time_ms()?;
        let finished = dispatch.finalize_next_requested_cancellation(
            ansi_dispatch::CancellationFinalizationIdentities::new(
                runtime_identity(now_ms),
                runtime_identity(now_ms),
            ),
            &format_timestamp(now_ms)?,
        )?;
        if finished.is_none() {
            return Ok(recovered);
        }
        recovered = true;
    }
}

pub(in crate::host::runtime) fn renew_due_agents(
    dispatch: &mut Dispatch,
    state: &mut ActorState,
) -> Result<bool, RuntimeError> {
    let now_ms = current_time_ms()?;
    let mut changed = false;
    for active in state.active_agents.values_mut() {
        if active.heartbeat_at_ms > now_ms {
            continue;
        }
        let renewed = dispatch.renew_claim(&active.claim, AGENT_LEASE_MS, now_ms)?;
        if renewed {
            active.heartbeat_at_ms = now_ms.saturating_add(state.lanes.heartbeat_ms);
            changed = true;
        } else {
            let _cancelled = active
                .cancellation
                .cancel(ansi_agent::AbortReason::Cancelled);
            append_child_fact(
                dispatch,
                "interrupted",
                &active.session,
                &active.session,
                serde_json::json!({"run": active.run, "reason": "runtime lease expired; inspect before continuing"}),
                Some(format!("job-interrupted:{}", active.run)),
            )?;
            dispatch.cancel_queue_item(
                active.claim.queue_item_id(),
                Some(&active.session),
                Some("runtime lease expired; inspect before continuing"),
                ansi_dispatch::CancellationIdentities::new(
                    runtime_identity(now_ms),
                    runtime_identity(now_ms),
                ),
            )?;
            active.heartbeat_at_ms = now_ms.saturating_add(state.lanes.heartbeat_ms);
            changed = true;
        }
    }
    Ok(changed)
}

pub(in crate::host::runtime) fn route_unrouted(
    dispatch: &mut Dispatch,
    routes: &[Route],
) -> Result<usize, RuntimeError> {
    let event_ids = dispatch.unrouted_ingress_events()?;
    let mut route_count: usize = 0;
    for event_id in event_ids {
        let event = dispatch
            .get_event(&event_id)?
            .ok_or_else(|| RuntimeError::new("an unrouted event is absent from the journal"))?;
        let decisions = route_event(&event, routes)?;
        let identity_count = if decisions.len() > 1 {
            decisions.len() + 1
        } else {
            1
        };
        let mut identities = Vec::with_capacity(identity_count);
        for _ in 0..identity_count {
            identities.push(runtime_identity(current_time_ms()?));
        }
        let outcome = dispatch.route_ingress_event(&event_id, routes, &identities)?;
        route_count = route_count.saturating_add(outcome.decisions().len());
    }
    Ok(route_count)
}

pub(in crate::host::runtime) fn status(
    dispatch: &Dispatch,
    wake: &RuntimeWake,
    state: &ActorState,
) -> Result<RuntimeStatus, RuntimeError> {
    let now_ms = current_time_ms()?;
    let mut queue = BTreeMap::new();
    for item in dispatch.list_queue_items()? {
        *queue.entry(item.status().to_string()).or_insert(0) += 1;
    }
    let active_waits = dispatch
        .list_waits()?
        .into_iter()
        .filter(|wait| wait.status() == ansi_dispatch::WaitStatus::Active)
        .count();
    let pending_publications = dispatch
        .list_deferred_publications()?
        .into_iter()
        .filter(|publication| {
            publication.status() == ansi_dispatch::DeferredPublicationStatus::Pending
        })
        .count();
    let pending_egress = dispatch
        .list_effects()?
        .into_iter()
        .filter(|effect| {
            effect.operation().starts_with("connector:")
                && matches!(
                    effect.status(),
                    EffectStatus::Planned | EffectStatus::Failed
                )
                && effect
                    .available_at()
                    .is_some_and(|available_at| available_at <= now_ms)
        })
        .count();
    Ok(RuntimeStatus {
        wake_epoch: wake.epoch(),
        queue,
        active_agents: state.active_agents.len(),
        agent_capacity: state.lanes.capacity(),
        active_egress: state.egress.active.len(),
        egress_capacity: EGRESS_CAPACITY,
        pending_egress,
        active_waits,
        pending_publications,
        next_deadline_ms: dispatch.next_deadline_ms(now_ms)?,
    })
}
