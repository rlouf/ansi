//! The runtime actor: its mailbox, its state, and the loop that drains the
//! one and refreshes the other. What each command does is in `commands`;
//! what enters from outside is in `ingress`; the refresh pass that claims,
//! renews, commits, and reports is in `refresh`.

use super::*;

mod commands;
mod ingress;
mod refresh;
use commands::{ACTOR_BATCH, Batch, handle_command};
pub(super) use ingress::*;
pub(super) use refresh::*;

#[allow(clippy::large_enum_variant)]
pub(super) enum RuntimeCommand {
    #[cfg(test)]
    ExecutorOpen {
        session: String,
        run: String,
        cwd: PathBuf,
        reply: mpsc::Sender<Result<ExecutorLease, RuntimeError>>,
    },
    SessionControl {
        params: Map<String, Value>,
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
    TickSchedules {
        now_ms: i64,
        reply: mpsc::Sender<Result<usize, RuntimeError>>,
    },
    #[cfg(test)]
    WebhookAddr {
        reply: mpsc::Sender<Result<Option<std::net::SocketAddr>, RuntimeError>>,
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
    RecordDelivery {
        transition: DeliveryTransition,
        reply: mpsc::Sender<Result<(), RuntimeError>>,
    },
    AgentFinished {
        claim: QueueClaim,
        execution: AgentExecution,
        retry_policy: RetryPolicy,
    },
    EgressFinished {
        claim: EgressDeliveryClaim,
        effect: Effect,
        execution: EgressExecution,
        retry_policy: RetryPolicy,
    },
    Query {
        query: Box<dyn FnOnce(&mut Dispatch) + Send>,
    },
    Mutate {
        mutation: Box<dyn FnOnce(&mut Dispatch) + Send>,
    },
    CancelActiveRun {
        queue_item_id: QueueItemId,
        reply: mpsc::Sender<bool>,
    },
}

/// Everything the actor owns between commands. What changes together is
/// grouped: the served project with what is compiled from it, and the
/// egress lane with its services.
pub(super) struct ActorState {
    pub(super) project: ServedProject,
    pub(super) egress: EgressLane,
    pub(super) active_agents: BTreeMap<String, ActiveAgent>,
    pub(super) lanes: Lanes,
    pub(super) plugins: Arc<LazyPluginService>,
    pub(super) executors: BTreeMap<String, ExecutorLease>,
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
    pub(super) children: BTreeMap<String, crate::host::runtime_services::Delegation>,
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
                    if let Some(child) = crate::host::runtime_services::delegation_of(&event)? {
                        self.children
                            .entry(child.session_id.clone())
                            .or_insert(child);
                    }
                }
                crate::host::event_types::JOB_RESULT => {
                    if let Some(queue) = event.payload.get("queue_item_id").and_then(Value::as_str)
                    {
                        self.results
                            .insert(queue.to_owned(), Value::Object(event.payload));
                    }
                }
                crate::host::event_types::JOB_JOINED => {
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
    ) -> Result<Vec<crate::host::runtime_services::Delegation>, RuntimeError> {
        let mut index = self.index.borrow_mut();
        index.refresh(dispatch)?;
        Ok(index.children.values().cloned().collect())
    }
}

#[derive(Clone, Debug)]
pub(super) struct ExecutorLease {
    pub(super) token: String,
    pub(super) session: String,
    pub(super) run: String,
    pub(super) cwd: PathBuf,
    pub(super) revision: String,
    pub(super) agent: String,
    pub(super) cancellation: CancellationToken,
    pub(super) waiting: Arc<std::sync::atomic::AtomicBool>,
    pub(super) source_active: Arc<std::sync::atomic::AtomicBool>,
    pub(super) waiters: std::collections::BTreeSet<String>,
    pub(super) parent_cursor: u64,
    pub(super) brief: Vec<Value>,
    pub(super) strict_filter: bool,
}

/// What a reader may know about an executor lease without asking the actor:
/// who holds it and whether it was cancelled. The live handles stay with
/// the actor.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ExecutorView {
    /// The lease token an executor-attached client presents.
    pub token: String,
    /// The session whose turn the executor serves.
    pub session: String,
    /// The run the executor belongs to.
    pub run: String,
    /// Whether the lease has been cancelled.
    pub cancelled: bool,
}

/// The actor's executor leases as readers see them, published after every
/// batch so a read never enters the mailbox to learn them.
pub type ExecutorViews = Arc<BTreeMap<String, ExecutorView>>;

