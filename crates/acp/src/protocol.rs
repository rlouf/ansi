//! Agent Client Protocol (ACP v1) wire types and event translation.
//!
//! Translates newline-delimited JSON-RPC 2.0 messages between an ACP client
//! (Zed, Toad, JetBrains, Neovim, or any stdio ACP frontend) and ANSI's
//! interpreter events, keeping wire framing strictly separated from runtime
//! management so the protocol can be tested without spawning a server.

use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};

use ansi_interpreter::{
    ActionSummary, CommandOutcome, CommandResult, InterpreterEvent, TurnInspection, TurnOutcome,
};

/// The ACP protocol version this server speaks.
pub(super) const ACP_PROTOCOL_VERSION: u64 = 1;

/// Standard JSON-RPC 2.0 error codes.
pub(super) const ERR_PARSE: i64 = -32700;
pub(super) const ERR_INVALID_REQUEST: i64 = -32600;
pub(super) const ERR_METHOD_NOT_FOUND: i64 = -32601;
pub(super) const ERR_INVALID_PARAMS: i64 = -32602;
pub(super) const ERR_INTERNAL: i64 = -32603;

/// One decoded JSON-RPC 2.0 request or notification from stdin.
#[derive(Clone, Debug, PartialEq)]
pub(super) struct IncomingMessage {
    /// Request identifier (`Some` for requests, `None` for notifications).
    pub(super) id: Option<Value>,
    /// JSON-RPC method name.
    pub(super) method: String,
    /// Optional parameters object (defaults to empty object when omitted).
    pub(super) params: Value,
}

/// Decodes one NDJSON line into an [`IncomingMessage`].
///
/// Returns `(id_if_known, code, message)` when the line is malformed or not a
/// valid JSON-RPC 2.0 request/notification.
pub(super) fn parse_message(line: &str) -> Result<IncomingMessage, (Option<Value>, i64, String)> {
    let raw: Value = serde_json::from_str(line)
        .map_err(|error| (None, ERR_PARSE, format!("invalid JSON: {error}")))?;
    let Some(object) = raw.as_object() else {
        return Err((
            None,
            ERR_INVALID_REQUEST,
            "JSON-RPC message must be an object".to_owned(),
        ));
    };
    let id = match object.get("id") {
        None => None,
        Some(value) if value.is_string() || value.is_i64() || value.is_u64() => Some(value.clone()),
        Some(_) => {
            return Err((
                None,
                ERR_INVALID_REQUEST,
                "JSON-RPC request id must be a string or integer".to_owned(),
            ));
        }
    };
    if object.get("jsonrpc").and_then(Value::as_str) != Some("2.0") {
        return Err((
            id,
            ERR_INVALID_REQUEST,
            "JSON-RPC version must be \"2.0\"".to_owned(),
        ));
    }
    let Some(method) = object
        .get("method")
        .and_then(Value::as_str)
        .filter(|method| !method.is_empty())
    else {
        return Err((
            id,
            ERR_INVALID_REQUEST,
            "JSON-RPC message requires a non-empty method".to_owned(),
        ));
    };
    let params = object
        .get("params")
        .cloned()
        .unwrap_or_else(|| Value::Object(Map::new()));
    Ok(IncomingMessage {
        id,
        method: method.to_owned(),
        params,
    })
}

/// Formats a successful JSON-RPC 2.0 response.
pub(super) fn ok_response(id: Value, result: Value) -> Value {
    json!({
        "jsonrpc": "2.0",
        "id": id,
        "result": result,
    })
}

/// Formats a JSON-RPC 2.0 error response.
pub(super) fn error_response(id: Option<Value>, code: i64, message: impl Into<String>) -> Value {
    json!({
        "jsonrpc": "2.0",
        "id": id.unwrap_or(Value::Null),
        "error": {
            "code": code,
            "message": message.into(),
        },
    })
}

