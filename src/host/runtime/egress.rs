//! Plans and delivers durable connector effects for the runtime actor.

use super::{
    ActorState, Arc, AssertUnwindSafe, BTreeMap, CancellationToken, ClaimToken, Dispatch, Effect,
    EffectDeliverySemantics, EgressDeliveryClaim, Event, EventFilter, Map, PathBuf,
    ProjectRevision, ProjectRevisionStore, RetryPolicy, RuntimeCommand, RuntimeError,
    RuntimeEventIdentity, Value, current_time_ms, effect_key, mpsc, next_event_id, panic,
    runtime_identity, thread,
};

const EGRESS_WORKER_NAME: &str = "native-egress";
const EGRESS_HEARTBEAT_MS: i64 = 15_000;
const EGRESS_LEASE_MS: u64 = 60_000;
pub(super) const EGRESS_CAPACITY: usize = 4;
/// Describes one connector operation for the internal egress lane.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct EgressTarget {
    connector_id: String,
    operation: String,
    semantics: EffectDeliverySemantics,
}

#[allow(dead_code)]
impl EgressTarget {
    pub(super) fn new(
        connector_id: impl Into<String>,
        operation: impl Into<String>,
        semantics: EffectDeliverySemantics,
    ) -> Result<Self, RuntimeError> {
        let connector_id = connector_id.into();
        let operation = operation.into();
        if connector_id.is_empty() || operation.is_empty() {
            return Err(RuntimeError::new(
                "connector egress fields must be non-empty",
            ));
        }
        Ok(Self {
            connector_id,
            operation,
            semantics,
        })
    }

    fn connector_id(&self) -> &str {
        &self.connector_id
    }

    fn operation(&self) -> &str {
        &self.operation
    }

    fn semantics(&self) -> EffectDeliverySemantics {
        self.semantics
    }
}

/// Carries one claimed connector delivery outside the Dispatch actor.
#[derive(Clone, Debug)]
#[allow(dead_code)]
pub(super) struct EgressTask {
    /// Identifies the retry-stable external effect.
    pub(super) effect_key: String,
    /// Identifies the project revision that selected this connector.
    pub(super) project_revision_id: String,
    /// Supplies the project directory for the selected revision.
    pub(super) project_root: PathBuf,
    /// Identifies the connector child.
    pub(super) connector_id: String,
    /// Names the connector method.
    pub(super) operation: String,
    /// Carries the published event payload.
    pub(super) payload: Map<String, Value>,
    /// Carries the authored connector options.
    pub(super) options: Map<String, Value>,
    /// Carries the stable connector idempotency key.
    pub(super) idempotency_key: String,
    /// Selects the durable retry contract.
    pub(super) semantics: EffectDeliverySemantics,
}

/// Reports the terminal result of one connector call.
#[derive(Clone, Debug)]
#[allow(dead_code)]
pub(super) enum EgressExecution {
    /// Carries a connector result object.
    Completed(Map<String, Value>),
    /// Carries a retry-safe connector failure message.
    Failed(String),
}

pub(super) type EgressRunner =
    dyn Fn(EgressTask, CancellationToken) -> EgressExecution + Send + Sync + 'static;

pub(super) struct EgressServices {
    pub(super) runner: Arc<EgressRunner>,
    pub(super) targets: BTreeMap<String, EgressTarget>,
    pub(super) adapters: Option<Arc<ansi_adapter::AdapterSupervisor>>,
}

impl EgressServices {
    pub(super) fn shutdown(&self) {
        if let Some(adapters) = &self.adapters {
            adapters.shutdown();
        }
    }

    #[cfg(test)]
    pub(super) fn webhook_addr(&self) -> Option<std::net::SocketAddr> {
        self.adapters
            .as_ref()
            .and_then(|adapters| adapters.webhook_addr())
    }
}

struct RuntimeIngressSink {
    sender: mpsc::Sender<RuntimeCommand>,
}

