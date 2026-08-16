//! Derives the exact semantic action space from authoritative knowledge.

use std::collections::{BTreeMap, BTreeSet};
use std::error::Error;
use std::fmt;

use serde::{Deserialize, Serialize};

use crate::actions::{Action, ActionKind, FinishStatus};
use crate::knowledge::KnowledgeState;
use crate::types::{FileRef, FileSnapshot, RelativePath, Revision, TestRef};

/// Refines an edit to the only currently valid revision and search source.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct EditFileDomain {
    /// Stores the exact revision against which edits may be generated.
    pub revision: Revision,
    /// Stores the authoritative content from which search values are derived.
    pub snapshot: FileSnapshot,
}

/// Selects whether one canonical tool is inherited, hidden, or narrowed.
///
/// # Examples
///
/// ```
/// use harness::contract::{ReadConstraints, ToolRule};
///
/// let rule: ToolRule<ReadConstraints> = ToolRule::Inherit;
/// assert_eq!(rule, ToolRule::Inherit);
/// ```
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(
    tag = "disposition",
    content = "constraints",
    rename_all = "snake_case"
)]
pub enum ToolRule<T> {
    /// Preserves the complete mandatory semantic domain.
    #[default]
    Inherit,
    /// Removes the tool from the model-visible action space.
    Disabled,
    /// Intersects the semantic domain with additional constraints.
    Refine(T),
}

/// Selects every semantically valid value or one exact allowlist.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(tag = "selection", content = "values", rename_all = "snake_case")]
pub enum Selection<T: Ord> {
    /// Preserves every semantically valid value.
    #[default]
    AnyValid,
    /// Retains only the listed values after strict reference validation.
    Only(BTreeSet<T>),
}

/// Selects the valid members and required shape of a collection argument.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(tag = "selection", content = "values", rename_all = "snake_case")]
pub enum CollectionSelection<T: Ord> {
    /// Permits any unique subset of the semantic domain.
    #[default]
    AnySubset,
    /// Permits any unique subset of the listed semantic values.
    SubsetOf(BTreeSet<T>),
    /// Requires exactly the listed semantic values without duplicates.
    Exactly(BTreeSet<T>),
}

/// Narrows a string argument by finite values and character-count bounds.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct StringConstraints {
    /// Selects any valid string or one finite value set.
    pub values: Selection<String>,
    /// Stores the optional inclusive minimum Unicode scalar value count.
    pub min_chars: Option<usize>,
    /// Stores the optional inclusive maximum Unicode scalar value count.
    pub max_chars: Option<usize>,
}

impl StringConstraints {
    /// Creates inclusive character-count bounds without restricting exact values.
    ///
    /// # Examples
    ///
    /// ```
    /// use harness::contract::{Selection, StringConstraints};
    ///
    /// let constraints = StringConstraints::bounded(1, 500);
    /// assert_eq!(constraints.values, Selection::AnyValid);
    /// assert_eq!(constraints.min_chars, Some(1));
    /// assert_eq!(constraints.max_chars, Some(500));
    /// ```
    #[must_use]
    pub const fn bounded(min_chars: usize, max_chars: usize) -> Self {
        Self {
            values: Selection::AnyValid,
            min_chars: Some(min_chars),
            max_chars: Some(max_chars),
        }
    }
}

/// Narrows the readable file domain.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct ReadConstraints {
    /// Selects readable file references.
    pub files: Selection<FileRef>,
}

/// Narrows the search query domain.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct SearchConstraints {
    /// Narrows non-empty search query text.
    pub query: StringConstraints,
}

/// Narrows editable files and model-owned edit strings.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct EditConstraints {
    /// Selects files already editable under the semantic contract.
    pub files: Selection<FileRef>,
    /// Narrows the mandatory unique non-empty search text.
    pub search: StringConstraints,
    /// Narrows replacement text without changing revision semantics.
    pub replacement: StringConstraints,
}

/// Narrows the runnable test collection.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RunTestsConstraints {
    /// Selects allowed or exactly required discovered tests.
    pub tests: CollectionSelection<TestRef>,
    /// Stores the policy-requested minimum unique test count.
    pub min_tests: usize,
    /// Stores the optional policy-requested maximum unique test count.
    pub max_tests: Option<usize>,
}

