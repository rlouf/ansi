//! Deterministic event route matching and session resolution.

mod template;

use std::collections::{BTreeMap, HashMap};
use std::fmt;
use std::str::FromStr;

use ansi_journal::Event;
use serde_json::{Map, Value};

pub use self::template::render_event_template;
use crate::identity::{QueueItemId, SessionId, queue_item_id};

/// Matches an event type with case-sensitive shell-style glob semantics.
///
/// # Examples
///
/// ```
/// let pattern = ansi_dispatch::EventPattern::new("orders.*");
/// let event = ansi_journal::Event {
///     id: "evt_1".to_owned(),
///     event_type: "orders.created".to_owned(),
///     source: "shop".to_owned(),
///     payload: serde_json::Map::new(),
///     idempotency_key: None,
///     caused_by: None,
///     session_id: None,
///     run_id: None,
///     turn_id: None,
///     timestamp_ms: 1,
///     cursor: None,
/// };
/// assert!(pattern.matches(&event));
/// ```
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct EventPattern {
    text: String,
    kind: PatternKind,
    filter: BTreeMap<String, Value>,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum PatternKind {
    Exact,
    ShellGlob,
}

impl EventPattern {
    /// Creates a pattern from its authored text.
    pub fn new(pattern: impl Into<String>) -> Self {
        EventPattern {
            text: pattern.into(),
            kind: PatternKind::ShellGlob,
            filter: BTreeMap::new(),
        }
    }

    /// Creates an exact event type accepted by a normalized authored agent.
    pub fn exact(event_type: impl Into<String>) -> Self {
        EventPattern {
            text: event_type.into(),
            kind: PatternKind::Exact,
            filter: BTreeMap::new(),
        }
    }

    /// Attaches declarative dotted-path `where:` payload predicates (combined with logical AND).
    pub fn with_filter(mut self, filter: BTreeMap<String, Value>) -> Self {
        self.filter = filter;
        self
    }

    /// Returns the authored pattern text.
    pub fn as_str(&self) -> &str {
        &self.text
    }

    /// Returns any attached payload filter predicates.
    pub fn filter(&self) -> &BTreeMap<String, Value> {
        &self.filter
    }

    /// Reports whether the event type and all `where:` payload predicates satisfy this pattern.
    pub fn matches(&self, event: &Event) -> bool {
        let type_matches = match self.kind {
            PatternKind::Exact => self.text == event.event_type,
            PatternKind::ShellGlob => shell_glob_matches(&self.text, &event.event_type),
        };
        if !type_matches {
            return false;
        }
        payload_matches_filter(&event.payload, &self.filter)
    }
}

fn payload_matches_filter(payload: &Map<String, Value>, filter: &BTreeMap<String, Value>) -> bool {
    for (path, matcher) in filter {
        let actual = resolve_payload_path(payload, path);
        if !matcher_matches(actual, matcher) {
            return false;
        }
    }
    true
}

/// Reports whether a payload satisfies every predicate of a `where` clause.
///
/// The clause is a JSON object of dotted paths and matchers, read exactly as
/// an [`EventPattern`] filter reads them, so a wait and a subscription share
/// one filter language.
pub(crate) fn payload_matches_where(
    payload: &Map<String, Value>,
    filter: &Map<String, Value>,
) -> bool {
    filter
        .iter()
        .all(|(path, matcher)| matcher_matches(resolve_payload_path(payload, path), matcher))
}

/// Names the first `where` predicate a payload filter cannot evaluate.
///
/// # Examples
///
/// ```
/// let filter = serde_json::json!({"data.state": {"matches": "open"}});
/// let error = ansi_dispatch::validate_payload_filter(filter.as_object().unwrap()).unwrap_err();
/// assert_eq!(error.path(), "data.state");
/// ```
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct PayloadFilterError {
    path: String,
    reason: &'static str,
}

impl PayloadFilterError {
    /// Returns the dotted path whose matcher is invalid.
    pub fn path(&self) -> &str {
        &self.path
    }

    /// Returns why the matcher cannot be evaluated.
    pub fn reason(&self) -> &'static str {
        self.reason
    }
}

