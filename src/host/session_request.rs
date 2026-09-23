//! The session-control vocabulary as one type. A request is a JSON object
//! naming its `action` beside that action's fields; the CLI, the backend,
//! and a session's `ctl` write it, and the runtime reads it. Defining it once
//! means a field is spelled in one place and a request the runtime cannot
//! act on is refused when it is read, not halfway through acting on it.

use std::path::PathBuf;

use serde::{Deserialize, Deserializer, Serialize};
use serde_json::{Map, Value};

use crate::host::session_facts::ShellCommandRecord;

/// One session-control request, tagged by its `action`.
#[derive(Clone, Debug, Deserialize, Serialize, PartialEq)]
#[serde(tag = "action", rename_all = "snake_case")]
pub enum SessionRequest {
    /// Registers the file a human shell's history notice is written to.
    HistoryNotice {
        /// The shell's session.
        #[serde(deserialize_with = "nonempty")]
        id: String,
        /// Where the notice goes; absolute.
        #[serde(deserialize_with = "nonempty")]
        path: String,
    },
    /// An agent asks its parent a question; requires an executor lease.
    Ask {
        /// The question.
        #[serde(deserialize_with = "nonempty")]
        text: String,
    },
    /// Lists a session's questions.
    Questions {
        /// The session.
        #[serde(deserialize_with = "nonempty")]
        id: String,
    },
    /// Shows one question; under a lease, the lease's session's.
    QuestionShow {
        /// The session, unless a lease names it.
        #[serde(default)]
        id: Option<String>,
        /// The question; the open one when omitted.
        #[serde(default)]
        question_id: Option<String>,
    },
    /// Claims the live input for a question.
    ClaimInput {
        /// The session asking.
        #[serde(deserialize_with = "nonempty")]
        id: String,
        /// The question; the open one when omitted.
        #[serde(default)]
        question_id: Option<String>,
        /// The claiming client.
        #[serde(deserialize_with = "nonempty")]
        owner: String,
        /// The claiming client's process, so a dead claim can be taken over.
        #[serde(default)]
        pid: Option<u64>,
    },
    /// Answers a question.
    Answer {
        /// The session asking.
        #[serde(deserialize_with = "nonempty")]
        id: String,
        /// The answer; may be empty.
        #[serde(default)]
        text: Option<String>,
        /// The question; the open one when omitted.
        #[serde(default)]
        question_id: Option<String>,
        /// The client that claimed the input, when one did.
        #[serde(default)]
        owner: Option<String>,
    },
    /// Retired: host command staging.
    ExecutionRequests,
    /// Retired: host command staging.
    ExecutionAccepted,
    /// Retired: host command staging.
    ExecutionStarted,
    /// Retired: host command staging.
    ExecutionResult,
    /// Retired: host command staging.
    ExecutionCancel,
    /// Closes the executor the envelope's lease names.
    #[serde(rename = "_executor_close")]
    ExecutorClose,
    /// Records the process an executor started.
    #[serde(rename = "_executor_started")]
    ExecutorStarted {
        /// The executor's process.
        #[serde(default)]
        pid: Option<u64>,
    },
    /// Marks the lease's input source finished.
    #[serde(rename = "_source_done")]
    SourceDone,
    /// Resumes a run parked on its children.
    #[serde(rename = "_resume")]
    Resume {
        /// The run.
        #[serde(deserialize_with = "nonempty")]
        run: String,
    },
    /// A parent starts waiting on a child.
    WaitOn {
        /// The child.
        #[serde(deserialize_with = "nonempty")]
        id: String,
    },
    /// A parent stops waiting on a child.
    WaitOff {
        /// The child.
        #[serde(deserialize_with = "nonempty")]
        id: String,
    },
    /// Admits a child under its tree limits. Under a lease the runtime fills
    /// `parent`, `revision_id`, `agent`, and a default `cwd` from the lease.
    Admit(Admission),
    /// Cancels a run, or a session's active turns and optionally its subtree.
    Cancel {
        /// The session.
        #[serde(deserialize_with = "nonempty")]
        id: String,
        /// The one run to end, as a frontend cancels the turn it submitted.
        #[serde(default)]
        run: Option<String>,
        /// Why, when a run is named.
        #[serde(default)]
        reason: Option<String>,
        /// Whether descendants are cancelled too.
        #[serde(default)]
        cascade: bool,
    },
    /// Lists every session.
    List,
    /// Shows one session.
    Show {
        /// The session: an id, a name, or a unique prefix.
        #[serde(deserialize_with = "nonempty")]
        id: String,
    },
    /// Queues a turn in a session.
    Send(Message),
    /// Names a session, or clears its name.
    Name {
        /// The session.
        #[serde(deserialize_with = "nonempty")]
        id: String,
        /// The name; none clears it.
        #[serde(default)]
        name: Option<String>,
    },
    /// Forks a session at one of its turns.
    Fork {
        /// The session.
        #[serde(deserialize_with = "nonempty")]
        id: String,
        /// The turn to fork at.
        turn: u64,
    },
    /// Binds a shell to a session.
    Bind {
        /// The session.
        #[serde(deserialize_with = "nonempty")]
        id: String,
        /// The shell's workspace; absolute.
        #[serde(deserialize_with = "nonempty")]
        workspace: String,
    },
    /// Records one state of a command the session's shell ran.
    Command {
        /// The session.
        #[serde(deserialize_with = "nonempty")]
        id: String,
        /// The command's state.
        record: ShellCommandRecord,
    },
}

