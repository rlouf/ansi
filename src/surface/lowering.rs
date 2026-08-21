//! Lowers presentation-decoded built-in arguments into canonical actions.

use std::path::{Component, Path, PathBuf};

use serde::Deserialize;

use crate::capability::CapabilityInvocation;
use crate::semantic::action::{
    Action, Bash, Edit, Glob, Read, Replacement, Search, SearchOutput, Write, WriteTarget,
};
use crate::semantic::contract::{ActionContract, ActionPermit, ContractViolation};
use crate::semantic::knowledge::KnowledgeState;
use crate::semantic::observation::{Observation, RejectionReason};
use crate::surface::presentation::{ModelResultErrorCode, ModelVisibleResult, PresentationError};

/// Either one semantic built-in action or a remaining custom capability invocation.
#[derive(Debug)]
pub(crate) enum LoweredInvocation {
    Semantic(Action),
    Capability(CapabilityInvocation),
}

/// Either one authorized semantic action or one routed custom capability.
#[derive(Debug)]
pub(crate) enum AuthorizedInvocation {
    Semantic(ActionPermit),
    Capability(CapabilityInvocation),
}

/// Authorizes a lowered invocation against current semantic knowledge.
pub(crate) fn authorize_invocation(
    invocation: LoweredInvocation,
    contract: &ActionContract,
    knowledge: &KnowledgeState,
) -> Result<AuthorizedInvocation, ContractViolation> {
    match invocation {
        LoweredInvocation::Semantic(action) => contract
            .authorize(&action, knowledge)
            .map(AuthorizedInvocation::Semantic),
        LoweredInvocation::Capability(invocation) => {
            Ok(AuthorizedInvocation::Capability(invocation))
        }
    }
}

/// Lowers canonical presentation arguments using current authoritative knowledge.
pub(crate) fn lower_invocation(
    invocation: CapabilityInvocation,
    knowledge: &KnowledgeState,
    workspace_root: &Path,
) -> Result<LoweredInvocation, PresentationError> {
    let tool = invocation.capability_id().as_str().to_owned();
    const BUILTIN_CAPABILITIES: [&str; 6] = [
        "fs.read",
        "fs.write",
        "fs.edit",
        "fs.glob",
        "fs.search",
        "process.bash",
    ];
    if !BUILTIN_CAPABILITIES.contains(&tool.as_str()) {
        return Ok(LoweredInvocation::Capability(invocation));
    }
    let (_tool, arguments) = invocation.into_parts();
    let action = match tool.as_str() {
        "fs.read" => {
            let arguments: ReadArgs = parse(arguments, &tool)?;
            let path = normalize_path(&arguments.path, workspace_root)?;
            Action::Read(Read {
                file: resolve_file(knowledge, &path)?,
                offset: arguments.offset,
                limit: arguments.limit,
            })
        }
        "fs.write" => {
            let arguments: WriteArgs = parse(arguments, &tool)?;
            let path = normalize_path(&arguments.path, workspace_root)?;
            let target = match resolve_file_optional(knowledge, &path) {
                Some(file) => {
                    let snapshot = knowledge.fresh_snapshot(file).ok_or_else(|| {
                        PresentationError::new(format!(
                            "read {} before overwriting it",
                            path.display()
                        ))
                    })?;
                    WriteTarget::Overwrite {
                        file,
                        base_revision: snapshot.revision().clone(),
                    }
                }
                None => WriteTarget::Create { path },
            };
            Action::Write(Write {
                target,
                content: arguments.content,
            })
        }
        "fs.edit" => {
            let arguments: EditArgs = parse(arguments, &tool)?;
            let path = normalize_path(&arguments.path, workspace_root)?;
            let file = resolve_file(knowledge, &path)?;
            let snapshot = knowledge.fresh_snapshot(file).ok_or_else(|| {
                PresentationError::new(format!("read {} before editing it", path.display()))
            })?;
            Action::Edit(Edit {
                file,
                base_revision: snapshot.revision().clone(),
                replacements: arguments
                    .edits
                    .into_iter()
                    .map(|edit| Replacement {
                        search: edit.old_text,
                        replacement: edit.new_text,
                    })
                    .collect(),
                replace_all: arguments.replace_all,
            })
        }
        "fs.glob" => {
            let arguments: GlobArgs = parse(arguments, &tool)?;
            Action::Glob(Glob {
                pattern: arguments.pattern,
                path: arguments
                    .path
                    .map(|path| normalize_path(&path, workspace_root))
                    .transpose()?,
            })
        }
        "fs.search" => {
            let arguments: SearchArgs = parse(arguments, &tool)?;
            Action::Search(Search {
                pattern: arguments.pattern,
                path: arguments
                    .path
                    .map(|path| normalize_path(&path, workspace_root))
                    .transpose()?,
                glob: arguments.glob,
                output: arguments.output_mode.unwrap_or_default(),
                before: arguments.context.or(arguments.before).unwrap_or(0),
                after: arguments.context.or(arguments.after).unwrap_or(0),
                case_insensitive: arguments.case_insensitive.unwrap_or(false),
                file_type: arguments.file_type,
                head_limit: arguments.head_limit,
                offset: arguments.offset.unwrap_or(0),
                multiline: arguments.multiline.unwrap_or(false),
            })
        }
        "process.bash" => {
            let arguments: BashArgs = parse(arguments, &tool)?;
            Action::Bash(Bash {
                command: arguments.command,
                timeout_millis: arguments.timeout_millis,
            })
        }
        _ => unreachable!("built-in identity was checked above"),
    };
    Ok(LoweredInvocation::Semantic(action))
}