impl fmt::Display for PayloadFilterError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(formatter, "where predicate {:?} {}", self.path, self.reason)
    }
}

impl std::error::Error for PayloadFilterError {}

/// Checks that a `where` clause uses only matchers the filter language defines.
///
/// A matcher is a scalar compared for equality, a non-empty list of
/// alternatives, or an object with exactly one of the operators `not`,
/// `exists`, `glob`, `prefix`, and `contains`. An unknown operator never
/// matches, so a clause is checked before anything waits on it.
///
/// # Errors
///
/// Returns [`PayloadFilterError`] naming the first path whose matcher is
/// malformed.
///
/// # Examples
///
/// ```
/// let filter = serde_json::json!({
///     "data.issueId": "REM-78",
///     "data.state": ["open", "triage"],
///     "data.botActor": {"exists": false},
/// });
/// assert!(ansi_dispatch::validate_payload_filter(filter.as_object().unwrap()).is_ok());
/// ```
pub fn validate_payload_filter(filter: &Map<String, Value>) -> Result<(), PayloadFilterError> {
    for (path, matcher) in filter {
        let invalid = |reason| PayloadFilterError {
            path: path.clone(),
            reason,
        };
        if path.split('.').any(str::is_empty) {
            return Err(invalid("is not a dotted path of non-empty segments"));
        }
        validate_matcher(matcher).map_err(invalid)?;
    }
    Ok(())
}

fn validate_matcher(matcher: &Value) -> Result<(), &'static str> {
    match matcher {
        Value::Array(items) => {
            if items.is_empty() {
                return Err("lists no alternative");
            }
            items.iter().try_for_each(validate_matcher)
        }
        Value::Object(map) => {
            let mut operators = map.iter();
            let (Some((operator, operand)), None) = (operators.next(), operators.next()) else {
                return Err("must name exactly one operator");
            };
            match operator.as_str() {
                "not" => validate_matcher(operand),
                "exists" if operand.is_boolean() => Ok(()),
                "exists" => Err("needs true or false after exists"),
                "glob" | "prefix" | "contains" if operand.is_string() => Ok(()),
                "glob" | "prefix" | "contains" => Err("needs a string operand"),
                _ => Err("uses an unknown operator"),
            }
        }
        Value::Null | Value::Bool(_) | Value::Number(_) | Value::String(_) => Ok(()),
    }
}

fn resolve_payload_path<'a>(payload: &'a Map<String, Value>, path: &str) -> Option<&'a Value> {
    let mut segments = path.split('.');
    let first = segments.next()?;
    let mut current = payload.get(first)?;
    for segment in segments {
        current = current.as_object()?.get(segment)?;
    }
    Some(current)
}

fn matcher_matches(actual: Option<&Value>, matcher: &Value) -> bool {
    match matcher {
        Value::Array(items) => items.iter().any(|item| matcher_matches(actual, item)),
        Value::Object(map) => {
            if map.len() != 1 {
                return false;
            }
            let (op, operand) = map.iter().next().expect("checked len == 1");
            match op.as_str() {
                "not" => !matcher_matches(actual, operand),
                "exists" => operand
                    .as_bool()
                    .is_some_and(|expected| actual.is_some() == expected),
                "glob" => operand.as_str().is_some_and(|pattern| {
                    actual
                        .and_then(Value::as_str)
                        .is_some_and(|text| shell_glob_matches(pattern, text))
                }),
                "prefix" => operand.as_str().is_some_and(|prefix| {
                    actual
                        .and_then(Value::as_str)
                        .is_some_and(|text| text.starts_with(prefix))
                }),
                "contains" => operand.as_str().is_some_and(|needle| {
                    actual
                        .and_then(Value::as_str)
                        .is_some_and(|text| text.contains(needle))
                }),
                _ => false,
            }
        }
        scalar => match actual {
            Some(value) => scalar_eq(value, scalar),
            None => false,
        },
    }
}

fn scalar_eq(actual: &Value, expected: &Value) -> bool {
    if actual == expected {
        return true;
    }
    if let (Some(a), Some(b)) = (actual.as_f64(), expected.as_f64()) {
        return a == b;
    }
    false
}