impl Default for RunTestsConstraints {
    fn default() -> Self {
        Self {
            tests: CollectionSelection::AnySubset,
            min_tests: 1,
            max_tests: None,
        }
    }
}

/// Narrows completion statuses and summary text.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct FinishConstraints {
    /// Selects statuses already supported by mandatory evidence rules.
    pub statuses: Selection<FinishStatus>,
    /// Narrows the human-readable completion summary.
    pub summary: StringConstraints,
}

/// Describes every policy-controlled narrowing for one turn.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct ActionSpaceRefinement {
    /// Controls the canonical read action.
    pub read: ToolRule<ReadConstraints>,
    /// Controls the canonical search action.
    pub search: ToolRule<SearchConstraints>,
    /// Controls the canonical edit action.
    pub edit: ToolRule<EditConstraints>,
    /// Controls the canonical test action.
    pub run_tests: ToolRule<RunTestsConstraints>,
    /// Controls the canonical finish action.
    pub finish: ToolRule<FinishConstraints>,
}

/// Stores one normalized string domain shared by compilers and validators.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StringDomain {
    /// Stores a finite exact value domain, or no set for any bounded string.
    pub values: Option<BTreeSet<String>>,
    /// Stores the inclusive minimum Unicode scalar value count.
    pub min_chars: usize,
    /// Stores the optional inclusive maximum Unicode scalar value count.
    pub max_chars: Option<usize>,
}

impl StringDomain {
    /// Returns whether text belongs to this normalized domain.
    #[must_use]
    pub fn allows(&self, value: &str) -> bool {
        let chars = char_count(value);
        if chars < self.min_chars {
            return false;
        }
        if let Some(max_chars) = self.max_chars
            && chars > max_chars
        {
            return false;
        }
        let Some(values) = &self.values else {
            return true;
        };
        values.contains(value)
    }
}

/// Stores the normalized readable file domain.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct EffectiveReadDomain {
    /// Stores the allowed current file references.
    pub files: Vec<FileRef>,
    /// Stores the authoritative surface label for each allowed file.
    pub labels: BTreeMap<FileRef, RelativePath>,
}

/// Stores the normalized search argument domain.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct EffectiveSearchDomain {
    /// Stores the normalized non-empty query domain.
    pub query: StringDomain,
}

/// Stores the normalized edit argument domain.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct EffectiveEditDomain {
    /// Stores selected semantic edit domains keyed by file reference.
    pub files: BTreeMap<FileRef, EditFileDomain>,
    /// Stores the authoritative surface label for each selected file.
    pub labels: BTreeMap<FileRef, RelativePath>,
    /// Stores policy search constraints in addition to per-file uniqueness.
    pub search: StringDomain,
    /// Stores the normalized replacement text domain.
    pub replacement: StringDomain,
}

/// Stores the normalized test collection domain.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct EffectiveRunTestsDomain {
    /// Stores allowed discovered tests in authoritative surface order.
    pub tests: Vec<TestRef>,
    /// Stores the authoritative surface label for each allowed test.
    pub labels: BTreeMap<TestRef, String>,
    /// Stores tests that every valid action must contain.
    pub required: BTreeSet<TestRef>,
    /// Stores the inclusive minimum unique test count.
    pub min_tests: usize,
    /// Stores the inclusive maximum unique test count.
    pub max_tests: usize,
}

/// Stores the normalized completion domain.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct EffectiveFinishDomain {
    /// Stores completion statuses supported by semantics and policy.
    pub statuses: Vec<FinishStatus>,
    /// Stores the normalized completion summary domain.
    pub summary: StringDomain,
}

/// Describes the fully resolved action space presented and enforced for one turn.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct EffectiveActionContract {
    /// Stores the visible read domain, or absence when reading is hidden.
    pub read: Option<EffectiveReadDomain>,
    /// Stores the visible search domain, or absence when searching is hidden.
    pub search: Option<EffectiveSearchDomain>,
    /// Stores the visible edit domain, or absence when editing is hidden.
    pub edit: Option<EffectiveEditDomain>,
    /// Stores the visible test domain, or absence when testing is hidden.
    pub run_tests: Option<EffectiveRunTestsDomain>,
    /// Stores the visible completion domain, or absence when finishing is hidden.
    pub finish: Option<EffectiveFinishDomain>,
}

