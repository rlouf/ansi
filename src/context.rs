//! Projects typed, deliberately lossy model context from authoritative state.

use std::collections::BTreeSet;
use std::fmt::Write as _;

use serde::{Deserialize, Serialize};

use crate::contract::ActionContract;
use crate::knowledge::KnowledgeState;
use crate::observations::{
    EditRejected, EditResult, Observation, ReadResult, SearchMatch, SearchResult, StaleRevision,
    TestOutcome, TestRunResult, TestStatus, WorkspaceObserved,
};
use crate::types::{FileRef, FileSnapshot, TestRef, WorkspaceId};

const REPOSITORY_SUMMARY_LIMIT: usize = 8;
const INSPECTED_FILES_LIMIT: usize = 10;

/// Selects how much of the ambient workspace inventory is model-visible.
///
/// This choice affects only context projection. It cannot change the file and
/// test domains derived independently in [`ActionContract`].
///
/// # Examples
///
/// ```
/// use harness::context::WorkspaceView;
///
/// let view = WorkspaceView::TopLevel;
/// assert_eq!(view, WorkspaceView::TopLevel);
/// ```
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum WorkspaceView {
    /// Omits the ambient workspace inventory from model context.
    None,
    /// Shows a bounded, deduplicated list of top-level workspace entries.
    TopLevel,
    /// Shows every currently observed file path.
    Full,
}

/// Selects the model-visible rendering of typed observations.
///
/// Neither rendering is authoritative or parsed back into knowledge.
///
/// # Examples
///
/// ```
/// use harness::context::ObservationFormat;
///
/// let format = ObservationFormat::NativeLike;
/// assert_eq!(format, ObservationFormat::NativeLike);
/// ```
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ObservationFormat {
    /// Uses tagged JSON, summarizing ambient workspace domains rather than expanding them.
    Structured,
    /// Uses deterministic command-like prose derived from typed observations.
    NativeLike,
}

/// Configures one reproducible model-context projection.
///
/// A zero observation-history limit omits prior observations. The default
/// preserves the original bounded top-level projection and does not add history.
///
/// # Examples
///
/// ```
/// use harness::context::{ContextConfig, ObservationFormat, WorkspaceView};
///
/// let config = ContextConfig::new(WorkspaceView::Full, 3, ObservationFormat::NativeLike);
/// assert_eq!(config.workspace_view(), WorkspaceView::Full);
/// assert_eq!(config.history_observations(), 3);
/// ```
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ContextConfig {
    workspace_view: WorkspaceView,
    history_observations: usize,
    observation_format: ObservationFormat,
}

impl ContextConfig {
    /// Creates one closed context configuration.
    #[must_use]
    pub const fn new(
        workspace_view: WorkspaceView,
        history_observations: usize,
        observation_format: ObservationFormat,
    ) -> Self {
        Self {
            workspace_view,
            history_observations,
            observation_format,
        }
    }

    /// Returns the ambient workspace projection policy.
    #[must_use]
    pub const fn workspace_view(&self) -> WorkspaceView {
        self.workspace_view
    }

    /// Returns the maximum number of recent observations shown.
    #[must_use]
    pub const fn history_observations(&self) -> usize {
        self.history_observations
    }

    /// Returns the selected observation rendering.
    #[must_use]
    pub const fn observation_format(&self) -> ObservationFormat {
        self.observation_format
    }
}

impl Default for ContextConfig {
    fn default() -> Self {
        Self::new(WorkspaceView::TopLevel, 0, ObservationFormat::Structured)
    }
}

/// Stores a bounded list without mixing omission prose into its entries.
///
/// # Examples
///
/// ```
/// use harness::context::{ContextConfig, ContextBlock, ObservationFormat, WorkspaceView};
/// use harness::context::project_context;
/// use harness::knowledge::KnowledgeState;
///
/// let context = project_context(
///     "Inspect the repository",
///     &KnowledgeState::default(),
///     &[],
///     &ContextConfig::new(WorkspaceView::Full, 0, ObservationFormat::Structured),
/// );
/// for block in context.blocks() {
///     match block {
///         ContextBlock::Task(_task) => {}
///         ContextBlock::Workspace(entries) => assert_eq!(entries.omitted(), 0),
///         ContextBlock::InspectedFiles(_entries) => {}
///         ContextBlock::History(_history) => {}
///     }
/// }
/// ```
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ContextEntries {
    entries: Vec<String>,
    omitted: usize,
}