/// Selects how an authored agent scopes durable session history.
///
/// The rule is resolved before a queue item becomes executable, so retries
/// keep the same durable session identity.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum SessionRule {
    /// Every event accepted by the agent shares one session.
    Shared,
    /// Every accepted event starts a distinct session.
    PerEvent,
    /// Event fields render a stable session suffix.
    Template(String),
}

impl SessionRule {
    /// Resolves the full agent session id before execution begins.
    ///
    /// # Errors
    ///
    /// Returns [`SessionError`] when a template is malformed, references a
    /// missing field, or applies an invalid Python format operation.
    pub fn resolve(&self, agent_id: &str, event: &Event) -> Result<SessionId, SessionError> {
        let suffix = match self {
            SessionRule::Shared => None,
            SessionRule::PerEvent => Some(event.id.clone()),
            SessionRule::Template(template) => Some(render_event_template(template, event)?),
        };
        Ok(SessionId::for_agent(agent_id, suffix.as_deref()))
    }
}

impl FromStr for SessionRule {
    type Err = SessionError;

    fn from_str(text: &str) -> Result<Self, Self::Err> {
        let rule = if text == "shared" {
            SessionRule::Shared
        } else if text == "per-event" {
            SessionRule::PerEvent
        } else {
            SessionRule::Template(text.to_owned())
        };
        Ok(rule)
    }
}

/// Describes one immutable event-to-agent route.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Route {
    agent_id: String,
    accepts: Vec<EventPattern>,
    session: SessionRule,
    lock_keys: Vec<String>,
    project_revision: Option<String>,
}

impl Route {
    /// Creates a route whose declaration order is retained by route planning.
    pub fn new(
        agent_id: impl Into<String>,
        accepts: Vec<EventPattern>,
        session: SessionRule,
        lock_keys: Vec<String>,
        project_revision: Option<String>,
    ) -> Self {
        Route {
            agent_id: agent_id.into(),
            accepts,
            session,
            lock_keys,
            project_revision,
        }
    }

    /// Returns the target agent id.
    pub fn agent_id(&self) -> &str {
        &self.agent_id
    }

    /// Reports whether at least one accepted pattern matches the event.
    pub fn matches(&self, event: &Event) -> bool {
        for pattern in &self.accepts {
            if pattern.matches(event) {
                return true;
            }
        }
        false
    }
}

/// Carries one deterministic event-to-agent binding.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct RouteDecision {
    agent_id: String,
    queue_item_id: QueueItemId,
    session_id: SessionId,
    lock_keys: Vec<String>,
    project_revision: Option<String>,
}

impl RouteDecision {
    pub(crate) fn bind_queue_item_id(&mut self, queue_item_id: QueueItemId) {
        self.queue_item_id = queue_item_id;
    }

    /// Returns the selected agent id.
    pub fn agent_id(&self) -> &str {
        &self.agent_id
    }

    /// Returns the retry-stable queue item identity.
    pub fn queue_item_id(&self) -> &QueueItemId {
        &self.queue_item_id
    }

    /// Returns the session resolved before execution.
    pub fn session_id(&self) -> &SessionId {
        &self.session_id
    }

    /// Returns every authored exclusion key in declaration order.
    pub fn lock_keys(&self) -> &[String] {
        &self.lock_keys
    }

    /// Returns the stored project revision when the route supplied one.
    pub fn project_revision(&self) -> Option<&str> {
        self.project_revision.as_deref()
    }
}

/// Plans every matching route while preserving declaration order.
///
/// # Errors
///
/// Returns [`SessionError`] if a matched route cannot resolve its session.
pub fn route_event(event: &Event, routes: &[Route]) -> Result<Vec<RouteDecision>, SessionError> {
    let mut decisions = Vec::new();
    for route in routes {
        if !route.matches(event) {
            continue;
        }
        decisions.push(RouteDecision {
            agent_id: route.agent_id.clone(),
            queue_item_id: queue_item_id(&event.id, &route.agent_id),
            session_id: route.session.resolve(&route.agent_id, event)?,
            lock_keys: route.lock_keys.clone(),
            project_revision: route.project_revision.clone(),
        });
    }
    if decisions.len() == 1 {
        decisions[0].queue_item_id = crate::identity::pending_queue_item_id(&event.id);
    }
    Ok(decisions)
}

