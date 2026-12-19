//! The session-control vocabulary as one type. A request is a JSON object
//! naming its `action` beside that action's fields; the CLI, the backend,
//! and a session's `ctl` write it, and the runtime reads it. Defining it once
//! means a field is spelled in one place and a request the runtime cannot
//! act on is refused when it is read, not halfway through acting on it.

use std::path::PathBuf;

use serde::{Deserialize, Deserializer, Serialize};
use serde_json::{Map, Value};

use crate::delegation::ParentContext;
use crate::session_facts::ShellCommandRecord;

/// One session-control request, tagged by its `action`.
#[derive(Clone, Debug, Deserialize, Serialize, PartialEq)]
#[serde(tag = "action", rename_all = "snake_case")]
pub enum SessionRequest {
    /// Admits a child under its tree limits.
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
    /// Optional structured input to the child's first turn.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub input: Option<Map<String, Value>>,
    /// What the child is told of its parent. When absent the child inherits
    /// the admitting session's mode, and a session that was not itself
    /// admitted sends the brief.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub parent_context: Option<ParentContext>,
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
    /// Caller-supplied structured input to this turn, not inherited.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub input: Option<Map<String, Value>>,
    /// Makes a retried send the same turn.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub key: Option<String>,
}

/// A request as it arrives: the action and, beside it, who is asking.
#[derive(Clone, Debug, PartialEq)]
pub struct SessionEnvelope {
    /// `namespace` or `guest` when the session itself wrote the request to its
    /// own files; the socket refuses that origin from clients.
    pub origin: Option<String>,
    /// Authenticated root session ID for untrusted `"guest"` requests.
    pub caller_session: Option<String>,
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
            Self::Cancel { id, .. }
            | Self::Show { id }
            | Self::Send(Message { id, .. })
            | Self::Name { id, .. }
            | Self::Fork { id, .. }
            | Self::Bind { id, .. }
            | Self::Command { id, .. } => Some(id),
            Self::Admit(_) | Self::List => None,
        }
    }

    /// Whether the request only reads: listing or showing sessions.
    #[must_use]
    pub fn is_read(&self) -> bool {
        matches!(self, Self::List | Self::Show { .. })
    }
}

impl SessionEnvelope {
    /// Reads a request from the object the wire carried.
    ///
    /// # Errors
    ///
    /// Returns a description of what is missing or malformed.
    pub fn parse(mut params: Map<String, Value>) -> Result<Self, String> {
        let origin = take_string(&mut params, "origin")?;
        let caller_session = take_string(&mut params, "caller_session")?;
        let action = params
            .get("action")
            .and_then(Value::as_str)
            .filter(|action| !action.is_empty())
            .ok_or("a session request names its action")?
            .to_owned();
        let request = serde_json::from_value(Value::Object(params))
            .map_err(|error| format!("invalid {action} request: {error}"))?;
        Ok(Self {
            origin,
            caller_session,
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
    fn session_envelope_parses_wire_requests_and_refuses_malformed_fields() {
        let request = SessionRequest::Name {
            id: "session-a".into(),
            name: Some("alpha".into()),
        };
        let parsed = parse(Value::Object(request.to_params())).unwrap();
        assert_eq!(parsed.request, request);
        assert_eq!(parsed.origin, None);

        let guest = parse(json!({"action": "list", "origin": "guest"})).unwrap();
        assert_eq!(guest.request, SessionRequest::List);
        assert_eq!(guest.origin.as_deref(), Some("guest"));

        assert!(parse(json!({"action": "send", "id": "session-a"})).is_err());
        assert!(parse(json!({"action": "send", "id": "", "text": "hi"})).is_err());
        assert!(parse(json!({"action": "shout"})).is_err());
        assert!(parse(json!({"id": "session-a"})).is_err());
    }

    #[test]
    fn an_admission_names_its_parent_context_or_leaves_it_to_the_runtime() {
        let examples: Value = serde_json::from_str(include_str!(
            "../../../spec/vectors/namespace/sessions.json"
        ))
        .unwrap();
        let mut record = examples["explicit_admit"].clone();
        record["action"] = json!("admit");
        let SessionRequest::Admit(admission) = parse(record.clone()).unwrap().request else {
            panic!("the example is an admission");
        };
        assert_eq!(admission.parent_context, Some(ParentContext::Explicit));
        assert_eq!(
            SessionRequest::Admit(admission).to_ctl_line()["parent_context"],
            "explicit"
        );

        // An admission that says nothing stays silent on the wire, so the
        // runtime applies the admitting session's mode.
        let silent = parse(examples["operations"]["admit"]["request"].clone()).unwrap();
        assert!(!silent.request.to_params().contains_key("parent_context"));

        record["parent_context"] = json!("everything");
        assert!(parse(record).unwrap_err().contains("invalid admit request"));
    }

    #[test]
    fn every_action_round_trips_and_maps_to_ctl() {
        let examples: Value = serde_json::from_str(include_str!(
            "../../../spec/vectors/namespace/sessions.json"
        ))
        .unwrap();
        let operations = examples["operations"].as_object().unwrap();
        assert_eq!(operations.len(), 9);
        for (action, example) in operations {
            let input = &example["request"];
            let req = parse(input.clone()).unwrap().request;
            assert_eq!(
                SessionEnvelope::parse(req.to_params()).unwrap().request,
                req
            );
            assert_eq!(req.is_read(), matches!(action.as_str(), "show" | "list"));
            let line = req.to_ctl_line();
            assert_eq!(line["op"], input["action"]);
            assert!(!line.contains_key("action") && !line.contains_key("id"));
        }
    }
}
