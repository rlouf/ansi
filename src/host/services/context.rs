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
        let tail_limit = invocation
            .timeline_tail_limit
            .unwrap_or(TIMELINE_TAIL_LIMIT);
        let mut start = invocation.timeline.len().saturating_sub(tail_limit);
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
            "tail_limit": tail_limit,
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
mod tests;