/// What a new child needs to start.
#[derive(Clone, Debug, Default, Deserialize, Serialize, PartialEq)]
pub struct Admission {
    /// The admitting session.
    #[serde(default)]
    pub parent: String,
    /// What the child is for.
    #[serde(deserialize_with = "nonempty")]
    pub objective: String,
    /// Makes a retried admission the same admission.
    #[serde(deserialize_with = "nonempty")]
    pub key: String,
    /// The revision the child runs.
    #[serde(default)]
    pub revision_id: String,
    /// The agent the child runs as.
    #[serde(default)]
    pub agent: String,
    /// Where the child was invoked; absolute.
    #[serde(default)]
    pub cwd: Option<PathBuf>,
    /// Input handed to the child as untrusted evidence.
    #[serde(default)]
    pub stdin: Option<String>,
    /// Where the child's shell writes its history notice.
    #[serde(default)]
    pub history_notice: Option<PathBuf>,
    /// Whether the child is a filter that may not stop to ask.
    #[serde(default)]
    pub strict_filter: bool,
}

/// A turn to queue in a session.
#[derive(Clone, Debug, Default, Deserialize, Serialize, PartialEq)]
pub struct Message {
    /// The session.
    #[serde(deserialize_with = "nonempty")]
    pub id: String,
    /// The turn's input.
    #[serde(deserialize_with = "nonempty")]
    pub text: String,
    /// The agent of a first turn; a later turn inherits its session's.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub agent: Option<String>,
    /// A revision to pin; the latest turn's otherwise.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub revision_id: Option<String>,
    /// The invocation context; the latest turn's otherwise.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub context: Option<Map<String, Value>>,
    /// Makes a retried send the same turn.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub key: Option<String>,
}

/// A request as it arrives: the action and, beside it, who is asking.
#[derive(Clone, Debug, PartialEq)]
pub struct SessionEnvelope {
    /// The executor lease of an agent acting through its shell.
    pub lease: Option<String>,
    /// `namespace` when the session itself wrote the request to its own
    /// files; the socket refuses that origin from clients.
    pub origin: Option<String>,
    /// What is asked.
    pub request: SessionRequest,
}

impl SessionRequest {
    /// The request as the JSON object the wire carries.
    #[must_use]
    pub fn to_params(&self) -> Map<String, Value> {
        match serde_json::to_value(self) {
            Ok(Value::Object(params)) => params,
            Ok(_) | Err(_) => unreachable!("a tagged request serializes as an object"),
        }
    }

    /// The request as a line for a session's own `ctl`, which names the
    /// session itself and takes the action as `op`.
    #[must_use]
    pub fn to_ctl_line(&self) -> Map<String, Value> {
        let mut params = self.to_params();
        params.remove("id");
        if let Some(action) = params.remove("action") {
            params.insert("op".to_owned(), action);
        }
        params
    }