impl ansi_adapter::IngressSink for RuntimeIngressSink {
    fn ingest(
        &self,
        draft: ansi_journal::DraftEvent,
    ) -> Result<ansi_adapter::IngressReceipt, String> {
        let (reply, receiver) = mpsc::channel();
        self.sender
            .send(RuntimeCommand::Ingest { draft, reply })
            .map_err(|_| "runtime actor stopped".to_owned())?;
        let result = receiver
            .recv()
            .map_err(|_| "runtime actor stopped during ingress".to_owned())?
            .map_err(|error| error.to_string())?;
        Ok(ansi_adapter::IngressReceipt {
            event_id: result.event_id,
            inserted: result.inserted,
        })
    }
}

fn map_delivery_semantics(semantics: ansi_manifest::DeliverySemantics) -> EffectDeliverySemantics {
    match semantics {
        ansi_manifest::DeliverySemantics::IdempotentWithKey => {
            EffectDeliverySemantics::IdempotentWithKey
        }
        ansi_manifest::DeliverySemantics::ConnectorDeduplicated => {
            EffectDeliverySemantics::ConnectorDeduplicated
        }
        ansi_manifest::DeliverySemantics::AtLeastOnce => EffectDeliverySemantics::AtLeastOnce,
        ansi_manifest::DeliverySemantics::UnsafeToRetry => EffectDeliverySemantics::UnsafeToRetry,
    }
}

fn unmap_delivery_semantics(
    semantics: EffectDeliverySemantics,
) -> ansi_manifest::DeliverySemantics {
    match semantics {
        EffectDeliverySemantics::IdempotentWithKey => {
            ansi_manifest::DeliverySemantics::IdempotentWithKey
        }
        EffectDeliverySemantics::ConnectorDeduplicated => {
            ansi_manifest::DeliverySemantics::ConnectorDeduplicated
        }
        EffectDeliverySemantics::AtLeastOnce => ansi_manifest::DeliverySemantics::AtLeastOnce,
        EffectDeliverySemantics::UnsafeToRetry => ansi_manifest::DeliverySemantics::UnsafeToRetry,
    }
}

pub(super) fn built_in_egress_services(
    revision: &ProjectRevision,
    sender: mpsc::Sender<RuntimeCommand>,
) -> Result<EgressServices, RuntimeError> {
    let config =
        crate::host::ProjectConfig::load(revision.project_root()).map_err(RuntimeError::new)?;
    if config.adapters.is_empty() && config.webhooks.is_none() {
        let runner = Arc::new(|task: EgressTask, _cancellation: CancellationToken| {
            EgressExecution::Failed(format!(
                "no adapter is installed for {:?}",
                task.connector_id
            ))
        });
        return Ok(EgressServices {
            runner,
            targets: BTreeMap::new(),
            adapters: None,
        });
    }

    let supervisor = Arc::new(ansi_adapter::AdapterSupervisor::start(
        config.adapters,
        config.webhooks,
        Arc::new(RuntimeIngressSink { sender }),
    )?);
    let mut targets = BTreeMap::new();
    for spec in supervisor.specs().values() {
        for operation in spec.operations.values() {
            let target = EgressTarget::new(
                spec.id.clone(),
                operation.name.clone(),
                map_delivery_semantics(operation.semantics),
            )?;
            targets.insert(operation.name.clone(), target);
        }
    }
    let runner_supervisor = Arc::clone(&supervisor);
    let runner: Arc<EgressRunner> = Arc::new(move |task: EgressTask, cancellation| {
        let request = ansi_adapter::DeliveryRequest {
            effect_key: task.effect_key,
            adapter_id: task.connector_id,
            operation: task.operation,
            idempotency_key: task.idempotency_key,
            payload: task.payload,
            options: task.options,
            semantics: unmap_delivery_semantics(task.semantics),
        };
        match runner_supervisor.deliver(request, || {
            ansi_agent::AbortSignal::reason(&cancellation).is_some()
        }) {
            Ok(result) => EgressExecution::Completed(result),
            Err(error) => EgressExecution::Failed(error),
        }
    });
    Ok(EgressServices {
        runner,
        targets,
        adapters: Some(supervisor),
    })
}

/// The actor's outbound deliveries: the services that carry them, absent
/// until the runtime serves its project, and the deliveries now running.
pub(super) struct EgressLane {
    pub(super) services: Option<EgressServices>,
    pub(super) active: BTreeMap<String, ActiveEgress>,
}