/// Renders one semantic observation for the current compatibility surfaces.
pub(crate) fn render_observation(
    observation: &Observation,
    knowledge: &KnowledgeState,
) -> ModelVisibleResult {
    match observation {
        Observation::WorkspaceObserved(workspace) => ModelVisibleResult::success(format!(
            "Observed {} files at workspace revision {}.",
            workspace.files.len(),
            workspace.workspace_revision
        )),
        Observation::FileRead(read) => {
            let mut rendered = String::new();
            let lines = read.contents.lines().collect::<Vec<_>>();
            let start = read.offset.saturating_sub(1).min(lines.len());
            let end = start.saturating_add(read.limit).min(lines.len());
            if lines.is_empty() {
                rendered.push_str("(empty file)");
            } else if start == lines.len() {
                rendered.push_str(&format!(
                    "Offset {} is beyond the end of the file ({} lines).",
                    read.offset,
                    lines.len()
                ));
            } else {
                for (index, line) in lines[start..end].iter().enumerate() {
                    rendered.push_str(&format!("{:>6}\t{}\n", start + index + 1, line));
                    if rendered.len() >= 100_000 {
                        rendered.truncate(100_000);
                        rendered.push_str("\n[Output truncated].");
                        break;
                    }
                }
                if end < lines.len() {
                    rendered.push_str(&format!(
                        "\n[Showing lines {}-{} of {}. Continue with offset={}].",
                        start + 1,
                        end,
                        lines.len(),
                        end + 1
                    ));
                }
            }
            ModelVisibleResult::success(rendered)
        }
        Observation::FileWritten(write) => ModelVisibleResult::success(format!(
            "Wrote {} at revision {}.",
            display_file(knowledge, write.file),
            write.revision
        )),
        Observation::FilesFound(found) => {
            if found.files.is_empty() {
                ModelVisibleResult::success("No files found.")
            } else {
                ModelVisibleResult::success(
                    found
                        .files
                        .iter()
                        .map(|file| display_file(knowledge, *file))
                        .collect::<Vec<_>>()
                        .join("\n"),
                )
            }
        }
        Observation::SearchCompleted(search) => {
            if search.matches.is_empty() {
                ModelVisibleResult::success("No matches found.")
            } else {
                let mut rendered = search
                    .matches
                    .iter()
                    .map(|matched| {
                        let path = display_file(knowledge, matched.file);
                        match search.output {
                            SearchOutput::FilesWithMatches => path,
                            SearchOutput::Count => format!("{path}:{}", matched.excerpt),
                            SearchOutput::Content => matched.line.map_or_else(
                                || format!("{path}:{}", matched.excerpt),
                                |line| format!("{path}:{line}:{}", matched.excerpt),
                            ),
                        }
                    })
                    .collect::<Vec<_>>()
                    .join("\n");
                if search.truncated {
                    rendered.push_str("\n[Results truncated; narrow the search or use offset].");
                }
                ModelVisibleResult::success(rendered)
            }
        }
        Observation::EditApplied(edit) => ModelVisibleResult::success(format!(
            "Updated {} at revision {}.",
            display_file(knowledge, edit.file),
            edit.revision
        )),
        Observation::CommandFinished(command) => {
            let mut rendered = command.stdout.clone();
            if !command.stderr.is_empty() {
                if !rendered.is_empty() && !rendered.ends_with('\n') {
                    rendered.push('\n');
                }
                rendered.push_str("[stderr]\n");
                rendered.push_str(&command.stderr);
            }
            if !rendered.is_empty() && !rendered.ends_with('\n') {
                rendered.push('\n');
            }
            let exit = command
                .exit_code
                .map_or_else(|| "signal".to_owned(), |code| code.to_string());
            rendered.push_str(&format!("[exit {exit}]"));
            ModelVisibleResult::success(rendered)
        }
        Observation::StaleAction(stale) => ModelVisibleResult::error(
            ModelResultErrorCode::StaleRevision,
            format!(
                "action revision {:?} is stale; current revision is {:?}",
                stale.expected_revision, stale.actual_revision
            ),
        ),
        Observation::ActionRejected(rejected) => {
            ModelVisibleResult::error(rejection_tool_code(rejected.reason), &rejected.message)
        }
    }
}