/// Formats a `session/update` JSON-RPC 2.0 notification.
pub(super) fn session_update(session_id: &str, update: Value) -> Value {
    json!({
        "jsonrpc": "2.0",
        "method": "session/update",
        "params": {
            "sessionId": session_id,
            "update": update,
        },
    })
}

/// Parameters for `initialize`.
#[derive(Clone, Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(super) struct InitializeParams {
    #[serde(default)]
    pub(super) protocol_version: Option<Value>,
}

/// Builds the ACP `initialize` response payload.
pub(super) fn initialize_result(params: &InitializeParams) -> Result<Value, String> {
    if let Some(version) = &params.protocol_version {
        let supported = match version {
            Value::Number(number) => number.as_u64() == Some(ACP_PROTOCOL_VERSION),
            Value::String(text) => text == "1",
            _ => false,
        };
        if !supported {
            return Err(format!(
                "unsupported ACP protocolVersion {version}; expected {ACP_PROTOCOL_VERSION}"
            ));
        }
    }
    Ok(json!({
        "protocolVersion": ACP_PROTOCOL_VERSION,
        "agentCapabilities": {
            "loadSession": true,
            "promptCapabilities": {
                "image": false,
                "audio": false,
                "embeddedContext": true,
            },
            "sessionCapabilities": {
                "list": {},
            },
        },
        "agentInfo": {
            "name": "ansi",
            "title": "ANSI",
            "version": env!("CARGO_PKG_VERSION"),
        },
    }))
}

/// Parameters for `session/new`.
#[derive(Clone, Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(super) struct NewSessionParams {
    #[serde(default)]
    pub(super) cwd: Option<String>,
}

/// Parameters for `session/load`.
#[derive(Clone, Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(super) struct LoadSessionParams {
    pub(super) session_id: String,
    #[serde(default)]
    pub(super) cwd: Option<String>,
}

/// Parameters for `session/list`.
#[derive(Clone, Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(super) struct ListSessionsParams {
    #[serde(default)]
    pub(super) cwd: Option<String>,
}

/// Parameters for `session/prompt`.
#[derive(Clone, Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(super) struct PromptParams {
    pub(super) session_id: String,
    pub(super) prompt: Vec<Value>,
}

/// Parameters for `session/cancel`.
#[derive(Clone, Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(super) struct CancelParams {
    pub(super) session_id: String,
}

/// One ACP session list entry.
#[derive(Clone, Debug, Serialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub(super) struct AcpSessionInfo {
    pub(super) session_id: String,
    pub(super) cwd: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(super) title: Option<String>,
}

/// Flattens ACP prompt content blocks into the text submitted to ANSI.
///
/// Supports `text`, `resource` (embedded text context), and `resource_link`
/// blocks. Rejects empty prompts or unsupported binary-only payloads cleanly.
pub(super) fn extract_prompt_text(blocks: &[Value]) -> Result<String, String> {
    let mut parts = Vec::new();
    for block in blocks {
        let Some(object) = block.as_object() else {
            return Err("prompt content block must be a JSON object".to_owned());
        };
        let kind = object.get("type").and_then(Value::as_str).unwrap_or("");
        match kind {
            "text" => {
                let text = object.get("text").and_then(Value::as_str).ok_or_else(|| {
                    "text prompt block is missing a string `text` field".to_owned()
                })?;
                parts.push(text.to_owned());
            }
            "resource" => {
                let resource = object
                    .get("resource")
                    .and_then(Value::as_object)
                    .ok_or_else(|| {
                        "resource prompt block is missing `resource` object".to_owned()
                    })?;
                let uri = resource
                    .get("uri")
                    .and_then(Value::as_str)
                    .unwrap_or("resource");
                if let Some(text) = resource.get("text").and_then(Value::as_str) {
                    parts.push(format!("[Context: {uri}]\n{text}"));
                } else {
                    return Err(format!("binary resource `{uri}` is not supported"));
                }
            }
            "resource_link" => {
                let uri = object
                    .get("uri")
                    .and_then(Value::as_str)
                    .ok_or_else(|| "resource_link block is missing `uri`".to_owned())?;
                let label = object.get("name").and_then(Value::as_str).unwrap_or(uri);
                parts.push(format!("[Reference: {label} ({uri})]"));
            }
            other => {
                return Err(format!("unsupported prompt content block type `{other}`"));
            }
        }
    }
    let combined = parts.join("\n\n");
    if combined.trim().is_empty() {
        return Err("prompt must contain non-empty text".to_owned());
    }
    Ok(combined)
}

