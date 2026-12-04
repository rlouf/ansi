//! Defines the pluggable session-runner boundary between the shared 9P/journal
//! kernel and concrete execution harnesses (built-in `ansi-agent`, Claude Code,
//! Codex, ACP).
//!
//! Keeping runner capabilities and turn execution behind this trait lets the
//! shared turn harness manage `/tools`, `/events`, `/skills`, `/agent/bin`,
//! `/agents`, and atomic event commits once while external runners stay free of
//! native prompt-building and `/context/` machinery.

use std::collections::BTreeMap;
use std::path::Path;
use std::sync::Arc;

use ansi_dispatch::AttemptCompletion;
use ansi_manifest::RunnerKind;
use serde_json::Value;

use super::{AgentExecutionError, AgentTask, CancellationToken, execution_failed};
use crate::services::Operation;

/// Declares which optional runtime surfaces a [`SessionRunner`] implements.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct RunnerCapabilities {
    /// Whether the runner manages prompt virtual memory via `/context/`.
    pub(crate) context_vm: bool,
    /// Whether the runner executes `pre-command`, `post-command`, and `pre-finish` hooks.
    pub(crate) hooks: bool,
    /// Whether the runner records exact provider request payloads for `show request`.
    pub(crate) exact_request_replay: bool,
    /// Whether the runner supports interactive PTY handoff.
    pub(crate) interactive_pty: bool,
}

/// One runner-supplied tool binding mounted under `/tools/{group}/{name}`.
pub(super) struct ExtraTool {
    pub(super) group: String,
    pub(super) name: String,
    pub(super) operation: Option<Arc<dyn Operation>>,
}

/// Runner-prepared state produced once before mounting tools and reused in
/// [`SessionRunner::run_turn`].
#[derive(Default)]
pub(super) struct PreparedTurn {
    pub(super) extra_tools: Vec<ExtraTool>,
    pub(super) resolved_model: Option<crate::model::ModelSelection>,
}

/// Shared kernel-prepared turn inputs passed to a [`SessionRunner`].
pub(super) struct RunnerTurn<'a> {
    pub(super) task: &'a AgentTask,
    pub(super) readers: &'a Arc<crate::journal_read::SharedReaders>,
    pub(super) environment: &'a Arc<crate::environment::Environment>,
    pub(super) workspace: &'a Path,
    pub(super) path_prelude: Option<&'a str>,
    pub(super) skill_catalog: &'a crate::skills::SkillCatalog,
    pub(super) resolved_model: Option<&'a crate::model::ModelSelection>,
    pub(super) cancellation: &'a CancellationToken,
}

/// Terminal turn result returned by a [`SessionRunner`] before staged `/events/`
/// controls are attached by the shared harness.
pub(super) struct RunnerOutcome {
    pub(super) completion: AttemptCompletion,
    pub(super) structured_output: Option<Value>,
    pub(super) cancelled: bool,
}

/// Executes one claimed turn for a specific [`RunnerKind`].
pub(super) trait SessionRunner: Send + Sync {
    /// Identifies which authored `runner:` kind this implementation handles.
    fn kind(&self) -> RunnerKind;

    /// Reports the optional runtime surfaces this runner implements.
    fn capabilities(&self) -> RunnerCapabilities;

    /// Prepares runner-specific `/tools/` operations and reusable model state
    /// for `task`.
    fn prepare_turn(&self, _task: &AgentTask) -> Result<PreparedTurn, AgentExecutionError> {
        Ok(PreparedTurn::default())
    }

    /// Executes one turn and returns its completion proposal.
    fn run_turn(&self, turn: &RunnerTurn<'_>) -> Result<RunnerOutcome, AgentExecutionError>;
}

/// Dispatches claimed turns to the registered [`SessionRunner`] for each [`RunnerKind`].
#[derive(Clone, Default)]
pub(in crate::runtime) struct RunnerRegistry {
    runners: BTreeMap<RunnerKind, Arc<dyn SessionRunner>>,
}

impl RunnerRegistry {
    /// Creates a registry pre-populated with only the built-in native runner.
    #[cfg(test)]
    pub(in crate::runtime) fn with_native() -> Self {
        let mut registry = Self::default();
        registry.register(Arc::new(super::native::NativeRunner));
        registry
    }

    /// Creates a registry populated with all built-in session runners
    /// (`native`, `claude`, and `codex`).
    pub(in crate::runtime) fn with_defaults() -> Self {
        let mut registry = Self::default();
        registry.register(Arc::new(super::native::NativeRunner));
        registry.register(Arc::new(super::external::ClaudeRunner));
        registry.register(Arc::new(super::external::CodexRunner));
        registry
    }

    /// Registers or replaces the runner implementation for its [`RunnerKind`].
    pub(super) fn register(&mut self, runner: Arc<dyn SessionRunner>) {
        self.runners.insert(runner.kind(), runner);
    }

    /// Resolves the runner for `kind`, failing explicitly when unavailable.
    pub(super) fn resolve(
        &self,
        kind: RunnerKind,
    ) -> Result<&Arc<dyn SessionRunner>, AgentExecutionError> {
        self.runners.get(&kind).ok_or_else(|| {
            execution_failed(format!(
                "runner {:?} is not available in this runtime",
                kind.as_str()
            ))
        })
    }
}