impl ContextEntries {
    /// Returns the projected entries in deterministic order.
    #[must_use]
    pub fn entries(&self) -> &[String] {
        &self.entries
    }

    /// Returns how many source entries were omitted.
    #[must_use]
    pub const fn omitted(&self) -> usize {
        self.omitted
    }
}

/// Borrows one ordered observation and its exact-turn label resolver.
///
/// This value is projector input only. The resulting [`ModelContext`] retains
/// rendered text, not the complete semantic contract.
///
/// # Examples
///
/// ```
/// use harness::context::ContextObservation;
/// use harness::contract::build_action_contract;
/// use harness::knowledge::KnowledgeState;
/// use harness::observations::{Observation, SearchResult};
/// use harness::types::WorkspaceId;
///
/// let workspace_id = WorkspaceId::new("workspace");
/// let observation = Observation::SearchResult(SearchResult {
///     query: "retry".to_owned(),
///     matches: Vec::new(),
/// });
/// let contract = build_action_contract(&KnowledgeState::default());
/// let item = ContextObservation::new(1, &workspace_id, &observation, &contract);
/// assert_eq!(item.iteration(), 1);
/// ```
#[derive(Debug, Clone, Copy)]
pub struct ContextObservation<'a> {
    iteration: usize,
    workspace_id: &'a WorkspaceId,
    observation: &'a Observation,
    contract: &'a ActionContract,
}

impl<'a> ContextObservation<'a> {
    /// Creates one borrowed trajectory item for projection.
    #[must_use]
    pub const fn new(
        iteration: usize,
        workspace_id: &'a WorkspaceId,
        observation: &'a Observation,
        contract: &'a ActionContract,
    ) -> Self {
        Self {
            iteration,
            workspace_id,
            observation,
            contract,
        }
    }

    /// Returns the original one-based harness iteration.
    #[must_use]
    pub const fn iteration(&self) -> usize {
        self.iteration
    }
}

/// Stores one rendered observation in model-visible history.
///
/// # Examples
///
/// ```
/// use harness::context::{ContextBlock, ContextConfig, ContextObservation, ObservationFormat,
///     WorkspaceView, project_context};
/// use harness::contract::build_action_contract;
/// use harness::knowledge::KnowledgeState;
/// use harness::observations::{Observation, SearchResult, WorkspaceObserved};
/// use harness::types::{WorkspaceId, WorkspaceRevision};
///
/// let workspace_id = WorkspaceId::new("workspace");
/// let state = harness::knowledge::reduce_knowledge(
///     KnowledgeState::default(),
///     WorkspaceObserved::new(
///         workspace_id.clone(),
///         "/workspace",
///         WorkspaceRevision::new("revision"),
///         Vec::new(),
///         Vec::new(),
///         Vec::new(),
///     ),
/// );
/// let observation = Observation::SearchResult(SearchResult {
///     query: "retry".to_owned(),
///     matches: Vec::new(),
/// });
/// let contract = build_action_contract(&state);
/// let history = [ContextObservation::new(1, &workspace_id, &observation, &contract)];
/// let context = project_context(
///     "Inspect",
///     &state,
///     &history,
///     &ContextConfig::new(WorkspaceView::None, 1, ObservationFormat::Structured),
/// );
/// let observation = context.blocks().iter().find_map(|block| match block {
///     ContextBlock::History(history) => history.observations().first(),
///     ContextBlock::Task(_task) => None,
///     ContextBlock::Workspace(_workspace) => None,
///     ContextBlock::InspectedFiles(_files) => None,
/// }).expect("the configured history should be present");
/// assert_eq!(observation.iteration(), 1);
/// ```
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RenderedObservation {
    iteration: usize,
    content: String,
}