impl EffectiveActionContract {
    /// Validates one canonical action against the normalized effective domain.
    #[must_use]
    pub fn allows(&self, action: &Action) -> bool {
        match action {
            Action::Read(read) => {
                let Some(domain) = &self.read else {
                    return false;
                };
                domain.files.contains(&read.file)
            }
            Action::Search(search) => {
                let Some(domain) = &self.search else {
                    return false;
                };
                domain.query.allows(&search.query)
            }
            Action::Edit(edit) => {
                let Some(domain) = &self.edit else {
                    return false;
                };
                let Some(file) = domain.files.get(&edit.file) else {
                    return false;
                };
                if edit.base_revision != file.revision {
                    return false;
                }
                if !domain.search.allows(&edit.search)
                    || !domain.replacement.allows(&edit.replacement)
                {
                    return false;
                }
                unique_substring(&file.snapshot.content, &edit.search)
            }
            Action::RunTests(run) => {
                let Some(domain) = &self.run_tests else {
                    return false;
                };
                let mut selected = BTreeSet::new();
                for test in &run.tests {
                    if !domain.tests.contains(test) || !selected.insert(*test) {
                        return false;
                    }
                }
                if selected.len() < domain.min_tests || selected.len() > domain.max_tests {
                    return false;
                }
                for required in &domain.required {
                    if !selected.contains(required) {
                        return false;
                    }
                }
                true
            }
            Action::Finish(finish) => {
                let Some(domain) = &self.finish else {
                    return false;
                };
                domain.statuses.contains(&finish.status) && domain.summary.allows(&finish.summary)
            }
        }
    }
}

/// Retains every input and output of monotone policy resolution.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PolicyResolution {
    /// Stores the mandatory semantic contract before policy narrowing.
    pub semantic: ActionContract,
    /// Stores the policy-authored narrowing request.
    pub refinement: ActionSpaceRefinement,
    /// Stores the normalized action space used for generation and validation.
    pub effective: EffectiveActionContract,
}

/// Identifies one closed argument field for typed refinement diagnostics.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ConstraintField {
    /// Identifies `Read.files`.
    ReadFiles,
    /// Identifies `Search.query`.
    SearchQuery,
    /// Identifies `Edit.files`.
    EditFiles,
    /// Identifies `Edit.search`.
    EditSearch,
    /// Identifies `Edit.replacement`.
    EditReplacement,
    /// Identifies `RunTests.tests`.
    RunTestsTests,
    /// Identifies `Finish.statuses`.
    FinishStatuses,
    /// Identifies `Finish.summary`.
    FinishSummary,
}

/// Reports why a policy refinement could not produce one effective contract.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "error", content = "value", rename_all = "snake_case")]
pub enum RefinementError {
    /// Reports a policy-selected file outside the corresponding semantic domain.
    UnknownFile(FileRef),
    /// Reports a policy-selected test outside the semantic test domain.
    UnknownTest(TestRef),
    /// Reports a completion status withheld by mandatory evidence rules.
    UnknownFinishStatus(FinishStatus),
    /// Reports an explicitly finite value domain with no values.
    EmptySelection {
        /// Identifies the empty argument domain.
        field: ConstraintField,
    },
    /// Reports contradictory inclusive string bounds.
    InvalidStringBounds {
        /// Identifies the string argument with contradictory bounds.
        field: ConstraintField,
    },
    /// Reports contradictory or unsatisfiable test cardinality.
    InvalidCardinality,
    /// Reports a refined tool with no valid action after semantic intersection.
    EmptyToolDomain {
        /// Identifies the tool whose refined domain is empty.
        action: ActionKind,
    },
    /// Reports a plan that hides or empties every canonical action.
    EmptyActionSpace,
}

