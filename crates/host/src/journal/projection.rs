//! Projects the journal into the transcript a person reads.
//!
//! A session's turns are its queue items in queue order; a turn's output is
//! the model-call and tool-call events of its run; the request a turn sent is
//! the prompt object its model-call event names. The REPL and the `sessions`
//! command both read through here, so a replayed turn never differs from the
//! turn the person saw live.
//! How one tool call reads, live or replayed, is in `tools`.

use std::collections::BTreeMap;
use std::path::PathBuf;

use crate::journal_read::JournalRead;
use ansi_dispatch::{DispatchError, QueueItem};
use ansi_journal::{Event, EventFilter};
use ansi_substrate::Object;
use serde_json::Value;

use crate::timeline::{NAME_EVENT, SHELL_BINDING_EVENT, SHELL_COMMAND_EVENT};
use crate::{InvocationContext, ShellCommandRecord};
use ansi_interpreter::{
    CommandOutputInspection, RecordedOutput, RequestInspection, TurnInspection, TurnSummary,
};

mod tools;
pub(crate) use tools::{command_finished, recorded_output, tool_finished, tool_started};

use crate::event_types;
/// The agent runner's model-call event.
pub(crate) const MODEL_CALL_EVENT: &str = event_types::MODEL_CALL_COMPLETED;
/// The agent runner's accepted-tool-call event.
pub(crate) const TOOL_STARTED_EVENT: &str = event_types::TOOL_CALL_STARTED;
/// The agent runner's successful tool-result event.
pub(crate) const TOOL_COMPLETED_EVENT: &str = event_types::TOOL_CALL_COMPLETED;
/// The agent runner's failed tool-result event.
pub(crate) const TOOL_FAILED_EVENT: &str = event_types::TOOL_CALL_FAILED;
/// The agent runner's aborted-turn event.
pub(crate) const TURN_FAILED_EVENT: &str = event_types::TURN_FAILED;

/// Reads one dispatch database as transcripts.
pub struct Projection<'a> {
    dispatch: &'a dyn JournalRead,
}

impl<'a> Projection<'a> {
    /// Projects through one journal reader, local or attached.
    #[must_use]
    pub fn new(dispatch: &'a dyn JournalRead) -> Self {
        Self { dispatch }
    }

