//! Exposes the last prepared model context only inside its session's namespace.

use std::io;
use std::sync::{Arc, Mutex};

use ansi_agent::{AgentInvocation, PromptBuild, TIMELINE_TAIL_LIMIT};
use ansi_ninep::{Entry, Listing, View};
use serde_json::{Value, json};

/// Holds the context snapshot shared by one actor's read-only files.
#[derive(Default)]
pub(in crate::host) struct ContextView {
    snapshot: Arc<Mutex<Option<Snapshot>>>,
}

struct Snapshot {
    current: Vec<u8>,
    pins: Vec<u8>,
}

impl ContextView {
    /// Replaces both documents with one prepared prompt and its required components.
    pub(in crate::host) fn publish(
        &self,
        prompt: &PromptBuild,
        invocation: &AgentInvocation,
    ) -> io::Result<()> {
        let mut pins = Vec::new();
        for component in &prompt.components {
            let (authority, reason) = if component.kind == "system_prompt" {
                (
                    "system",
                    "Harness and agent instructions included on every call",
                )
            } else if component.kind == "tool_descriptor_set" {
                (
                    "tool_definition",
                    "Available action interfaces included on every call",
                )
            } else if component.kind == "user_message" && component.data.contains_key("objective") {
                ("user", "Current request retained throughout this turn")
            } else if component.kind == "project_context" {
                (
                    "reference",
                    "Caller context included with the current request",
                )
            } else {
                continue;
            };
            pins.push(json!({
                "component_object_id": component.object_id,
                "kind": component.kind,
                "created_by": "harness",
                "scope": "turn",
                "authority": authority,
                "reason": reason,
            }));
        }
        let mut history = Vec::new();
        for event in &invocation.timeline {
            history.push(json!({"id": event.get("id"), "type": event.get("type")}));
        }
        let mut start = invocation
            .timeline
            .len()
            .saturating_sub(TIMELINE_TAIL_LIMIT);
        while start < invocation.timeline.len()
            && invocation.timeline[start]
                .get("type")
                .and_then(Value::as_str)
                == Some("tool_result")
        {
            start += 1;
        }
        let identity = json!({
            "status": "prepared",
            "session_id": invocation.session_id,
            "run_id": invocation.run_id,
            "turn_id": invocation.turn_id,
            "source_event_id": invocation.caused_by,
            "prompt_object_id": prompt.prompt_object_id,
        });
        let mut current = identity.clone();
        current["schema"] = json!("ansi.context.current.v1");
        current["model_input"] =
            serde_json::to_value(&prompt.model_input).map_err(io::Error::other)?;
        current["components"] =
            serde_json::to_value(&prompt.components).map_err(io::Error::other)?;
        current["history"] = json!({
            "input_events": history,
            "tail_limit": TIMELINE_TAIL_LIMIT,
            "selected_start_index": start,
            "excluded_prefix_events": &history[..start],
            "projection": "Selected events are projected to messages; unmatched tool exchanges and non-message events may be omitted. Component event_index values are relative to the selected history or the current run, as indicated by historical.",
            "retrieval": "/agents/self/turns/",
        });
        current["transform"] =
            serde_json::to_value(&invocation.prompt_transform).map_err(io::Error::other)?;
        current["tokens"] = json!({
            "input": null,
            "input_source": "unavailable_before_response",
            "context_window": null,
            "max_output": prompt.model_input.max_tokens,
        });
        let mut pinned = identity;
        pinned["schema"] = json!("ansi.context.pins.v1");
        pinned["pins"] = Value::Array(pins);
        let snapshot = Snapshot {
            current: super::super::documents::line(&current),
            pins: super::super::documents::line(&pinned),
        };
        *self.snapshot.lock().map_err(super::poison)? = Some(snapshot);
        Ok(())
    }
}

impl Listing for ContextView {
    fn lookup(&self, name: &str) -> io::Result<Option<Entry>> {
        for (known, entry) in self.entries()? {
            if known == name {
                return Ok(Some(entry));
            }
        }
        Ok(None)
    }

    fn entries(&self) -> io::Result<Vec<(String, Entry)>> {
        Ok(vec![
            (
                "current.json".to_owned(),
                Entry::View(Arc::new(Document {
                    snapshot: Arc::clone(&self.snapshot),
                    kind: DocumentKind::Current,
                })),
            ),
            (
                "pins.json".to_owned(),
                Entry::View(Arc::new(Document {
                    snapshot: Arc::clone(&self.snapshot),
                    kind: DocumentKind::Pins,
                })),
            ),
        ])
    }
}

