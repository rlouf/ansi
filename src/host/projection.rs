//! Projects the journal into the transcript a person reads.
//!
//! A session's turns are its queue items in queue order; a turn's output is
//! the model-call and tool-call events of its run; the request a turn sent is
//! the prompt object its model-call event names. The REPL and the `sessions`
//! command both read through here, so a replayed turn never differs from the
//! turn the person saw live.

use std::collections::BTreeMap;
use std::path::PathBuf;

use super::journal_read::JournalRead;
use ansi_agent::CapabilityId;
use ansi_dispatch::{DispatchError, QueueItem, SessionId};
use ansi_journal::{Event, EventFilter};
use ansi_substrate::Object;
use serde_json::{Map, Value};

use crate::host::timeline::{NAME_EVENT, SHELL_BINDING_EVENT, SHELL_COMMAND_EVENT};
use crate::host::{InvocationContext, ShellCommandRecord};
use crate::interpreter::{
    ActionSummary, CommandFinished, CommandOutputInspection, CommandTermination, InterpreterEvent,
    RecordedOutput, RequestInspection, TurnInspection, TurnSummary, compact_command_result,
};

/// The agent runner's model-call event.
pub(crate) const MODEL_CALL_EVENT: &str = "zeta.model_call.completed";
/// The agent runner's accepted-tool-call event.
pub(crate) const TOOL_STARTED_EVENT: &str = "zeta.tool_call.started";
/// The agent runner's successful tool-result event.
pub(crate) const TOOL_COMPLETED_EVENT: &str = "zeta.tool_call.completed";
/// The agent runner's failed tool-result event.
pub(crate) const TOOL_FAILED_EVENT: &str = "zeta.tool_call.failed";
/// The agent runner's aborted-turn event.
pub(crate) const TURN_FAILED_EVENT: &str = "zeta.turn.failed";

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
        let jobs = super::runtime_services::delegations(self.dispatch)?;
        loop {
            let before = sessions.len();
            for job in &jobs {
                if sessions.contains(&job.parent_session) {
                    sessions.insert(job.session_id.clone());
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
        let mut items = self.dispatch.list_queue_items()?;
        items.retain(|item| item.session_id().map(SessionId::as_str) == Some(session));
        items.sort_by_key(QueueItem::input_cursor);
        Ok(items)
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
        for attempt in self.dispatch.list_attempts()? {
            if attempt.queue_item_id() == item.id() {
                run = attempt.run_id().map(|run_id| run_id.as_str().to_owned());
            }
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
        let input = self.turn_input(&item)?;
        let mut output = Vec::new();
        if let Some(run) = self.turn_run(&item)? {
            let events = self.run_events(&run)?;
            let requested = self.dispatch.get_event(item.event_id())?;
            let context = InvocationContext::from_value(requested.as_ref().and_then(|event| {
                if event.event_type == "session.message.requested" {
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
                        "runtime.attempt.failed" => output.push(RecordedOutput::Error(
                            event
                                .payload
                                .get("error")
                                .and_then(Value::as_str)
                                .unwrap_or("The run failed.")
                                .to_owned(),
                        )),
                        "runtime.attempt.cancelled" => {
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
        Ok(Some(TurnInspection {
            turn: number,
            input,
            output,
        }))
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
        let mut first: BTreeMap<String, QueueItem> = BTreeMap::new();
        for item in self.dispatch.list_queue_items()? {
            let Some(session) = item.session_id() else {
                continue;
            };
            let replace = match first.get(session.as_str()) {
                Some(existing) => item.input_cursor() < existing.input_cursor(),
                None => true,
            };
            if replace {
                first.insert(session.as_str().to_owned(), item);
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
        let events = self.dispatch.list_events(&EventFilter {
            session_id: Some(session.to_owned()),
            newest_first: true,
            ..EventFilter::default()
        })?;
        for event in events {
            if event.event_type == NAME_EVENT {
                continue;
            }
            return Ok(event.cursor.unwrap_or(0));
        }
        Ok(0)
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

/// Publishes only the final text committed by a normally finished model run.
pub(crate) fn completed_answer(events: &[Event]) -> Result<Option<&str>, &'static str> {
    let mut terminal = None;
    for event in events {
        match event.event_type.as_str() {
            "runtime.attempt.completed"
            | "runtime.attempt.failed"
            | "runtime.attempt.cancelled" => terminal = Some(event),
            _other => {}
        }
    }
    let Some(terminal) = terminal else {
        return Ok(None);
    };
    if terminal.event_type != "runtime.attempt.completed" {
        return Ok(None);
    }
    let result = terminal
        .payload
        .get("result")
        .ok_or("The completed run has no retained result.")?;
    match result.get("stop_reason").and_then(Value::as_str) {
        Some("finished") => {}
        Some("max_model_calls") => {
            return Err("The run reached its model-call limit before finishing.");
        }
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

/// Projects one journal event into the durable output a turn replay shows.
pub(crate) fn recorded_output(event: &Event) -> Vec<RecordedOutput> {
    let payload = &event.payload;
    let name = payload
        .get("name")
        .and_then(Value::as_str)
        .unwrap_or("tool");
    let capability_id = payload_capability_id(payload);
    if event.event_type == MODEL_CALL_EVENT {
        let content = payload.get("content").and_then(Value::as_str).unwrap_or("");
        if content.is_empty() {
            return Vec::new();
        }
        return vec![RecordedOutput::AssistantText(content.to_owned())];
    }
    if event.event_type == TOOL_STARTED_EVENT {
        let input = payload
            .get("input")
            .and_then(Value::as_object)
            .cloned()
            .unwrap_or_default();
        return match tool_started(capability_id.as_ref(), name, &input) {
            InterpreterEvent::ShellCommand(command) => vec![RecordedOutput::ShellCommand(command)],
            InterpreterEvent::ActionStarted(summary) => {
                vec![RecordedOutput::ActionStarted(summary)]
            }
            _other => Vec::new(),
        };
    }
    if event.event_type == TOOL_COMPLETED_EVENT || event.event_type == TOOL_FAILED_EVENT {
        let result = payload
            .get("result")
            .and_then(Value::as_object)
            .cloned()
            .unwrap_or_default();
        let mut output = Vec::new();
        for finished in tool_finished(capability_id.as_ref(), name, &result) {
            match finished {
                InterpreterEvent::CommandResult(result) => {
                    output.push(RecordedOutput::CommandResult(result));
                }
                InterpreterEvent::FileEdited(path) => output.push(RecordedOutput::FileEdited(path)),
                InterpreterEvent::Error(error) => output.push(RecordedOutput::Error(error)),
                _other => {}
            }
        }
        return output;
    }
    if event.event_type == TURN_FAILED_EVENT {
        let reason = payload
            .get("reason")
            .and_then(Value::as_str)
            .unwrap_or("aborted");
        return vec![RecordedOutput::Error(format!("turn aborted: {reason}"))];
    }
    Vec::new()
}

/// Says what a tool call does to the workspace, decided once from the
/// canonical capability id so that neither a model-facing alias nor a
/// profile rename reaches the transcript.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ToolKind {
    Shell,
    Read,
    Write,
    Edit,
    List,
    Search,
    Other,
}

fn tool_kind(capability_id: Option<&CapabilityId>) -> ToolKind {
    let Some(capability_id) = capability_id else {
        return ToolKind::Other;
    };
    match capability_id.as_str() {
        "zeta.bash" => ToolKind::Shell,
        "zeta.read" => ToolKind::Read,
        "zeta.write" => ToolKind::Write,
        "zeta.edit" | "zeta.patch" => ToolKind::Edit,
        "zeta.ls" => ToolKind::List,
        "zeta.grep" | "zeta.ast_grep" => ToolKind::Search,
        _other => ToolKind::Other,
    }
}

/// Reads the canonical capability id a tool event carries, if the call
/// resolved to one.
fn payload_capability_id(payload: &Map<String, Value>) -> Option<CapabilityId> {
    payload
        .get("capability_id")
        .and_then(Value::as_str)
        .and_then(|id| id.parse().ok())
}

/// Renders an accepted tool call the way the REPL shows it live.
pub(crate) fn tool_started(
    capability_id: Option<&CapabilityId>,
    name: &str,
    input: &Map<String, Value>,
) -> InterpreterEvent {
    let text = |key: &str| {
        input
            .get(key)
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_owned()
    };
    match tool_kind(capability_id) {
        ToolKind::Shell => InterpreterEvent::ShellCommand(text("command")),
        ToolKind::Read => {
            InterpreterEvent::ActionStarted(ActionSummary::Read { path: text("path") })
        }
        ToolKind::Write => {
            InterpreterEvent::ActionStarted(ActionSummary::Write { path: text("path") })
        }
        ToolKind::Edit => {
            InterpreterEvent::ActionStarted(ActionSummary::Edit { path: text("path") })
        }
        ToolKind::List => InterpreterEvent::ActionStarted(ActionSummary::Glob {
            pattern: text("path"),
        }),
        ToolKind::Search => InterpreterEvent::ActionStarted(ActionSummary::Search {
            pattern: text("pattern"),
        }),
        ToolKind::Other => InterpreterEvent::ActionStarted(ActionSummary::Capability {
            tool: name.to_owned(),
        }),
    }
}

/// Renders a returned tool call the way the REPL shows it live.
pub(crate) fn tool_finished(
    capability_id: Option<&CapabilityId>,
    name: &str,
    result: &Map<String, Value>,
) -> Vec<InterpreterEvent> {
    let ok = result.get("ok") == Some(&Value::Bool(true));
    let kind = tool_kind(capability_id);
    if kind == ToolKind::Shell {
        let Some(finished) = command_from_result(result) else {
            return Vec::new();
        };
        return vec![InterpreterEvent::CommandResult(compact_command_result(
            &finished,
        ))];
    }
    if !ok {
        let message = result
            .get("error")
            .and_then(|error| error.get("message"))
            .and_then(Value::as_str)
            .unwrap_or("failed");
        return vec![InterpreterEvent::Error(format!("{name}: {message}"))];
    }
    match kind {
        ToolKind::Write | ToolKind::Edit => {
            let path = result
                .get("metadata")
                .and_then(|metadata| metadata.get("path"))
                .and_then(Value::as_str)
                .unwrap_or_default();
            if path.is_empty() {
                return Vec::new();
            }
            vec![InterpreterEvent::FileEdited(PathBuf::from(path))]
        }
        ToolKind::Shell | ToolKind::Read | ToolKind::List | ToolKind::Search | ToolKind::Other => {
            Vec::new()
        }
    }
}

/// Returns the finished command a bash tool-result event describes.
pub(crate) fn command_finished(event: &Event) -> Option<CommandFinished> {
    if event.event_type != TOOL_COMPLETED_EVENT && event.event_type != TOOL_FAILED_EVENT {
        return None;
    }
    let capability_id = payload_capability_id(&event.payload);
    if tool_kind(capability_id.as_ref()) != ToolKind::Shell {
        return None;
    }
    command_from_result(event.payload.get("result")?.as_object()?)
}

/// Rebuilds a finished command from the bash tool's result object.
fn command_from_result(result: &Map<String, Value>) -> Option<CommandFinished> {
    let metadata = result.get("metadata")?.as_object()?;
    let command = metadata.get("command")?.as_str()?.to_owned();
    let status = metadata.get("status").and_then(Value::as_i64).unwrap_or(-1);
    let timed_out = metadata.get("timed_out").and_then(Value::as_bool) == Some(true);
    let text = result
        .get("content")
        .and_then(Value::as_array)
        .and_then(|content| content.first())
        .and_then(|first| first.get("text"))
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_owned();
    let termination = if timed_out {
        CommandTermination::TimedOut
    } else {
        CommandTermination::Exited {
            code: i32::try_from(status).unwrap_or(-1),
        }
    };
    Some(CommandFinished {
        command,
        termination,
        duration_millis: metadata
            .get("duration_ms")
            .and_then(Value::as_u64)
            .unwrap_or(0),
        stdout: text,
        stdout_truncated: metadata
            .get("stdout_truncated")
            .and_then(Value::as_bool)
            .unwrap_or(false),
        stderr: String::new(),
        stderr_truncated: metadata
            .get("stderr_truncated")
            .and_then(Value::as_bool)
            .unwrap_or(false),
    })
}

#[cfg(test)]
mod tests {
    use ansi_dispatch::Dispatch;
    use ansi_dispatch::{RuntimeEventIdentity, SessionMessageIdentities, SessionMessageRequest};
    use ansi_journal::DraftEvent;
    use serde_json::json;

    use super::*;

    fn id(capability_id: &str) -> CapabilityId {
        capability_id.parse().unwrap()
    }

    #[test]
    fn completed_answers_preserve_plain_json_and_empty_model_text() {
        for answer in ["exact answer\n", "{\"outcome\":\"failed\"}", ""] {
            let events = [terminal_event(
                "runtime.attempt.completed",
                json!({
                    "result": {"stop_reason": "finished", "final_answer": answer}
                }),
            )];
            assert_eq!(completed_answer(&events), Ok(Some(answer)));
        }
    }

    #[test]
    fn completed_answers_reject_unfinished_missing_and_oversized_output() {
        for result in [
            json!({"stop_reason": "max_model_calls", "final_answer": "partial"}),
            json!({"stop_reason": "tool_stop", "final_answer": "partial"}),
            json!({"final_answer": "partial"}),
            json!({"stop_reason": "finished"}),
            json!({"stop_reason": "finished", "final_answer": null}),
            json!({"stop_reason": "finished", "final_answer": "é".repeat(512 * 1024 + 1)}),
        ] {
            let events = [terminal_event(
                "runtime.attempt.completed",
                json!({"result": result}),
            )];
            assert!(completed_answer(&events).is_err());
        }
        assert_eq!(completed_answer(&[]), Ok(None));
    }

    #[test]
    fn completed_answers_do_not_publish_failed_or_cancelled_run_output() {
        let completion = terminal_event(
            "runtime.attempt.completed",
            json!({
                "result": {"stop_reason": "finished", "final_answer": "candidate"}
            }),
        );
        for event_type in ["runtime.attempt.failed", "runtime.attempt.cancelled"] {
            let terminal = terminal_event(
                event_type,
                json!({
                    "result": {"stop_reason": "finished", "final_answer": "must not escape"}
                }),
            );
            assert_eq!(completed_answer(&[completion.clone(), terminal]), Ok(None));
        }
    }

    #[test]
    fn shell_replay_uses_committed_answers_while_repl_keeps_the_model_transcript() {
        let mut dispatch = Dispatch::open_in_memory().unwrap();
        let result = json!({
            "stop_reason": "finished", "final_answer": "artifact",
        });
        for (number, terminal_type) in [
            (1, "runtime.attempt.completed"),
            (2, "runtime.attempt.completed"),
            (3, "runtime.attempt.failed"),
            (4, "runtime.attempt.cancelled"),
            (5, "runtime.attempt.completed"),
        ] {
            let run = format!("run-{number}");
            let mut request = SessionMessageRequest::new(
                "review the changes",
                "interactive",
                "session-1".parse().unwrap(),
                "revision-1",
                run.parse().unwrap(),
            );
            if number != 1 {
                request = request.with_context(
                    json!({
                        "mode": if number == 5 { "standalone" } else { "shell" },
                        "cwd": "/workspace",
                    })
                    .as_object()
                    .unwrap()
                    .clone(),
                );
            }
            let submitted = dispatch
                .submit_session_message(
                    &request,
                    SessionMessageIdentities::new(
                        RuntimeEventIdentity::new(format!("unused-{number}"), 1234).unwrap(),
                        RuntimeEventIdentity::new(format!("input-{number}"), 1234).unwrap(),
                        RuntimeEventIdentity::new(format!("available-{number}"), 1234).unwrap(),
                    ),
                )
                .unwrap();
            let mut event = terminal_event(
                terminal_type,
                json!({
                    "attempt_id": format!("attempt-{number}"),
                    "queue_item_id": submitted.queue_item_id().as_str(),
                    "event_id": submitted.event_id(),
                    "result": result, "error": "provider disconnected",
                }),
            );
            event.id = format!("terminal-{number}");
            event.run_id = Some(run);
            let mut started = event.clone();
            started.id = format!("started-{number}");
            started.event_type = "runtime.attempt.started".to_owned();
            dispatch.append_trusted_event(started).unwrap();
            for (index, event_type, payload) in [
                (
                    0,
                    MODEL_CALL_EVENT,
                    json!({"content": "Checking the workspace."}),
                ),
                (
                    1,
                    TOOL_STARTED_EVENT,
                    json!({"name": "Bash", "capability_id": "zeta.bash", "input": {"command": "pwd"}}),
                ),
                (
                    2,
                    MODEL_CALL_EVENT,
                    json!({"content": "uncommitted model text"}),
                ),
            ] {
                let mut output = event.clone();
                output.id = format!("output-{number}-{index}");
                output.event_type = event_type.to_owned();
                output.payload = payload.as_object().unwrap().clone();
                dispatch.append_trusted_event(output).unwrap();
            }
            dispatch.append_trusted_event(event.clone()).unwrap();
        }
        let replay = Projection::new(&dispatch)
            .turn_inspection("session-1", 2)
            .unwrap()
            .unwrap();
        assert_eq!(
            replay.output,
            [
                RecordedOutput::AssistantText("Checking the workspace.".to_owned()),
                RecordedOutput::ShellCommand("pwd".to_owned()),
                RecordedOutput::AssistantText("artifact".to_owned()),
            ]
        );
        for number in [1, 5] {
            let ordinary = Projection::new(&dispatch)
                .turn_inspection("session-1", number)
                .unwrap()
                .unwrap();
            assert!(ordinary.output.contains(&RecordedOutput::AssistantText(
                "uncommitted model text".to_owned()
            )));
        }
        assert!(
            Projection::new(&dispatch)
                .run_events("run-2")
                .unwrap()
                .iter()
                .any(|event| event.payload.get("content") == Some(&json!("uncommitted model text")))
        );
        for (number, diagnostic) in [
            (3, RecordedOutput::Error("provider disconnected".to_owned())),
            (
                4,
                RecordedOutput::Notice("The run was cancelled.".to_owned()),
            ),
        ] {
            let replay = Projection::new(&dispatch)
                .turn_inspection("session-1", number)
                .unwrap()
                .unwrap();
            assert!(replay.output.contains(&diagnostic));
            assert!(
                !replay
                    .output
                    .contains(&RecordedOutput::AssistantText("artifact".to_owned()))
            );
            assert!(!replay.output.contains(&RecordedOutput::AssistantText(
                "uncommitted model text".to_owned()
            )));
        }
    }

    fn terminal_event(event_type: &str, payload: Value) -> Event {
        let mut fields = json!({
            "attempt_id": "attempt-1", "queue_item_id": "queue-1",
            "event_id": "input-1", "target_agent": "interactive", "attempt_number": 1,
            "started_at": "2026-09-07T00:00:00Z",
        })
        .as_object()
        .unwrap()
        .clone();
        fields.extend(payload.as_object().unwrap().clone());
        Event::from_draft(
            "terminal-1",
            1234,
            DraftEvent {
                event_type: event_type.to_owned(),
                source: "test".to_owned(),
                payload: fields,
                idempotency_key: None,
                caused_by: None,
                session_id: Some("session-1".to_owned()),
                run_id: Some("run-1".to_owned()),
                turn_id: None,
            },
        )
    }

    #[test]
    fn bash_results_become_command_results_and_edits_become_file_notices() {
        let bash = json!({
            "ok": false,
            "content": [{"type": "text", "text": "boom"}],
            "metadata": {"command": "false", "status": 1, "duration_ms": 3, "timed_out": false,
                         "stdout_truncated": false, "stderr_truncated": false},
        });
        let events = tool_finished(
            Some(&id("zeta.bash")),
            "exec_command",
            bash.as_object().unwrap(),
        );
        let [InterpreterEvent::CommandResult(result)] = events.as_slice() else {
            panic!("bash results must render as command results");
        };
        assert_eq!(result.exit_code, Some(1));

        let edit = json!({"ok": true, "metadata": {"path": "src/lib.rs"}});
        assert_eq!(
            tool_finished(
                Some(&id("zeta.patch")),
                "apply_patch",
                edit.as_object().unwrap()
            ),
            vec![InterpreterEvent::FileEdited(PathBuf::from("src/lib.rs"))]
        );
        let failed = json!({"ok": false, "error": {"code": "missing", "message": "no file"}});
        assert_eq!(
            tool_finished(Some(&id("zeta.read")), "read", failed.as_object().unwrap()),
            vec![InterpreterEvent::Error("read: no file".to_owned())]
        );
    }

    #[test]
    fn a_call_that_resolved_to_no_capability_renders_under_the_name_the_model_used() {
        let input = json!({"command": "ls -la"}).as_object().cloned().unwrap();
        assert_eq!(
            tool_started(None, "bash", &input),
            InterpreterEvent::ActionStarted(ActionSummary::Capability {
                tool: "bash".to_owned()
            })
        );
        let result = json!({"ok": false, "error": {"code": "unknown", "message": "no such tool"}});
        assert_eq!(
            tool_finished(None, "bash", result.as_object().unwrap()),
            vec![InterpreterEvent::Error("bash: no such tool".to_owned())]
        );
    }

    #[test]
    fn started_tools_render_as_shell_commands_or_actions() {
        let input = json!({"command": "ls -la"}).as_object().cloned().unwrap();
        assert_eq!(
            tool_started(Some(&id("zeta.bash")), "exec_command", &input),
            InterpreterEvent::ShellCommand("ls -la".to_owned())
        );
        let input = json!({"path": "README.md"}).as_object().cloned().unwrap();
        assert_eq!(
            tool_started(Some(&id("zeta.read")), "read", &input),
            InterpreterEvent::ActionStarted(ActionSummary::Read {
                path: "README.md".to_owned()
            })
        );
    }
}
