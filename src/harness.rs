//! Implements the one-observation, one-action bootstrap agent loop.

use std::error::Error;
use std::fmt;
use std::mem;

use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};

use crate::actions::{Action, Finish};
use crate::compiler::{CompiledConstraint, CompilerError, ConstraintCompiler, ConstraintMode};
use crate::context::{ContextObservation, ModelContext, project_context};
use crate::contract::{
    ActionContract, ActionSpaceRefinement, PolicyResolution, RefinementError,
    build_action_contract, resolve_refinement,
};
use crate::executor::{ExecutionError, Executor};
use crate::knowledge::{KnowledgeState, reduce_knowledge};
use crate::model::{
    Model, ModelError, ModelGeneration, ModelOutput, ModelProfile, ModelSurfaceError,
};
use crate::observations::Observation;
use crate::types::{WorkspaceId, WorkspaceRevision};
use crate::workspace::{Workspace, WorkspaceError};

/// Stores the immutable task specification shared by every turn in one episode.
///
/// # Examples
///
/// ```
/// use harness::harness::EpisodeSpec;
///
/// let episode = EpisodeSpec::new("Inspect retry behavior.");
/// assert_eq!(episode.task(), "Inspect retry behavior.");
/// ```
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct EpisodeSpec {
    task: String,
}

impl EpisodeSpec {
    /// Creates an episode with one stable task.
    #[must_use]
    pub fn new(task: impl Into<String>) -> Self {
        Self { task: task.into() }
    }

    /// Returns the task presented consistently throughout this episode.
    #[must_use]
    pub fn task(&self) -> &str {
        &self.task
    }
}

/// Identifies a linked policy implementation and its canonical configuration.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PolicyIdentity {
    /// Stores the stable human-readable policy name.
    pub name: String,
    /// Stores the linked implementation version.
    pub version: String,
    /// Stores the canonical policy configuration used for this episode.
    pub configuration: serde_json::Value,
    /// Stores the verified digest of the canonical configuration bytes.
    pub configuration_digest: String,
}

impl PolicyIdentity {
    /// Creates an identity and computes its canonical configuration digest.
    #[must_use]
    pub fn new(
        name: impl Into<String>,
        version: impl Into<String>,
        configuration: serde_json::Value,
    ) -> Self {
        let configuration = canonical_json_value(configuration);
        let bytes = serde_json::to_vec(&configuration)
            .expect("serde_json::Value always serializes to canonical JSON bytes");
        let configuration_digest = digest_bytes(&bytes);
        Self {
            name: name.into(),
            version: version.into(),
            configuration,
            configuration_digest,
        }
    }
}

/// Identifies one policy lifecycle boundary that returned an implementation error.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PolicyStage {
    /// Identifies policy identity resolution.
    Identity,
    /// Identifies initial state construction.
    Initialize,
    /// Identifies action-space planning.
    Plan,
    /// Identifies an atomic state transition.
    Update,
    /// Identifies canonical state serialization or restoration.
    Checkpoint,
}

/// Reports a failure owned by linked policy code or checkpoint serialization.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PolicyError {
    /// Identifies the failing policy lifecycle boundary.
    pub stage: PolicyStage,
    /// Stores a human-readable implementation diagnostic.
    pub message: String,
}

impl PolicyError {
    /// Creates one owned policy diagnostic.
    #[must_use]
    pub fn new(stage: PolicyStage, message: impl Into<String>) -> Self {
        Self {
            stage,
            message: message.into(),
        }
    }
}

impl fmt::Display for PolicyError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            formatter,
            "policy {:?} failed: {}",
            self.stage, self.message
        )
    }
}

impl Error for PolicyError {}

/// Stores restorable canonical policy state and its deterministic digest.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PolicyStateCheckpoint {
    /// Stores canonical JSON state for restoration and replay.
    pub value: serde_json::Value,
    /// Stores the BLAKE3 digest of the canonical state bytes.
    pub digest: String,
}

impl PolicyStateCheckpoint {
    /// Serializes one policy state into a canonical restorable checkpoint.
    ///
    /// # Errors
    ///
    /// Returns [`PolicyError`] when the state cannot be represented as JSON.
    pub fn capture<T: Serialize>(state: &T) -> Result<Self, PolicyError> {
        let value = serde_json::to_value(state)
            .map_err(|error| PolicyError::new(PolicyStage::Checkpoint, error.to_string()))?;
        let value = canonical_json_value(value);
        let bytes = serde_json::to_vec(&value)
            .map_err(|error| PolicyError::new(PolicyStage::Checkpoint, error.to_string()))?;
        Ok(Self {
            value,
            digest: digest_bytes(&bytes),
        })
    }