impl fmt::Display for RefinementError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::UnknownFile(file) => write!(formatter, "policy selected unknown file {file}"),
            Self::UnknownTest(test) => write!(formatter, "policy selected unknown test {test}"),
            Self::UnknownFinishStatus(status) => {
                write!(
                    formatter,
                    "policy selected unavailable finish status {status:?}"
                )
            }
            Self::EmptySelection { field } => {
                write!(formatter, "policy selected an empty {field:?} domain")
            }
            Self::InvalidStringBounds { field } => {
                write!(formatter, "policy supplied invalid bounds for {field:?}")
            }
            Self::InvalidCardinality => {
                formatter.write_str("policy supplied invalid test cardinality")
            }
            Self::EmptyToolDomain { action } => {
                write!(formatter, "policy refinement empties the {action:?} action")
            }
            Self::EmptyActionSpace => formatter.write_str("policy refinement empties all actions"),
        }
    }
}

impl Error for RefinementError {}

/// Describes the semantic actions and runtime-refined values valid for one turn.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ActionContract {
    /// Stores every current file reference that a read may select.
    pub readable_files: Vec<FileRef>,
    /// Stores the authoritative model-facing path for every readable file.
    pub readable_file_labels: BTreeMap<FileRef, RelativePath>,
    /// Stores current read snapshots that an edit may select.
    pub editable_files: BTreeMap<FileRef, EditFileDomain>,
    /// Stores every discovered test reference that a test run may select.
    pub runnable_tests: Vec<TestRef>,
    /// Stores the authoritative model-facing name for every runnable test.
    pub runnable_test_labels: BTreeMap<TestRef, String>,
    /// Stores explicit completion statuses supported by current evidence policy.
    pub finish_statuses: Vec<FinishStatus>,
    /// Reports whether lazy non-empty searches are currently supported.
    pub can_search: bool,
}

impl ActionContract {
    /// Returns every file in the current read runtime domain.
    #[must_use]
    pub fn readable_files(&self) -> &[FileRef] {
        &self.readable_files
    }

    /// Validates one typed action against all current runtime refinements.
    #[must_use]
    pub fn allows(&self, action: &Action) -> bool {
        match action {
            Action::Read(read) => self.readable_files.contains(&read.file),
            Action::Search(search) => self.can_search && !search.query.is_empty(),
            Action::Edit(edit) => {
                let Some(domain) = self.editable_files.get(&edit.file) else {
                    return false;
                };
                if edit.base_revision != domain.revision || edit.search.is_empty() {
                    return false;
                }
                unique_substring(&domain.snapshot.content, &edit.search)
            }
            Action::RunTests(run) => {
                if run.tests.is_empty() {
                    return false;
                }
                let mut selected = BTreeSet::new();
                for test in &run.tests {
                    if !self.runnable_tests.contains(test) || !selected.insert(*test) {
                        return false;
                    }
                }
                true
            }
            Action::Finish(finish) => self.finish_statuses.contains(&finish.status),
        }
    }
}

/// Derives one turn's semantic action contract from authoritative knowledge.
#[must_use]
pub fn build_action_contract(knowledge: &KnowledgeState) -> ActionContract {
    let mut readable = Vec::new();
    for file in knowledge.files.values() {
        readable.push(file);
    }
    readable.sort_by(|left, right| left.path.cmp(&right.path));
    let mut readable_files = Vec::new();
    let mut readable_file_labels = BTreeMap::new();
    for file in readable {
        readable_files.push(file.reference);
        readable_file_labels.insert(file.reference, file.path.clone());
    }

    let mut editable_files = BTreeMap::new();
    for file in &knowledge.editable_files {
        let Some(current_revision) = knowledge.current_revisions.get(file) else {
            continue;
        };
        let key = (*file, current_revision.clone());
        let Some(snapshot) = knowledge.file_snapshots.get(&key) else {
            continue;
        };
        editable_files.insert(
            *file,
            EditFileDomain {
                revision: current_revision.clone(),
                snapshot: snapshot.clone(),
            },
        );
    }

    let mut runnable = Vec::new();
    for test in knowledge.discovered_tests.values() {
        runnable.push(test);
    }
    runnable.sort_by(|left, right| left.name.cmp(&right.name));
    let mut runnable_tests = Vec::new();
    let mut runnable_test_labels = BTreeMap::new();
    for test in runnable {
        runnable_tests.push(test.reference);
        runnable_test_labels.insert(test.reference, test.name.clone());
    }

    let mut finish_statuses = vec![FinishStatus::NoChangeRequired, FinishStatus::Blocked];
    let passing_current_evidence = knowledge.test_runs.iter().any(|run| {
        knowledge.workspace_revision.as_ref() == Some(&run.workspace_revision) && run.passed()
    });
    if passing_current_evidence {
        finish_statuses.insert(0, FinishStatus::Fixed);
    }

    ActionContract {
        readable_files,
        readable_file_labels,
        editable_files,
        runnable_tests,
        runnable_test_labels,
        finish_statuses,
        can_search: !knowledge.files.is_empty(),
    }
}

