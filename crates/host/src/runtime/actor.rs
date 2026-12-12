//! The runtime actor: its mailbox, its state, and the loop that drains the
//! one and refreshes the other. What each command does is in `commands`;
//! what enters from outside is in `ingress`; the refresh pass that claims,
//! renews, commits, and reports is in `refresh`.

use super::*;
use std::io::Write;
use std::time::Instant;

fn monotonic_now() -> Instant {
    #[cfg(test)]
    if let Some(now) = tests::clock::instant() {
        return now;
    }
    Instant::now()
}

mod commands;
mod dead_end;
mod ingress;
mod refresh;
use commands::{ACTOR_BATCH, Batch, finish_pending_agents, handle_command};
pub(super) use dead_end::dead_end;
pub(super) use ingress::*;
pub(super) use refresh::*;

#[allow(clippy::large_enum_variant)]
pub(super) enum RuntimeCommand {
    #[cfg(test)]
    Step {
        reply: mpsc::Sender<Result<(), RuntimeError>>,
    },
    SessionControl {
        envelope: crate::SessionEnvelope,
        reply: mpsc::Sender<Result<Value, RuntimeError>>,
    },
    ServeProject {
        reply: mpsc::Sender<Result<(), RuntimeError>>,
    },
    Ingest {
        draft: DraftEvent,
        reply: mpsc::Sender<Result<IngressResult, RuntimeError>>,
    },
    Reload {
        revision: ProjectRevision,
        reply: mpsc::Sender<Result<(), RuntimeError>>,
    },
    Status {
        reply: mpsc::Sender<Result<RuntimeStatus, RuntimeError>>,
    },
    /// Asks why a turn of `target` could never start while `reader` keeps
    /// running; the reply is `None` when it can.
    DeadEnd {
        reader: String,
        target: String,
        reply: mpsc::Sender<Result<Option<String>, RuntimeError>>,
    },
    TickSchedules {
        now_ms: i64,
        reply: mpsc::Sender<Result<usize, RuntimeError>>,
    },
    Shutdown {
        reply: mpsc::Sender<Result<(), RuntimeError>>,
    },
    RecordAgentDraft {
        event_id: String,
        draft: DraftEvent,
        reply: mpsc::Sender<Result<String, String>>,
    },
    AgentProgress {
        progress: AgentProgress,
    },
    RecordAgentTrace {
        trace: ansi_agent::TraceBatch,
        reply: mpsc::Sender<Result<(), String>>,
    },
    AgentFinished {
        claim: QueueClaim,
        execution: AgentExecution,
        retry_policy: RetryPolicy,
    },
    PushSteer {
        session_id: String,
        message: ansi_agent::SteerMessage,
        reply: mpsc::Sender<bool>,
    },
    DrainSteer {
        session_id: String,
        reply: mpsc::Sender<Vec<ansi_agent::SteerMessage>>,
    },
    Query {
        query: Box<dyn FnOnce(&Dispatch) + Send>,
    },
    Mutate {
        mutation: Box<dyn FnOnce(&mut Dispatch) + Send>,
    },
}

/// Everything the actor owns between commands.
pub(super) struct ActorState {
    pub(super) project: ServedProject,
    pub(super) active_agents: BTreeMap<String, ActiveAgent>,
    /// Retains exited workers until their outcome or cancellation is durable.
    pub(super) pending_completions: Vec<(QueueClaim, AgentExecution, RetryPolicy)>,
    /// Replays durable ANSI events after restart without repeating matched waits.
    /// What the delivery passes have already read of the journal.
    pub(super) mail: ansi_dispatch::MailScan,
    pub(super) steer_inboxes: BTreeMap<String, Vec<ansi_agent::SteerMessage>>,
    pub(super) lanes: Lanes,
    pub(super) plugins: Arc<LazyPluginService>,
    /// Child facts folded from the journal once, then advanced by cursor.
    pub(super) index: std::cell::RefCell<JournalIndex>,
    pub(super) stopping: Option<mpsc::Sender<Result<(), RuntimeError>>>,
}

