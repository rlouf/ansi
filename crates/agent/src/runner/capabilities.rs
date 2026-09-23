//! The routes one invocation may call, and argument validation against them.
//! Without it a model could reach a capability its agent never declared.

use std::collections::{HashMap, HashSet};

use serde_json::{Map, Value, json};

use crate::capability::{Capability, CapabilityId};
use crate::error::AgentError;
use crate::invocation::AgentInvocation;

use super::schema::schema_error;
use super::tool_calls::ParsedToolCall;
use super::values::object;

pub(super) struct CapabilitySet {
    routes: HashMap<String, Route>,
    declared_names: HashMap<String, usize>,
    declared_ids: HashSet<String>,
    pub(super) descriptors: Vec<Value>,
    pub(super) allowed_ids: Vec<CapabilityId>,
}

pub(super) struct Route {
    pub(super) id: CapabilityId,
    schema: Map<String, Value>,
    pub(super) kind: RouteKind,
}

pub(super) enum RouteKind {
    External(Box<Capability>),
    Publish,
    Wait,
    Cancel,
    QueryContextBudget,
}

impl CapabilitySet {
    pub(super) fn new(
        invocation: &AgentInvocation,
        declarations: &[Capability],
    ) -> Result<Self, AgentError> {
        let mut by_id = HashMap::new();
        let mut declared_names = HashMap::new();
        let mut declared_ids = HashSet::new();
        for declaration in declarations {
            if by_id.insert(declaration.id.as_str(), declaration).is_some() {
                return Err(AgentError::invocation(format!(
                    "duplicate capability id: {}",
                    declaration.id
                )));
            }
            let count = declared_names
                .entry(declaration.id.model_name().to_owned())
                .or_insert(0);
            *count += 1;
            declared_ids.insert(declaration.id.to_string());
        }
        let mut set = CapabilitySet {
            routes: HashMap::new(),
            declared_names,
            declared_ids,
            descriptors: Vec::new(),
            allowed_ids: Vec::new(),
        };
        for id in &invocation.allowed_capabilities {
            let Some(declaration) = by_id.get(id.as_str()) else {
                return Err(AgentError::invocation(format!(
                    "unknown capability grant: {id}"
                )));
            };
            let kind = match declaration.id.as_str() {
                "ansi.query_content"
                | "ansi.transform_content"
                | "ansi.finish"
                | "ansi.query_log" => {
                    return Err(AgentError::invocation(format!(
                        "unsupported capability grant: {id}"
                    )));
                }
                "ansi.query_context_budget" => RouteKind::QueryContextBudget,
                _ => RouteKind::External(Box::new((*declaration).clone())),
            };
            set.add_route(
                declaration.id.model_name(),
                Route {
                    id: declaration.id.clone(),
                    schema: declaration.input_schema.clone(),
                    kind,
                },
                declaration.description.as_str(),
            )?;
        }
        if invocation.runtime_controls == crate::RuntimeControls::Disabled {
            return Ok(set);
        }
        if !invocation.publishable_events.is_empty() && invocation.source_queue_item_id.is_some() {
            set.add_internal(
                "publish_event",
                "ansi.publish_event",
                "Request an event when this agent attempt completes successfully.",
                object(json!({
                    "type": "object",
                    "required": ["event_type", "payload"],
                    "properties": {
                        "event_type": {"type": "string"},
                        "payload": {"type": "object"},
                        "at": {"type": "string"},
                    },
                    "additionalProperties": false,
                })),
                RouteKind::Publish,
            )?;
        }
        if invocation.source_queue_item_id.is_some() {
            set.add_internal(
                "wait_for",
                "ansi.wait_for",
                "End this run and resume when a matching event arrives.",
                object(json!({
                    "type": "object",
                    "required": ["event_type"],
                    "properties": {
                        "event_type": {"type": "string", "minLength": 1},
                        "fields": {"type": "object"},
                        "deadline": {"type": "string"},
                    },
                    "additionalProperties": false,
                })),
                RouteKind::Wait,
            )?;
        }
        if invocation.source_queue_item_id.is_some()
            && invocation.source_agent_id.is_some()
            && invocation.source_session_id.is_some()
        {
            set.add_internal(
                "cancel",
                "ansi.cancel",
                "Cancel an active wait or pending deferred publication from this session.",
                object(json!({
                    "type": "object",
                    "required": ["handle"],
                    "properties": {
                        "handle": {"type": "string", "pattern": "^(?:wait|pub)_.+$"},
                        "reason": {"type": "string", "minLength": 1},
                    },
                    "additionalProperties": false,
                })),
                RouteKind::Cancel,
            )?;
        }
        Ok(set)
    }

    fn add_internal(
        &mut self,
        name: &str,
        id: &str,
        description: &str,
        schema: Map<String, Value>,
        kind: RouteKind,
    ) -> Result<(), AgentError> {
        let id = id.parse::<CapabilityId>()?;
        self.add_route(name, Route { id, schema, kind }, description)
    }

    fn add_route(&mut self, name: &str, route: Route, description: &str) -> Result<(), AgentError> {
        if self.routes.contains_key(name) {
            return Err(AgentError::invocation(format!(
                "reserved or ambiguous capability name: {name}"
            )));
        }
        self.allowed_ids.push(route.id.clone());
        self.descriptors.push(json!({
            "type": "function",
                "function": {
                    "name": name,
                    "description": description,
                    "parameters": route.schema,
                },
        }));
        self.routes.insert(name.to_owned(), route);
        Ok(())
    }

    pub(super) fn validate<'a>(
        &'a self,
        parsed: &ParsedToolCall,
    ) -> Result<ValidatedRoute<'a>, (String, String)> {
        if let Some(parse_error) = &parsed.parse_error {
            return Err((parsed.parse_error_code.to_owned(), parse_error.clone()));
        }
        let Some(route) = self.routes.get(parsed.name.as_str()) else {
            let known_name = self.declared_names.get(parsed.name.as_str()) == Some(&1);
            if known_name || self.declared_ids.contains(parsed.name.as_str()) {
                return Err((
                    "disallowed-tool".to_owned(),
                    format!("tool is not allowed for this run: {}", parsed.name),
                ));
            }
            return Err((
                "unknown-tool".to_owned(),
                format!("unknown tool: {}", parsed.name),
            ));
        };
        if let Some(message) = schema_error(&Value::Object(parsed.params.clone()), &route.schema) {
            return Err((
                "invalid-tool-args".to_owned(),
                format!("model arguments: {message}"),
            ));
        }
        let canonical_params = parsed.params.clone();
        Ok(ValidatedRoute {
            route,
            canonical_params,
        })
    }
}

pub(super) struct ValidatedRoute<'a> {
    pub(super) route: &'a Route,
    pub(super) canonical_params: Map<String, Value>,
}