pub(super) struct ActiveEgress {
    pub(super) claim: EgressDeliveryClaim,
    pub(super) cancellation: CancellationToken,
    pub(super) heartbeat_at_ms: i64,
    pub(super) thread: thread::JoinHandle<()>,
}

pub(super) fn plan_pending_egress(
    dispatch: &mut Dispatch,
    state: &ActorState,
) -> Result<bool, RuntimeError> {
    let Some(services) = &state.egress.services else {
        return Ok(false);
    };
    let events = dispatch.list_events(&EventFilter::default())?;
    let mut changed = false;
    for event in events {
        let Some(agent_slug) = event.source.strip_prefix("agent:") else {
            continue;
        };
        let Some((revision_id, queue_item_id)) = published_event_origin(dispatch, &event)? else {
            continue;
        };
        let revision = if revision_id == state.project.revision.revision_id() {
            state.project.revision.clone()
        } else {
            state.project.archive.load(&revision_id)?.ok_or_else(|| {
                RuntimeError::new(format!(
                    "the egress project revision is unavailable: {revision_id}"
                ))
            })?
        };
        let Some(agent) = revision.agent(agent_slug) else {
            return Err(RuntimeError::new(format!(
                "the egress agent is absent from revision {revision_id}: {agent_slug}"
            )));
        };
        if !agent.publishes.contains(&event.event_type) {
            continue;
        }
        let Some(connector) = services.targets.get(&event.event_type) else {
            continue;
        };
        let binding = agent
            .egress
            .iter()
            .find(|binding| binding.event == event.event_type);
        let idempotency_key = match binding.and_then(|binding| binding.idempotency_key.as_deref()) {
            Some(template) => ansi_dispatch::render_event_template(template, &event)?,
            None => format!("{}:{}", connector.connector_id(), event.id),
        };
        let options = binding
            .map(|binding| binding.options.clone())
            .unwrap_or_default();
        let mut params = Map::new();
        params.insert(
            "connector_id".to_owned(),
            Value::String(connector.connector_id().to_owned()),
        );
        params.insert(
            "connector_operation".to_owned(),
            Value::String(connector.operation().to_owned()),
        );
        params.insert(
            "event_type".to_owned(),
            Value::String(event.event_type.clone()),
        );
        params.insert("payload".to_owned(), Value::Object(event.payload.clone()));
        params.insert("options".to_owned(), Value::Object(options));
        params.insert("idempotency_key".to_owned(), Value::String(idempotency_key));
        params.insert(
            "project_revision".to_owned(),
            Value::String(revision_id.clone()),
        );
        let operation = format!(
            "connector:{}:{}",
            connector.connector_id(),
            connector.operation()
        );
        let key = effect_key(&event.id, &operation, &params)?;
        let planned = planned_egress_effect(
            runtime_identity(current_time_ms()?),
            &event,
            queue_item_id.as_deref(),
            &key,
            &operation,
            connector.semantics(),
            params,
        );
        let outcome = dispatch.append_trusted_event(planned)?;
        changed |= outcome.inserted;
    }
    Ok(changed)
}

fn published_event_origin(
    dispatch: &Dispatch,
    event: &Event,
) -> Result<Option<(String, Option<String>)>, RuntimeError> {
    let chain = dispatch.causal_chain(&event.id)?;
    for ancestor in chain.into_iter().rev() {
        if ancestor.event_type != ansi_dispatch::event_types::ATTEMPT_COMPLETED {
            continue;
        }
        let Some(revision_id) = ancestor
            .payload
            .get("project_revision")
            .and_then(Value::as_str)
            .filter(|value| !value.is_empty())
        else {
            return Ok(None);
        };
        let queue_item_id = ancestor
            .payload
            .get("queue_item_id")
            .and_then(Value::as_str)
            .filter(|value| !value.is_empty())
            .map(str::to_owned);
        return Ok(Some((revision_id.to_owned(), queue_item_id)));
    }
    Ok(None)
}