    /// Restores one typed policy state from the canonical checkpoint.
    ///
    /// # Errors
    ///
    /// Returns [`PolicyError`] when the linked policy state type has changed or
    /// the checkpoint does not match it.
    pub fn restore<T: DeserializeOwned>(&self) -> Result<T, PolicyError> {
        let value = canonical_json_value(self.value.clone());
        let bytes = serde_json::to_vec(&value)
            .map_err(|error| PolicyError::new(PolicyStage::Checkpoint, error.to_string()))?;
        let digest = digest_bytes(&bytes);
        if digest != self.digest {
            return Err(PolicyError::new(
                PolicyStage::Checkpoint,
                "checkpoint digest does not match its canonical state",
            ));
        }
        serde_json::from_value(value)
            .map_err(|error| PolicyError::new(PolicyStage::Checkpoint, error.to_string()))
    }
}

/// Supplies authoritative turn inputs to linked policy code.
#[derive(Debug, Clone, Copy)]
pub struct PolicyTurn<'a> {
    /// Stores stable task text from the episode specification.
    pub task: &'a str,
    /// Stores the one-based attempted turn number.
    pub iteration: usize,
    /// Stores authoritative knowledge after this turn's ambient observation.
    pub knowledge: &'a KnowledgeState,
    /// Stores mandatory semantic validity before policy narrowing.
    pub semantic_contract: &'a ActionContract,
}

/// Stores an owned policy-turn input suitable for deterministic plan replay.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PolicyTurnCheckpoint {
    /// Stores stable task text from the episode specification.
    pub task: String,
    /// Stores the one-based attempted turn number.
    pub iteration: usize,
    /// Stores authoritative knowledge used by the policy plan.
    pub knowledge: KnowledgeState,
    /// Stores the mandatory semantic contract used by the policy plan.
    pub semantic_contract: ActionContract,
}

impl PolicyTurnCheckpoint {
    /// Captures one borrowed policy turn for later replay.
    #[must_use]
    pub fn capture(turn: PolicyTurn<'_>) -> Self {
        Self {
            task: turn.task.to_owned(),
            iteration: turn.iteration,
            knowledge: turn.knowledge.clone(),
            semantic_contract: turn.semantic_contract.clone(),
        }
    }

    /// Borrows the stored turn using the live planning interface.
    #[must_use]
    pub fn turn(&self) -> PolicyTurn<'_> {
        PolicyTurn {
            task: &self.task,
            iteration: self.iteration,
            knowledge: &self.knowledge,
            semantic_contract: &self.semantic_contract,
        }
    }
}

/// Describes one policy-selected profile and monotone action-space refinement.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PolicyPlan {
    /// Stores the model-facing profile used for this exact turn.
    pub profile: ModelProfile,
    /// Stores the policy-authored action-space narrowing.
    pub actions: ActionSpaceRefinement,
}

/// Supplies stable typed outcomes to atomic policy state transitions.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "event", content = "value", rename_all = "snake_case")]
pub enum PolicyEvent {
    /// Reports an ambient transition between workspace identities.
    WorkspaceChanged {
        /// Stores the previous workspace identity.
        previous: WorkspaceId,
        /// Stores the newly observed workspace identity.
        current: WorkspaceId,
    },
    /// Reports a constraint compiler failure without integration-specific text.
    CompilerFailure,
    /// Reports model generation failure without provider-specific metadata.
    ModelFailure,
    /// Reports output lowering failure without raw provider output.
    LoweringFailure,
    /// Reports a canonical action excluded by the effective contract.
    ContractViolation {
        /// Stores the rejected canonical action.
        action: Action,
    },
    /// Reports explicit model-selected completion.
    Finish {
        /// Stores the evidence-sensitive completion action.
        finish: Finish,
    },
    /// Reports executor failure after one valid canonical selection.
    ExecutionFailure {
        /// Stores the action that reached the executor boundary.
        action: Action,
    },
    /// Reports one typed executor observation for a canonical action.
    ActionObserved {
        /// Stores the action that produced the observation.
        action: Action,
        /// Stores the authoritative typed observation.
        observation: Observation,
    },
}

/// Defines one linked Rust policy with immutable configuration and serializable state.
pub trait AgentPolicy {
    /// Names the mutable episode state owned by the harness.
    type State: Serialize + DeserializeOwned;

    /// Returns the stable implementation and configuration identity.
    ///
    /// # Errors
    ///
    /// Returns [`PolicyError`] when linked configuration cannot be identified.
    fn identity(&self) -> Result<PolicyIdentity, PolicyError>;

    /// Creates mutable state exactly once for one episode.
    ///
    /// # Errors
    ///
    /// Returns [`PolicyError`] when initial state cannot be constructed.
    fn initialize(&self, episode: &EpisodeSpec) -> Result<Self::State, PolicyError>;

