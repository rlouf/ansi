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
        RuntimeCommand::Step { reply } => {
            batch.refresh = true;
            batch.reply_when_refreshed(reply, Ok(()));
        }
        RuntimeCommand::SessionControl { envelope, reply } => {
            let result = session_control(dispatch, state, envelope);
            if result.is_ok() {
                batch.changed();
            }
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
        RuntimeCommand::DeadEnd {
            reader,
            target,
            reply,
        } => {
            let _sent = reply.send(dead_end(dispatch, state, &reader, &target));
        }
        RuntimeCommand::TickSchedules { now_ms, reply } => {
            let result = tick_schedules(dispatch, state, now_ms);
            if result.is_ok() {
                batch.changed();
            }
            batch.reply_when_refreshed(reply, result);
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
        RuntimeCommand::AgentFinished {
            claim,
            execution,
            retry_policy,
        } => {
            if state.active_agents.contains_key(claim.token().as_str()) {
                state
                    .pending_completions
                    .push((claim, execution, retry_policy));
            }
        }
        RuntimeCommand::PushSteer {
            session_id,
            message,
            reply,
        } => {
            let active = state
                .active_agents
                .values()
                .any(|agent| agent.session == session_id);
            if active {
                state
                    .steer_inboxes
                    .entry(session_id)
                    .or_default()
                    .push(message);
            }
            let _sent = reply.send(active);
        }
        RuntimeCommand::DrainSteer { session_id, reply } => {
            let drained = state.steer_inboxes.remove(&session_id).unwrap_or_default();
            let _sent = reply.send(drained);
        }
        RuntimeCommand::Query { query } => {
            query(dispatch);
        }
        RuntimeCommand::Mutate { mutation } => {
            mutation(dispatch);
            batch.changed();
        }
    }
}

/// Starts the background lane, which a runtime serving only interactive turns
/// leaves idle.
fn serve_project(
    state: &mut ActorState,
    _sender: &mpsc::Sender<RuntimeCommand>,
    batch: &mut Batch,
    reply: mpsc::Sender<Result<(), RuntimeError>>,
) {
    state.lanes.background = AGENT_CAPACITY;
    batch.changed();
    batch.reply_when_refreshed(reply, Ok(()));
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
}

/// Keeps terminal proposals owned until persistence succeeds, without rerunning workers.
pub(super) fn finish_pending_agents(
    dispatch: &mut Dispatch,
    state: &mut ActorState,
    batch: &mut Batch,
) -> Result<(), RuntimeError> {
    if state.pending_completions.is_empty() {
        return Ok(());
    }
    let mut failure = None;
    for (claim, execution, retry_policy) in std::mem::take(&mut state.pending_completions) {
        match persist_agent_outcome(dispatch, &claim, &execution, retry_policy) {
            Ok(changed) => {
                if let Some(active) = state.active_agents.remove(claim.token().as_str()) {
                    state.steer_inboxes.remove(&active.session);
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
                state
                    .pending_completions
                    .push((claim, execution, retry_policy));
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