/// Resolves one monotone policy refinement against mandatory semantic validity.
///
/// # Errors
///
/// Returns [`RefinementError`] when the policy references unavailable values,
/// supplies contradictory constraints, empties a refined tool, or leaves no
/// valid action.
pub fn resolve_refinement(
    semantic: &ActionContract,
    refinement: &ActionSpaceRefinement,
) -> Result<PolicyResolution, RefinementError> {
    let effective = EffectiveActionContract {
        read: resolve_read(semantic, &refinement.read)?,
        search: resolve_search(semantic, &refinement.search)?,
        edit: resolve_edit(semantic, &refinement.edit)?,
        run_tests: resolve_run_tests(semantic, &refinement.run_tests)?,
        finish: resolve_finish(semantic, &refinement.finish)?,
    };
    if effective.read.is_none()
        && effective.search.is_none()
        && effective.edit.is_none()
        && effective.run_tests.is_none()
        && effective.finish.is_none()
    {
        return Err(RefinementError::EmptyActionSpace);
    }
    Ok(PolicyResolution {
        semantic: semantic.clone(),
        refinement: refinement.clone(),
        effective,
    })
}

fn resolve_read(
    semantic: &ActionContract,
    rule: &ToolRule<ReadConstraints>,
) -> Result<Option<EffectiveReadDomain>, RefinementError> {
    match rule {
        ToolRule::Disabled => Ok(None),
        ToolRule::Inherit => {
            if semantic.readable_files.is_empty() {
                return Ok(None);
            }
            Ok(Some(EffectiveReadDomain {
                files: semantic.readable_files.clone(),
                labels: labels_for_files(&semantic.readable_files, &semantic.readable_file_labels),
            }))
        }
        ToolRule::Refine(constraints) => {
            let files = select_files(
                &semantic.readable_files,
                &constraints.files,
                ConstraintField::ReadFiles,
            )?;
            if files.is_empty() {
                return Err(RefinementError::EmptyToolDomain {
                    action: ActionKind::Read,
                });
            }
            let labels = labels_for_files(&files, &semantic.readable_file_labels);
            Ok(Some(EffectiveReadDomain { files, labels }))
        }
    }
}

fn resolve_search(
    semantic: &ActionContract,
    rule: &ToolRule<SearchConstraints>,
) -> Result<Option<EffectiveSearchDomain>, RefinementError> {
    match rule {
        ToolRule::Disabled => Ok(None),
        ToolRule::Inherit => {
            if !semantic.can_search {
                return Ok(None);
            }
            Ok(Some(EffectiveSearchDomain {
                query: StringDomain {
                    values: None,
                    min_chars: 1,
                    max_chars: None,
                },
            }))
        }
        ToolRule::Refine(constraints) => {
            if !semantic.can_search {
                return Err(RefinementError::EmptyToolDomain {
                    action: ActionKind::Search,
                });
            }
            let query = normalize_string(
                &constraints.query,
                1,
                ActionKind::Search,
                ConstraintField::SearchQuery,
            )?;
            Ok(Some(EffectiveSearchDomain { query }))
        }
    }
}