    /// Plans one model-visible action space from authoritative turn inputs.
    ///
    /// # Errors
    ///
    /// Returns [`PolicyError`] when linked policy planning fails.
    fn plan(&self, state: &Self::State, turn: PolicyTurn<'_>) -> Result<PolicyPlan, PolicyError>;

    /// Returns new state atomically from one stable typed outcome.
    ///
    /// # Errors
    ///
    /// Returns [`PolicyError`] without mutating prior state when the transition fails.
    fn update(&self, state: &Self::State, event: &PolicyEvent) -> Result<Self::State, PolicyError>;
}

/// Preserves current behavior under one fixed profile and inherit-all refinement.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct InheritAllPolicy {
    profile: ModelProfile,
}

impl InheritAllPolicy {
    /// Creates a fixed-profile policy that preserves every semantic action.
    #[must_use]
    pub const fn new(profile: ModelProfile) -> Self {
        Self { profile }
    }

    /// Returns the fixed profile selected for every turn.
    #[must_use]
    pub const fn profile(&self) -> &ModelProfile {
        &self.profile
    }
}

impl AgentPolicy for InheritAllPolicy {
    type State = ();

    fn identity(&self) -> Result<PolicyIdentity, PolicyError> {
        let configuration = serde_json::to_value(self)
            .map_err(|error| PolicyError::new(PolicyStage::Identity, error.to_string()))?;
        Ok(PolicyIdentity::new("inherit_all", "0", configuration))
    }

    fn initialize(&self, _episode: &EpisodeSpec) -> Result<Self::State, PolicyError> {
        Ok(())
    }

    fn plan(&self, _state: &Self::State, _turn: PolicyTurn<'_>) -> Result<PolicyPlan, PolicyError> {
        Ok(PolicyPlan {
            profile: self.profile.clone(),
            actions: ActionSpaceRefinement::default(),
        })
    }

    fn update(
        &self,
        _state: &Self::State,
        _event: &PolicyEvent,
    ) -> Result<Self::State, PolicyError> {
        Ok(())
    }
}

/// Replays one policy plan from canonical state and turn checkpoints.
///
/// # Errors
///
/// Returns [`PolicyError`] when state restoration or linked planning fails.
pub fn replay_policy_plan<P: AgentPolicy>(
    policy: &P,
    state: &PolicyStateCheckpoint,
    turn: &PolicyTurnCheckpoint,
) -> Result<PolicyPlan, PolicyError> {
    let state = state.restore::<P::State>()?;
    policy.plan(&state, turn.turn())
}

/// Replays one atomic policy transition from a canonical state checkpoint.
///
/// # Errors
///
/// Returns [`PolicyError`] when state restoration or linked transition fails.
pub fn replay_policy_update<P: AgentPolicy>(
    policy: &P,
    state: &PolicyStateCheckpoint,
    event: &PolicyEvent,
) -> Result<PolicyStateCheckpoint, PolicyError> {
    let state = state.restore::<P::State>()?;
    let state = policy.update(&state, event)?;
    PolicyStateCheckpoint::capture(&state)
}

fn canonical_json_value(value: serde_json::Value) -> serde_json::Value {
    match value {
        serde_json::Value::Object(values) => {
            let mut entries = Vec::new();
            for (name, value) in values {
                entries.push((name, canonical_json_value(value)));
            }
            entries.sort_by(|left, right| left.0.cmp(&right.0));
            let mut values = serde_json::Map::new();
            for (name, value) in entries {
                values.insert(name, value);
            }
            serde_json::Value::Object(values)
        }
        serde_json::Value::Array(values) => {
            let mut canonical = Vec::new();
            for value in values {
                canonical.push(canonical_json_value(value));
            }
            serde_json::Value::Array(canonical)
        }
        serde_json::Value::Null => serde_json::Value::Null,
        serde_json::Value::Bool(value) => serde_json::Value::Bool(value),
        serde_json::Value::Number(value) => serde_json::Value::Number(value),
        serde_json::Value::String(value) => serde_json::Value::String(value),
    }
}

fn digest_bytes(bytes: &[u8]) -> String {
    format!("blake3:{}", blake3::hash(bytes).to_hex())
}

/// Records how one canonical action entered the semantic harness.
///
/// # Examples
///
/// ```
/// use harness::actions::{Action, Search};
/// use harness::harness::ActionSelection;
///
/// let action = Action::Search(Search::new("retry"));
/// let selection = ActionSelection::Canonical {
///     action: action.clone(),
/// };
/// assert_eq!(selection.action(), &action);
/// ```
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ActionSelection {
    /// Records exact model text and the action lowered from the turn surface.
    Lowered {
        /// Stores the raw provider output before interpretation.
        output: ModelOutput,
        /// Stores the canonical action recovered from that output.
        action: Action,
    },
    /// Records trusted canonical input from a deterministic semantic test double.
    Canonical {
        /// Stores the action that still requires defensive contract validation.
        action: Action,
    },
}

impl ActionSelection {
    /// Returns the canonical action selected for contract validation.
    #[must_use]
    pub const fn action(&self) -> &Action {
        match self {
            Self::Lowered {
                output: _output,
                action,
            } => action,
            Self::Canonical { action } => action,
        }
    }
}

