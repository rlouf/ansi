//! Deterministic, read-only friction extractor over the runtime SQLite journal.
//!
//! Scans selected sessions without making any model calls, surfaces high-signal
//! failure, retry, truncation, delivery-conflict, correction, and recurring-tool
//! patterns, and materializes an inspectable `/evidence` bundle.

mod classify;
mod evidence;

use std::collections::{BTreeMap, BTreeSet};
use std::path::PathBuf;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use ansi_dispatch::Dispatch;
use ansi_journal::{Event, EventFilter};
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::host::event_types;
use crate::host::project_revision::ProjectRevisionStore;
use crate::host::session_index::{Selection, select_session, session_index};

use super::{LEARN_SESSION_PREFIX, LearnError};
use classify::{CommandCounts, extract_session_friction, truncate_snippet};

pub use evidence::{EvidenceBundle, write_evidence_bundle};

const MAX_SNIPPET_CHARS: usize = 300;

/// Filters which sessions `ansi learn` inspects from the runtime journal.
#[derive(Clone, Debug, Default)]
pub struct LearnFilter {
    /// Canonical workspace filter (`None` when `--all` is set).
    pub workspace: Option<PathBuf>,
    /// Explicit session selectors (`--session`, repeatable).
    pub sessions: Vec<String>,
    /// Inspect only the single most recent matching session (`--last`).
    pub last: bool,
    /// Optional agent slug filter (`--agent`).
    pub agent: Option<String>,
    /// Optional model profile/name filter (`--model`).
    pub model: Option<String>,
    /// Strictly exclude events at or below this cursor (from watermark).
    pub after_cursor: Option<u64>,
    /// Exclude events older than this Unix epoch millisecond timestamp (`--since`).
    pub since_ms: Option<i64>,
}

/// High-signal friction category extracted from durable session traces.
#[derive(Clone, Copy, Debug, Deserialize, Eq, Ord, PartialEq, PartialOrd, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum FrictionKind {
    /// Turn abort, `MaxModelCalls`, command timeout, or `pre-finish` rejection.
    MechanicalFailure,
    /// Isolated workspace write-scope violation, merge conflict, or delivery abort.
    DeliveryFailure,
    /// Failed tool call, blocked `pre-command`, or non-zero shell exit.
    ToolRetry,
    /// Truncated command stdout/stderr that may warrant filtering or a helper.
    OutputTruncation,
    /// Follow-up user message correcting or redirecting an earlier finished turn.
    UserCorrection,
    /// Recurring shell command or pipeline candidate for `bin/` tool forging.
    RecurringCommand,
}

impl FrictionKind {
    /// Stable snake_case identifier for rendering.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::MechanicalFailure => "mechanical_failure",
            Self::DeliveryFailure => "delivery_failure",
            Self::ToolRetry => "tool_retry",
            Self::OutputTruncation => "output_truncation",
            Self::UserCorrection => "user_correction",
            Self::RecurringCommand => "recurring_command",
        }
    }
}

/// One cited friction signal grounded in a specific journal event.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct FrictionItem {
    /// Friction category.
    pub kind: FrictionKind,
    /// Session where the signal occurred.
    pub session_id: String,
    /// Cited durable event id.
    pub event_id: String,
    /// Journal cursor of the cited event.
    pub cursor: u64,
    /// Unix millisecond timestamp of the cited event.
    pub timestamp_ms: i64,
    /// Concise one-line description.
    pub summary: String,
    /// Bounded evidence snippet when available.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub detail: Option<String>,
}

/// Summary of one inspected session included in the friction report.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct SessionDigest {
    /// Session id.
    pub session_id: String,
    /// Optional human-assigned session name.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    /// Agent slug that ran the session.
    pub agent: String,
    /// Workspace path from the pinned revision.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub workspace: Option<PathBuf>,
    /// Number of user turns in the session.
    pub turns: usize,
    /// Highest journal cursor seen in this session.
    pub latest_cursor: u64,
    /// Friction items attributed to this session.
    pub friction_count: usize,
}

