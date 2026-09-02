//! Builds inspection payloads from a transcript.
//!
//! The live REPL and `ansi sessions show` read the same transcript shape, so
//! one adapter turns it into [`InterpreterInspection`] payloads and neither
//! renderer needs to know whether the entries came from memory or the store.
//!
//! [`InterpreterInspection`]: super::InterpreterInspection

use crate::runtime::journal::SessionEvent;
use crate::runtime::trajectory::ModelAttempt;
use crate::transcript::{SessionError, SessionTranscript, TranscriptEventId};

use super::record::command_observations;
use super::{CommandOutputInspection, TurnInspection, TurnSummary};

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
