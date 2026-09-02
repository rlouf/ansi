//! Revision-bound exact-substring edits applied as one atomic replacement.

use crate::semantic::action::{Edit, Replacement};
use crate::semantic::observation::{EditApplied, Observation, RejectionReason};
use crate::world::filesystem::dir::read_bounded;
use crate::world::filesystem::revision::{hex_revision, supplied_hash};
use crate::world::filesystem::{
    ActionFailure, FilesystemWorld, OperationResult, workspace_failure,
};

#[derive(Debug)]
struct EditSpan<'a> {
    start: usize,
    end: usize,
    new_text: &'a str,
}

impl FilesystemWorld {
    pub(super) fn edit(&mut self, edit: Edit) -> Result<OperationResult, ActionFailure> {
        let Edit {
            file,
            base_revision,
            replacements,
            replace_all,
        } = edit;
        validate_replacements(&replacements)?;
        let relative = self.file_path(file)?;
        let expected = supplied_hash(&base_revision)?;
        let (opened, metadata) = self
            .workspace
            .open_file(&relative)
            .map_err(|error| workspace_failure(&relative, error))?;
        let max_file_bytes = self.limits.max_file_bytes;
        if metadata.len() > max_file_bytes {
            return Err(ActionFailure::new(
                RejectionReason::InputTooLarge,
                format!("{} is too large to edit", relative.display()),
            ));
        }
        let bytes = read_bounded(opened, max_file_bytes)
            .map_err(|error| workspace_failure(&relative, error.into()))?;
        if bytes.len() as u64 > max_file_bytes {
            return Err(ActionFailure::new(
                RejectionReason::InputTooLarge,
                format!("{} is too large to edit", relative.display()),
            ));
        }
        if blake3::hash(&bytes) != expected {
            self.index.forget(&relative);
            return Err(ActionFailure::new(
                RejectionReason::StaleRevision,
                format!(
                    "{} changed after the action was generated; read it again",
                    relative.display()
                ),
            ));
        }
        let content = std::str::from_utf8(&bytes).map_err(|_error| {
            ActionFailure::new(
                RejectionReason::InvalidUtf8,
                format!("{} is not a UTF-8 text file", relative.display()),
            )
        })?;
        let replacement = apply_replacements(content, &replacements, replace_all)?;
        if replacement.len() > self.limits.max_write_bytes {
            return Err(ActionFailure::new(
                RejectionReason::InputTooLarge,
                format!(
                    "edited file would exceed {} bytes",
                    self.limits.max_write_bytes
                ),
            ));
        }
        self.atomic_write(
            &relative,
            replacement.as_bytes(),
            Some(metadata.permissions()),
            false,
            Some(expected),
        )?;
        let revision = hex_revision(&blake3::hash(replacement.as_bytes()));
        self.cache_revision(&relative, revision.clone());
        let file = self.index.reference(&relative);
        let observation = Observation::EditApplied(EditApplied {
            file,
            previous_revision: hex_revision(&expected),
            revision,
            contents: replacement.into(),
        });
        Ok(OperationResult::new(observation).after_effect())
    }
}

fn validate_replacements(replacements: &[Replacement]) -> Result<(), ActionFailure> {
    if replacements.is_empty() {
        return Err(ActionFailure::new(
            RejectionReason::InvalidArguments,
            "edits must contain at least one replacement",
        ));
    }
    for replacement in replacements {
        if replacement.search.is_empty() {
            return Err(ActionFailure::new(
                RejectionReason::InvalidArguments,
                "edit target cannot be empty",
            ));
        }
        if replacement.search == replacement.replacement {
            return Err(ActionFailure::new(
                RejectionReason::NoChange,
                "edit target and replacement are identical",
            ));
        }
    }
    Ok(())
}

fn apply_replacements(
    content: &str,
    replacements: &[Replacement],
    replace_all: bool,
) -> Result<String, ActionFailure> {
    let mut spans = Vec::new();
    for replacement in replacements {
        let mut starts = Vec::new();
        for (start, _matched) in content.match_indices(&replacement.search) {
            starts.push(start);
        }
        if starts.is_empty() {
            return Err(ActionFailure::new(
                RejectionReason::EditTargetNotFound,
                "edit target was not found in the file",
            ));
        }
        if starts.len() > 1 && !replace_all {
            return Err(ActionFailure::new(
                RejectionReason::AmbiguousEditTarget,
                format!(
                    "edit target matched {} spans; include more context",
                    starts.len()
                ),
            ));
        }
        if !replace_all {
            starts.truncate(1);
        }
        for start in starts {
            spans.push(EditSpan {
                start,
                end: start + replacement.search.len(),
                new_text: replacement.replacement.as_str(),
            });
        }
    }
    spans.sort_by_key(|span| span.start);
    for pair in spans.windows(2) {
        if pair[0].end > pair[1].start {
            return Err(ActionFailure::new(
                RejectionReason::InvalidArguments,
                "edit targets overlap; merge them into one replacement",
            ));
        }
    }
    let mut edited = String::with_capacity(content.len());
    let mut cursor = 0;
    for span in &spans {
        edited.push_str(&content[cursor..span.start]);
        edited.push_str(span.new_text);
        cursor = span.end;
    }
    edited.push_str(&content[cursor..]);
    Ok(edited)
}
