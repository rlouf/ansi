//! What the actor does with each command it takes from its mailbox.
//!
//! A command changes durable or in-memory state and says what the batch
//! owes afterwards: a refresh, a wake, or a reply held until the refresh has
//! run. Keeping one function per command that does more than answer keeps
//! the dispatching `match` readable as the list of what the actor accepts.

use super::*;

/// How many queued commands one actor iteration handles before it refreshes.
pub(super) const ACTOR_BATCH: usize = 64;

/// A reply held back until the batch's refresh has run, so a caller that
/// changed durable state sees that change acted on when its reply arrives.
type Deferred = Box<dyn FnOnce(&Result<bool, String>)>;

/// What one drained mailbox asks of the actor once its commands are handled.
///
/// Sixteen children reporting at once used to cost sixteen refresh passes
/// and sixteen wake signals; a batch costs one of each.
#[derive(Default)]
pub(super) struct Batch {
    pub(super) refresh: bool,
    pub(super) wake: bool,
    pub(super) deferred: Vec<Deferred>,
}

impl Batch {
    /// Asks for a refresh and a wake once the batch is handled.
    fn changed(&mut self) {
        self.refresh = true;
        self.wake = true;
    }

    /// Sends `result` once the batch's refresh has run, whatever it found.
    fn reply_after_refresh<T: 'static>(
        &mut self,
        reply: mpsc::Sender<Result<T, RuntimeError>>,
        result: Result<T, RuntimeError>,
    ) {
        self.deferred.push(Box::new(move |_refreshed| {
            let _sent = reply.send(result);
        }));
    }

    /// Sends `result` once the batch's refresh has run, or the refresh's
    /// failure in its place, so the caller learns its change was acted on.
    fn reply_when_refreshed<T: 'static>(
        &mut self,
        reply: mpsc::Sender<Result<T, RuntimeError>>,
        result: Result<T, RuntimeError>,
    ) {
        self.deferred.push(Box::new(move |refreshed| {
            let result = result.and_then(|value| {
                refreshed
                    .as_ref()
                    .map(|_changed| value)
                    .map_err(|error| refresh_failure(error))
            });
            let _sent = reply.send(result);
        }));
    }
}

fn refresh_failure(error: &str) -> RuntimeError {
    RuntimeError::new(error.to_owned())
}

pub(super) fn handle_command(
    command: RuntimeCommand,
    dispatch: &mut Dispatch,
    state: &mut ActorState,
    sender: &mpsc::Sender<RuntimeCommand>,
    wake: &RuntimeWake,
    progress: &ProgressSink,
    batch: &mut Batch,
) {
    match command {
        #[cfg(test)]
        RuntimeCommand::ExecutorOpen {
            session,
            run,
            cwd,
            reply,
        } => {
            let result = open_executor(dispatch, state, session, run, cwd);
            let _sent = reply.send(result);
        }
        RuntimeCommand::SessionControl { params, reply } => {
            let result = session_control(dispatch, state, params);
            batch.changed();
            batch.reply_after_refresh(reply, result);
        }
        RuntimeCommand::ServeProject { reply } => serve_project(state, sender, batch, reply),
        RuntimeCommand::Ingest { draft, reply } => {
            let result = ingest_and_route(dispatch, &state.project.routes, draft);
            if result.is_ok() {
                batch.changed();
            }
            batch.reply_after_refresh(reply, result);
        }
        RuntimeCommand::Reload { revision, reply } => {
            let result = reload_actor(state, revision);
            if result.is_ok() {
                batch.changed();
            }
            batch.reply_when_refreshed(reply, result);
        }
        RuntimeCommand::Status { reply } => {
            let _sent = reply.send(status(dispatch, wake, state));
        }
        RuntimeCommand::TickSchedules { now_ms, reply } => {
            let result = tick_schedules(dispatch, state, now_ms);
            if result.is_ok() {
                batch.changed();
            }
            batch.reply_when_refreshed(reply, result);
        }
        #[cfg(test)]
        RuntimeCommand::WebhookAddr { reply } => {
            let addr = state
                .egress
                .services
                .as_ref()
                .and_then(EgressServices::webhook_addr);
            let _sent = reply.send(Ok(addr));
        }
        RuntimeCommand::Shutdown { reply } => begin_shutdown(state, reply),
        RuntimeCommand::RecordAgentDraft {
            event_id,
            draft,
            reply,
        } => {
            let result = record_agent_draft(dispatch, &event_id, draft);
            if result.is_ok() {
                batch.wake = true;
            }
            let _sent = reply.send(result);
        }
        RuntimeCommand::AgentProgress { progress: update } => {
            progress.send(update);
        }
        RuntimeCommand::RecordAgentTrace { trace, reply } => {
            let result = record_agent_trace(dispatch, &trace);
            let _sent = reply.send(result);
        }
        RuntimeCommand::RecordDelivery { transition, reply } => {
            let result = record_delivery(dispatch, transition);
            if result.is_ok() {
                batch.wake = true;
            }
            let _sent = reply.send(result);
        }
        RuntimeCommand::AgentFinished {
            claim,
            execution,
            retry_policy,
        } => agent_finished(dispatch, state, batch, &claim, execution, retry_policy),
        RuntimeCommand::Query { query } => {
            query(dispatch);
        }
        RuntimeCommand::Mutate { mutation } => {
            mutation(dispatch);
            batch.changed();
        }
        RuntimeCommand::CancelActiveRun {
            queue_item_id,
            reply,
        } => {
            let cancelled = cancel_turn_tree(dispatch, state, &queue_item_id).unwrap_or(false);
            let _sent = reply.send(cancelled);
        }
        RuntimeCommand::EgressFinished {
            claim,
            effect,
            execution,
            retry_policy,
        } => egress_finished(
            dispatch,
            state,
            batch,
            &claim,
            &effect,
            execution,
            retry_policy,
        ),
    }
}

