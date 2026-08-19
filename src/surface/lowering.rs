//! Lowers presentation-decoded built-in arguments into canonical actions.

use std::path::{Component, Path, PathBuf};

use serde::Deserialize;

use crate::action::{
    Action, Bash, Edit, Glob, Read, Replacement, Search, SearchOutput, Write, WriteTarget,
};
use crate::knowledge::KnowledgeState;
use crate::observation::{Observation, RejectionReason, TestStatus};
use crate::presentation::{PresentationError, ToolExecution};
use crate::tool::{ToolErrorCode, ToolInvocation};

/// Either one semantic built-in action or an explicitly opaque custom invocation.
#[derive(Debug)]
pub(crate) enum LoweredInvocation {
    Semantic(Action),
    Opaque(ToolInvocation),
}

/// Lowers canonical presentation arguments using current authoritative knowledge.
pub(crate) fn lower_invocation(
    invocation: ToolInvocation,
    knowledge: &KnowledgeState,
    workspace_root: &Path,
) -> Result<LoweredInvocation, PresentationError> {
    let tool = invocation.tool().as_str().to_owned();
    if !matches!(
        tool.as_str(),
        "fs.read" | "fs.write" | "fs.edit" | "fs.glob" | "fs.search" | "process.bash"
    ) {
        return Ok(LoweredInvocation::Opaque(invocation));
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
) -> ToolExecution {
    match observation {
        Observation::WorkspaceObserved(workspace) => ToolExecution::success(format!(
            "Observed {} files at workspace revision {}.",
            workspace.files.len(),
            workspace.workspace_revision
        )),
        Observation::FileRead(read) => {
            let mut rendered = String::new();
            if read.contents.is_empty() {
                rendered.push_str("(empty file)");
            } else {
                for (index, line) in read.contents.lines().enumerate() {
                    rendered.push_str(&format!("{:>6}\t{}\n", index + 1, line));
                    if rendered.len() >= 100_000 {
                        rendered.truncate(100_000);
                        rendered.push_str("\n[Output truncated].");
                        break;
                    }
                }
            }
            ToolExecution::success(rendered)
        }
        Observation::FileWritten(write) => ToolExecution::success(format!(
            "Wrote {} at revision {}.",
            display_file(knowledge, write.file),
            write.revision
        )),
        Observation::FilesFound(found) => {
            if found.files.is_empty() {
                ToolExecution::success("No files found.")
            } else {
                ToolExecution::success(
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
                ToolExecution::success("No matches found.")
            } else {
                ToolExecution::success(
                    search
                        .matches
                        .iter()
                        .map(|matched| {
                            let path = display_file(knowledge, matched.file);
                            matched.line.map_or_else(
                                || format!("{path}:{}", matched.excerpt),
                                |line| format!("{path}:{line}:{}", matched.excerpt),
                            )
                        })
                        .collect::<Vec<_>>()
                        .join("\n"),
                )
            }
        }
        Observation::EditApplied(edit) => ToolExecution::success(format!(
            "Updated {} at revision {}.",
            display_file(knowledge, edit.file),
            edit.revision
        )),
        Observation::TestsFinished(tests) => {
            let failures = tests
                .results
                .iter()
                .filter(|result| result.status == TestStatus::Failed)
                .count();
            ToolExecution::success(format!(
                "Ran {} tests: {} failed.",
                tests.results.len(),
                failures
            ))
        }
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
            ToolExecution::success(rendered)
        }
        Observation::StaleAction(stale) => ToolExecution::error(
            ToolErrorCode::StaleRevision,
            format!(
                "action revision {:?} is stale; current revision is {:?}",
                stale.expected_revision, stale.actual_revision
            ),
        ),
        Observation::ActionRejected(rejected) => {
            ToolExecution::error(rejection_tool_code(rejected.reason), &rejected.message)
        }
    }
}

fn display_file(knowledge: &KnowledgeState, file: crate::refs::FileRef) -> String {
    knowledge.files().get(&file.id()).map_or_else(
        || file.to_string(),
        |known| known.path().display().to_string(),
    )
}

fn rejection_tool_code(reason: RejectionReason) -> ToolErrorCode {
    match reason {
        RejectionReason::InvalidArguments => ToolErrorCode::InvalidArguments,
        RejectionReason::InvalidPath => ToolErrorCode::InvalidPath,
        RejectionReason::NotFound => ToolErrorCode::NotFound,
        RejectionReason::NotAFile => ToolErrorCode::NotAFile,
        RejectionReason::NotADirectory => ToolErrorCode::NotADirectory,
        RejectionReason::PermissionDenied => ToolErrorCode::PermissionDenied,
        RejectionReason::InvalidUtf8 => ToolErrorCode::InvalidUtf8,
        RejectionReason::InvalidGlob => ToolErrorCode::InvalidGlob,
        RejectionReason::InvalidRegex => ToolErrorCode::InvalidRegex,
        RejectionReason::MissingSnapshot => ToolErrorCode::MustReadBeforeEdit,
        RejectionReason::StaleRevision => ToolErrorCode::StaleRevision,
        RejectionReason::EditTargetNotFound => ToolErrorCode::EditTargetNotFound,
        RejectionReason::AmbiguousEditTarget => ToolErrorCode::AmbiguousEditTarget,
        RejectionReason::NoChange => ToolErrorCode::NoChange,
        RejectionReason::InputTooLarge => ToolErrorCode::InputTooLarge,
        RejectionReason::SpawnFailed => ToolErrorCode::SpawnFailed,
        RejectionReason::Timeout => ToolErrorCode::Timeout,
        RejectionReason::Unsupported => ToolErrorCode::UnknownTool,
        RejectionReason::Io => ToolErrorCode::Io,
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
) -> Result<crate::refs::FileRef, PresentationError> {
    resolve_file_optional(knowledge, path).ok_or_else(|| {
        PresentationError::new(format!("{} is not a known current file", path.display()))
    })
}

fn resolve_file_optional(knowledge: &KnowledgeState, path: &Path) -> Option<crate::refs::FileRef> {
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
