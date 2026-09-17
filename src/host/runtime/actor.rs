//! The runtime actor: its mailbox, its state, and the refresh that claims
//! work, renews leases, and commits finished executions.

use super::*;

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

pub(super) struct ActorState {
    pub(super) revision: ProjectRevision,
    pub(super) routes: Vec<Route>,
    pub(super) scheduler: Scheduler,
    pub(super) next_schedule_tick_ms: i64,
    pub(super) archive: ProjectRevisionStore,
    pub(super) active_agents: BTreeMap<String, ActiveAgent>,
    pub(super) active_egress: BTreeMap<String, ActiveEgress>,
    pub(super) egress: Option<EgressServices>,
    pub(super) lanes: Lanes,
    pub(super) plugins: Arc<LazyPluginService>,
    pub(super) executors: BTreeMap<String, ExecutorLease>,
    /// Child facts folded from the journal once, then advanced by cursor.
    pub(super) index: std::cell::RefCell<JournalIndex>,
    pub(super) stopping: Option<mpsc::Sender<Result<(), RuntimeError>>>,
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
                "session.message.requested" => {
                    if let Some(child) = crate::host::runtime_services::delegation_of(&event)? {
                        self.children
                            .entry(child.session_id.clone())
                            .or_insert(child);
                    }
                }
                "ansi.job.result" => {
                    if let Some(queue) = event.payload.get("queue_item_id").and_then(Value::as_str)
                    {
                        self.results
                            .insert(queue.to_owned(), Value::Object(event.payload));
                    }
                }
                "ansi.job.joined" => {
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

#[allow(clippy::too_many_arguments)]
pub(super) fn run_actor(
    mut dispatch: Dispatch,
    revision: ProjectRevision,
    routes: Vec<Route>,
    scheduler: Scheduler,
    archive: ProjectRevisionStore,
    receiver: mpsc::Receiver<RuntimeCommand>,
    sender: mpsc::Sender<RuntimeCommand>,
    wake: RuntimeWake,
    progress: ProgressSink,
    views: watch::Sender<ExecutorViews>,
    agent_runner: Option<Arc<AgentRunner>>,
    egress: Option<EgressServices>,
    lanes: Lanes,
    plugins: Arc<LazyPluginService>,
) {
    let now_ms = current_time_ms().unwrap_or(0);
    let mut state = ActorState {
        revision,
        routes,
        scheduler,
        next_schedule_tick_ms: now_ms,
        archive,
        active_agents: BTreeMap::new(),
        active_egress: BTreeMap::new(),
        egress,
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
                        &wake,
                        &progress,
                        &mut batch,
                    );
                }
            }
            Received::Deadline => {
                let scheduled = current_time_ms()
                    .ok()
                    .filter(|now_ms| *now_ms >= state.next_schedule_tick_ms)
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
            Received::Closed => return,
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
        for deferred in batch.deferred {
            deferred(&refreshed);
        }
        if batch.wake {
            wake.signal();
        }
        publish_executor_views(&state, &views);
        if state.stopping.is_some()
            && state.active_agents.is_empty()
            && state.active_egress.is_empty()
            && state.executors.is_empty()
        {
            if let Some(reply) = state.stopping.take() {
                let _sent = reply.send(Ok(()));
            }
            return;
        }
    }
}

/// How many queued commands one actor iteration handles before it refreshes.
const ACTOR_BATCH: usize = 64;

/// A reply held back until the batch's refresh has run, so a caller that
/// changed durable state sees that change acted on when its reply arrives.
type Deferred = Box<dyn FnOnce(&Result<bool, String>)>;

/// What one drained mailbox asks of the actor once its commands are handled.
///
/// Sixteen children reporting at once used to cost sixteen refresh passes
/// and sixteen wake signals; a batch costs one of each.
#[derive(Default)]
struct Batch {
    refresh: bool,
    wake: bool,
    deferred: Vec<Deferred>,
}

fn refresh_failure(error: &str) -> RuntimeError {
    RuntimeError::new(error.to_owned())
}