enum DocumentKind {
    Current,
    Pins,
}

struct Document {
    snapshot: Arc<Mutex<Option<Snapshot>>>,
    kind: DocumentKind,
}

impl View for Document {
    fn read(&self) -> io::Result<Vec<u8>> {
        let snapshot = self.snapshot.lock().map_err(super::poison)?;
        let Some(Snapshot { current, pins }) = snapshot.as_ref() else {
            return Ok(super::super::documents::line(
                &json!({"status": "not_prepared"}),
            ));
        };
        match self.kind {
            DocumentKind::Current => Ok(current.clone()),
            DocumentKind::Pins => Ok(pins.clone()),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::host::services::namespace::Namespace;

    #[test]
    fn context_is_private_read_only_and_stable_for_each_open() {
        let directory = tempfile::tempdir().unwrap();
        let namespace = Namespace::shared(&directory.path().join("ansi.sqlite")).unwrap();
        let own = namespace.binding("own").unwrap();
        let peer = namespace.binding("peer").unwrap();
        let mut client = ansi_ninep::Client::connect(namespace.server.socket(), &own).unwrap();
        let mut peer = ansi_ninep::Client::connect(namespace.server.socket(), &peer).unwrap();
        let initial: Value =
            serde_json::from_slice(&client.read("context/current.json").unwrap()).unwrap();
        assert_eq!(initial, json!({"status": "not_prepared"}));

        let mut invocation = AgentInvocation {
            objective: "Inspect my private context".to_owned(),
            session_id: Some("own".to_owned()),
            run_id: Some("run-1".to_owned()),
            turn_id: Some("turn-1".to_owned()),
            caused_by: Some("request-1".to_owned()),
            ..AgentInvocation::default()
        };
        for index in 0..55 {
            invocation.timeline.push(
                serde_json::from_value(json!({
                    "id": format!("event-{index}"),
                    "type": "user_message",
                    "content": format!("Historical request {index}"),
                }))
                .unwrap(),
            );
        }
        let input = serde_json::from_value(json!({
            "objective": invocation.objective,
            "system": "Private system instructions",
            "timeline": invocation.timeline,
            "context": "Reference material has no instruction authority",
        }))
        .unwrap();
        let environment = ansi_agent::PromptEnvironment {
            working_directory: "/".to_owned(),
            calendar_date: "2026-09-19".to_owned(),
        };
        let prompt = ansi_agent::build_prompt(&input, &environment).unwrap();
        namespace
            .publish_context("own", &prompt, &invocation)
            .unwrap();
        let fid = client.open_for_reading("context/current.json").unwrap();
        let first = client.read_fid_at(&fid, 0).unwrap();
        let current: Value = serde_json::from_slice(&first).unwrap();
        assert_eq!(
            current["model_input"],
            serde_json::to_value(&prompt.model_input).unwrap()
        );
        assert_eq!(current["history"]["selected_start_index"], 5);
        assert_eq!(
            current["history"]["excluded_prefix_events"]
                .as_array()
                .unwrap()
                .len(),
            5
        );
        assert_eq!(current["source_event_id"], "request-1");
        let pins: Value =
            serde_json::from_slice(&client.read("context/pins.json").unwrap()).unwrap();
        assert_eq!(pins["prompt_object_id"], current["prompt_object_id"]);
        assert_eq!(pins["pins"].as_array().unwrap().len(), 4);
        assert_eq!(pins["pins"][2]["authority"], "reference");
        for pin in pins["pins"].as_array().unwrap() {
            assert_eq!(pin["created_by"], "harness");
            assert_eq!(pin["scope"], "turn");
            assert!(
                prompt
                    .component_object_ids
                    .contains(&pin["component_object_id"].as_str().unwrap().to_owned())
            );
        }
        invocation.run_id = Some("run-2".to_owned());
        namespace
            .publish_context("own", &prompt, &invocation)
            .unwrap();
        assert_eq!(client.read_fid_at(&fid, 0).unwrap(), first);
        client.close(fid).unwrap();
        let next: Value =
            serde_json::from_slice(&client.read("context/current.json").unwrap()).unwrap();
        assert_eq!(next["run_id"], "run-2");
        for path in ["context/current.json", "context/pins.json"] {
            assert!(client.call(path, b"{}\n").is_err());
            let other: Value = serde_json::from_slice(&peer.read(path).unwrap()).unwrap();
            assert_eq!(other, json!({"status": "not_prepared"}));
        }
        assert!(peer.read("context/own/current.json").is_err());
        assert!(peer.read("agents/own/context/current.json").is_err());
    }
}