/// Classifies what happened after a canonical action was selected.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ActionOutcome {
    /// Records an action defensively blocked by the effective contract.
    ContractViolation,
    /// Records explicit completion handled by the harness.
    Finish,
    /// Records the typed observation returned by the executor.
    Observation(Observation),
    /// Records an executor failure after the model selected a valid action.
    ExecutionError(ExecutionError),
}

/// Classifies every projected turn outcome, including compilation failure.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TraceOutcome {
    /// Records linked policy failure before a model action could complete.
    PolicyFailure {
        /// Stores the typed lifecycle error returned by linked policy code.
        error: PolicyError,
    },
    /// Records an invalid or empty refinement rejected before compilation.
    RefinementFailure {
        /// Stores the typed fail-closed refinement diagnostic.
        error: RefinementError,
    },
    /// Records a requested generation constraint mode that could not compile.
    CompilerFailure {
        /// Stores the typed compiler failure.
        error: CompilerError,
    },
    /// Records a model adapter failure before any output was available.
    ModelFailure {
        /// Stores the typed adapter failure.
        error: ModelError,
    },
    /// Records raw model output that could not become a canonical action.
    LoweringFailure {
        /// Stores the exact uninterpreted model output.
        output: ModelOutput,
        /// Stores the typed failure from the turn-pinned surface.
        error: ModelSurfaceError,
    },
    /// Records a canonical action and its validation or execution result.
    Action {
        /// Identifies whether the action was lowered or supplied canonically.
        selection: ActionSelection,
        /// Stores what happened after canonical action selection.
        outcome: ActionOutcome,
    },
}

/// Records one attempted atomic policy-state transition.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PolicyTransitionTrace {
    /// Records a turn outcome that does not enter the policy update boundary.
    NotAttempted,
    /// Records one committed transition with restorable before and after state.
    Updated {
        /// Stores canonical state supplied to the policy update.
        state_before: PolicyStateCheckpoint,
        /// Stores the stable typed event supplied to the policy update.
        event: PolicyEvent,
        /// Stores canonical state committed after serialization succeeded.
        state_after: PolicyStateCheckpoint,
    },
    /// Records one rejected transition whose prior state remained authoritative.
    Failed {
        /// Stores canonical state supplied to the policy update.
        state_before: PolicyStateCheckpoint,
        /// Stores the stable typed event supplied to the policy update.
        event: PolicyEvent,
        /// Stores the typed lifecycle or checkpoint failure.
        error: PolicyError,
    },
}

/// Reports whether one model action completed the task or requires another iteration.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum StepOutcome {
    /// Requests another ambient refresh and model action.
    Continue,
    /// Returns the explicit finish action selected by the model.
    Finished(Finish),
}

/// Records enough structured state to distinguish model, contract, and world failures.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TraceEntry {
    /// Stores the one-based attempted policy turn.
    pub iteration: usize,
    /// Stores the linked policy implementation and canonical configuration.
    pub policy: PolicyIdentity,
    /// Stores canonical policy state used to plan this turn.
    pub state_before: PolicyStateCheckpoint,
    /// Stores owned authoritative planning inputs for deterministic replay.
    pub turn: PolicyTurnCheckpoint,
    /// Stores a workspace-identity transition applied before planning, when any.
    pub workspace_transition: Option<PolicyTransitionTrace>,
    /// Stores the policy plan, or absence when policy planning failed.
    pub plan: Option<PolicyPlan>,
    /// Stores semantic, authored, and normalized action spaces after validation.
    pub resolution: Option<PolicyResolution>,
    /// Stores the resolved model-facing ABI used to compile this turn.
    pub profile: Option<ModelProfile>,
    /// Stores the generation constraint condition requested for this turn.
    pub constraint_mode: ConstraintMode,
    /// Stores the ambient workspace identity used to project this turn.
    pub workspace_id_before: Option<WorkspaceId>,
    /// Stores the ambient workspace revision used to derive the contract.
    pub workspace_revision_before: Option<WorkspaceRevision>,
    /// Stores a deterministic digest of the model-visible projection.
    pub context_digest: Option<String>,
    /// Stores the exact typed projection prepared for this compilation attempt.
    pub context: Option<ModelContext>,
    /// Stores the independently derived semantic action contract.
    pub contract: ActionContract,
    /// Stores model, lowering, validation, completion, or execution evidence.
    pub outcome: TraceOutcome,
    /// Stores the outcome-driven policy transition attempted after this turn.
    pub transition: PolicyTransitionTrace,
    /// Stores the authoritative workspace revision after reducing the outcome.
    pub workspace_revision_after: Option<WorkspaceRevision>,
}