fn resolve_edit(
    semantic: &ActionContract,
    rule: &ToolRule<EditConstraints>,
) -> Result<Option<EffectiveEditDomain>, RefinementError> {
    match rule {
        ToolRule::Disabled => Ok(None),
        ToolRule::Inherit => {
            if semantic.editable_files.is_empty() {
                return Ok(None);
            }
            let domain = EffectiveEditDomain {
                files: semantic.editable_files.clone(),
                labels: labels_for_edit_files(semantic, &semantic.editable_files),
                search: StringDomain {
                    values: None,
                    min_chars: 1,
                    max_chars: None,
                },
                replacement: StringDomain {
                    values: None,
                    min_chars: 0,
                    max_chars: None,
                },
            };
            if !edit_domain_has_action(&domain) {
                return Ok(None);
            }
            Ok(Some(domain))
        }
        ToolRule::Refine(constraints) => {
            let files = select_edit_files(semantic, &constraints.files)?;
            if files.is_empty() {
                return Err(RefinementError::EmptyToolDomain {
                    action: ActionKind::Edit,
                });
            }
            let mut search = normalize_string(
                &constraints.search,
                1,
                ActionKind::Edit,
                ConstraintField::EditSearch,
            )?;
            retain_feasible_search_values(&mut search, &files);
            let replacement = normalize_string(
                &constraints.replacement,
                0,
                ActionKind::Edit,
                ConstraintField::EditReplacement,
            )?;
            let domain = EffectiveEditDomain {
                labels: labels_for_edit_files(semantic, &files),
                files,
                search,
                replacement,
            };
            if !edit_domain_has_action(&domain) {
                return Err(RefinementError::EmptyToolDomain {
                    action: ActionKind::Edit,
                });
            }
            Ok(Some(domain))
        }
    }
}

fn resolve_run_tests(
    semantic: &ActionContract,
    rule: &ToolRule<RunTestsConstraints>,
) -> Result<Option<EffectiveRunTestsDomain>, RefinementError> {
    match rule {
        ToolRule::Disabled => Ok(None),
        ToolRule::Inherit => {
            if semantic.runnable_tests.is_empty() {
                return Ok(None);
            }
            Ok(Some(EffectiveRunTestsDomain {
                tests: semantic.runnable_tests.clone(),
                labels: labels_for_tests(&semantic.runnable_tests, &semantic.runnable_test_labels),
                required: BTreeSet::new(),
                min_tests: 1,
                max_tests: semantic.runnable_tests.len(),
            }))
        }
        ToolRule::Refine(constraints) => {
            if let Some(max_tests) = constraints.max_tests
                && constraints.min_tests > max_tests
            {
                return Err(RefinementError::InvalidCardinality);
            }
            let (tests, required) = select_tests(semantic, &constraints.tests)?;
            if tests.is_empty() {
                return Err(RefinementError::EmptyToolDomain {
                    action: ActionKind::RunTests,
                });
            }
            let mut min_tests = constraints.min_tests.max(1);
            min_tests = min_tests.max(required.len());
            let requested_max = constraints.max_tests.unwrap_or(tests.len());
            let max_tests = requested_max.min(tests.len());
            if min_tests > max_tests {
                return Err(RefinementError::InvalidCardinality);
            }
            let labels = labels_for_tests(&tests, &semantic.runnable_test_labels);
            Ok(Some(EffectiveRunTestsDomain {
                tests,
                labels,
                required,
                min_tests,
                max_tests,
            }))
        }
    }
}

fn resolve_finish(
    semantic: &ActionContract,
    rule: &ToolRule<FinishConstraints>,
) -> Result<Option<EffectiveFinishDomain>, RefinementError> {
    match rule {
        ToolRule::Disabled => Ok(None),
        ToolRule::Inherit => {
            if semantic.finish_statuses.is_empty() {
                return Ok(None);
            }
            Ok(Some(EffectiveFinishDomain {
                statuses: semantic.finish_statuses.clone(),
                summary: StringDomain {
                    values: None,
                    min_chars: 0,
                    max_chars: None,
                },
            }))
        }
        ToolRule::Refine(constraints) => {
            let statuses = select_finish_statuses(semantic, &constraints.statuses)?;
            if statuses.is_empty() {
                return Err(RefinementError::EmptyToolDomain {
                    action: ActionKind::Finish,
                });
            }
            let summary = normalize_string(
                &constraints.summary,
                0,
                ActionKind::Finish,
                ConstraintField::FinishSummary,
            )?;
            Ok(Some(EffectiveFinishDomain { statuses, summary }))
        }
    }
}

