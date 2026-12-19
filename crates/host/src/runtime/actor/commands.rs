//! What the actor does with each command it takes from its mailbox.
//!
//! A command changes durable or in-memory state and says what the batch
//! owes afterwards: a refresh, a wake, or a reply held until the refresh has
//! run. Keeping one function per command that does more than answer keeps
//! the dispatching `match` readable as the list of what the actor accepts.

use super::*;

/// How many queued commands one actor iteration handles before it refreshes.
pub(in crate::runtime) const ACTOR_BATCH: usize = 64;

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
    deferred: Vec<Deferred>,
}

impl Batch {
    /// Capture one bounded mailbox snapshot before invoking any callback.
    pub(super) fn drain(
        &mut self,
        received: Received,
        receiver: &mpsc::Receiver<RuntimeCommand>,
    ) -> Option<Vec<RuntimeCommand>> {
        match received {
            Received::Closed => None,
            Received::Deadline => {
                self.refresh = true;
                Some(Vec::new())
            }
            Received::Command(first) => Some(
                std::iter::once(first)
                    .chain(receiver.try_iter())
                    .take(ACTOR_BATCH)
                    .collect(),
            ),
        }
    }

    /// A caller with a deferred reply already sees the new wake epoch.
    pub(super) fn complete(self, wake: &RuntimeWake, refreshed: &Result<bool, String>) {
        if self.wake || matches!(refreshed, Ok(true)) {
            wake.signal();
        }
        for deferred in self.deferred {
            deferred(refreshed);
        }
    }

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
                    .map_err(|error| RuntimeError::new(error.to_owned()))
            });
            let _sent = reply.send(result);
        }));
    }
}

pub(super) fn handle_command(
    command: RuntimeCommand,
    dispatch: &mut Dispatch,
    state: &mut ActorState,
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
            let read = envelope.request.is_read();
            let result = session_control(dispatch, state, envelope);
            if !read && result.is_ok() {
                batch.changed();
            }
            batch.reply_after_refresh(reply, result);
        }
        RuntimeCommand::ServeProject { reply } => serve_project(state, batch, reply),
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
        RuntimeCommand::Drain { for_ms, reply } => {
            // The end time is on the actor's clock, the one the claim rule
            // and the deadline read.
            let result = current_time_ms().map(|now_ms| {
                state.drain_until_ms = for_ms.map(|for_ms| now_ms.saturating_add(for_ms.max(0)));
            });
            // The refresh that follows starts the held turns when a drain ends.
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
            state
                .completions
                .accept(&state.workers, claim, execution, retry_policy);
        }
        RuntimeCommand::PushSteer {
            session_id,
            message,
            reply,
        } => {
            let active = state.workers.steer(session_id, message);
            let _sent = reply.send(active);
        }
        RuntimeCommand::DrainSteer { session_id, reply } => {
            let drained = state.workers.drain(&session_id);
            let _sent = reply.send(drained);
        }
        RuntimeCommand::Query { query } => {
            query(dispatch);
        }
        RuntimeCommand::Mutate { mutation } => {
            // An unrestricted mutation can even replace the Dispatch connection.
            state.histories.invalidate();
            mutation(dispatch);
            batch.changed();
        }
    }
}

/// Starts the background lane, which a runtime serving only interactive turns
/// leaves idle.
fn serve_project(
    state: &mut ActorState,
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
    state.workers.cancel(|_| true);
}

#[test]
fn refresh_failure_only_replaces_success_for_refresh_dependent_replies() {
    let (wake, epochs) = RuntimeWake::new(ansi_ninep::Wake::new());
    let mut batch = Batch::default();
    let (accepted, receipt) = mpsc::channel();
    let (dependent, response) = mpsc::channel();
    let (refused, error) = mpsc::channel();
    batch.changed();
    batch.reply_after_refresh(accepted, Ok(1));
    batch.reply_when_refreshed(dependent, Ok(2));
    batch.reply_when_refreshed(refused, Err::<(), _>(RuntimeError::new("refused")));
    assert!(receipt.try_recv().is_err());
    batch.complete(&wake, &Err("maintenance".to_owned()));
    assert_eq!(receipt.recv().unwrap().unwrap(), 1);
    assert_eq!(*epochs.borrow(), 1);
    assert_eq!(
        response.recv().unwrap().unwrap_err().to_string(),
        "maintenance"
    );
    assert_eq!(error.recv().unwrap().unwrap_err().to_string(), "refused");
}