fn context_observations<'a>(
    trace: &'a [TraceEntry],
    workspace_id: Option<&WorkspaceId>,
) -> Vec<ContextObservation<'a>> {
    let Some(workspace_id) = workspace_id else {
        return Vec::new();
    };
    let mut observations = Vec::new();
    for entry in trace.iter().rev() {
        let Some(entry_workspace_id) = entry.workspace_id_before.as_ref() else {
            break;
        };
        if entry_workspace_id != workspace_id {
            break;
        }
        match &entry.outcome {
            TraceOutcome::PolicyFailure { error: _error } => {}
            TraceOutcome::RefinementFailure { error: _error } => {}
            TraceOutcome::CompilerFailure { error: _error } => {}
            TraceOutcome::ModelFailure { error: _error } => {}
            TraceOutcome::LoweringFailure {
                output: _output,
                error: _error,
            } => {}
            TraceOutcome::Action {
                selection: _selection,
                outcome,
            } => match outcome {
                ActionOutcome::ContractViolation => {}
                ActionOutcome::Finish => {}
                ActionOutcome::Observation(observation) => {
                    observations.push(ContextObservation::new(
                        entry.iteration,
                        entry_workspace_id,
                        observation,
                        &entry.contract,
                    ));
                }
                ActionOutcome::ExecutionError(_error) => {}
            },
        }
    }
    observations.reverse();
    observations
}

/// Reports where one harness iteration failed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HarnessError {
    /// Reports failure while refreshing ambient state.
    Workspace(WorkspaceError),
    /// Reports linked policy lifecycle or checkpoint failure.
    Policy(PolicyError),
    /// Reports a fail-closed invalid policy refinement.
    Refinement(RefinementError),
    /// Reports failure while compiling the semantic contract.
    Compiler(CompilerError),
    /// Reports failure while requesting one model action.
    Model(ModelError),
    /// Reports model output rejected by the exact compiled turn surface.
    Lowering(ModelSurfaceError),
    /// Reports failure at the executor boundary.
    Execution(ExecutionError),
    /// Reports a model action excluded by the independently derived contract.
    ContractViolation {
        /// Stores the rejected typed action.
        action: Action,
    },
}

impl fmt::Display for HarnessError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Workspace(error) => write!(formatter, "ambient observation failed: {error}"),
            Self::Policy(error) => error.fmt(formatter),
            Self::Refinement(error) => write!(formatter, "policy refinement failed: {error}"),
            Self::Compiler(error) => write!(formatter, "constraint compilation failed: {error}"),
            Self::Model(error) => write!(formatter, "model generation failed: {error}"),
            Self::Lowering(error) => write!(formatter, "model output lowering failed: {error}"),
            Self::Execution(error) => write!(formatter, "action execution failed: {error}"),
            Self::ContractViolation { action } => {
                write!(
                    formatter,
                    "action is outside the current contract: {action:?}"
                )
            }
        }
    }
}

impl Error for HarnessError {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        match self {
            Self::Workspace(error) => Some(error),
            Self::Policy(error) => Some(error),
            Self::Refinement(error) => Some(error),
            Self::Compiler(error) => Some(error),
            Self::Model(error) => Some(error),
            Self::Lowering(error) => Some(error),
            Self::Execution(error) => Some(error),
            Self::ContractViolation { action: _action } => None,
        }
    }
}

impl From<WorkspaceError> for HarnessError {
    fn from(error: WorkspaceError) -> Self {
        Self::Workspace(error)
    }
}

impl From<PolicyError> for HarnessError {
    fn from(error: PolicyError) -> Self {
        Self::Policy(error)
    }
}

impl From<RefinementError> for HarnessError {
    fn from(error: RefinementError) -> Self {
        Self::Refinement(error)
    }
}

impl From<CompilerError> for HarnessError {
    fn from(error: CompilerError) -> Self {
        Self::Compiler(error)
    }
}

impl From<ModelError> for HarnessError {
    fn from(error: ModelError) -> Self {
        Self::Model(error)
    }
}

impl From<ModelSurfaceError> for HarnessError {
    fn from(error: ModelSurfaceError) -> Self {
        Self::Lowering(error)
    }
}

impl From<ExecutionError> for HarnessError {
    fn from(error: ExecutionError) -> Self {
        Self::Execution(error)
    }
}

struct TraceFrame {
    iteration: usize,
    policy: PolicyIdentity,
    state_before: PolicyStateCheckpoint,
    turn: PolicyTurnCheckpoint,
    workspace_transition: Option<PolicyTransitionTrace>,
    plan: Option<PolicyPlan>,
    resolution: Option<PolicyResolution>,
    profile: Option<ModelProfile>,
    constraint_mode: ConstraintMode,
    workspace_id_before: Option<WorkspaceId>,
    workspace_revision_before: Option<WorkspaceRevision>,
    context_digest: Option<String>,
    context: Option<ModelContext>,
    contract: ActionContract,
}