fn select_files(
    semantic: &[FileRef],
    selection: &Selection<FileRef>,
    field: ConstraintField,
) -> Result<Vec<FileRef>, RefinementError> {
    match selection {
        Selection::AnyValid => Ok(semantic.to_vec()),
        Selection::Only(selected) => {
            if selected.is_empty() {
                return Err(RefinementError::EmptySelection { field });
            }
            for file in selected {
                if !semantic.contains(file) {
                    return Err(RefinementError::UnknownFile(*file));
                }
            }
            let mut files = Vec::new();
            for file in semantic {
                if selected.contains(file) {
                    files.push(*file);
                }
            }
            Ok(files)
        }
    }
}

fn select_edit_files(
    semantic: &ActionContract,
    selection: &Selection<FileRef>,
) -> Result<BTreeMap<FileRef, EditFileDomain>, RefinementError> {
    match selection {
        Selection::AnyValid => Ok(semantic.editable_files.clone()),
        Selection::Only(selected) => {
            if selected.is_empty() {
                return Err(RefinementError::EmptySelection {
                    field: ConstraintField::EditFiles,
                });
            }
            for file in selected {
                if !semantic.editable_files.contains_key(file) {
                    return Err(RefinementError::UnknownFile(*file));
                }
            }
            let mut files = BTreeMap::new();
            for (file, domain) in &semantic.editable_files {
                if selected.contains(file) {
                    files.insert(*file, domain.clone());
                }
            }
            Ok(files)
        }
    }
}

fn select_tests(
    semantic: &ActionContract,
    selection: &CollectionSelection<TestRef>,
) -> Result<(Vec<TestRef>, BTreeSet<TestRef>), RefinementError> {
    match selection {
        CollectionSelection::AnySubset => Ok((semantic.runnable_tests.clone(), BTreeSet::new())),
        CollectionSelection::SubsetOf(selected) => {
            let tests = selected_tests(semantic, selected)?;
            Ok((tests, BTreeSet::new()))
        }
        CollectionSelection::Exactly(selected) => {
            let tests = selected_tests(semantic, selected)?;
            Ok((tests, selected.clone()))
        }
    }
}

fn selected_tests(
    semantic: &ActionContract,
    selected: &BTreeSet<TestRef>,
) -> Result<Vec<TestRef>, RefinementError> {
    if selected.is_empty() {
        return Err(RefinementError::EmptySelection {
            field: ConstraintField::RunTestsTests,
        });
    }
    for test in selected {
        if !semantic.runnable_tests.contains(test) {
            return Err(RefinementError::UnknownTest(*test));
        }
    }
    let mut tests = Vec::new();
    for test in &semantic.runnable_tests {
        if selected.contains(test) {
            tests.push(*test);
        }
    }
    Ok(tests)
}

fn select_finish_statuses(
    semantic: &ActionContract,
    selection: &Selection<FinishStatus>,
) -> Result<Vec<FinishStatus>, RefinementError> {
    match selection {
        Selection::AnyValid => Ok(semantic.finish_statuses.clone()),
        Selection::Only(selected) => {
            if selected.is_empty() {
                return Err(RefinementError::EmptySelection {
                    field: ConstraintField::FinishStatuses,
                });
            }
            for status in selected {
                if !semantic.finish_statuses.contains(status) {
                    return Err(RefinementError::UnknownFinishStatus(*status));
                }
            }
            let mut statuses = Vec::new();
            for status in &semantic.finish_statuses {
                if selected.contains(status) {
                    statuses.push(*status);
                }
            }
            Ok(statuses)
        }
    }
}