impl RenderedObservation {
    /// Returns the original one-based harness iteration.
    #[must_use]
    pub const fn iteration(&self) -> usize {
        self.iteration
    }

    /// Returns the projected model-visible content.
    #[must_use]
    pub fn content(&self) -> &str {
        &self.content
    }
}

/// Stores a bounded chronological window of rendered observations.
///
/// # Examples
///
/// ```
/// # use harness::context::{ContextBlock, ContextConfig, ContextObservation,
/// #     ObservationFormat, WorkspaceView, project_context};
/// # use harness::contract::build_action_contract;
/// # use harness::knowledge::{KnowledgeState, reduce_knowledge};
/// # use harness::observations::{Observation, SearchResult, WorkspaceObserved};
/// # use harness::types::{WorkspaceId, WorkspaceRevision};
/// # let workspace_id = WorkspaceId::new("workspace");
/// # let state = reduce_knowledge(
/// #     KnowledgeState::default(),
/// #     WorkspaceObserved::new(
/// #         workspace_id.clone(),
/// #         "/workspace",
/// #         WorkspaceRevision::new("revision"),
/// #         Vec::new(),
/// #         Vec::new(),
/// #         Vec::new(),
/// #     ),
/// # );
/// # let observation = Observation::SearchResult(SearchResult {
/// #     query: "retry".to_owned(),
/// #     matches: Vec::new(),
/// # });
/// # let contract = build_action_contract(&state);
/// # let observations = [ContextObservation::new(
/// #     1,
/// #     &workspace_id,
/// #     &observation,
/// #     &contract,
/// # )];
/// # let context = project_context(
/// #     "Inspect",
/// #     &state,
/// #     &observations,
/// #     &ContextConfig::new(WorkspaceView::None, 1, ObservationFormat::Structured),
/// # );
/// let history = context.blocks().iter().find_map(|block| match block {
///     ContextBlock::History(history) => Some(history),
///     ContextBlock::Task(_task) => None,
///     ContextBlock::Workspace(_workspace) => None,
///     ContextBlock::InspectedFiles(_files) => None,
/// }).expect("the configured history should be present");
/// assert_eq!(history.observations().len(), 1);
/// assert_eq!(history.omitted(), 0);
/// ```
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ObservationHistory {
    observations: Vec<RenderedObservation>,
    omitted: usize,
}

impl ObservationHistory {
    /// Returns retained observations in chronological order.
    #[must_use]
    pub fn observations(&self) -> &[RenderedObservation] {
        &self.observations
    }

    /// Returns how many earlier observations were omitted.
    #[must_use]
    pub const fn omitted(&self) -> usize {
        self.omitted
    }
}

/// Represents one typed block in the model-visible context sequence.
///
/// Block order is fixed by [`project_context`] so profiles cannot duplicate or
/// reorder the task independently of the semantic harness.
///
/// # Examples
///
/// ```
/// use harness::context::{ContextBlock, ContextConfig, project_context};
/// use harness::knowledge::KnowledgeState;
///
/// let context = project_context("Inspect", &KnowledgeState::default(), &[], &ContextConfig::default());
/// let first = &context.blocks()[0];
/// match first {
///     ContextBlock::Task(task) => assert_eq!(task, "Inspect"),
///     ContextBlock::Workspace(_workspace) => panic!("task must be first"),
///     ContextBlock::InspectedFiles(_files) => panic!("task must be first"),
///     ContextBlock::History(_history) => panic!("task must be first"),
/// }
/// ```
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ContextBlock {
    /// Stores the user task for every model turn.
    Task(String),
    /// Stores the selected ambient workspace inventory projection.
    Workspace(ContextEntries),
    /// Stores bounded paths whose contents were previously read.
    InspectedFiles(ContextEntries),
    /// Stores recent typed observations rendered for the model.
    History(ObservationHistory),
}

/// Stores the exact typed projection supplied to the model.
///
/// # Examples
///
/// ```
/// use harness::context::{ContextConfig, project_context};
/// use harness::knowledge::KnowledgeState;
///
/// let context = project_context("Inspect", &KnowledgeState::default(), &[], &ContextConfig::default());
/// assert_eq!(context.task(), "Inspect");
/// assert!(context.render().starts_with("Task:\nInspect\n"));
/// ```
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ModelContext {
    blocks: Vec<ContextBlock>,
}