    /// The reader this projection reads through.
    #[must_use]
    pub fn journal(&self) -> &'a dyn JournalRead {
        self.dispatch
    }

    /// Resolves initialized shells before any model turn has been submitted.
    ///
    /// # Errors
    ///
    /// Returns [`DispatchError`] when the journal cannot be read.
    pub fn shell_bindings(&self) -> Result<BTreeMap<String, PathBuf>, DispatchError> {
        let mut bindings = BTreeMap::new();
        for event in self.dispatch.list_events(&EventFilter {
            event_type: Some(SHELL_BINDING_EVENT.to_owned()),
            ..EventFilter::default()
        })? {
            if event.event_type != SHELL_BINDING_EVENT {
                continue;
            }
            let Some(session) = event.session_id else {
                continue;
            };
            let Some(workspace) = event.payload.get("workspace").and_then(Value::as_str) else {
                continue;
            };
            bindings.insert(session, PathBuf::from(workspace));
        }
        Ok(bindings)
    }

    /// Returns each execution's latest state after an import cursor.
    ///
    /// # Errors
    ///
    /// Returns [`DispatchError`] when the journal cannot be read.
    pub fn shell_commands(
        &self,
        session: &str,
        after: u64,
    ) -> Result<Vec<ShellCommandRecord>, DispatchError> {
        let mut records = BTreeMap::new();
        let mut sessions = std::collections::BTreeSet::from([session.to_owned()]);
        let children = crate::runtime_services::delegations(self.dispatch)?;
        loop {
            let before = sessions.len();
            for child in &children {
                if sessions.contains(&child.parent_session) {
                    sessions.insert(child.session_id.clone());
                }
            }
            if sessions.len() == before {
                break;
            }
        }
        let mut events = Vec::new();
        for session in sessions {
            events.extend(self.dispatch.list_events(&EventFilter {
                session_id: Some(session),
                event_type: Some(SHELL_COMMAND_EVENT.to_owned()),
                after_cursor: Some(after),
                ..EventFilter::default()
            })?);
        }
        for event in events {
            let invalid = |field| DispatchError::CorruptJournal {
                cursor: event.cursor,
                field,
            };
            let address = event
                .payload
                .get("object_id")
                .and_then(Value::as_str)
                .ok_or_else(|| invalid("shell_command.object_id"))?;
            let object = self
                .dispatch
                .trace_object(address)?
                .ok_or_else(|| invalid("shell_command.object_id"))?;
            if object.kind != "shell_command" || object.schema != "ansi.shell_command.v1" {
                return Err(invalid("shell_command.schema"));
            }
            let mut record: ShellCommandRecord = serde_json::from_value(Value::Object(object.data))
                .map_err(|_error| invalid("shell_command.data"))?;
            if Some(record.session.as_str()) != event.session_id.as_deref()
                || event.payload.get("id").and_then(Value::as_str) != Some(record.id.as_str())
            {
                return Err(invalid("shell_command.identity"));
            }
            record.object_id = Some(address.to_owned());
            record.cursor = event.cursor.unwrap_or(0);
            records.insert(record.id.clone(), record);
        }
        let mut result = Vec::new();
        for record in records.into_values() {
            if record.cursor > after {
                result.push(record);
            }
        }
        result.sort_by_key(|record| record.cursor);
        Ok(result)
    }

    /// Returns a session's turns: its queue items in the order they were queued.
    ///
    /// # Errors
    ///
    /// Returns [`DispatchError`] when the queue cannot be read.
    pub fn turns(&self, session: &str) -> Result<Vec<QueueItem>, DispatchError> {
        self.dispatch.session_queue_items(session)
    }

    /// Returns the turn with one-based number `number`, when it exists.
    ///
    /// # Errors
    ///
    /// Returns [`DispatchError`] when the queue cannot be read.
    pub fn turn(&self, session: &str, number: u64) -> Result<Option<QueueItem>, DispatchError> {
        if number == 0 {
            return Ok(None);
        }
        let index = usize::try_from(number - 1).unwrap_or(usize::MAX);
        Ok(self.turns(session)?.into_iter().nth(index))
    }

    /// Returns the text the person or event submitted for a turn.
    ///
    /// # Errors
    ///
    /// Returns [`DispatchError`] when the journal cannot be read.
    pub fn turn_input(&self, item: &QueueItem) -> Result<String, DispatchError> {
        let event = self.dispatch.get_event(item.event_id())?;
        Ok(event
            .and_then(|event| {
                event
                    .payload
                    .get("message")
                    .and_then(Value::as_str)
                    .map(str::to_owned)
            })
            .unwrap_or_default())
    }

    /// Returns the run id of a turn's latest attempt.
    ///
    /// # Errors
    ///
    /// Returns [`DispatchError`] when the attempts cannot be read.
    pub fn turn_run(&self, item: &QueueItem) -> Result<Option<String>, DispatchError> {
        let mut run = None;
        for attempt in self.dispatch.attempts_for(item.id())? {
            run = attempt.run_id().map(|run_id| run_id.as_str().to_owned());
        }
        Ok(run)
    }

    /// Returns every event of one run in cursor order.
    ///
    /// # Errors
    ///
    /// Returns [`DispatchError`] when the journal cannot be read.
    pub fn run_events(&self, run: &str) -> Result<Vec<Event>, DispatchError> {
        self.dispatch.list_events(&EventFilter {
            run_id: Some(run.to_owned()),
            ..EventFilter::default()
        })
    }

    /// Returns every event on one session in cursor order.
    ///
    /// # Errors
    ///
    /// Returns [`DispatchError`] when the journal cannot be read.
    pub fn session_events(&self, session: &str) -> Result<Vec<Event>, DispatchError> {
        self.dispatch.list_events(&EventFilter {
            session_id: Some(session.to_owned()),
            ..EventFilter::default()
        })
    }

    /// Returns the numbered turns of a session with their inputs.
    ///
    /// # Errors
    ///
    /// Returns [`DispatchError`] when the journal cannot be read.
    pub fn history(&self, session: &str) -> Result<Vec<TurnSummary>, DispatchError> {
        let mut summaries = Vec::new();
        for (index, item) in self.turns(session)?.iter().enumerate() {
            summaries.push(TurnSummary {
                turn: u64::try_from(index).unwrap_or(u64::MAX).saturating_add(1),
                input: self.turn_input(item)?,
            });
        }
        Ok(summaries)
    }

    /// Replays one turn as the durable output it produced.
    ///
    /// # Errors
    ///
    /// Returns [`DispatchError`] when the journal cannot be read.
    pub fn turn_inspection(
        &self,
        session: &str,
        number: u64,
    ) -> Result<Option<TurnInspection>, DispatchError> {
        let Some(item) = self.turn(session, number)? else {
            return Ok(None);
        };
        Ok(Some(self.turn_inspection_for_item(&item, number)?))
    }

    /// Replays one already-loaded queue item as the durable output it produced,
    /// avoiding a repeated `turns()` fetch when replaying a whole session.
    ///
    /// # Errors
    ///
    /// Returns [`DispatchError`] when the journal cannot be read.
    pub fn turn_inspection_for_item(
        &self,
        item: &QueueItem,
        number: u64,
    ) -> Result<TurnInspection, DispatchError> {
        let input = self.turn_input(item)?;
        let mut output = Vec::new();
        if let Some(run) = self.turn_run(item)? {
            let events = self.run_events(&run)?;
            let requested = self.dispatch.get_event(item.event_id())?;
            let context = InvocationContext::from_value(requested.as_ref().and_then(|event| {
                if event.event_type == ansi_dispatch::event_types::SESSION_MESSAGE_REQUESTED {
                    event.payload.get("context")
                } else {
                    None
                }
            }))
            .map_err(|_error| DispatchError::CorruptJournal {
                cursor: requested.as_ref().and_then(|event| event.cursor),
                field: "invocation context",
            })?;
            let shell = context.is_some_and(|context| context.is_shell());
            let mut pending = Vec::new();
            for event in &events {
                if shell && event.event_type == MODEL_CALL_EVENT {
                    pending.extend(recorded_output(event));
                    continue;
                }
                if shell && event.event_type == TOOL_STARTED_EVENT {
                    output.append(&mut pending);
                }
                output.extend(recorded_output(event));
                if shell {
                    match event.event_type.as_str() {
                        ansi_dispatch::event_types::ATTEMPT_FAILED => {
                            output.push(RecordedOutput::Error(
                                event
                                    .payload
                                    .get("error")
                                    .and_then(Value::as_str)
                                    .unwrap_or("The run failed.")
                                    .to_owned(),
                            ))
                        }
                        ansi_dispatch::event_types::ATTEMPT_CANCELLED => {
                            output.push(RecordedOutput::Notice("The run was cancelled.".to_owned()))
                        }
                        _other => {}
                    }
                }
            }
            if shell {
                match completed_answer(&events) {
                    Ok(Some(answer)) if !answer.is_empty() => {
                        output.push(RecordedOutput::AssistantText(answer.to_owned()))
                    }
                    Ok(_answer) => {}
                    Err(error) => output.push(RecordedOutput::Error(error.to_owned())),
                }
            }
        }
        Ok(TurnInspection {
            turn: number,
            input,
            output,
        })
    }

    /// Returns the complete captured command output of one turn.
    ///
    /// # Errors
    ///
    /// Returns [`DispatchError`] when the journal cannot be read.
    pub fn command_output(
        &self,
        session: &str,
        number: u64,
    ) -> Result<Option<CommandOutputInspection>, DispatchError> {
        let Some(item) = self.turn(session, number)? else {
            return Ok(None);
        };
        let mut commands = Vec::new();
        if let Some(run) = self.turn_run(&item)? {
            for event in self.run_events(&run)? {
                if let Some(command) = command_finished(&event) {
                    commands.push(command);
                }
            }
        }
        Ok(Some(CommandOutputInspection {
            turn: number,
            commands,
        }))
    }

    /// Returns the last model request one turn sent, rebuilt from its prompt object.
    ///
    /// `provider` and `model` name the endpoint the session uses; the journal
    /// does not repeat them per call.
    ///
    /// # Errors
    ///
    /// Returns [`DispatchError`] when the journal or trace cannot be read.
    pub fn request(
        &self,
        session: &str,
        number: u64,
        provider: &str,
        model: &str,
    ) -> Result<Option<RequestInspection>, DispatchError> {
        let Some(item) = self.turn(session, number)? else {
            return Ok(None);
        };
        let Some(run) = self.turn_run(&item)? else {
            return Ok(None);
        };
        let mut model_calls = Vec::new();
        for event in self.run_events(&run)? {
            if event.event_type == MODEL_CALL_EVENT {
                model_calls.push(event);
            }
        }
        let Some(last) = model_calls.last() else {
            return Ok(None);
        };
        let Some(prompt_object_id) = last.payload.get("prompt_object_id").and_then(Value::as_str)
        else {
            return Ok(None);
        };
        let Some((prompt, components)) = self.prompt(prompt_object_id)? else {
            return Ok(None);
        };
        let mut system_prompt = String::new();
        let mut messages = Vec::new();
        let mut tools = Vec::new();
        for component in components {
            if component.kind == "system_prompt" {
                system_prompt = component
                    .data
                    .get("content")
                    .and_then(Value::as_str)
                    .unwrap_or_default()
                    .to_owned();
            }
            if component.kind == "tool_descriptor_set" {
                tools = component
                    .data
                    .get("tools")
                    .and_then(Value::as_array)
                    .cloned()
                    .unwrap_or_default();
            }
            if let Some(message) = component.data.get("message") {
                messages.push(message.clone());
            }
        }
        Ok(Some(RequestInspection {
            turn: number,
            index: model_calls.len(),
            provider: provider.to_owned(),
            model: model.to_owned(),
            system_prompt,
            messages,
            tools,
            payload: Value::Null,
            payload_address: prompt
                .data
                .get("payload_address")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_owned(),
        }))
    }

    /// Returns the first queue item of every session, keyed by session id.
    ///
    /// # Errors
    ///
    /// Returns [`DispatchError`] when the queue cannot be read.
    pub fn first_turns(&self) -> Result<BTreeMap<String, QueueItem>, DispatchError> {
        // One indexed read per session, rather than a walk of every queue
        // item the store has ever held.
        let mut first = BTreeMap::new();
        for session in self.dispatch.list_sessions()? {
            let id = session.session_id().as_str();
            if let Some(item) = self.dispatch.session_queue_items(id)?.into_iter().next() {
                first.insert(id.to_owned(), item);
            }
        }
        Ok(first)
    }

    /// Returns the current name of every named session. The latest naming
    /// fact wins and a null name clears an earlier one.
    ///
    /// # Errors
    ///
    /// Returns [`DispatchError`] when the journal cannot be read.
    pub fn session_names(&self) -> Result<BTreeMap<String, String>, DispatchError> {
        let events = self.dispatch.list_events(&EventFilter {
            event_type: Some(NAME_EVENT.to_owned()),
            ..EventFilter::default()
        })?;
        let mut names = BTreeMap::new();
        for event in events {
            let Some(session) = &event.session_id else {
                continue;
            };
            match event.payload.get("name").and_then(Value::as_str) {
                Some(name) => names.insert(session.clone(), name.to_owned()),
                None => names.remove(session),
            };
        }
        Ok(names)
    }

    /// Returns the cursor of the newest activity on a session, or zero.
    /// Naming a session is not activity: renaming an old session must not
    /// make it the one `--continue` resumes.
    ///
    /// # Errors
    ///
    /// Returns [`DispatchError`] when the journal cannot be read.
    pub fn latest_cursor(&self, session: &str) -> Result<u64, DispatchError> {
        // Newest first, a page at a time: naming facts are skipped, and a
        // session is rarely more than a page of them deep.
        const PAGE: usize = 16;
        let mut before_cursor = None;
        loop {
            let events = self.dispatch.list_events(&EventFilter {
                session_id: Some(session.to_owned()),
                newest_first: true,
                limit: Some(PAGE),
                before_cursor,
                ..EventFilter::default()
            })?;
            let Some(last) = events.last() else {
                return Ok(0);
            };
            before_cursor = last.cursor;
            for event in &events {
                if event.event_type != NAME_EVENT {
                    return Ok(event.cursor.unwrap_or(0));
                }
            }
            if before_cursor.is_none() {
                return Ok(0);
            }
        }
    }

    fn prompt(
        &self,
        prompt_object_id: &str,
    ) -> Result<Option<(Object, Vec<Object>)>, DispatchError> {
        let Some(prompt) = self.dispatch.trace_object(prompt_object_id)? else {
            return Ok(None);
        };
        let mut components = Vec::new();
        for link in &prompt.links {
            if let Some(component) = self.dispatch.trace_object(link)? {
                components.push(component);
            }
        }
        Ok(Some((prompt, components)))
    }
}