fn normalize_string(
    constraints: &StringConstraints,
    semantic_min: usize,
    action: ActionKind,
    field: ConstraintField,
) -> Result<StringDomain, RefinementError> {
    if let (Some(min_chars), Some(max_chars)) = (constraints.min_chars, constraints.max_chars)
        && min_chars > max_chars
    {
        return Err(RefinementError::InvalidStringBounds { field });
    }
    let min_chars = constraints.min_chars.unwrap_or(0).max(semantic_min);
    if let Some(max_chars) = constraints.max_chars
        && min_chars > max_chars
    {
        return Err(RefinementError::EmptyToolDomain { action });
    }
    let values = match &constraints.values {
        Selection::AnyValid => None,
        Selection::Only(selected) => {
            if selected.is_empty() {
                return Err(RefinementError::EmptySelection { field });
            }
            let mut values = BTreeSet::new();
            for value in selected {
                let chars = char_count(value);
                if chars < min_chars {
                    continue;
                }
                if let Some(max_chars) = constraints.max_chars
                    && chars > max_chars
                {
                    continue;
                }
                values.insert(value.clone());
            }
            if values.is_empty() {
                return Err(RefinementError::EmptyToolDomain { action });
            }
            Some(values)
        }
    };
    Ok(StringDomain {
        values,
        min_chars,
        max_chars: constraints.max_chars,
    })
}

fn retain_feasible_search_values(
    domain: &mut StringDomain,
    files: &BTreeMap<FileRef, EditFileDomain>,
) {
    let Some(values) = &domain.values else {
        return;
    };
    let mut feasible = BTreeSet::new();
    for value in values {
        for file in files.values() {
            if unique_substring(&file.snapshot.content, value) {
                feasible.insert(value.clone());
                break;
            }
        }
    }
    domain.values = Some(feasible);
}

fn edit_domain_has_action(domain: &EffectiveEditDomain) -> bool {
    let Some(values) = &domain.search.values else {
        for file in domain.files.values() {
            if has_unique_bounded_substring(&file.snapshot.content, &domain.search) {
                return true;
            }
        }
        return false;
    };
    for value in values {
        for file in domain.files.values() {
            if unique_substring(&file.snapshot.content, value) {
                return true;
            }
        }
    }
    false
}

fn has_unique_bounded_substring(content: &str, domain: &StringDomain) -> bool {
    if domain.max_chars.is_none() {
        return char_count(content) >= domain.min_chars.max(1);
    }
    let mut boundaries = Vec::new();
    for (index, _character) in content.char_indices() {
        boundaries.push(index);
    }
    boundaries.push(content.len());
    let chars = boundaries.len().saturating_sub(1);
    let min_chars = domain.min_chars.max(1);
    let max_chars = domain.max_chars.unwrap_or(chars).min(chars);
    if min_chars > max_chars {
        return false;
    }
    for length in min_chars..=max_chars {
        let mut counts = BTreeMap::new();
        for start in 0..=chars - length {
            let candidate = &content[boundaries[start]..boundaries[start + length]];
            let count = counts.entry(candidate).or_insert(0_usize);
            *count += 1;
        }
        for count in counts.values() {
            if *count == 1 {
                return true;
            }
        }
    }
    false
}

fn labels_for_files(
    files: &[FileRef],
    labels: &BTreeMap<FileRef, RelativePath>,
) -> BTreeMap<FileRef, RelativePath> {
    let mut selected = BTreeMap::new();
    for file in files {
        if let Some(label) = labels.get(file) {
            selected.insert(*file, label.clone());
        }
    }
    selected
}

fn labels_for_edit_files(
    semantic: &ActionContract,
    files: &BTreeMap<FileRef, EditFileDomain>,
) -> BTreeMap<FileRef, RelativePath> {
    let mut labels = BTreeMap::new();
    for file in files.keys() {
        if let Some(label) = semantic.readable_file_labels.get(file) {
            labels.insert(*file, label.clone());
        }
    }
    labels
}

fn labels_for_tests(
    tests: &[TestRef],
    labels: &BTreeMap<TestRef, String>,
) -> BTreeMap<TestRef, String> {
    let mut selected = BTreeMap::new();
    for test in tests {
        if let Some(label) = labels.get(test) {
            selected.insert(*test, label.clone());
        }
    }
    selected
}

fn char_count(value: &str) -> usize {
    let mut count = 0;
    for _character in value.chars() {
        count += 1;
    }
    count
}

fn unique_substring(content: &str, search: &str) -> bool {
    let content = content.as_bytes();
    let search = search.as_bytes();
    if search.is_empty() || search.len() > content.len() {
        return false;
    }
    let mut occurrences = 0;
    for candidate in content.windows(search.len()) {
        if candidate == search {
            occurrences += 1;
            if occurrences > 1 {
                return false;
            }
        }
    }
    occurrences == 1
}
