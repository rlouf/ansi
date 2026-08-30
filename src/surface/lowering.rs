//! Lowers presentation-decoded built-in arguments into canonical actions.

use std::path::{Component, Path, PathBuf};

use serde::de::DeserializeOwned;

use crate::capability::CapabilityInvocation;
use crate::capability::builtin::{
    BashArguments, EditArguments, GlobArguments, ReadArguments, SearchArguments, WriteArguments,
};
use crate::semantic::action::{
    Action, Bash, Edit, Glob, Read, Replacement, Search, SearchOutput, Write, WriteTarget,
};
use crate::semantic::domain::{ActionDomain, ActionPermit, AuthorizationError};
use crate::semantic::knowledge::KnowledgeState;
use crate::semantic::observation::{CommandTermination, Observation, RejectionReason};
use crate::surface::presentation::{
    MAX_MODEL_VISIBLE_RESULT_BYTES, ModelResultErrorCode, ModelVisibleResult, PresentationError,
};

const MODEL_VISIBLE_TRUNCATION_MARKER: &str = "\n[Model-visible result truncated].";

struct BoundedText {
    value: String,
    limit: usize,
    truncated: bool,
}

impl BoundedText {
    fn new(limit: usize) -> Self {
        Self {
            value: String::new(),
            limit,
            truncated: false,
        }
    }

    fn push_str(&mut self, value: &str) {
        let remaining = self.limit.saturating_sub(self.value.len());
        if value.len() <= remaining {
            self.value.push_str(value);
            return;
        }
        self.value
            .push_str(&value[..value.floor_char_boundary(remaining)]);
        self.truncated = true;
    }

    fn is_truncated(&self) -> bool {
        self.truncated
    }

    fn finish_with_suffix(self, suffix: &str) -> String {
        self.finish_with_suffix_and_marker(suffix, MODEL_VISIBLE_TRUNCATION_MARKER)
    }