/// Summary of a previous `ansi learn` session recovered from the journal.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct PriorLearnSession {
    /// Session id.
    pub session_id: String,
    /// Recorded outcome (`discarded`, `applied`, `invalid`, or `recorded`).
    pub outcome: String,
    /// Conclusion or steering preview.
    pub summary: String,
}

/// Complete deterministic friction digest produced for one `ansi learn` run.
#[derive(Clone, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
pub struct FrictionReport {
    /// Inspected sessions.
    pub sessions: Vec<SessionDigest>,
    /// Friction signals sorted by severity and cursor.
    pub items: Vec<FrictionItem>,
    /// Prior `ansi learn` sessions discovered in the journal.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub prior_learn_sessions: Vec<PriorLearnSession>,
    /// Highest cursor seen across inspected sessions.
    pub highest_cursor: u64,
    /// Most frequent non-`interactive` agent across inspected sessions.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub inferred_agent: Option<String>,
}

/// Parses a human lookback duration like `7d`, `24h`, `30m`, or `90s`.
///
/// # Errors
///
/// Returns [`LearnError::InvalidInput`] if the string is empty, zero, or has an unknown suffix.
pub fn parse_since_duration(raw: &str) -> Result<Duration, LearnError> {
    let trimmed = raw.trim();
    if trimmed.len() < 2 {
        return Err(LearnError::InvalidInput(format!(
            "invalid --since duration {raw:?}; use e.g. 7d, 24h, 30m, or 60s"
        )));
    }
    let (digits, unit) = trimmed.split_at(trimmed.len() - 1);
    let value: u64 = digits.parse().map_err(|_| {
        LearnError::InvalidInput(format!(
            "invalid --since duration {raw:?}; expected positive integer with d/h/m/s suffix"
        ))
    })?;
    if value == 0 {
        return Err(LearnError::InvalidInput(
            "--since duration must be positive".to_owned(),
        ));
    }
    let multiplier = match unit {
        "s" => 1_u64,
        "m" => 60,
        "h" => 3_600,
        "d" => 86_400,
        _ => {
            return Err(LearnError::InvalidInput(format!(
                "invalid --since unit {unit:?} in {raw:?}; expected d, h, m, or s"
            )));
        }
    };
    value
        .checked_mul(multiplier)
        .map(Duration::from_secs)
        .ok_or_else(|| LearnError::InvalidInput(format!("--since duration {raw:?} overflows")))
}

/// Computes `now - duration` as Unix epoch milliseconds.
#[must_use]
pub fn since_cutoff_ms(duration: Duration) -> i64 {
    let now_ms = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis();
    let delta_ms = duration.as_millis();
    i64::try_from(now_ms.saturating_sub(delta_ms)).unwrap_or(0)
}