impl TraceFrame {
    fn finish(
        self,
        outcome: TraceOutcome,
        transition: PolicyTransitionTrace,
        workspace_revision_after: Option<WorkspaceRevision>,
    ) -> TraceEntry {
        TraceEntry {
            iteration: self.iteration,
            policy: self.policy,
            state_before: self.state_before,
            turn: self.turn,
            workspace_transition: self.workspace_transition,
            plan: self.plan,
            resolution: self.resolution,
            profile: self.profile,
            constraint_mode: self.constraint_mode,
            workspace_id_before: self.workspace_id_before,
            workspace_revision_before: self.workspace_revision_before,
            context_digest: self.context_digest,
            context: self.context,
            contract: self.contract,
            outcome,
            transition,
            workspace_revision_after,
        }
    }
}

/// Composes a workspace, compiler, model, and linked policy around authoritative state.
#[derive(Debug)]
pub struct AgentHarness<W, M, C, P>
where
    P: AgentPolicy,
{
    workspace: W,
    model: M,
    compiler: C,
    policy: P,
    episode: EpisodeSpec,
    policy_identity: PolicyIdentity,
    policy_state: P::State,
    policy_checkpoint: PolicyStateCheckpoint,
    executor: Executor,
    knowledge: KnowledgeState,
    trace: Vec<TraceEntry>,
    history_workspace_id: Option<WorkspaceId>,
    history_trace_start: usize,
}

impl<W, M, C, P> AgentHarness<W, M, C, P>
where
    P: AgentPolicy,
{
    /// Creates one episode and initializes its linked policy state exactly once.
    ///
    /// # Errors
    ///
    /// Returns [`PolicyError`] when identity, initialization, or the initial
    /// restorable checkpoint cannot be established.
    pub fn new(
        workspace: W,
        model: M,
        compiler: C,
        policy: P,
        episode: EpisodeSpec,
    ) -> Result<Self, PolicyError> {
        let policy_identity = policy.identity()?;
        let policy_state = policy.initialize(&episode)?;
        let policy_checkpoint = PolicyStateCheckpoint::capture(&policy_state)?;
        Ok(Self {
            workspace,
            model,
            compiler,
            policy,
            episode,
            policy_identity,
            policy_state,
            policy_checkpoint,
            executor: Executor::new(),
            knowledge: KnowledgeState::default(),
            trace: Vec::new(),
            history_workspace_id: None,
            history_trace_start: 0,
        })
    }

    /// Returns the immutable task specification for this episode.
    #[must_use]
    pub const fn episode(&self) -> &EpisodeSpec {
        &self.episode
    }

    /// Returns the linked immutable policy configuration.
    #[must_use]
    pub const fn policy(&self) -> &P {
        &self.policy
    }

    /// Returns the authoritative policy state committed so far.
    #[must_use]
    pub const fn policy_state(&self) -> &P::State {
        &self.policy_state
    }

    /// Returns the authoritative state established so far.
    #[must_use]
    pub const fn knowledge(&self) -> &KnowledgeState {
        &self.knowledge
    }

    /// Returns the model adapter and its test-visible history.
    #[must_use]
    pub const fn model(&self) -> &M {
        &self.model
    }

    /// Returns the compiler adapter and its test-visible history.
    #[must_use]
    pub const fn compiler(&self) -> &C {
        &self.compiler
    }

    /// Returns structured entries for every attempted policy-planned turn.
    #[must_use]
    pub fn trace(&self) -> &[TraceEntry] {
        &self.trace
    }

    fn transition_policy(
        &mut self,
        event: PolicyEvent,
    ) -> (PolicyTransitionTrace, Option<PolicyError>) {
        let state_before = self.policy_checkpoint.clone();
        let next_state = match self.policy.update(&self.policy_state, &event) {
            Ok(next_state) => next_state,
            Err(error) => {
                let transition = PolicyTransitionTrace::Failed {
                    state_before,
                    event,
                    error: error.clone(),
                };
                return (transition, Some(error));
            }
        };
        let state_after = match PolicyStateCheckpoint::capture(&next_state) {
            Ok(state_after) => state_after,
            Err(error) => {
                let transition = PolicyTransitionTrace::Failed {
                    state_before,
                    event,
                    error: error.clone(),
                };
                return (transition, Some(error));
            }
        };
        self.policy_state = next_state;
        self.policy_checkpoint = state_after.clone();
        (
            PolicyTransitionTrace::Updated {
                state_before,
                event,
                state_after,
            },
            None,
        )
    }

    fn record_policy_event(
        &mut self,
        frame: TraceFrame,
        outcome: TraceOutcome,
        event: PolicyEvent,
        workspace_revision_after: Option<WorkspaceRevision>,
    ) -> Result<(), PolicyError> {
        let (transition, error) = self.transition_policy(event);
        self.trace
            .push(frame.finish(outcome, transition, workspace_revision_after));
        let Some(error) = error else { return Ok(()) };
        Err(error)
    }
}