pub(super) fn executor_views(state: &ActorState) -> BTreeMap<String, ExecutorView> {
    state
        .executors
        .values()
        .map(|lease| {
            (
                lease.token.clone(),
                ExecutorView {
                    token: lease.token.clone(),
                    session: lease.session.clone(),
                    run: lease.run.clone(),
                    cancelled: ansi_agent::AbortSignal::reason(&lease.cancellation).is_some(),
                },
            )
        })
        .collect()
}

fn publish_executor_views(state: &ActorState, views: &watch::Sender<ExecutorViews>) {
    let current = executor_views(state);
    if *views.borrow().as_ref() != current {
        views.send_replace(Arc::new(current));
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
    pub(super) paused: bool,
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
    pub(super) views: watch::Sender<ExecutorViews>,
    pub(super) agent_runner: Option<Arc<AgentRunner>>,
    pub(super) egress: Option<EgressServices>,
    pub(super) lanes: Lanes,
    pub(super) plugins: Arc<LazyPluginService>,
}

pub(super) fn run_actor(config: ActorConfig) {
    let ActorConfig {
        mut dispatch,
        project,
        receiver,
        sender,
        wake,
        progress,
        views,
        agent_runner,
        egress,
        lanes,
        plugins,
    } = config;
    let mut state = ActorState {
        project,
        egress: EgressLane {
            services: egress,
            active: BTreeMap::new(),
        },
        active_agents: BTreeMap::new(),
        lanes,
        executors: BTreeMap::new(),
        index: std::cell::RefCell::default(),
        stopping: None,
        plugins,
    };
    if refresh_actor_state(&mut dispatch, &mut state, &sender, agent_runner.as_ref())
        .unwrap_or(false)
    {
        wake.signal();
    }
    publish_executor_views(&state, &views);
    loop {
        let deadline = next_actor_deadline(&dispatch, &state).ok().flatten();
        let received = match deadline {
            Some(deadline) => receive_until(&receiver, deadline),
            None => receiver
                .recv()
                .map(Received::Command)
                .unwrap_or(Received::Closed),
        };
        let _renewed = renew_due_agents(&mut dispatch, &mut state).and_then(|agents| {
            renew_due_egress(&mut dispatch, &mut state).map(|egress| agents || egress)
        });
        let mut batch = Batch::default();
        match received {
            Received::Command(command) => {
                let mut commands = vec![command];
                while commands.len() < ACTOR_BATCH {
                    let Ok(command) = receiver.try_recv() else {
                        break;
                    };
                    commands.push(command);
                }
                for command in commands {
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
            }
            Received::Deadline => {
                let scheduled = current_time_ms()
                    .ok()
                    .filter(|now_ms| *now_ms >= state.project.next_schedule_tick_ms)
                    .map(|now_ms| tick_schedules(&mut dispatch, &mut state, now_ms))
                    .transpose()
                    .map(|count| count.unwrap_or(0) > 0)
                    .unwrap_or(false);
                let renewed = renew_due_agents(&mut dispatch, &mut state)
                    .and_then(|renewed_agents| {
                        let renewed_egress = renew_due_egress(&mut dispatch, &mut state)?;
                        Ok(renewed_agents || renewed_egress)
                    })
                    .unwrap_or(false);
                batch.refresh = true;
                batch.wake |= scheduled || renewed;
            }
            Received::Closed => {
                if let Some(services) = state.egress.services.take() {
                    services.shutdown();
                }
                return;
            }
        }
        let refreshed = if batch.refresh {
            refresh_actor_state(&mut dispatch, &mut state, &sender, agent_runner.as_ref())
                .map_err(|error| error.to_string())
        } else {
            Ok(false)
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
        publish_executor_views(&state, &views);
        if state.stopping.is_some()
            && state.active_agents.is_empty()
            && state.egress.active.is_empty()
            && state.executors.is_empty()
        {
            if let Some(services) = state.egress.services.take() {
                services.shutdown();
            }
            if let Some(reply) = state.stopping.take() {
                let _sent = reply.send(Ok(()));
            }
            return;
        }
    }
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
    match receiver.recv_timeout(Duration::from_millis(remaining_ms as u64)) {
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
    let egress = dispatch.next_egress_deadline_ms(now_ms)?;
    let agent_heartbeat = state
        .active_agents
        .values()
        .map(|active| active.heartbeat_at_ms)
        .min();
    let egress_heartbeat = state
        .egress
        .active
        .values()
        .map(|active| active.heartbeat_at_ms)
        .min();
    Ok([
        durable,
        egress,
        agent_heartbeat,
        egress_heartbeat,
        Some(state.project.next_schedule_tick_ms),
    ]
    .into_iter()
    .flatten()
    .min())
}