fn handle_command(
    command: RuntimeCommand,
    dispatch: &mut Dispatch,
    state: &mut ActorState,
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
            batch.refresh = true;
            batch.wake = true;
            batch.deferred.push(Box::new(move |_refreshed| {
                let _sent = reply.send(result);
            }));
        }
        RuntimeCommand::ServeProject { reply } => {
            let prepared = built_in_egress_services(&state.revision).map(|egress| {
                state.egress = Some(egress);
                state.lanes.background = AGENT_CAPACITY;
            });
            batch.refresh = true;
            batch.wake = true;
            batch.deferred.push(Box::new(move |refreshed| {
                let result = prepared.and_then(|()| {
                    refreshed
                        .as_ref()
                        .map(|_changed| ())
                        .map_err(|error| refresh_failure(error))
                });
                let _sent = reply.send(result);
            }));
        }
        RuntimeCommand::Ingest { draft, reply } => {
            let result = ingest_and_route(dispatch, &state.routes, draft);
            if result.is_ok() {
                batch.refresh = true;
                batch.wake = true;
            }
            batch.deferred.push(Box::new(move |_refreshed| {
                let _sent = reply.send(result);
            }));
        }
        RuntimeCommand::Reload { revision, reply } => {
            let result = reload_actor(state, revision);
            if result.is_ok() {
                batch.refresh = true;
                batch.wake = true;
            }
            batch.deferred.push(Box::new(move |refreshed| {
                let result = result.and_then(|()| {
                    refreshed
                        .as_ref()
                        .map(|_changed| ())
                        .map_err(|error| refresh_failure(error))
                });
                let _sent = reply.send(result);
            }));
        }
        RuntimeCommand::Status { reply } => {
            let _sent = reply.send(status(dispatch, wake, state));
        }
        RuntimeCommand::TickSchedules { now_ms, reply } => {
            let result = tick_schedules(dispatch, state, now_ms);
            if result.is_ok() {
                batch.refresh = true;
                batch.wake = true;
            }
            batch.deferred.push(Box::new(move |refreshed| {
                let result = result.and_then(|count| {
                    refreshed
                        .as_ref()
                        .map(|_changed| count)
                        .map_err(|error| refresh_failure(error))
                });
                let _sent = reply.send(result);
            }));
        }
        RuntimeCommand::Shutdown { reply } => {
            state.stopping = Some(reply);
            for active in state.active_agents.values() {
                let _cancelled = active
                    .cancellation
                    .cancel(ansi_agent::AbortReason::Cancelled);
            }
            for active in state.active_egress.values() {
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
            let key = claim.token().as_str().to_owned();
            let Some(active) = state.active_agents.remove(&key) else {
                return;
            };
            let _joined = active.thread.join();
            let changed =
                commit_agent_execution(dispatch, &state.routes, &claim, execution, retry_policy)
                    .or_else(|error| {
                        fail_claimed_agent(dispatch, &claim, retry_policy, error.to_string())
                    })
                    .unwrap_or(false);
            batch.refresh = true;
            batch.wake |= changed;
        }
        RuntimeCommand::Query { query } => {
            query(dispatch);
        }
        RuntimeCommand::Mutate { mutation } => {
            mutation(dispatch);
            batch.refresh = true;
            batch.wake = true;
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
        } => {
            let key = claim.token().as_str().to_owned();
            let Some(active) = state.active_egress.remove(&key) else {
                return;
            };
            let _joined = active.thread.join();
            let changed =
                commit_egress_execution(dispatch, &claim, &effect, execution, retry_policy)
                    .unwrap_or(false);
            batch.refresh = true;
            batch.wake |= changed;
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
        .active_egress
        .values()
        .map(|active| active.heartbeat_at_ms)
        .min();
    Ok([
        durable,
        egress,
        agent_heartbeat,
        egress_heartbeat,
        Some(state.next_schedule_tick_ms),
    ]
    .into_iter()
    .flatten()
    .min())
}

pub(super) fn reload_actor(
    state: &mut ActorState,
    revision: ProjectRevision,
) -> Result<(), RuntimeError> {
    let routes = revision.routes()?;
    let scheduler = Scheduler::from_agents(revision.agents())?;
    state.archive.record(&revision)?;
    if let Some(egress) = state.egress.as_mut() {
        egress.targets = egress_targets(&revision)?;
    }
    state.revision = revision;
    state.routes = routes;
    state.scheduler = scheduler;
    state.next_schedule_tick_ms = current_time_ms()?;
    Ok(())
}

pub(super) fn tick_schedules(
    dispatch: &mut Dispatch,
    state: &mut ActorState,
    now_ms: i64,
) -> Result<usize, RuntimeError> {
    state.next_schedule_tick_ms = now_ms.saturating_add(SCHEDULE_TICK_INTERVAL_MS);
    if state.lanes.background == 0 {
        return Ok(0);
    }
    let mut ids = UuidIdSource::new("scheduler");
    let requested = state.scheduler.tick(dispatch, now_ms, &mut ids)?;
    route_unrouted(dispatch, &state.routes)?;
    Ok(requested.len())
}

pub(super) fn ingest_and_route(
    dispatch: &mut Dispatch,
    routes: &[Route],
    draft: DraftEvent,
) -> Result<IngressResult, RuntimeError> {
    let event = Event::from_draft(&next_event_id("evt"), current_time_ms()?, draft);
    let outcome = if event.event_type == timeline::SHELL_COMMAND_EVENT {
        crate::host::append_session_event(dispatch, event)
    } else {
        dispatch.ingest_event(event)
    }?;
    let _routed = route_unrouted(dispatch, routes)?;
    let route_count = dispatch
        .list_queue_items()?
        .into_iter()
        .filter(|item| item.event_id() == outcome.event.id && !item.target_agent().is_empty())
        .count();
    Ok(IngressResult {
        event_id: outcome.event.id,
        inserted: outcome.inserted,
        route_count,
    })
}

pub(super) fn record_agent_draft(
    dispatch: &mut Dispatch,
    event_id: &str,
    draft: DraftEvent,
) -> Result<String, String> {
    let timestamp_ms = current_time_ms().map_err(|error| error.to_string())?;
    let event = Event::from_draft(event_id, timestamp_ms, draft);
    let outcome =
        crate::host::append_session_event(dispatch, event).map_err(|error| error.to_string())?;
    Ok(outcome.event.id)
}

pub(super) fn record_agent_trace(
    dispatch: &mut Dispatch,
    trace: &ansi_agent::TraceBatch,
) -> Result<(), String> {
    let objects = trace
        .objects
        .iter()
        .map(|value| (value.id.as_str(), &value.object))
        .collect::<Vec<_>>();
    let derivations = trace
        .derivations
        .iter()
        .map(|value| (value.id.as_str(), &value.derivation))
        .collect::<Vec<_>>();
    dispatch
        .persist_trace(&objects, &derivations)
        .map_err(|error| error.to_string())
}

pub(super) fn refresh_actor_state(
    dispatch: &mut Dispatch,
    state: &mut ActorState,
    sender: &mpsc::Sender<RuntimeCommand>,
    agent_runner: Option<&Arc<AgentRunner>>,
) -> Result<bool, RuntimeError> {
    let renewed_agents = renew_due_agents(dispatch, state)?;
    let renewed_egress = renew_due_egress(dispatch, state)?;
    let joined = record_child_results(dispatch, state)?;
    if state.stopping.is_some() {
        return Ok(joined || renewed_agents || renewed_egress);
    }
    let advanced = advance_actor_state(dispatch, &state.routes)?;
    let planned = plan_pending_egress(dispatch, state)?;
    let claimed_agents = fill_agent_lane(dispatch, state, sender, agent_runner)?;
    let claimed_egress = fill_egress_lane(dispatch, state, sender)?;
    Ok(joined
        || renewed_agents
        || renewed_egress
        || advanced
        || planned
        || claimed_agents
        || claimed_egress)
}

pub(super) fn advance_actor_state(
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

pub(super) fn fill_agent_lane(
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
                    .map_err(|release| RuntimeError::new(release.to_string()))?;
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

pub(super) fn active_in_lane(state: &ActorState, lane: QueueLane) -> usize {
    let mut count = 0;
    for active in state.active_agents.values() {
        if active.lane == lane && !active.paused {
            count += 1;
        }
    }
    count
}

pub(super) fn build_agent_task(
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
    let revision = if revision_id == state.revision.revision_id() {
        state.revision.clone()
    } else {
        state.archive.load(revision_id)?.ok_or_else(|| {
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
    let invocation =
        InvocationContext::from_value(if event.event_type == "session.message.requested" {
            event.payload.get("context")
        } else {
            None
        })
        .map_err(RuntimeError::new)?
        .unwrap_or_else(|| InvocationContext::Standalone {
            cwd: agent_base_directory(&agent, revision.project_root()),
        });
    Ok(AgentTask {
        queue_item_id: claim.queue_item_id().as_str().to_owned(),
        project_root: revision.project_root().to_path_buf(),
        invocation,
        timeline,
        agent,
        event,
        session_id,
        run_id,
        retry_policy,
        event_sink: None,
        plugins: None,
    })
}

pub(super) fn commit_agent_execution(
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
            fail_claimed_agent_with_code(dispatch, claim, retry_policy, error.detail, error.code)
        }
    }
}

pub(super) fn fail_claimed_agent(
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

pub(super) fn fail_claimed_agent_with_code(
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

pub(super) fn retry_policy_for_agent(agent_id: &str, revision: &ProjectRevision) -> RetryPolicy {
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

pub(super) fn renew_due_agents(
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

pub(super) fn route_unrouted(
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

pub(super) fn status(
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
        active_egress: state.active_egress.len(),
        egress_capacity: EGRESS_CAPACITY,
        pending_egress,
        active_waits,
        pending_publications,
        next_deadline_ms: dispatch.next_deadline_ms(now_ms)?,
    })
}
