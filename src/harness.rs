//! Implements the one-observation, one-action bootstrap agent loop.

use std::error::Error;
use std::fmt;
use std::mem;

use crate::actions::{Action, Finish};
use crate::compiler::{CompiledConstraint, CompilerError, ConstraintCompiler, ConstraintMode};
use crate::context::{ContextObservation, ModelContext, project_context};
use crate::contract::{ActionContract, build_action_contract};
use crate::executor::{ExecutionError, Executor};
use crate::knowledge::{KnowledgeState, reduce_knowledge};
use crate::model::{
    Model, ModelError, ModelGeneration, ModelOutput, ModelProfile, ModelSurfaceError,
};
use crate::observations::Observation;
use crate::types::{WorkspaceId, WorkspaceRevision};
use crate::workspace::{Workspace, WorkspaceError};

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
    /// Records an action defensively blocked by the semantic contract.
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
    /// Stores the one-based model iteration.
    pub iteration: usize,
    /// Stores the resolved model-facing ABI used to compile this turn.
    pub profile: ModelProfile,
    /// Stores the generation constraint condition requested for this turn.
    pub constraint_mode: ConstraintMode,
    /// Stores the ambient workspace identity used to project this turn.
    pub workspace_id_before: Option<WorkspaceId>,
    /// Stores the ambient workspace revision used to derive the contract.
    pub workspace_revision_before: Option<WorkspaceRevision>,
    /// Stores a deterministic digest of the model-visible projection.
    pub context_digest: String,
    /// Stores the exact typed projection prepared for this compilation attempt.
    pub context: ModelContext,
    /// Stores the independently derived semantic action contract.
    pub contract: ActionContract,
    /// Stores model, lowering, validation, completion, or execution evidence.
    pub outcome: TraceOutcome,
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

/// Composes a workspace, compiler, and model around authoritative knowledge.
#[derive(Debug)]
pub struct AgentHarness<W, M, C> {
    workspace: W,
    model: M,
    compiler: C,
    profile: ModelProfile,
    executor: Executor,
    knowledge: KnowledgeState,
    trace: Vec<TraceEntry>,
    history_workspace_id: Option<WorkspaceId>,
    history_trace_start: usize,
}