impl ModelContext {
    /// Returns the task text supplied by the caller.
    #[must_use]
    pub fn task(&self) -> &str {
        for block in &self.blocks {
            match block {
                ContextBlock::Task(task) => return task,
                ContextBlock::Workspace(_workspace) => {}
                ContextBlock::InspectedFiles(_files) => {}
                ContextBlock::History(_history) => {}
            }
        }
        unreachable!("projected model context always contains a task block")
    }

    /// Returns the ordered typed blocks supplied to the model adapter.
    #[must_use]
    pub fn blocks(&self) -> &[ContextBlock] {
        &self.blocks
    }

    /// Renders the projection without expanding complete runtime domains.
    #[must_use]
    pub fn render(&self) -> String {
        let mut rendered = String::new();
        for block in &self.blocks {
            match block {
                ContextBlock::Task(task) => {
                    writeln!(rendered, "Task:\n{task}")
                        .expect("writing model context to a String cannot fail");
                }
                ContextBlock::Workspace(entries) => {
                    render_entries(&mut rendered, "Workspace", entries, "workspace entries");
                }
                ContextBlock::InspectedFiles(entries) => {
                    render_entries(
                        &mut rendered,
                        "Already inspected",
                        entries,
                        "inspected files",
                    );
                }
                ContextBlock::History(history) => render_history(&mut rendered, history),
            }
        }
        rendered
    }
}