impl<W, M, C, P> AgentHarness<W, M, C, P>
where
    W: Workspace,
    C: ConstraintCompiler,
    M: Model<C::Compiled>,
    P: AgentPolicy,
{
    /// Performs one ambient refresh and exactly one policy-planned model action.
    ///
    /// # Errors
    ///
    /// Returns the typed error from the failing boundary. Invalid policy plans
    /// fail closed, and failed policy updates retain the preceding state.
    pub fn step(&mut self) -> Result<StepOutcome, HarnessError> {
        let ambient = self.workspace.observe()?;
        self.knowledge = reduce_knowledge(mem::take(&mut self.knowledge), ambient);
        let workspace_id_before = self.knowledge.workspace_id.clone();
        let mut workspace_transition = None;
        if self.history_workspace_id != workspace_id_before {
            let previous = self.history_workspace_id.clone();
            self.history_workspace_id = workspace_id_before.clone();
            self.history_trace_start = self.trace.len();
            if let (Some(previous), Some(current)) = (previous, workspace_id_before.clone()) {
                let event = PolicyEvent::WorkspaceChanged { previous, current };
                let (transition, error) = self.transition_policy(event);
                workspace_transition = Some(transition);
                if let Some(error) = error {
                    let contract = build_action_contract(&self.knowledge);
                    let iteration = self.trace.len() + 1;
                    let turn = PolicyTurn {
                        task: self.episode.task(),
                        iteration,
                        knowledge: &self.knowledge,
                        semantic_contract: &contract,
                    };
                    let frame = TraceFrame {
                        iteration,
                        policy: self.policy_identity.clone(),
                        state_before: self.policy_checkpoint.clone(),
                        turn: PolicyTurnCheckpoint::capture(turn),
                        workspace_transition,
                        plan: None,
                        resolution: None,
                        profile: None,
                        constraint_mode: self.compiler.mode(),
                        workspace_id_before,
                        workspace_revision_before: self.knowledge.workspace_revision.clone(),
                        context_digest: None,
                        context: None,
                        contract,
                    };
                    let workspace_revision_after = self.knowledge.workspace_revision.clone();
                    self.trace.push(frame.finish(
                        TraceOutcome::PolicyFailure {
                            error: error.clone(),
                        },
                        PolicyTransitionTrace::NotAttempted,
                        workspace_revision_after,
                    ));
                    return Err(HarnessError::Policy(error));
                }
            }
        }

        let contract = build_action_contract(&self.knowledge);
        let iteration = self.trace.len() + 1;
        let turn = PolicyTurn {
            task: self.episode.task(),
            iteration,
            knowledge: &self.knowledge,
            semantic_contract: &contract,
        };
        let state_before = self.policy_checkpoint.clone();
        let turn_checkpoint = PolicyTurnCheckpoint::capture(turn);
        let workspace_revision_before = self.knowledge.workspace_revision.clone();
        let constraint_mode = self.compiler.mode();
        let plan = match self.policy.plan(&self.policy_state, turn) {
            Ok(plan) => plan,
            Err(error) => {
                let frame = TraceFrame {
                    iteration,
                    policy: self.policy_identity.clone(),
                    state_before,
                    turn: turn_checkpoint,
                    workspace_transition,
                    plan: None,
                    resolution: None,
                    profile: None,
                    constraint_mode,
                    workspace_id_before,
                    workspace_revision_before: workspace_revision_before.clone(),
                    context_digest: None,
                    context: None,
                    contract,
                };
                self.trace.push(frame.finish(
                    TraceOutcome::PolicyFailure {
                        error: error.clone(),
                    },
                    PolicyTransitionTrace::NotAttempted,
                    workspace_revision_before,
                ));
                return Err(HarnessError::Policy(error));
            }
        };
        let resolution = match resolve_refinement(&contract, &plan.actions) {
            Ok(resolution) => resolution,
            Err(error) => {
                let frame = TraceFrame {
                    iteration,
                    policy: self.policy_identity.clone(),
                    state_before,
                    turn: turn_checkpoint,
                    workspace_transition,
                    plan: Some(plan.clone()),
                    resolution: None,
                    profile: Some(plan.profile),
                    constraint_mode,
                    workspace_id_before,
                    workspace_revision_before: workspace_revision_before.clone(),
                    context_digest: None,
                    context: None,
                    contract,
                };
                self.trace.push(frame.finish(
                    TraceOutcome::RefinementFailure {
                        error: error.clone(),
                    },
                    PolicyTransitionTrace::NotAttempted,
                    workspace_revision_before,
                ));
                return Err(HarnessError::Refinement(error));
            }
        };

        let history = context_observations(
            &self.trace[self.history_trace_start..],
            workspace_id_before.as_ref(),
        );
        let context = project_context(
            self.episode.task(),
            &self.knowledge,
            &history,
            plan.profile.context(),
        );
        let context_digest = digest_bytes(context.render().as_bytes());
        let effective = resolution.effective.clone();
        let frame = TraceFrame {
            iteration,
            policy: self.policy_identity.clone(),
            state_before,
            turn: turn_checkpoint,
            workspace_transition,
            plan: Some(plan.clone()),
            resolution: Some(resolution),
            profile: Some(plan.profile.clone()),
            constraint_mode,
            workspace_id_before,
            workspace_revision_before: workspace_revision_before.clone(),
            context_digest: Some(context_digest),
            context: Some(context.clone()),
            contract,
        };
        let compiled = match self.compiler.compile(&plan.profile, &effective) {
            Ok(compiled) => compiled,
            Err(error) => {
                let outcome = TraceOutcome::CompilerFailure {
                    error: error.clone(),
                };
                self.record_policy_event(
                    frame,
                    outcome,
                    PolicyEvent::CompilerFailure,
                    workspace_revision_before,
                )?;
                return Err(HarnessError::Compiler(error));
            }
        };
        let compiled_mode = compiled.mode();
        if compiled_mode != constraint_mode {
            let error = CompilerError::ModeMismatch {
                requested: constraint_mode,
                compiled: compiled_mode,
            };
            let outcome = TraceOutcome::CompilerFailure {
                error: error.clone(),
            };
            self.record_policy_event(
                frame,
                outcome,
                PolicyEvent::CompilerFailure,
                workspace_revision_before,
            )?;
            return Err(HarnessError::Compiler(error));
        }
        let generation = match self.model.generate(&context, &compiled) {
            Ok(generation) => generation,
            Err(error) => {
                let outcome = TraceOutcome::ModelFailure {
                    error: error.clone(),
                };
                self.record_policy_event(
                    frame,
                    outcome,
                    PolicyEvent::ModelFailure,
                    workspace_revision_before,
                )?;
                return Err(HarnessError::Model(error));
            }
        };
        let selection = match generation {
            ModelGeneration::Output(output) => {
                let action = match compiled.surface().lower_output(&output) {
                    Ok(action) => action,
                    Err(error) => {
                        let outcome = TraceOutcome::LoweringFailure {
                            output,
                            error: error.clone(),
                        };
                        self.record_policy_event(
                            frame,
                            outcome,
                            PolicyEvent::LoweringFailure,
                            workspace_revision_before,
                        )?;
                        return Err(HarnessError::Lowering(error));
                    }
                };
                ActionSelection::Lowered { output, action }
            }
            ModelGeneration::Canonical(action) => ActionSelection::Canonical { action },
        };
        let action = selection.action().clone();

        if !effective.allows(&action) {
            let outcome = TraceOutcome::Action {
                selection,
                outcome: ActionOutcome::ContractViolation,
            };
            self.record_policy_event(
                frame,
                outcome,
                PolicyEvent::ContractViolation {
                    action: action.clone(),
                },
                workspace_revision_before,
            )?;
            return Err(HarnessError::ContractViolation { action });
        }

        if let Action::Finish(finish) = &action {
            let finish = finish.clone();
            let outcome = TraceOutcome::Action {
                selection,
                outcome: ActionOutcome::Finish,
            };
            self.record_policy_event(
                frame,
                outcome,
                PolicyEvent::Finish {
                    finish: finish.clone(),
                },
                workspace_revision_before,
            )?;
            return Ok(StepOutcome::Finished(finish));
        }

        let observation = match self.executor.execute(&mut self.workspace, action.clone()) {
            Ok(observation) => observation,
            Err(error) => {
                let outcome = TraceOutcome::Action {
                    selection,
                    outcome: ActionOutcome::ExecutionError(error.clone()),
                };
                self.record_policy_event(
                    frame,
                    outcome,
                    PolicyEvent::ExecutionFailure { action },
                    workspace_revision_before,
                )?;
                return Err(HarnessError::Execution(error));
            }
        };
        self.knowledge = reduce_knowledge(mem::take(&mut self.knowledge), observation.clone());
        let workspace_revision_after = self.knowledge.workspace_revision.clone();
        let event = PolicyEvent::ActionObserved {
            action,
            observation: observation.clone(),
        };
        let outcome = TraceOutcome::Action {
            selection,
            outcome: ActionOutcome::Observation(observation),
        };
        self.record_policy_event(frame, outcome, event, workspace_revision_after)?;
        Ok(StepOutcome::Continue)
    }

    /// Repeats one-action steps until the model explicitly finishes.
    ///
    /// # Errors
    ///
    /// Returns the typed error from the first failing step.
    pub fn run(&mut self) -> Result<Finish, HarnessError> {
        loop {
            match self.step()? {
                StepOutcome::Continue => {}
                StepOutcome::Finished(finish) => return Ok(finish),
            }
        }
    }
}