/// Starts the built-in egress services and the background lane, which a
/// runtime serving only interactive turns leaves idle.
fn serve_project(
    state: &mut ActorState,
    sender: &mpsc::Sender<RuntimeCommand>,
    batch: &mut Batch,
    reply: mpsc::Sender<Result<(), RuntimeError>>,
) {
    let prepared = if state.egress.services.is_some() {
        state.lanes.background = AGENT_CAPACITY;
        Ok(())
    } else {
        built_in_egress_services(&state.project.revision, sender.clone()).map(|egress| {
            state.egress.services = Some(egress);
            state.lanes.background = AGENT_CAPACITY;
        })
    };
    batch.changed();
    batch.reply_when_refreshed(reply, prepared);
}

/// Cancels everything running and holds `reply` until the loop sees the
/// last of it finish.
fn begin_shutdown(state: &mut ActorState, reply: mpsc::Sender<Result<(), RuntimeError>>) {
    state.stopping = Some(reply);
    for active in state.active_agents.values() {
        let _cancelled = active
            .cancellation
            .cancel(ansi_agent::AbortReason::Cancelled);
    }
    for active in state.egress.active.values() {
        let _cancelled = active
            .cancellation
            .cancel(ansi_agent::AbortReason::Cancelled);
    }
    for executor in state.executors.values() {
        let _cancelled = executor
            .cancellation
            .cancel(ansi_agent::AbortReason::Cancelled);
    }
}

/// Joins a finished agent's thread and commits what it returned, failing
/// the claim when the commit itself fails.
fn agent_finished(
    dispatch: &mut Dispatch,
    state: &mut ActorState,
    batch: &mut Batch,
    claim: &QueueClaim,
    execution: AgentExecution,
    retry_policy: RetryPolicy,
) {
    let key = claim.token().as_str().to_owned();
    let Some(active) = state.active_agents.remove(&key) else {
        return;
    };
    let _joined = active.thread.join();
    let changed = commit_agent_execution(
        dispatch,
        &state.project.routes,
        claim,
        execution,
        retry_policy,
    )
    .or_else(|error| fail_claimed_agent(dispatch, claim, retry_policy, error.to_string()))
    .unwrap_or(false);
    batch.refresh = true;
    batch.wake |= changed;
}

/// Records one durable `runtime.delivery.*` lifecycle fact through Dispatch.
fn record_delivery(
    dispatch: &mut Dispatch,
    transition: DeliveryTransition,
) -> Result<(), RuntimeError> {
    let now_ms = current_time_ms()?;
    let identity = runtime_identity(now_ms);
    match transition {
        DeliveryTransition::Prepared(prepared) => {
            dispatch.record_delivery_prepared(identity, &prepared)?;
        }
        DeliveryTransition::Merged(merged) => {
            dispatch.record_delivery_merged(identity, &merged)?;
        }
        DeliveryTransition::Conflicted(conflicted) => {
            dispatch.record_delivery_conflicted(identity, &conflicted)?;
        }
        DeliveryTransition::Aborted(aborted) => {
            dispatch.record_delivery_aborted(identity, &aborted)?;
        }
    }
    Ok(())
}

/// Joins a finished egress delivery's thread and commits its outcome.
fn egress_finished(
    dispatch: &mut Dispatch,
    state: &mut ActorState,
    batch: &mut Batch,
    claim: &EgressDeliveryClaim,
    effect: &Effect,
    execution: EgressExecution,
    retry_policy: RetryPolicy,
) {
    let key = claim.token().as_str().to_owned();
    let Some(active) = state.egress.active.remove(&key) else {
        return;
    };
    let _joined = active.thread.join();
    let changed =
        commit_egress_execution(dispatch, claim, effect, execution, retry_policy).unwrap_or(false);
    batch.refresh = true;
    batch.wake |= changed;
}