impl<W, M, C> AgentHarness<W, M, C> {
    /// Creates a harness with empty knowledge that will be populated ambiently.
    #[must_use]
    pub fn new(workspace: W, model: M, compiler: C, profile: ModelProfile) -> Self {
        Self {
            workspace,
            model,
            compiler,
            profile,
            executor: Executor::new(),
            knowledge: KnowledgeState::default(),
            trace: Vec::new(),
            history_workspace_id: None,
            history_trace_start: 0,
        }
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

    /// Returns the resolved model-facing ABI selected for this run.
    #[must_use]
    pub const fn profile(&self) -> &ModelProfile {
        &self.profile
    }

    /// Returns structured entries for every completed projection and compilation attempt.
    #[must_use]
    pub fn trace(&self) -> &[TraceEntry] {
        &self.trace
    }
}

impl<W, M, C> AgentHarness<W, M, C>
where
    W: Workspace,
    C: ConstraintCompiler,
    M: Model<C::Compiled>,
{
    /// Performs one ambient refresh and exactly one model action.
    ///
    /// # Errors
    ///
    /// Returns the typed error from the failing boundary, including contract violations.
    pub fn step(&mut self, task: &str) -> Result<StepOutcome, HarnessError> {
        let ambient = self.workspace.observe()?;
        self.knowledge = reduce_knowledge(mem::take(&mut self.knowledge), ambient);
        let workspace_id_before = self.knowledge.workspace_id.clone();
        if self.history_workspace_id != workspace_id_before {
            self.history_workspace_id = workspace_id_before.clone();
            self.history_trace_start = self.trace.len();
        }
        let history = context_observations(
            &self.trace[self.history_trace_start..],
            workspace_id_before.as_ref(),
        );
        let context = project_context(task, &self.knowledge, &history, self.profile.context());
        let contract = build_action_contract(&self.knowledge);
        let iteration = self.trace.len() + 1;
        let workspace_revision_before = self.knowledge.workspace_revision.clone();
        let rendered_context = context.render();
        let context_digest = format!(
            "blake3:{}",
            blake3::hash(rendered_context.as_bytes()).to_hex()
        );
        let constraint_mode = self.compiler.mode();
        let compiled = match self.compiler.compile(&self.profile, &contract) {
            Ok(compiled) => compiled,
            Err(error) => {
                self.trace.push(TraceEntry {
                    iteration,
                    profile: self.profile.clone(),
                    constraint_mode,
                    workspace_id_before,
                    workspace_revision_before: workspace_revision_before.clone(),
                    context_digest,
                    context,
                    contract,
                    outcome: TraceOutcome::CompilerFailure {
                        error: error.clone(),
                    },
                    workspace_revision_after: workspace_revision_before,
                });
                return Err(HarnessError::Compiler(error));
            }
        };
        let compiled_mode = compiled.mode();
        if compiled_mode != constraint_mode {
            let error = CompilerError::ModeMismatch {
                requested: constraint_mode,
                compiled: compiled_mode,
            };
            self.trace.push(TraceEntry {
                iteration,
                profile: self.profile.clone(),
                constraint_mode,
                workspace_id_before,
                workspace_revision_before: workspace_revision_before.clone(),
                context_digest,
                context,
                contract,
                outcome: TraceOutcome::CompilerFailure {
                    error: error.clone(),
                },
                workspace_revision_after: workspace_revision_before,
            });
            return Err(HarnessError::Compiler(error));
        }
        let generation = match self.model.generate(&context, &compiled) {
            Ok(generation) => generation,
            Err(error) => {
                self.trace.push(TraceEntry {
                    iteration,
                    profile: self.profile.clone(),
                    constraint_mode,
                    workspace_id_before,
                    workspace_revision_before: workspace_revision_before.clone(),
                    context_digest,
                    context,
                    contract,
                    outcome: TraceOutcome::ModelFailure {
                        error: error.clone(),
                    },
                    workspace_revision_after: workspace_revision_before,
                });
                return Err(HarnessError::Model(error));
            }
        };
        let selection = match generation {
            ModelGeneration::Output(output) => {
                let action = match compiled
                    .surface()
                    .lower(output.presentation, output.text.as_str())
                {
                    Ok(action) => action,
                    Err(error) => {
                        self.trace.push(TraceEntry {
                            iteration,
                            profile: self.profile.clone(),
                            constraint_mode,
                            workspace_id_before,
                            workspace_revision_before: workspace_revision_before.clone(),
                            context_digest,
                            context,
                            contract,
                            outcome: TraceOutcome::LoweringFailure {
                                output,
                                error: error.clone(),
                            },
                            workspace_revision_after: workspace_revision_before,
                        });
                        return Err(HarnessError::Lowering(error));
                    }
                };
                ActionSelection::Lowered { output, action }
            }
            ModelGeneration::Canonical(action) => ActionSelection::Canonical { action },
        };
        let action = selection.action().clone();

        if !contract.allows(&action) {
            self.trace.push(TraceEntry {
                iteration,
                profile: self.profile.clone(),
                constraint_mode,
                workspace_id_before,
                workspace_revision_before: workspace_revision_before.clone(),
                context_digest,
                context,
                contract,
                outcome: TraceOutcome::Action {
                    selection,
                    outcome: ActionOutcome::ContractViolation,
                },
                workspace_revision_after: workspace_revision_before,
            });
            return Err(HarnessError::ContractViolation { action });
        }

        match &action {
            Action::Finish(finish) => {
                self.trace.push(TraceEntry {
                    iteration,
                    profile: self.profile.clone(),
                    constraint_mode,
                    workspace_id_before,
                    workspace_revision_before: workspace_revision_before.clone(),
                    context_digest,
                    context,
                    contract,
                    outcome: TraceOutcome::Action {
                        selection,
                        outcome: ActionOutcome::Finish,
                    },
                    workspace_revision_after: workspace_revision_before,
                });
                return Ok(StepOutcome::Finished(finish.clone()));
            }
            Action::Read(_read) => {}
            Action::Search(_search) => {}
            Action::Edit(_edit) => {}
            Action::RunTests(_run_tests) => {}
        }

        let observation = match self.executor.execute(&mut self.workspace, action) {
            Ok(observation) => observation,
            Err(error) => {
                self.trace.push(TraceEntry {
                    iteration,
                    profile: self.profile.clone(),
                    constraint_mode,
                    workspace_id_before,
                    workspace_revision_before: workspace_revision_before.clone(),
                    context_digest,
                    context,
                    contract,
                    outcome: TraceOutcome::Action {
                        selection,
                        outcome: ActionOutcome::ExecutionError(error.clone()),
                    },
                    workspace_revision_after: workspace_revision_before,
                });
                return Err(HarnessError::Execution(error));
            }
        };
        self.knowledge = reduce_knowledge(mem::take(&mut self.knowledge), observation.clone());
        let workspace_revision_after = self.knowledge.workspace_revision.clone();
        self.trace.push(TraceEntry {
            iteration,
            profile: self.profile.clone(),
            constraint_mode,
            workspace_id_before,
            workspace_revision_before,
            context_digest,
            context,
            contract,
            outcome: TraceOutcome::Action {
                selection,
                outcome: ActionOutcome::Observation(observation),
            },
            workspace_revision_after,
        });
        Ok(StepOutcome::Continue)
    }

    /// Repeats one-action steps until the model explicitly finishes.
    ///
    /// # Errors
    ///
    /// Returns the typed error from the first failing step.
    pub fn run(&mut self, task: &str) -> Result<Finish, HarnessError> {
        loop {
            match self.step(task)? {
                StepOutcome::Continue => {}
                StepOutcome::Finished(finish) => return Ok(finish),
            }
        }
    }
}
