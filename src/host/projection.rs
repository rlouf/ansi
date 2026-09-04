//! Projects the journal into the transcript a person reads.
//!
//! A session's turns are its queue items in queue order; a turn's output is
//! the model-call and tool-call events of its run; the request a turn sent is
//! the prompt object its model-call event names. The REPL and the `sessions`
//! command both read through here, so a replayed turn never differs from the
//! turn the person saw live.

use std::collections::BTreeMap;
use std::path::PathBuf;

use ansi_dispatch::{Dispatch, DispatchError, QueueItem, SessionId};
use ansi_journal::{Event, EventFilter};
use ansi_substrate::Object;
use serde_json::{Map, Value};

use crate::host::timeline::NAME_EVENT;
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
    dispatch: &'a Dispatch,
}

impl<'a> Projection<'a> {
    /// Projects through one dispatch connection.
    #[must_use]
    pub fn new(dispatch: &'a Dispatch) -> Self {
        Self { dispatch }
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
            for event in self.run_events(&run)? {
                output.extend(recorded_output(&event));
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

/// Projects one journal event into the durable output a turn replay shows.
pub(crate) fn recorded_output(event: &Event) -> Vec<RecordedOutput> {
    let payload = &event.payload;
    let name = payload
        .get("name")
        .and_then(Value::as_str)
        .unwrap_or("tool");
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
        return match tool_started(name, &input) {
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
        for finished in tool_finished(name, &result) {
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

/// Renders an accepted tool call the way the REPL shows it live.
pub(crate) fn tool_started(name: &str, input: &Map<String, Value>) -> InterpreterEvent {
    let text = |key: &str| {
        input
            .get(key)
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_owned()
    };
    match name {
        "bash" | "exec_command" => InterpreterEvent::ShellCommand(text("command")),
        "read" => InterpreterEvent::ActionStarted(ActionSummary::Read { path: text("path") }),
        "write" => InterpreterEvent::ActionStarted(ActionSummary::Write { path: text("path") }),
        "edit" | "patch" | "apply_patch" => {
            InterpreterEvent::ActionStarted(ActionSummary::Edit { path: text("path") })
        }
        "ls" => InterpreterEvent::ActionStarted(ActionSummary::Glob {
            pattern: text("path"),
        }),
        "grep" | "ast_grep" => InterpreterEvent::ActionStarted(ActionSummary::Search {
            pattern: text("pattern"),
        }),
        other => InterpreterEvent::ActionStarted(ActionSummary::Capability {
            tool: other.to_owned(),
        }),
    }
}

/// Renders a returned tool call the way the REPL shows it live.
pub(crate) fn tool_finished(name: &str, result: &Map<String, Value>) -> Vec<InterpreterEvent> {
    let ok = result.get("ok") == Some(&Value::Bool(true));
    match name {
        "bash" | "exec_command" => {
            let Some(finished) = command_from_result(result) else {
                return Vec::new();
            };
            vec![InterpreterEvent::CommandResult(compact_command_result(
                &finished,
            ))]
        }
        "write" | "edit" | "patch" | "apply_patch" if ok => {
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
        _other if ok => Vec::new(),
        other => {
            let message = result
                .get("error")
                .and_then(|error| error.get("message"))
                .and_then(Value::as_str)
                .unwrap_or("failed");
            vec![InterpreterEvent::Error(format!("{other}: {message}"))]
        }
    }
}

/// Returns the finished command a bash tool-result event describes.
pub(crate) fn command_finished(event: &Event) -> Option<CommandFinished> {
    if event.event_type != TOOL_COMPLETED_EVENT && event.event_type != TOOL_FAILED_EVENT {
        return None;
    }
    let name = event.payload.get("name").and_then(Value::as_str)?;
    if name != "bash" && name != "exec_command" {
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
    use serde_json::json;

    use super::*;

    #[test]
    fn bash_results_become_command_results_and_edits_become_file_notices() {
        let bash = json!({
            "ok": false,
            "content": [{"type": "text", "text": "boom"}],
            "metadata": {"command": "false", "status": 1, "duration_ms": 3, "timed_out": false,
                         "stdout_truncated": false, "stderr_truncated": false},
        });
        let events = tool_finished("bash", bash.as_object().unwrap());
        let [InterpreterEvent::CommandResult(result)] = events.as_slice() else {
            panic!("bash results must render as command results");
        };
        assert_eq!(result.exit_code, Some(1));

        let edit = json!({"ok": true, "metadata": {"path": "src/lib.rs"}});
        assert_eq!(
            tool_finished("edit", edit.as_object().unwrap()),
            vec![InterpreterEvent::FileEdited(PathBuf::from("src/lib.rs"))]
        );
        let failed = json!({"ok": false, "error": {"code": "missing", "message": "no file"}});
        assert_eq!(
            tool_finished("read", failed.as_object().unwrap()),
            vec![InterpreterEvent::Error("read: no file".to_owned())]
        );
    }

    #[test]
    fn started_tools_render_as_shell_commands_or_actions() {
        let input = json!({"command": "ls -la"}).as_object().cloned().unwrap();
        assert_eq!(
            tool_started("bash", &input),
            InterpreterEvent::ShellCommand("ls -la".to_owned())
        );
        let input = json!({"path": "README.md"}).as_object().cloned().unwrap();
        assert_eq!(
            tool_started("read", &input),
            InterpreterEvent::ActionStarted(ActionSummary::Read {
                path: "README.md".to_owned()
            })
        );
    }
}