    fn finish_with_suffix_and_marker(mut self, suffix: &str, truncation_marker: &str) -> String {
        let marker = if self.truncated {
            truncation_marker
        } else {
            ""
        };
        if self
            .value
            .len()
            .saturating_add(suffix.len())
            .saturating_add(marker.len())
            > self.limit
        {
            self.truncated = true;
        }
        let marker = if self.truncated {
            truncation_marker
        } else {
            ""
        };
        let retained = self
            .limit
            .saturating_sub(suffix.len())
            .saturating_sub(marker.len());
        self.value
            .truncate(self.value.floor_char_boundary(retained));
        self.value.push_str(suffix);
        self.value.push_str(marker);
        self.value
    }
}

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
    domain: &ActionDomain,
    knowledge: &KnowledgeState,
) -> Result<AuthorizedInvocation, AuthorizationError> {
    match invocation {
        LoweredInvocation::Semantic(action) => domain
            .authorize(action, knowledge)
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
    const WORLD_TOOLS: [&str; 6] = [
        "fs.read",
        "fs.write",
        "fs.edit",
        "fs.glob",
        "fs.search",
        "process.bash",
    ];
    if !WORLD_TOOLS.contains(&tool.as_str()) {
        return Ok(LoweredInvocation::Capability(invocation));
    }
    let (_tool, arguments) = invocation.into_parts();
    let action = match tool.as_str() {
        "fs.read" => {
            let arguments: ReadArguments = parse(arguments, &tool)?;
            let path = normalize_path(&arguments.path, workspace_root)?;
            Action::Read(Read {
                file: resolve_file(knowledge, &path)?,
                offset: arguments.offset,
                limit: arguments.limit,
            })
        }
        "fs.write" => {
            let arguments: WriteArguments = parse(arguments, &tool)?;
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
            let arguments: EditArguments = parse(arguments, &tool)?;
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
            let arguments: GlobArguments = parse(arguments, &tool)?;
            Action::Glob(Glob {
                pattern: arguments.pattern,
                path: arguments
                    .path
                    .map(|path| normalize_path(&path, workspace_root))
                    .transpose()?,
            })
        }
        "fs.search" => {
            let arguments: SearchArguments = parse(arguments, &tool)?;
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
            let arguments: BashArguments = parse(arguments, &tool)?;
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
            let line_count = read.contents.lines().count();
            let start = read.offset.saturating_sub(1).min(line_count);
            let end = start.saturating_add(read.limit).min(line_count);
            let mut rendered = BoundedText::new(MAX_MODEL_VISIBLE_RESULT_BYTES);
            if line_count == 0 {
                rendered.push_str("(empty file)");
            } else if start == line_count {
                rendered.push_str(&format!(
                    "Offset {} is beyond the end of the file ({} lines).",
                    read.offset, line_count
                ));
            } else {
                for (index, line) in read
                    .contents
                    .lines()
                    .skip(start)
                    .take(read.limit)
                    .enumerate()
                {
                    rendered.push_str(&format!("{:>6}\t", start + index + 1));
                    rendered.push_str(line);
                    rendered.push_str("\n");
                    if rendered.is_truncated() {
                        break;
                    }
                }
                if end < line_count {
                    rendered.push_str(&format!(
                        "\n[Showing lines {}-{} of {}. Continue with offset={}].",
                        start + 1,
                        end,
                        line_count,
                        end + 1
                    ));
                }
            }
            ModelVisibleResult::success(
                rendered.finish_with_suffix_and_marker("", "\n[Output truncated]."),
            )
        }
        Observation::FileWritten(write) => ModelVisibleResult::success(format!(
            "Wrote {} at revision {}.",
            display_file(knowledge, write.file),
            write.revision
        )),
        Observation::FilesFound(found) => {
            let suffix = if found.truncated {
                "\n[Results truncated; narrow the glob.]"
            } else {
                ""
            };
            if found.files.is_empty() {
                ModelVisibleResult::success(format!("No files found.{suffix}"))
            } else {
                let mut rendered = BoundedText::new(MAX_MODEL_VISIBLE_RESULT_BYTES);
                for (index, file) in found.files.iter().enumerate() {
                    if index != 0 {
                        rendered.push_str("\n");
                    }
                    rendered.push_str(&display_file(knowledge, file.file));
                }
                ModelVisibleResult::success(rendered.finish_with_suffix(suffix))
            }
        }
        Observation::SearchCompleted(search) => {
            let suffix = if search.truncated {
                "\n[Results truncated; narrow the search or use offset]."
            } else {
                ""
            };
            if search.matches.is_empty() {
                ModelVisibleResult::success(format!("No matches found.{suffix}"))
            } else {
                let mut rendered = BoundedText::new(MAX_MODEL_VISIBLE_RESULT_BYTES);
                for (index, matched) in search.matches.iter().enumerate() {
                    if index != 0 {
                        rendered.push_str("\n");
                    }
                    let path = display_file(knowledge, matched.file);
                    rendered.push_str(&path);
                    match search.output {
                        SearchOutput::FilesWithMatches => {}
                        SearchOutput::Count => {
                            rendered.push_str(":");
                            rendered.push_str(&matched.excerpt);
                        }
                        SearchOutput::Content => {
                            if let Some(line) = matched.line {
                                rendered.push_str(&format!(":{line}"));
                            }
                            rendered.push_str(":");
                            rendered.push_str(&matched.excerpt);
                        }
                    }
                    if rendered.is_truncated() {
                        break;
                    }
                }
                ModelVisibleResult::success(rendered.finish_with_suffix(suffix))
            }
        }
        Observation::EditApplied(edit) => ModelVisibleResult::success(format!(
            "Updated {} at revision {}.",
            display_file(knowledge, edit.file),
            edit.revision
        )),
        Observation::CommandFinished(command) => {
            let timeout = match command.termination {
                CommandTermination::Exited { .. } | CommandTermination::Signaled { .. } => false,
                CommandTermination::TimedOut => true,
            };
            let prefix_bytes = if timeout {
                "Error [timeout]: ".len()
            } else {
                0
            };
            let mut rendered =
                BoundedText::new(MAX_MODEL_VISIBLE_RESULT_BYTES.saturating_sub(prefix_bytes));
            rendered.push_str(&command.stdout);
            if !command.stderr.is_empty() {
                if !command.stdout.is_empty() && !command.stdout.ends_with('\n') {
                    rendered.push_str("\n");
                }
                rendered.push_str("[stderr]\n");
                rendered.push_str(&command.stderr);
            }
            let mut suffix = String::new();
            if command.stdout_truncated {
                suffix.push_str("\n[stdout truncated]");
            }
            if command.stderr_truncated {
                suffix.push_str("\n[stderr truncated]");
            }
            match command.termination {
                CommandTermination::Exited { code } => {
                    suffix.push_str(&format!("\n[exit {code}]"));
                }
                CommandTermination::Signaled { signal } => match signal {
                    Some(signal) => suffix.push_str(&format!("\n[signal {signal}]")),
                    None => suffix.push_str("\n[signal]"),
                },
                CommandTermination::TimedOut => suffix.push_str("\n[timed out]"),
            }
            let rendered = rendered.finish_with_suffix(&suffix);
            if timeout {
                ModelVisibleResult::error(ModelResultErrorCode::Timeout, rendered)
            } else {
                ModelVisibleResult::success(rendered)
            }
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
        RejectionReason::StaleRevision => ModelResultErrorCode::StaleRevision,
        RejectionReason::EditTargetNotFound => ModelResultErrorCode::EditTargetNotFound,
        RejectionReason::AmbiguousEditTarget => ModelResultErrorCode::AmbiguousEditTarget,
        RejectionReason::NoChange => ModelResultErrorCode::NoChange,
        RejectionReason::InputTooLarge => ModelResultErrorCode::InputTooLarge,
        RejectionReason::SpawnFailed => ModelResultErrorCode::SpawnFailed,
        RejectionReason::Timeout => ModelResultErrorCode::Timeout,
        RejectionReason::Cancelled => ModelResultErrorCode::Cancelled,
        RejectionReason::Unsupported => ModelResultErrorCode::UnknownTool,
        RejectionReason::Io => ModelResultErrorCode::Io,
    }
}

fn parse<T: DeserializeOwned>(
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