/// Tracks active tool calls and streaming state for one ACP turn or replay.
#[derive(Default)]
pub(super) struct TurnTranslator {
    next_call_id: u64,
    active_tool_call: Option<String>,
    streamed_assistant_delta: bool,
    pub(super) outcome: Option<TurnOutcome>,
    pub(super) last_error: Option<String>,
}

impl TurnTranslator {
    /// Translates one live [`InterpreterEvent`] into zero or more ACP
    /// `session/update` `update` payloads.
    pub(super) fn translate(&mut self, event: &InterpreterEvent) -> Vec<Value> {
        match event {
            InterpreterEvent::ReasoningDelta(text) if !text.is_empty() => {
                vec![thought_chunk(text)]
            }
            InterpreterEvent::AssistantDelta(text) if !text.is_empty() => {
                self.streamed_assistant_delta = true;
                vec![agent_message_chunk(text)]
            }
            InterpreterEvent::AssistantText(text) => {
                let already_streamed = std::mem::take(&mut self.streamed_assistant_delta);
                if already_streamed || text.is_empty() {
                    Vec::new()
                } else {
                    vec![agent_message_chunk(text)]
                }
            }
            InterpreterEvent::ShellCommand(command) => {
                self.streamed_assistant_delta = false;
                let id = self.start_tool_call();
                vec![json!({
                    "sessionUpdate": "tool_call",
                    "toolCallId": id,
                    "title": command,
                    "kind": "execute",
                    "status": "in_progress",
                    "rawInput": { "command": command },
                })]
            }
            InterpreterEvent::ActionStarted(summary) => {
                self.streamed_assistant_delta = false;
                let id = self.start_tool_call();
                vec![json!({
                    "sessionUpdate": "tool_call",
                    "toolCallId": id,
                    "title": summary.started(),
                    "kind": action_kind(summary),
                    "status": "in_progress",
                })]
            }
            InterpreterEvent::ActionFinished(summary) => {
                let Some(id) = self.active_tool_call.take() else {
                    return Vec::new();
                };
                vec![json!({
                    "sessionUpdate": "tool_call_update",
                    "toolCallId": id,
                    "title": summary.completed(),
                    "status": "completed",
                })]
            }
            InterpreterEvent::CommandResult(result) => {
                let id = self
                    .active_tool_call
                    .take()
                    .unwrap_or_else(|| self.mint_call_id());
                vec![command_result_update(&id, result)]
            }
            InterpreterEvent::Error(message) => {
                self.last_error = Some(message.clone());
                if let Some(id) = self.active_tool_call.take() {
                    vec![json!({
                        "sessionUpdate": "tool_call_update",
                        "toolCallId": id,
                        "status": "failed",
                        "content": [{
                            "type": "content",
                            "content": { "type": "text", "text": message },
                        }],
                    })]
                } else {
                    Vec::new()
                }
            }
            InterpreterEvent::TurnFinished { outcome, .. } => {
                self.outcome = Some(*outcome);
                if let Some(id) = self.active_tool_call.take() {
                    let status = if *outcome == TurnOutcome::Succeeded {
                        "completed"
                    } else {
                        "failed"
                    };
                    vec![json!({
                        "sessionUpdate": "tool_call_update",
                        "toolCallId": id,
                        "status": status,
                    })]
                } else {
                    Vec::new()
                }
            }
            InterpreterEvent::TurnStarted { .. }
            | InterpreterEvent::ReasoningDelta(_)
            | InterpreterEvent::AssistantDelta(_)
            | InterpreterEvent::Activity(_)
            | InterpreterEvent::ActivityFinished(_)
            | InterpreterEvent::Subagents(_)
            | InterpreterEvent::TurnUsage(_)
            | InterpreterEvent::FileEdited(_)
            | InterpreterEvent::Status(_)
            | InterpreterEvent::Inspection(_)
            | InterpreterEvent::Notice(_) => Vec::new(),
        }
    }