    /// The session the request names, when it names one by id.
    #[must_use]
    pub fn session_id(&self) -> Option<&str> {
        match self {
            Self::HistoryNotice { id, .. }
            | Self::Questions { id }
            | Self::ClaimInput { id, .. }
            | Self::Answer { id, .. }
            | Self::WaitOn { id }
            | Self::WaitOff { id }
            | Self::Cancel { id, .. }
            | Self::Show { id }
            | Self::Send(Message { id, .. })
            | Self::Name { id, .. }
            | Self::Fork { id, .. }
            | Self::Bind { id, .. }
            | Self::Command { id, .. } => Some(id),
            Self::QuestionShow { id, .. } => id.as_deref(),
            Self::Ask { .. }
            | Self::ExecutionRequests
            | Self::ExecutionAccepted
            | Self::ExecutionStarted
            | Self::ExecutionResult
            | Self::ExecutionCancel
            | Self::ExecutorClose
            | Self::ExecutorStarted { .. }
            | Self::SourceDone
            | Self::Resume { .. }
            | Self::Admit(_)
            | Self::List => None,
        }
    }

    /// Whether the request only reads: listing or showing sessions, listing
    /// a session's questions, or showing a question without a lease that
    /// would make the show a wait-releasing write.
    #[must_use]
    pub fn is_read(&self, lease: Option<&str>) -> bool {
        match self {
            Self::List | Self::Show { .. } | Self::Questions { .. } => true,
            Self::QuestionShow { .. } => lease.is_none(),
            _write => false,
        }
    }
}

impl SessionEnvelope {
    /// Reads a request from the object the wire carried.
    ///
    /// # Errors
    ///
    /// Returns a description of what is missing or malformed.
    pub fn parse(mut params: Map<String, Value>) -> Result<Self, String> {
        let lease = take_string(&mut params, "lease")?;
        let origin = take_string(&mut params, "origin")?;
        let action = params
            .get("action")
            .and_then(Value::as_str)
            .filter(|action| !action.is_empty())
            .ok_or("a session request names its action")?
            .to_owned();
        let request = serde_json::from_value(Value::Object(params))
            .map_err(|error| format!("invalid {action} request: {error}"))?;
        Ok(Self {
            lease,
            origin,
            request,
        })
    }
}

fn take_string(params: &mut Map<String, Value>, field: &str) -> Result<Option<String>, String> {
    match params.remove(field) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(value)) => Ok(Some(value)),
        Some(_other) => Err(format!("{field} is a string")),
    }
}

/// A required string that is present and not empty.
fn nonempty<'de, D: Deserializer<'de>>(deserializer: D) -> Result<String, D::Error> {
    let value = String::deserialize(deserializer)?;
    if value.is_empty() {
        return Err(serde::de::Error::custom(
            "an empty string where text is required",
        ));
    }
    Ok(value)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn parse(value: Value) -> Result<SessionEnvelope, String> {
        SessionEnvelope::parse(value.as_object().unwrap().clone())
    }

    #[test]
    fn a_request_round_trips_through_its_wire_object() {
        let request = SessionRequest::ClaimInput {
            id: "session-a".into(),
            question_id: Some("question-1".into()),
            owner: "terminal".into(),
            pid: Some(42),
        };
        let parsed = parse(Value::Object(request.to_params())).unwrap();
        assert_eq!(parsed.request, request);
        assert_eq!(parsed.lease, None);
    }

    #[test]
    fn the_envelope_is_taken_off_before_the_action_is_read() {
        let parsed = parse(json!({"action": "_executor_close", "lease": "token"})).unwrap();
        assert_eq!(parsed.request, SessionRequest::ExecutorClose);
        assert_eq!(parsed.lease.as_deref(), Some("token"));
    }

    #[test]
    fn missing_or_empty_required_fields_are_refused_when_read() {
        assert!(parse(json!({"action": "send", "id": "session-a"})).is_err());
        assert!(parse(json!({"action": "send", "id": "", "text": "hi"})).is_err());
        assert!(parse(json!({"action": "shout"})).is_err());
        assert!(parse(json!({"id": "session-a"})).is_err());
    }
}