/// Normalized token usage parsed from one `runtime.attempt.completed` event.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub(crate) struct AttemptUsage {
    pub(crate) input_tokens: u64,
    pub(crate) output_tokens: u64,
    pub(crate) total_tokens: u64,
    pub(crate) cached_tokens: u64,
    pub(crate) cache_creation_tokens: u64,
    pub(crate) context_window_tokens: Option<u64>,
}

/// Extracts normalized token usage from a `runtime.attempt.completed` event.
pub(crate) fn parse_attempt_usage(event: &Event) -> Option<AttemptUsage> {
    if event.event_type != ansi_dispatch::event_types::ATTEMPT_COMPLETED {
        return None;
    }
    let result = event.payload.get("result")?;
    let usage = result.get("usage").and_then(Value::as_object)?;
    let input_tokens = usage
        .get("input_tokens")
        .or_else(|| usage.get("prompt_tokens"))
        .and_then(Value::as_u64)
        .unwrap_or(0);
    let output_tokens = usage
        .get("output_tokens")
        .or_else(|| usage.get("completion_tokens"))
        .and_then(Value::as_u64)
        .unwrap_or(0);
    let total_tokens = usage
        .get("total_tokens")
        .and_then(Value::as_u64)
        .unwrap_or_else(|| input_tokens.saturating_add(output_tokens));
    let cached_tokens = usage
        .get("cached_tokens")
        .or_else(|| usage.get("cache_read_input_tokens"))
        .or_else(|| {
            usage
                .get("input_tokens_details")
                .and_then(|details| details.get("cached_tokens"))
        })
        .or_else(|| {
            usage
                .get("prompt_tokens_details")
                .and_then(|details| details.get("cached_tokens"))
        })
        .and_then(Value::as_u64)
        .unwrap_or(0);
    let cache_creation_tokens = usage
        .get("cache_creation_input_tokens")
        .and_then(Value::as_u64)
        .unwrap_or(0);
    let context_window_tokens = result
        .get("context_window_tokens")
        .or_else(|| usage.get("context_window_tokens"))
        .and_then(Value::as_u64)
        .filter(|tokens| *tokens > 0);
    Some(AttemptUsage {
        input_tokens,
        output_tokens,
        total_tokens,
        cached_tokens,
        cache_creation_tokens,
        context_window_tokens,
    })
}

