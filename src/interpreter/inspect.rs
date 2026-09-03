//! Builds inspection payloads from a transcript.
//!
//! The live REPL and `ansi sessions show` read the same transcript shape, so
//! one adapter turns it into [`InterpreterInspection`] payloads and neither
//! renderer needs to know whether the entries came from memory or the store.
//!
//! [`InterpreterInspection`]: super::InterpreterInspection

use crate::runtime::agent::PromptPreview;
use crate::runtime::journal::SessionEvent;
use crate::runtime::trajectory::ModelAttempt;
use crate::skill::{SkillCatalogSnapshot, SkillDiagnosticSeverity, SkillManifest, SkillScope};
use crate::transcript::{SessionError, SessionTranscript, TranscriptEventId};

use super::record::command_observations;
use super::{
    CommandOutputInspection, ContextPreview, RequestInspection, SkillInspection, SkillSummary,
    TurnInspection, TurnSummary,
};

/// Reads inspection views from the active branch of one transcript.
///
/// `entry_events` loads the journal events recorded under one entry;
/// persisted entries hydrate lazily, so it may consult the store.
pub(crate) struct TranscriptInspector<'a, F> {
    transcript: &'a SessionTranscript,
    entry_events: F,
}

impl<'a, F> TranscriptInspector<'a, F>
where
    F: Fn(TranscriptEventId) -> Result<Vec<SessionEvent>, SessionError>,
{
    pub(crate) const fn new(transcript: &'a SessionTranscript, entry_events: F) -> Self {
        Self {
            transcript,
            entry_events,
        }
    }

    pub(crate) fn history(&self) -> Vec<TurnSummary> {
        let mut history = Vec::new();
        for entry in self.transcript.active_events() {
            let Some(turn) = entry.turn else {
                continue;
            };
            history.push(TurnSummary {
                turn,
                input: entry.input.display(),
            });
        }
        history
    }

    /// Returns the number of the most recent numbered turn.
    #[must_use]
    #[cfg(feature = "terminal")]
    pub fn last_turn(&self) -> Option<u64> {
        let mut last = None;
        for entry in self.transcript.active_events() {
            if let Some(turn) = entry.turn {
                last = Some(turn);
            }
        }
        last
    }

    pub(crate) fn turn(&self, number: u64) -> Option<TurnInspection> {
        let id = self.transcript.event_at_active_turn(number)?;
        let entry = self.transcript.event(id)?;
        let turn = entry.turn?;
        Some(TurnInspection {
            turn,
            input: entry.input.display(),
            output: entry.output.clone(),
        })
    }

    pub(crate) fn command_output(
        &self,
        number: u64,
    ) -> Result<Option<CommandOutputInspection>, SessionError> {
        let Some(id) = self.transcript.event_at_active_turn(number) else {
            return Ok(None);
        };
        let events = (self.entry_events)(id)?;
        let mut commands = Vec::new();
        for command in command_observations(&events) {
            commands.push(command.clone());
        }
        Ok(Some(CommandOutputInspection {
            turn: number,
            commands,
        }))
    }

    /// Returns the latest prepared request of one turn, or of the whole branch.
    pub(crate) fn request(&self, turn: Option<u64>) -> Result<Option<ModelAttempt>, SessionError> {
        if let Some(turn) = turn {
            let Some(id) = self.transcript.event_at_active_turn(turn) else {
                return Ok(None);
            };
            let events = (self.entry_events)(id)?;
            return Ok(last_model_attempt(&events));
        }
        let mut lineage = self.transcript.lineage(self.transcript.active_head());
        while let Some(id) = lineage.pop() {
            let events = (self.entry_events)(id)?;
            if let Some(attempt) = last_model_attempt(&events) {
                return Ok(Some(attempt));
            }
        }
        Ok(None)
    }
}

fn last_model_attempt(events: &[SessionEvent]) -> Option<ModelAttempt> {
    for event in events.iter().rev() {
        let SessionEvent::ModelAttemptPrepared(attempt) = event else {
            continue;
        };
        return Some(attempt.clone());
    }
    None
}

/// Presents one recorded model attempt as a host-neutral request inspection.
pub(crate) fn request_inspection(turn: u64, attempt: &ModelAttempt) -> RequestInspection {
    let prompt = attempt.request.prompt();
    let mut messages = Vec::new();
    for message in prompt.conversation().messages() {
        messages.push(serde_json::to_value(message).unwrap_or(serde_json::Value::Null));
    }
    let mut tools = Vec::new();
    for tool in prompt.tools() {
        tools.push(serde_json::to_value(tool).unwrap_or(serde_json::Value::Null));
    }
    RequestInspection {
        turn,
        index: attempt.step,
        provider: attempt.request.metadata().provider().to_owned(),
        model: attempt.request.metadata().model().to_owned(),
        system_prompt: prompt.system_prompt().to_owned(),
        messages,
        tools,
        payload: attempt.request.payload().clone(),
        payload_address: attempt.request.payload_hash().to_owned(),
    }
}

/// Presents the agent's next prompt as a host-neutral context preview.
pub(crate) fn context_preview(preview: &PromptPreview) -> ContextPreview {
    let prompt = preview.prompt();
    let mut messages = Vec::new();
    for message in prompt.conversation().messages() {
        messages.push(serde_json::to_value(message).unwrap_or(serde_json::Value::Null));
    }
    let mut tools = Vec::new();
    for tool in prompt.tools() {
        tools.push(serde_json::to_value(tool).unwrap_or(serde_json::Value::Null));
    }
    ContextPreview {
        system_prompt: prompt.system_prompt().to_owned(),
        messages,
        tools,
        estimated_input_tokens: preview.estimated_input_tokens(),
    }
}

/// Presents the agent's skill catalog as a host-neutral skill inspection.
pub(crate) fn skill_inspection(
    catalog: &SkillCatalogSnapshot,
    active: &[SkillManifest],
) -> SkillInspection {
    let mut available = Vec::new();
    for manifest in &catalog.effective {
        let scope = match manifest.scope {
            SkillScope::Explicit => "explicit",
            SkillScope::Project => "project",
            SkillScope::Global => "global",
        };
        available.push(SkillSummary {
            name: manifest.name.clone(),
            description: manifest.description.clone(),
            path: manifest.discovered_path.clone(),
            scope: scope.to_owned(),
        });
    }
    let mut active_names = Vec::new();
    for manifest in active {
        active_names.push(manifest.name.clone());
    }
    let mut diagnostics = Vec::new();
    for shadowed in &catalog.shadowed {
        diagnostics.push(format!(
            "{}: {} shadows {}",
            shadowed.name,
            shadowed.selected.display(),
            shadowed.shadowed.display()
        ));
    }
    for diagnostic in &catalog.diagnostics {
        let severity = match diagnostic.severity {
            SkillDiagnosticSeverity::Warning => "warning",
            SkillDiagnosticSeverity::Error => "error",
        };
        let mut line = format!("{severity} [{}] {}", diagnostic.code, diagnostic.message);
        if let Some(path) = &diagnostic.path {
            line.push_str(&format!(" ({})", path.display()));
        }
        diagnostics.push(line);
    }
    SkillInspection {
        available,
        active: active_names,
        diagnostics,
    }
}