    /// Replays one durable [`TurnInspection`] into ACP `session/update`
    /// payloads for `session/load`.
    pub(super) fn replay_turn(&mut self, inspection: &TurnInspection) -> Vec<Value> {
        let mut updates = Vec::new();
        if !inspection.input.is_empty() {
            updates.push(user_message_chunk(&inspection.input));
        }
        self.streamed_assistant_delta = false;
        for output in &inspection.output {
            let event = InterpreterEvent::from(output.clone());
            updates.extend(self.translate(&event));
        }
        if let Some(id) = self.active_tool_call.take() {
            updates.push(json!({
                "sessionUpdate": "tool_call_update",
                "toolCallId": id,
                "status": "completed",
            }));
        }
        updates
    }

    /// Maps the final turn outcome into an ACP `stopReason` string or error.
    pub(super) fn stop_reason(&self) -> Result<&'static str, String> {
        match self.outcome.unwrap_or(TurnOutcome::Succeeded) {
            TurnOutcome::Succeeded => Ok("end_turn"),
            TurnOutcome::Cancelled => Ok("cancelled"),
            TurnOutcome::Failed | TurnOutcome::Blocked => {
                if let Some(error) = &self.last_error {
                    if error == ansi_frontend::projection::MODEL_CALL_LIMIT
                        || error.contains("model-call limit")
                        || error.contains("step budget")
                        || error.contains("max_model_calls")
                    {
                        return Ok("max_turn_requests");
                    }
                    return Err(error.clone());
                }
                Err("turn failed".to_owned())
            }
        }
    }

    fn mint_call_id(&mut self) -> String {
        self.next_call_id += 1;
        format!("call-{}", self.next_call_id)
    }

    fn start_tool_call(&mut self) -> String {
        let id = self.mint_call_id();
        self.active_tool_call = Some(id.clone());
        id
    }
}

fn user_message_chunk(text: &str) -> Value {
    json!({
        "sessionUpdate": "user_message_chunk",
        "content": { "type": "text", "text": text },
    })
}

fn agent_message_chunk(text: &str) -> Value {
    json!({
        "sessionUpdate": "agent_message_chunk",
        "content": { "type": "text", "text": text },
    })
}

fn thought_chunk(text: &str) -> Value {
    json!({
        "sessionUpdate": "agent_thought_chunk",
        "content": { "type": "text", "text": text },
    })
}

fn action_kind(summary: &ActionSummary) -> &'static str {
    match summary {
        ActionSummary::Read { .. } => "read",
        ActionSummary::Write { .. } | ActionSummary::Edit { .. } => "edit",
        ActionSummary::Glob { .. } | ActionSummary::Search { .. } => "search",
        ActionSummary::Capability { .. } => "other",
    }
}

fn command_result_update(id: &str, result: &CommandResult) -> Value {
    let status = match result.outcome {
        CommandOutcome::Succeeded => "completed",
        CommandOutcome::Failed | CommandOutcome::TimedOut | CommandOutcome::Signalled => "failed",
    };
    json!({
        "sessionUpdate": "tool_call_update",
        "toolCallId": id,
        "status": status,
        "content": [{
            "type": "content",
            "content": {
                "type": "text",
                "text": result.rendered(),
            },
        }],
        "rawOutput": {
            "exitCode": result.exit_code,
            "durationMillis": result.duration_millis,
            "capturedLines": result.captured_lines,
            "truncated": result.capture_truncated,
            "excerpt": result.excerpt,
        },
    })
}