/// Extracts a deterministic friction report from `dispatch` without mutating it.
///
/// # Errors
///
/// Returns [`LearnError`] when the journal cannot be queried or an explicit
/// `--session` selector matches no session or is ambiguous.
pub fn extract_friction(
    dispatch: &Dispatch,
    revision_store: &ProjectRevisionStore,
    filter: &LearnFilter,
) -> Result<FrictionReport, LearnError> {
    let mut revision_cache: BTreeMap<String, Option<PathBuf>> = BTreeMap::new();
    let mut model_cache: BTreeMap<String, Option<String>> = BTreeMap::new();
    let entries = session_index(dispatch, |rev_id| {
        revision_cache
            .entry(rev_id.to_owned())
            .or_insert_with(|| {
                let rev = revision_store.load(rev_id).ok().flatten()?;
                for agent in rev.active_agents() {
                    let key = format!("{rev_id}::{}", agent.slug);
                    let profile = rev
                        .agent(&agent.slug)
                        .and_then(|spec| spec.model.as_ref())
                        .and_then(|m| m.profile())
                        .map(str::to_owned);
                    model_cache.insert(key, profile);
                }
                Some(rev.project_root().to_path_buf())
            })
            .clone()
    })?;

    let mut prior_learn = Vec::new();
    let mut candidates = Vec::new();
    for entry in entries {
        let is_learn = entry
            .name
            .as_deref()
            .is_some_and(|name| name.starts_with(LEARN_SESSION_PREFIX));
        if is_learn {
            if let Some(ws) = &filter.workspace
                && entry.workspace.as_deref() != Some(ws.as_path())
            {
                continue;
            }
            if let Some(summary) =
                summarize_prior_learn(dispatch, &entry.id, entry.name.as_deref())?
            {
                prior_learn.push(summary);
            }
            continue;
        }
        if entry.turns == 0 {
            continue;
        }
        candidates.push(entry);
    }

    let selected_ids = resolve_selected_sessions(&candidates, &filter.sessions)?;
    let mut filtered = Vec::new();
    for entry in candidates {
        if let Some(ids) = &selected_ids {
            if !ids.contains(&entry.id) {
                continue;
            }
        } else {
            if let Some(ws) = &filter.workspace
                && entry.workspace.as_deref() != Some(ws.as_path())
            {
                continue;
            }
            if let Some(agent) = &filter.agent
                && entry.agent != *agent
            {
                continue;
            }
            if let Some(after) = filter.after_cursor
                && entry.latest_cursor <= after
            {
                continue;
            }
        }
        if let Some(model_filter) = &filter.model {
            let matches_revision_model = entry.revision_id.as_deref().is_some_and(|rev_id| {
                model_cache
                    .get(&format!("{rev_id}::{}", entry.agent))
                    .and_then(|opt| opt.as_deref())
                    == Some(model_filter.as_str())
            });
            if !matches_revision_model
                && !session_mentions_model(dispatch, &entry.id, model_filter)?
            {
                continue;
            }
        }
        filtered.push(entry);
    }

    filtered.sort_by_key(|entry| entry.latest_cursor);
    if filter.last
        && let Some(last) = filtered.pop()
    {
        filtered = vec![last];
    }

    let mut report = FrictionReport {
        prior_learn_sessions: prior_learn,
        ..FrictionReport::default()
    };
    let mut command_counts: CommandCounts = BTreeMap::new();
    let mut agent_counts: BTreeMap<String, usize> = BTreeMap::new();

    for entry in filtered {
        let events = dispatch.list_events(&EventFilter {
            session_id: Some(entry.id.clone()),
            ..EventFilter::default()
        })?;
        let scoped_events: Vec<&Event> = events
            .iter()
            .filter(|event| {
                let cursor = event.cursor.unwrap_or(0);
                if selected_ids.is_none()
                    && !filter.last
                    && let Some(after) = filter.after_cursor
                    && cursor <= after
                {
                    return false;
                }
                if let Some(since_ms) = filter.since_ms
                    && event.timestamp_ms < since_ms
                {
                    return false;
                }
                true
            })
            .collect();
        if scoped_events.is_empty() {
            continue;
        }
        let session_cursor = scoped_events
            .iter()
            .filter_map(|e| e.cursor)
            .max()
            .unwrap_or(entry.latest_cursor);
        report.highest_cursor = report.highest_cursor.max(session_cursor);

        let before_count = report.items.len();
        extract_session_friction(
            &entry.id,
            &scoped_events,
            &mut report.items,
            &mut command_counts,
        );
        let friction_count = report.items.len() - before_count;

        if !entry.agent.is_empty() && entry.agent != "interactive" {
            *agent_counts.entry(entry.agent.clone()).or_insert(0) += 1;
        }
        report.sessions.push(SessionDigest {
            session_id: entry.id,
            name: entry.name,
            agent: entry.agent,
            workspace: entry.workspace,
            turns: entry.turns,
            latest_cursor: session_cursor,
            friction_count,
        });
    }

    for (signature, occurrences) in command_counts {
        let is_pipeline = signature.contains('|') || signature.contains("&&");
        if occurrences.len() >= 2 && (is_pipeline || occurrences.len() >= 3) {
            let first = &occurrences[0];
            report.items.push(FrictionItem {
                kind: FrictionKind::RecurringCommand,
                session_id: first.session_id.clone(),
                event_id: first.event_id.clone(),
                cursor: first.cursor,
                timestamp_ms: first.timestamp_ms,
                summary: format!(
                    "command pattern ran {} times (candidate for bin/ helper): {}",
                    occurrences.len(),
                    truncate_snippet(&signature, 100)
                ),
                detail: Some(truncate_snippet(&first.command, MAX_SNIPPET_CHARS)),
            });
        }
    }

    report
        .items
        .sort_by_key(|item| (item.kind, item.cursor, item.event_id.clone()));
    report.inferred_agent = agent_counts
        .into_iter()
        .max_by_key(|(_slug, count)| *count)
        .map(|(slug, _count)| slug);
    Ok(report)
}