/// The revision the actor serves and what is compiled from it, replaced
/// together when the project reloads, beside the archive that keeps every
/// revision a queued turn may still pin.
pub(super) struct ServedProject {
    pub(super) revision: ProjectRevision,
    pub(super) routes: Vec<Route>,
    pub(super) scheduler: Scheduler,
    pub(super) next_schedule_tick_ms: i64,
    pub(super) archive: ProjectRevisionStore,
}

/// The child facts the actor consults on every tick and request.
///
/// Rebuilding them from the whole journal on each use made a runtime with a
/// large journal spend its time deserializing events; this folds only the
/// events appended since the last look.
#[derive(Default)]
pub(super) struct JournalIndex {
    pub(super) cursor: u64,
    pub(super) children: BTreeMap<String, crate::runtime_services::Delegation>,
    pub(super) results: BTreeMap<String, Value>,
    pub(super) joined: BTreeSet<String>,
}

impl JournalIndex {
    pub(super) fn refresh(&mut self, dispatch: &Dispatch) -> Result<(), RuntimeError> {
        let events = dispatch.list_events(&EventFilter {
            after_cursor: Some(self.cursor),
            ..EventFilter::default()
        })?;
        for event in events {
            if let Some(cursor) = event.cursor {
                self.cursor = self.cursor.max(cursor);
            }
            match event.event_type.as_str() {
                ansi_dispatch::event_types::SESSION_MESSAGE_REQUESTED => {
                    if let Some(child) = crate::runtime_services::delegation_of(&event)? {
                        self.children
                            .entry(child.session_id.clone())
                            .or_insert(child);
                    }
                }
                crate::event_types::JOB_RESULT => {
                    if let Some(queue) = event.payload.get("queue_item_id").and_then(Value::as_str)
                    {
                        self.results
                            .insert(queue.to_owned(), Value::Object(event.payload));
                    }
                }
                crate::event_types::JOB_JOINED => {
                    if let Some(queue) = event.payload.get("queue_item_id").and_then(Value::as_str)
                    {
                        self.joined.insert(queue.to_owned());
                    }
                }
                _ => {}
            }
        }
        Ok(())
    }
}

impl ActorState {
    /// Returns every admitted child, folding new journal events first.
    pub(super) fn children(
        &self,
        dispatch: &Dispatch,
    ) -> Result<Vec<crate::runtime_services::Delegation>, RuntimeError> {
        let mut index = self.index.borrow_mut();
        index.refresh(dispatch)?;
        Ok(index.children.values().cloned().collect())
    }
}

/// How many agents may run at once in each lane.
///
/// Interactive turns have their own capacity and are claimed first, so a
/// person's turn never waits behind scheduled work.
#[derive(Clone, Copy, Debug)]
pub struct Lanes {
    pub(super) interactive: usize,
    pub(super) delegated: usize,
    pub(super) background: usize,
    /// How long a running agent goes between renewing its claim.
    pub(super) heartbeat_ms: i64,
}

impl Lanes {
    pub(super) fn server() -> Self {
        Self {
            interactive: INTERACTIVE_CAPACITY,
            delegated: SUBAGENT_CAPACITY,
            background: AGENT_CAPACITY,
            heartbeat_ms: AGENT_HEARTBEAT_MS,
        }
    }

    pub(super) fn interactive_only() -> Self {
        Self {
            interactive: INTERACTIVE_CAPACITY,
            delegated: SUBAGENT_CAPACITY,
            background: 0,
            heartbeat_ms: AGENT_HEARTBEAT_MS,
        }
    }

    /// A test's runtime renews claims this often, so a test of expiry need
    /// not wait a real heartbeat.
    #[cfg(test)]
    pub(super) fn with_heartbeat_ms(mut self, heartbeat_ms: i64) -> Self {
        self.heartbeat_ms = heartbeat_ms;
        self
    }

    /// A test's runtime runs this many delegated turns at a time, as
    /// `ANSI_SUBAGENT_SLOTS` would set it.
    #[cfg(test)]
    pub(super) fn with_delegated_slots(mut self, delegated: usize) -> Self {
        self.delegated = delegated;
        self
    }