fn planned_egress_effect(
    identity: RuntimeEventIdentity,
    source: &Event,
    queue_item_id: Option<&str>,
    effect_key: &str,
    operation: &str,
    semantics: EffectDeliverySemantics,
    params: Map<String, Value>,
) -> Event {
    let mut payload = Map::new();
    payload.insert(
        "effect_key".to_owned(),
        Value::String(effect_key.to_owned()),
    );
    payload.insert("operation".to_owned(), Value::String(operation.to_owned()));
    payload.insert(
        "semantics".to_owned(),
        Value::String(effect_semantics_name(semantics).to_owned()),
    );
    payload.insert("scope".to_owned(), Value::String(source.id.clone()));
    payload.insert(
        "queue_item_id".to_owned(),
        queue_item_id
            .map(|value| Value::String(value.to_owned()))
            .unwrap_or(Value::Null),
    );
    payload.insert("params".to_owned(), Value::Object(params));
    payload.insert("status".to_owned(), Value::String("planned".to_owned()));
    Event {
        id: identity.id().to_owned(),
        event_type: "runtime.effect.planned".to_owned(),
        source: "ansi".to_owned(),
        payload,
        idempotency_key: Some(format!("runtime.effect.planned:{effect_key}")),
        caused_by: Some(source.id.clone()),
        session_id: source.session_id.clone(),
        run_id: source.run_id.clone(),
        turn_id: source.turn_id.clone(),
        timestamp_ms: identity.timestamp_ms(),
        cursor: None,
    }
}

fn effect_semantics_name(semantics: EffectDeliverySemantics) -> &'static str {
    match semantics {
        EffectDeliverySemantics::IdempotentWithKey => "idempotent_with_key",
        EffectDeliverySemantics::ConnectorDeduplicated => "connector_deduplicated",
        EffectDeliverySemantics::AtLeastOnce => "at_least_once",
        EffectDeliverySemantics::UnsafeToRetry => "unsafe_to_retry",
    }
}

pub(super) fn fill_egress_lane(
    dispatch: &mut Dispatch,
    state: &mut ActorState,
    sender: &mpsc::Sender<RuntimeCommand>,
) -> Result<bool, RuntimeError> {
    let Some(services) = &state.egress.services else {
        return Ok(false);
    };
    let mut claimed = false;
    while state.egress.active.len() < EGRESS_CAPACITY {
        let now_ms = current_time_ms()?;
        let token = ClaimToken::new(next_event_id("egress_claim")).map_err(|error| {
            RuntimeError::new(format!("cannot create native egress claim: {error}"))
        })?;
        let Some((claim, _effect)) = dispatch.claim_next_egress_delivery(
            EGRESS_WORKER_NAME,
            token,
            EGRESS_LEASE_MS,
            now_ms,
        )?
        else {
            break;
        };
        claimed = true;
        let effect = match dispatch.start_claimed_egress_delivery(
            &claim,
            now_ms,
            runtime_identity(now_ms),
        ) {
            Ok(effect) => effect,
            Err(error) => return Err(RuntimeError::from(error)),
        };
        let task = match build_egress_task(&effect, &state.project.revision, &state.project.archive)
        {
            Ok(task) => task,
            Err(error) => {
                commit_egress_execution(
                    dispatch,
                    &claim,
                    &effect,
                    EgressExecution::Failed(error.to_string()),
                    RetryPolicy::default(),
                )?;
                continue;
            }
        };
        let cancellation = CancellationToken::new();
        let worker_cancellation = cancellation.clone();
        let worker_runner = Arc::clone(&services.runner);
        let worker_sender = sender.clone();
        let worker_claim = claim.clone();
        let worker_effect = effect.clone();
        let retry_policy = RetryPolicy::default();
        let thread = match thread::Builder::new()
            .name(format!("ansi-egress-{}", task.connector_id))
            .spawn(move || {
                let execution = match panic::catch_unwind(AssertUnwindSafe(|| {
                    worker_runner(task, worker_cancellation)
                })) {
                    Ok(execution) => execution,
                    Err(_panic) => EgressExecution::Failed(
                        "the native connector egress worker panicked".to_owned(),
                    ),
                };
                let _sent = worker_sender.send(RuntimeCommand::EgressFinished {
                    claim: worker_claim,
                    effect: worker_effect,
                    execution,
                    retry_policy,
                });
            }) {
            Ok(thread) => thread,
            Err(error) => {
                commit_egress_execution(
                    dispatch,
                    &claim,
                    &effect,
                    EgressExecution::Failed(format!(
                        "cannot start native connector worker: {error}"
                    )),
                    retry_policy,
                )?;
                continue;
            }
        };
        state.egress.active.insert(
            claim.token().as_str().to_owned(),
            ActiveEgress {
                claim,
                cancellation,
                heartbeat_at_ms: now_ms.saturating_add(EGRESS_HEARTBEAT_MS),
                thread,
            },
        );
    }
    Ok(claimed)
}