/// Reports why a session template cannot produce a stable string suffix.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum SessionError {
    /// A replacement field has no closing brace or a lone closing brace exists.
    MalformedTemplate(String),
    /// The requested event or payload field does not exist.
    MissingField(String),
    /// The requested indexing or attribute operation is invalid for its value.
    InvalidField(String),
    /// A conversion or format specification is invalid for its value.
    InvalidFormat(String),
}

impl fmt::Display for SessionError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            SessionError::MalformedTemplate(template) => {
                write!(formatter, "malformed session template {template:?}")
            }
            SessionError::MissingField(field) => {
                write!(
                    formatter,
                    "session template references missing field {field:?}"
                )
            }
            SessionError::InvalidField(field) => {
                write!(formatter, "invalid session template field {field:?}")
            }
            SessionError::InvalidFormat(specification) => {
                write!(formatter, "invalid session format {specification:?}")
            }
        }
    }
}

impl std::error::Error for SessionError {}

fn shell_glob_matches(pattern: &str, candidate: &str) -> bool {
    let pattern: Vec<char> = pattern.chars().collect();
    let candidate: Vec<char> = candidate.chars().collect();
    let mut memo = HashMap::new();
    glob_suffix_matches(&pattern, &candidate, 0, 0, &mut memo)
}

fn glob_suffix_matches(
    pattern: &[char],
    candidate: &[char],
    pattern_index: usize,
    candidate_index: usize,
    memo: &mut HashMap<(usize, usize), bool>,
) -> bool {
    if let Some(answer) = memo.get(&(pattern_index, candidate_index)) {
        return *answer;
    }
    let answer = if pattern_index == pattern.len() {
        candidate_index == candidate.len()
    } else if pattern[pattern_index] == '*' {
        glob_suffix_matches(pattern, candidate, pattern_index + 1, candidate_index, memo)
            || (candidate_index < candidate.len()
                && glob_suffix_matches(
                    pattern,
                    candidate,
                    pattern_index,
                    candidate_index + 1,
                    memo,
                ))
    } else if candidate_index == candidate.len() {
        false
    } else if pattern[pattern_index] == '?' {
        glob_suffix_matches(
            pattern,
            candidate,
            pattern_index + 1,
            candidate_index + 1,
            memo,
        )
    } else if pattern[pattern_index] == '[' {
        match character_class(pattern, pattern_index, candidate[candidate_index]) {
            Some((class_end, true)) => {
                glob_suffix_matches(pattern, candidate, class_end + 1, candidate_index + 1, memo)
            }
            Some((_class_end, false)) => false,
            None => {
                pattern[pattern_index] == candidate[candidate_index]
                    && glob_suffix_matches(
                        pattern,
                        candidate,
                        pattern_index + 1,
                        candidate_index + 1,
                        memo,
                    )
            }
        }
    } else {
        pattern[pattern_index] == candidate[candidate_index]
            && glob_suffix_matches(
                pattern,
                candidate,
                pattern_index + 1,
                candidate_index + 1,
                memo,
            )
    };
    memo.insert((pattern_index, candidate_index), answer);
    answer
}

fn character_class(pattern: &[char], start: usize, candidate: char) -> Option<(usize, bool)> {
    let mut index = start + 1;
    let negated = pattern.get(index) == Some(&'!');
    if negated {
        index += 1;
    }
    let content_start = index;
    if pattern.get(index) == Some(&']') {
        index += 1;
    }
    while index < pattern.len() && pattern[index] != ']' {
        index += 1;
    }
    if index == pattern.len() || index == content_start {
        return None;
    }

    let mut matched = false;
    let mut class_index = content_start;
    while class_index < index {
        let first = pattern[class_index];
        if class_index + 2 < index && pattern[class_index + 1] == '-' {
            let last = pattern[class_index + 2];
            if first <= candidate && candidate <= last {
                matched = true;
            }
            class_index += 3;
        } else {
            if first == candidate {
                matched = true;
            }
            class_index += 1;
        }
    }
    if negated {
        matched = !matched;
    }
    Some((index, matched))
}

#[cfg(test)]
mod tests;