fn resolve_selected_sessions(
    candidates: &[crate::host::SessionIndexEntry],
    selectors: &[String],
) -> Result<Option<BTreeSet<String>>, LearnError> {
    if selectors.is_empty() {
        return Ok(None);
    }
    let pairs: Vec<(&str, Option<&str>)> = candidates
        .iter()
        .map(|e| (e.id.as_str(), e.name.as_deref()))
        .collect();
    let mut ids = BTreeSet::new();
    for selector in selectors {
        match select_session(pairs.iter().copied(), selector) {
            Selection::Unique(id) => {
                ids.insert(id);
            }
            Selection::Ambiguous => {
                return Err(LearnError::InvalidInput(format!(
                    "session selector {selector:?} is ambiguous"
                )));
            }
            Selection::None => {
                return Err(LearnError::InvalidInput(format!(
                    "no session matches {selector:?}"
                )));
            }
        }
    }
    Ok(Some(ids))
}

fn summarize_prior_learn(
    dispatch: &Dispatch,
    session_id: &str,
    session_name: Option<&str>,
) -> Result<Option<PriorLearnSession>, LearnError> {
    let events = dispatch.list_events(&EventFilter {
        session_id: Some(session_id.to_owned()),
        ..EventFilter::default()
    })?;
    let mut outcome = match session_name {
        Some(name) if name.contains("-discarded-") => "discarded".to_owned(),
        Some(name) if name.contains("-applied-") => "applied".to_owned(),
        Some(name) if name.contains("-invalid-") => "invalid".to_owned(),
        _ => "recorded".to_owned(),
    };
    let mut last_note = String::new();
    for event in &events {
        if event.event_type == event_types::LEARN_OUTCOME {
            if let Some(status) = event.payload.get("outcome").and_then(Value::as_str) {
                outcome = status.to_owned();
            }
            if let Some(note) = event.payload.get("summary").and_then(Value::as_str) {
                last_note = note.to_owned();
            }
        } else if event.event_type == event_types::MODEL_CALL_COMPLETED
            && let Some(content) = event.payload.get("content").and_then(Value::as_str)
            && !content.trim().is_empty()
        {
            last_note = truncate_snippet(content.trim(), 160);
        }
    }
    if last_note.is_empty() && outcome == "recorded" {
        return Ok(None);
    }
    Ok(Some(PriorLearnSession {
        session_id: session_id.to_owned(),
        outcome,
        summary: last_note,
    }))
}

fn session_mentions_model(
    dispatch: &Dispatch,
    session_id: &str,
    model_filter: &str,
) -> Result<bool, LearnError> {
    let events = dispatch.list_events(&EventFilter {
        session_id: Some(session_id.to_owned()),
        ..EventFilter::default()
    })?;
    Ok(events.iter().any(|event| {
        event
            .payload
            .get("model")
            .and_then(Value::as_str)
            .is_some_and(|m| m == model_filter)
    }))
}