fn build_egress_task(
    effect: &Effect,
    active_revision: &ProjectRevision,
    archive: &ProjectRevisionStore,
) -> Result<EgressTask, RuntimeError> {
    let value = |field: &'static str| {
        effect
            .params()
            .get(field)
            .and_then(Value::as_str)
            .filter(|value| !value.is_empty())
            .map(str::to_owned)
            .ok_or_else(|| RuntimeError::new(format!("egress effect lacks {field}")))
    };
    let object = |field: &'static str| {
        effect
            .params()
            .get(field)
            .and_then(Value::as_object)
            .cloned()
            .ok_or_else(|| RuntimeError::new(format!("egress effect lacks {field}")))
    };
    let project_revision_id = value("project_revision")?;
    let revision = if project_revision_id == active_revision.revision_id() {
        active_revision.clone()
    } else {
        archive.load(&project_revision_id)?.ok_or_else(|| {
            RuntimeError::new(format!(
                "the egress project revision is unavailable: {project_revision_id}"
            ))
        })?
    };
    Ok(EgressTask {
        effect_key: effect.key().to_owned(),
        project_revision_id,
        project_root: revision.project_root().to_path_buf(),
        connector_id: value("connector_id")?,
        operation: value("connector_operation")?,
        payload: object("payload")?,
        options: object("options")?,
        idempotency_key: value("idempotency_key")?,
        semantics: effect.semantics(),
    })
}

pub(super) fn commit_egress_execution(
    dispatch: &mut Dispatch,
    claim: &EgressDeliveryClaim,
    effect: &Effect,
    execution: EgressExecution,
    retry_policy: RetryPolicy,
) -> Result<bool, RuntimeError> {
    let now_ms = current_time_ms()?;
    match execution {
        EgressExecution::Completed(result) => dispatch.complete_claimed_egress_delivery(
            claim,
            now_ms,
            runtime_identity(now_ms),
            result,
        )?,
        EgressExecution::Failed(detail) => {
            let mut result = Map::new();
            result.insert("error".to_owned(), Value::String(detail));
            if effect.semantics() == EffectDeliverySemantics::UnsafeToRetry {
                dispatch.mark_claimed_egress_delivery_ambiguous(
                    claim,
                    now_ms,
                    runtime_identity(now_ms),
                    result,
                )?;
            } else {
                let retry_at = if retry_policy.permits_retry_after(effect.delivery_attempts()) {
                    let delay = retry_policy.delay_ms(effect.delivery_attempts())?;
                    let delay = i64::try_from(delay)
                        .map_err(|_error| RuntimeError::new("egress retry delay is too large"))?;
                    Some(now_ms.checked_add(delay).ok_or_else(|| {
                        RuntimeError::new("egress retry time is outside the Unix range")
                    })?)
                } else {
                    None
                };
                dispatch.fail_claimed_egress_delivery(
                    claim,
                    now_ms,
                    runtime_identity(now_ms),
                    result,
                    retry_at,
                )?;
            }
        }
    }
    Ok(true)
}

pub(super) fn renew_due_egress(
    dispatch: &mut Dispatch,
    state: &mut ActorState,
) -> Result<bool, RuntimeError> {
    let now_ms = current_time_ms()?;
    let mut changed = false;
    for active in state.egress.active.values_mut() {
        if active.heartbeat_at_ms > now_ms {
            continue;
        }
        let renewed =
            dispatch.renew_egress_delivery_claim(&active.claim, EGRESS_LEASE_MS, now_ms)?;
        if renewed {
            active.heartbeat_at_ms = now_ms.saturating_add(EGRESS_HEARTBEAT_MS);
            changed = true;
        } else {
            let _cancelled = active
                .cancellation
                .cancel(ansi_agent::AbortReason::Cancelled);
        }
    }
    Ok(changed)
}