    pub(super) fn configured(mut self) -> Result<Self, RuntimeError> {
        for (name, capacity) in [
            ("ANSI_INTERACTIVE_SLOTS", &mut self.interactive),
            ("ANSI_SUBAGENT_SLOTS", &mut self.delegated),
        ] {
            match std::env::var(name) {
                Ok(value) => *capacity = parse_slot_count(name, &value)?,
                Err(std::env::VarError::NotPresent) => {}
                Err(std::env::VarError::NotUnicode(_value)) => {
                    return Err(RuntimeError::new(format!(
                        "{name} must be a positive integer"
                    )));
                }
            }
        }
        Ok(self)
    }

    pub(super) fn capacity(self) -> usize {
        self.interactive
            .saturating_add(self.delegated)
            .saturating_add(self.background)
    }
}

pub(super) fn parse_slot_count(name: &str, value: &str) -> Result<usize, RuntimeError> {
    match value.parse::<usize>() {
        Ok(value) if value > 0 => Ok(value),
        Ok(_) | Err(_) => Err(RuntimeError::new(format!(
            "{name} must be a positive integer"
        ))),
    }
}

pub(super) struct ActiveAgent {
    pub(super) claim: QueueClaim,
    pub(super) cancellation: CancellationToken,
    pub(super) heartbeat_at_ms: i64,
    pub(super) thread: thread::JoinHandle<()>,
    pub(super) lane: QueueLane,
    pub(super) session: String,
    pub(super) run: String,
    pub(super) lease_failure: Option<String>,
}

/// What the actor thread starts with: its store, the project it serves, its
/// mailbox, the signals it raises for readers, and what runs its lanes.
pub(super) struct ActorConfig {
    pub(super) dispatch: Dispatch,
    pub(super) project: ServedProject,
    pub(super) receiver: mpsc::Receiver<RuntimeCommand>,
    pub(super) sender: mpsc::Sender<RuntimeCommand>,
    pub(super) wake: RuntimeWake,
    pub(super) progress: ProgressSink,
    pub(super) agent_runner: Option<Arc<AgentRunner>>,
    pub(super) lanes: Lanes,
    pub(super) plugins: Arc<LazyPluginService>,
    pub(super) health: watch::Sender<RuntimeHealth>,
}

struct Maintenance {
    health: watch::Sender<RuntimeHealth>,
    retry_at: Option<Instant>,
    retry_delay_ms: u64,
}

impl Maintenance {
    fn failed(&mut self, error: &RuntimeError) {
        self.retry_delay_ms = self.retry_delay_ms.saturating_mul(2).clamp(1_000, 30_000);
        self.retry_at = Some(monotonic_now() + Duration::from_millis(self.retry_delay_ms));
        let error = error.to_string();
        if self.health.borrow().error.as_ref() != Some(&error) {
            let _written = writeln!(
                std::io::stderr(),
                "ansi: runtime degraded: {error}; retrying maintenance in {} ms",
                self.retry_delay_ms,
            );
        }
        self.health.send_replace(RuntimeHealth {
            error: Some(error),
            retry_delay_ms: Some(self.retry_delay_ms),
        });
    }

    fn recovered(&mut self) {
        if self.retry_at.take().is_some() {
            self.retry_delay_ms = 0;
            self.health.send_replace(RuntimeHealth::default());
            let _written = writeln!(std::io::stderr(), "ansi: runtime maintenance recovered");
        }
    }

    fn ready(&self) -> bool {
        match self.retry_at {
            Some(deadline) => monotonic_now() >= deadline,
            None => true,
        }
    }

    fn pending_error(&self) -> String {
        self.health.borrow().error.clone().unwrap_or_default()
    }
}