/// Projects typed model context without changing authoritative state.
///
/// The action contract remains independently derived from [`KnowledgeState`].
/// History input must be ordered by harness iteration; only the most recent
/// contiguous observations for the current workspace identity are eligible.
///
/// # Examples
///
/// ```
/// use harness::context::{ContextConfig, project_context};
/// use harness::knowledge::KnowledgeState;
///
/// let state = KnowledgeState::default();
/// let context = project_context("Inspect", &state, &[], &ContextConfig::default());
/// assert_eq!(context.task(), "Inspect");
/// ```
#[must_use]
pub fn project_context(
    task: impl Into<String>,
    knowledge: &KnowledgeState,
    history: &[ContextObservation<'_>],
    config: &ContextConfig,
) -> ModelContext {
    let mut blocks = vec![ContextBlock::Task(task.into())];
    match config.workspace_view {
        WorkspaceView::None => {}
        WorkspaceView::TopLevel => {
            blocks.push(ContextBlock::Workspace(top_level_workspace(knowledge)));
        }
        WorkspaceView::Full => {
            blocks.push(ContextBlock::Workspace(full_workspace(knowledge)));
        }
    }

    let inspected = inspected_files(knowledge);
    if !inspected.entries.is_empty() {
        blocks.push(ContextBlock::InspectedFiles(inspected));
    }

    if let Some(history) = observation_history(knowledge, history, config) {
        blocks.push(ContextBlock::History(history));
    }

    ModelContext { blocks }
}

fn top_level_workspace(knowledge: &KnowledgeState) -> ContextEntries {
    let mut entries = BTreeSet::new();
    for file in knowledge.files.values() {
        let path = file.path.as_str();
        if path.contains('/') {
            let top_level = path
                .split('/')
                .next()
                .expect("a non-empty path containing a separator has a first component");
            entries.insert(format!("{top_level}/"));
        } else {
            entries.insert(path.to_owned());
        }
    }
    bounded_entries(entries, REPOSITORY_SUMMARY_LIMIT)
}

fn full_workspace(knowledge: &KnowledgeState) -> ContextEntries {
    let mut entries = Vec::new();
    for file in knowledge.files.values() {
        entries.push(file.path.as_str().to_owned());
    }
    entries.sort();
    ContextEntries {
        entries,
        omitted: 0,
    }
}

fn inspected_files(knowledge: &KnowledgeState) -> ContextEntries {
    let mut entries = BTreeSet::new();
    for (file, _revision) in knowledge.file_snapshots.keys() {
        let Some(file) = knowledge.file_catalog.get(&file.id) else {
            continue;
        };
        entries.insert(file.path.as_str().to_owned());
    }
    bounded_entries(entries, INSPECTED_FILES_LIMIT)
}

fn bounded_entries(entries: BTreeSet<String>, limit: usize) -> ContextEntries {
    let omitted = entries.len().saturating_sub(limit);
    let mut bounded = Vec::new();
    for entry in entries {
        if bounded.len() == limit {
            break;
        }
        bounded.push(entry);
    }
    ContextEntries {
        entries: bounded,
        omitted,
    }
}

fn observation_history(
    knowledge: &KnowledgeState,
    history: &[ContextObservation<'_>],
    config: &ContextConfig,
) -> Option<ObservationHistory> {
    if config.history_observations == 0 {
        return None;
    }
    let workspace_id = knowledge.workspace_id.as_ref()?;

    let mut current_workspace = Vec::new();
    for item in history.iter().rev() {
        if item.workspace_id != workspace_id {
            break;
        }
        current_workspace.push(*item);
    }
    current_workspace.reverse();
    if current_workspace.is_empty() {
        return None;
    }

    let omitted = current_workspace
        .len()
        .saturating_sub(config.history_observations);
    let mut observations = Vec::new();
    for item in &current_workspace[omitted..] {
        observations.push(RenderedObservation {
            iteration: item.iteration,
            content: render_observation(item.observation, item.contract, config.observation_format),
        });
    }
    Some(ObservationHistory {
        observations,
        omitted,
    })
}

fn render_entries(
    rendered: &mut String,
    heading: &str,
    entries: &ContextEntries,
    omitted_label: &str,
) {
    writeln!(rendered, "{heading}:").expect("writing model context to a String cannot fail");
    for entry in &entries.entries {
        writeln!(rendered, "{entry}").expect("writing model context to a String cannot fail");
    }
    if entries.omitted > 0 {
        writeln!(rendered, "... {} more {omitted_label}", entries.omitted)
            .expect("writing model context to a String cannot fail");
    }
}

fn render_history(rendered: &mut String, history: &ObservationHistory) {
    rendered.push_str("Recent observations:\n");
    if history.omitted > 0 {
        writeln!(
            rendered,
            "... {} earlier observations omitted",
            history.omitted
        )
        .expect("writing model context to a String cannot fail");
    }
    for observation in &history.observations {
        writeln!(rendered, "Turn {}:", observation.iteration)
            .expect("writing model context to a String cannot fail");
        rendered.push_str(&observation.content);
        if !observation.content.ends_with('\n') {
            rendered.push('\n');
        }
    }
}

fn render_observation(
    observation: &Observation,
    contract: &ActionContract,
    format: ObservationFormat,
) -> String {
    match format {
        ObservationFormat::Structured => render_structured_observation(observation),
        ObservationFormat::NativeLike => render_native_observation(observation, contract),
    }
}

#[derive(Serialize)]
struct StructuredWorkspaceObservation<'a> {
    observation: &'static str,
    root: &'a str,
    workspace_revision: &'a crate::types::WorkspaceRevision,
    file_count: usize,
    editable_file_count: usize,
    test_count: usize,
}

fn render_structured_observation(observation: &Observation) -> String {
    match observation {
        Observation::WorkspaceObserved(observation) => {
            let WorkspaceObserved {
                workspace_id: _workspace_id,
                root,
                workspace_revision,
                files,
                editable_files,
                tests,
            } = observation;
            serde_json::to_string(&StructuredWorkspaceObservation {
                observation: "workspace_observed",
                root,
                workspace_revision,
                file_count: files.len(),
                editable_file_count: editable_files.len(),
                test_count: tests.len(),
            })
            .expect("typed workspace summaries contain only serializable values")
        }
        Observation::ReadResult(_read) => render_structured_executor_observation(observation),
        Observation::SearchResult(_search) => render_structured_executor_observation(observation),
        Observation::EditResult(_edit) => render_structured_executor_observation(observation),
        Observation::TestRunResult(_tests) => render_structured_executor_observation(observation),
        Observation::StaleRevision(_stale) => render_structured_executor_observation(observation),
        Observation::EditRejected(_rejected) => render_structured_executor_observation(observation),
    }
}

fn render_structured_executor_observation(observation: &Observation) -> String {
    serde_json::to_string(observation)
        .expect("typed executor observations contain only serializable values")
}

fn render_native_observation(observation: &Observation, contract: &ActionContract) -> String {
    let mut rendered = String::new();
    match observation {
        Observation::WorkspaceObserved(observation) => {
            let WorkspaceObserved {
                workspace_id: _workspace_id,
                root,
                workspace_revision,
                files,
                editable_files: _editable_files,
                tests,
            } = observation;
            write!(
                rendered,
                "Observed {root} at {workspace_revision}: {} files, {} tests.",
                files.len(),
                tests.len()
            )
            .expect("writing an observation to a String cannot fail");
        }
        Observation::ReadResult(observation) => {
            let ReadResult { snapshot } = observation;
            let FileSnapshot {
                file,
                revision,
                content,
            } = snapshot;
            let label = file_label(contract, *file);
            write!(rendered, "$ cat {label}\n{content}\n[revision {revision}]")
                .expect("writing an observation to a String cannot fail");
        }
        Observation::SearchResult(observation) => {
            let SearchResult { query, matches } = observation;
            writeln!(rendered, "$ rg {query}")
                .expect("writing an observation to a String cannot fail");
            for search_match in matches {
                let SearchMatch {
                    file,
                    revision: _revision,
                    line_number,
                    line,
                } = search_match;
                let label = file_label(contract, *file);
                writeln!(rendered, "{label}:{line_number}:{line}")
                    .expect("writing an observation to a String cannot fail");
            }
        }
        Observation::EditResult(observation) => {
            let EditResult {
                file,
                previous_revision,
                new_revision,
                workspace_revision,
            } = observation;
            let label = file_label(contract, *file);
            write!(
                rendered,
                "Edited {label}: {previous_revision} -> {new_revision} (workspace {workspace_revision})."
            )
            .expect("writing an observation to a String cannot fail");
        }
        Observation::TestRunResult(observation) => {
            let TestRunResult {
                outcomes,
                workspace_revision,
            } = observation;
            for outcome in outcomes {
                let TestOutcome {
                    test,
                    status,
                    detail,
                } = outcome;
                let label = test_label(contract, *test);
                let status = test_status(*status);
                writeln!(rendered, "{label}: {status}")
                    .expect("writing an observation to a String cannot fail");
                if !detail.is_empty() {
                    writeln!(rendered, "{detail}")
                        .expect("writing an observation to a String cannot fail");
                }
            }
            write!(rendered, "workspace revision: {workspace_revision}")
                .expect("writing an observation to a String cannot fail");
        }
        Observation::StaleRevision(observation) => {
            let StaleRevision {
                file,
                expected_revision,
                actual_revision,
                workspace_revision,
            } = observation;
            let label = file_label(contract, *file);
            write!(
                rendered,
                "Stale edit for {label}: expected {expected_revision}, actual {actual_revision:?} (workspace {workspace_revision})."
            )
            .expect("writing an observation to a String cannot fail");
        }
        Observation::EditRejected(observation) => {
            let EditRejected {
                file,
                revision,
                reason,
            } = observation;
            let label = file_label(contract, *file);
            write!(
                rendered,
                "Edit rejected for {label} at {revision}: {reason:?}."
            )
            .expect("writing an observation to a String cannot fail");
        }
    }
    rendered
}

fn file_label(contract: &ActionContract, file: FileRef) -> String {
    let Some(path) = contract.readable_file_labels.get(&file) else {
        return file.to_string();
    };
    path.as_str().to_owned()
}

fn test_label(contract: &ActionContract, test: TestRef) -> String {
    let Some(name) = contract.runnable_test_labels.get(&test) else {
        return test.to_string();
    };
    name.clone()
}

const fn test_status(status: TestStatus) -> &'static str {
    match status {
        TestStatus::Passed => "passed",
        TestStatus::Failed => "failed",
        TestStatus::Error => "error",
    }
}