fn display_file(knowledge: &KnowledgeState, file: crate::semantic::refs::FileRef) -> String {
    knowledge.files().get(&file.id()).map_or_else(
        || file.to_string(),
        |known| known.path().display().to_string(),
    )
}

fn rejection_tool_code(reason: RejectionReason) -> ModelResultErrorCode {
    match reason {
        RejectionReason::InvalidArguments => ModelResultErrorCode::InvalidArguments,
        RejectionReason::InvalidPath => ModelResultErrorCode::InvalidPath,
        RejectionReason::NotFound => ModelResultErrorCode::NotFound,
        RejectionReason::NotAFile => ModelResultErrorCode::NotAFile,
        RejectionReason::NotADirectory => ModelResultErrorCode::NotADirectory,
        RejectionReason::PermissionDenied => ModelResultErrorCode::PermissionDenied,
        RejectionReason::InvalidUtf8 => ModelResultErrorCode::InvalidUtf8,
        RejectionReason::InvalidGlob => ModelResultErrorCode::InvalidGlob,
        RejectionReason::InvalidRegex => ModelResultErrorCode::InvalidRegex,
        RejectionReason::MissingSnapshot => ModelResultErrorCode::MissingSnapshot,
        RejectionReason::StaleRevision => ModelResultErrorCode::StaleRevision,
        RejectionReason::EditTargetNotFound => ModelResultErrorCode::EditTargetNotFound,
        RejectionReason::AmbiguousEditTarget => ModelResultErrorCode::AmbiguousEditTarget,
        RejectionReason::NoChange => ModelResultErrorCode::NoChange,
        RejectionReason::InputTooLarge => ModelResultErrorCode::InputTooLarge,
        RejectionReason::SpawnFailed => ModelResultErrorCode::SpawnFailed,
        RejectionReason::Timeout => ModelResultErrorCode::Timeout,
        RejectionReason::Unsupported => ModelResultErrorCode::UnknownTool,
        RejectionReason::Io => ModelResultErrorCode::Io,
    }
}

fn parse<T: for<'de> Deserialize<'de>>(
    arguments: serde_json::Value,
    tool: &str,
) -> Result<T, PresentationError> {
    serde_json::from_value(arguments).map_err(|error| {
        PresentationError::new(format!("{tool} canonical arguments are invalid: {error}"))
    })
}

fn normalize_path(value: &str, workspace_root: &Path) -> Result<PathBuf, PresentationError> {
    let supplied = Path::new(value);
    let relative = if supplied.is_absolute() {
        supplied.strip_prefix(workspace_root).map_err(|_error| {
            PresentationError::new(format!("{} is outside the workspace", supplied.display()))
        })?
    } else {
        supplied
    };
    let mut normalized = PathBuf::new();
    for component in relative.components() {
        match component {
            Component::CurDir => {}
            Component::Normal(part) => normalized.push(part),
            Component::ParentDir | Component::RootDir | Component::Prefix(_) => {
                return Err(PresentationError::new(format!(
                    "{} is not a workspace-relative path",
                    supplied.display()
                )));
            }
        }
    }
    if normalized.as_os_str().is_empty() {
        return Err(PresentationError::new("path cannot be empty"));
    }
    Ok(normalized)
}

fn resolve_file(
    knowledge: &KnowledgeState,
    path: &Path,
) -> Result<crate::semantic::refs::FileRef, PresentationError> {
    resolve_file_optional(knowledge, path).ok_or_else(|| {
        PresentationError::new(format!("{} is not a known current file", path.display()))
    })
}

fn resolve_file_optional(
    knowledge: &KnowledgeState,
    path: &Path,
) -> Option<crate::semantic::refs::FileRef> {
    knowledge
        .files()
        .values()
        .find(|file| file.is_present() && file.path() == path)
        .map(|file| file.reference())
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct ReadArgs {
    path: String,
    offset: Option<usize>,
    limit: Option<usize>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct WriteArgs {
    path: String,
    content: String,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct EditArgs {
    path: String,
    edits: Vec<ExactEdit>,
    #[serde(default)]
    replace_all: bool,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct ExactEdit {
    old_text: String,
    new_text: String,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct GlobArgs {
    pattern: String,
    path: Option<String>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct SearchArgs {
    pattern: String,
    path: Option<String>,
    glob: Option<String>,
    output_mode: Option<SearchOutput>,
    before: Option<usize>,
    after: Option<usize>,
    context: Option<usize>,
    #[serde(rename = "line_numbers")]
    _line_numbers: Option<bool>,
    case_insensitive: Option<bool>,
    file_type: Option<String>,
    head_limit: Option<usize>,
    offset: Option<usize>,
    multiline: Option<bool>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct BashArgs {
    command: String,
    timeout_millis: Option<u64>,
    #[serde(rename = "description")]
    _description: Option<String>,
}