pub(super) fn run_actor(config: ActorConfig) {
    let ActorConfig {
        mut dispatch,
        project,
        receiver,
        sender,
        wake,
        progress,
        agent_runner,
        lanes,
        plugins,
        health,
    } = config;
    let mut state = ActorState {
        project,
        active_agents: BTreeMap::new(),
        pending_completions: Vec::new(),
        mail: ansi_dispatch::MailScan::default(),
        steer_inboxes: BTreeMap::new(),
        lanes,
        index: std::cell::RefCell::default(),
        stopping: None,
        plugins,
    };
    let mut maintenance = Maintenance {
        health,
        retry_at: None,
        retry_delay_ms: 0,
    };
    let mut shutdown_error = None;
    match refresh_actor_state(&mut dispatch, &mut state, &sender, agent_runner.as_ref()) {
        Ok(true) => {
            wake.signal();
        }
        Ok(false) => {}
        Err(error) => {
            maintenance.failed(&error.context("refresh runtime work"));
            wake.signal();
        }
    }
    loop {
        let received = match maintenance.retry_at {
            Some(deadline) => receive_for(
                &receiver,
                deadline.saturating_duration_since(monotonic_now()),
            ),
            None => match next_actor_deadline(&dispatch, &state) {
                Ok(Some(deadline)) => receive_until(&receiver, deadline),
                Ok(None) => match receiver.recv() {
                    Ok(command) => Received::Command(command),
                    Err(_closed) => Received::Closed,
                },
                Err(error) => {
                    maintenance.failed(&error.context("read maintenance deadline"));
                    continue;
                }
            },
        };
        if let Received::Closed = received {
            return;
        }
        let mut batch = Batch::default();
        let mut maintain = maintenance.ready();
        if maintain {
            match renew_due_agents(&mut dispatch, &mut state) {
                Ok(changed) => batch.wake = changed,
                Err(error) => {
                    maintenance.failed(&error.context("renew agent leases"));
                    batch.wake = true;
                    maintain = false;
                }
            }
        }
        let commands = match received {
            Received::Command(command) => {
                let mut commands = vec![command];
                while commands.len() < ACTOR_BATCH {
                    let Ok(command) = receiver.try_recv() else {
                        break;
                    };
                    commands.push(command);
                }
                commands
            }
            Received::Deadline => {
                batch.refresh = true;
                Vec::new()
            }
            Received::Closed => unreachable!("closed receiver returned above"),
        };
        let mut commands = commands.into_iter();
        loop {
            if maintain
                && let Err(error) = finish_pending_agents(&mut dispatch, &mut state, &mut batch)
            {
                maintenance.failed(&error);
                batch.wake = true;
                maintain = false;
            }
            let Some(command) = commands.next() else {
                break;
            };
            handle_command(
                command,
                &mut dispatch,
                &mut state,
                &sender,
                &wake,
                &progress,
                &mut batch,
            );
        }
        let refreshed = if maintain {
            match refresh_due_work(
                &mut dispatch,
                &mut state,
                &sender,
                agent_runner.as_ref(),
                batch.refresh || maintenance.retry_at.is_some(),
            ) {
                Ok(changed) => {
                    if shutdown_error.is_none() {
                        maintenance.recovered();
                    }
                    Ok(changed)
                }
                Err(error) => {
                    maintenance.failed(&error);
                    batch.wake = true;
                    Err(error.to_string())
                }
            }
        } else {
            Err(maintenance.pending_error())
        };
        if refreshed == Ok(true) {
            batch.wake = true;
        }
        // Wake before replying, so a caller that has its reply already sees
        // the change it caused.
        if batch.wake {
            wake.signal();
        }
        for deferred in batch.deferred {
            deferred(&refreshed);
        }
        if state.stopping.is_some() {
            for (claim, _execution, _retry_policy) in std::mem::take(&mut state.pending_completions)
            {
                if let Some(active) = state.active_agents.remove(claim.token().as_str()) {
                    let _joined = active.thread.join();
                    state.steer_inboxes.remove(&active.session);
                    let outcome = match active.lease_failure {
                        Some(_reason) => "cancellation",
                        None => "completion",
                    };
                    shutdown_error = Some(format!(
                        "stopped with an unpersisted {outcome} for session {} (queue item {}): {}",
                        active.session,
                        claim.queue_item_id(),
                        maintenance.pending_error(),
                    ));
                }
            }
        }
        if state.stopping.is_some() && state.active_agents.is_empty() {
            if let Some(reply) = state.stopping.take() {
                let result = match shutdown_error {
                    Some(error) => {
                        let _written = writeln!(std::io::stderr(), "ansi: {error}");
                        maintenance.health.send_replace(RuntimeHealth {
                            error: Some(error.clone()),
                            retry_delay_ms: None,
                        });
                        Err(RuntimeError::new(error))
                    }
                    None => Ok(()),
                };
                let _sent = reply.send(result);
            }
            return;
        }
    }
}