/// Why a completed run stopped before a final answer, when it reached its
/// model-call limit: the step budget a turn was given.
pub const MODEL_CALL_LIMIT: &str = "The run reached its model-call limit before finishing.";

/// Whether the run's completed attempt stopped at its model-call limit.
pub(crate) fn reached_model_call_limit(events: &[Event]) -> bool {
    completed_answer(events) == Err(MODEL_CALL_LIMIT)
}

/// Publishes only the final text committed by a normally finished model run.
pub(crate) fn completed_answer(events: &[Event]) -> Result<Option<&str>, &'static str> {
    let mut terminal = None;
    for event in events {
        match event.event_type.as_str() {
            ansi_dispatch::event_types::ATTEMPT_COMPLETED
            | ansi_dispatch::event_types::ATTEMPT_FAILED
            | ansi_dispatch::event_types::ATTEMPT_CANCELLED => terminal = Some(event),
            _other => {}
        }
    }
    let Some(terminal) = terminal else {
        return Ok(None);
    };
    if terminal.event_type != ansi_dispatch::event_types::ATTEMPT_COMPLETED {
        return Ok(None);
    }
    let result = terminal
        .payload
        .get("result")
        .ok_or("The completed run has no retained result.")?;
    match result.get("stop_reason").and_then(Value::as_str) {
        Some("finished") => {}
        Some("max_model_calls") => return Err(MODEL_CALL_LIMIT),
        _reason => return Err("The run stopped before a final answer was completed."),
    }
    let answer = result
        .get("final_answer")
        .and_then(Value::as_str)
        .ok_or("The completed run has no retained final answer.")?;
    if answer.len() > 1024 * 1024 {
        return Err("The final answer exceeds the 1 MiB output limit.");
    }
    Ok(Some(answer))
}

#[cfg(test)]
mod tests;