fn refresh_due_work(
    dispatch: &mut Dispatch,
    state: &mut ActorState,
    sender: &mpsc::Sender<RuntimeCommand>,
    agent_runner: Option<&Arc<AgentRunner>>,
    mut refresh: bool,
) -> Result<bool, RuntimeError> {
    let now_ms = current_time_ms().map_err(|error| error.context("read maintenance clock"))?;
    let mut changed = false;
    if now_ms >= state.project.next_schedule_tick_ms {
        changed = tick_schedules(dispatch, state, now_ms)
            .map_err(|error| error.context("publish scheduled work"))?
            > 0;
        refresh = true;
    }
    if refresh {
        changed |= refresh_actor_state(dispatch, state, sender, agent_runner)
            .map_err(|error| error.context("refresh runtime work"))?;
        next_actor_deadline(dispatch, state)
            .map_err(|error| error.context("read maintenance deadline"))?;
    }
    Ok(changed)
}

#[allow(clippy::large_enum_variant)]
pub(super) enum Received {
    Command(RuntimeCommand),
    Deadline,
    Closed,
}

pub(super) fn receive_until(
    receiver: &mpsc::Receiver<RuntimeCommand>,
    deadline_ms: i64,
) -> Received {
    let Ok(now_ms) = current_time_ms() else {
        return Received::Deadline;
    };
    let remaining_ms = deadline_ms.saturating_sub(now_ms).max(0);
    receive_for(receiver, Duration::from_millis(remaining_ms as u64))
}

fn receive_for(receiver: &mpsc::Receiver<RuntimeCommand>, timeout: Duration) -> Received {
    #[cfg(test)]
    if tests::clock::current().is_some() && !timeout.is_zero() {
        return receiver.recv().map_or(Received::Closed, Received::Command);
    }
    match receiver.recv_timeout(timeout) {
        Ok(command) => Received::Command(command),
        Err(mpsc::RecvTimeoutError::Timeout) => Received::Deadline,
        Err(mpsc::RecvTimeoutError::Disconnected) => Received::Closed,
    }
}

pub(super) fn next_actor_deadline(
    dispatch: &Dispatch,
    state: &ActorState,
) -> Result<Option<i64>, RuntimeError> {
    let now_ms = current_time_ms()?;
    if dispatch.has_due_maintenance(now_ms)? {
        return Ok(Some(now_ms));
    }
    let durable = dispatch.next_deadline_ms(now_ms)?;
    let agent_heartbeat = state
        .active_agents
        .values()
        .map(|active| active.heartbeat_at_ms)
        .min();
    Ok([
        durable,
        agent_heartbeat,
        Some(state.project.next_schedule_tick_ms),
    ]
    .into_iter()
    .flatten()
    .min())
}

#[cfg(test)]
mod maintenance_tests {
    use super::*;

    #[test]
    fn retry_delay_is_capped_and_resets_after_recovery() {
        let (health, snapshot) = watch::channel(RuntimeHealth::default());
        let mut maintenance = Maintenance {
            health,
            retry_at: None,
            retry_delay_ms: 0,
        };
        for delay in [1_000, 2_000, 4_000, 8_000, 16_000, 30_000, 30_000] {
            maintenance.failed(&RuntimeError::new("database unavailable"));
            assert_eq!(snapshot.borrow().retry_delay_ms, Some(delay));
            assert!(!maintenance.ready());
        }
        maintenance.recovered();
        assert_eq!(*snapshot.borrow(), RuntimeHealth::default());
        assert!(maintenance.ready());
        maintenance.failed(&RuntimeError::new("another failure"));
        assert_eq!(snapshot.borrow().retry_delay_ms, Some(1_000));
    }
}
