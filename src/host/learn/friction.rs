//! Deterministic, read-only friction extractor over the runtime SQLite journal.
//!
//! Scans selected sessions without making any model calls, surfaces high-signal
//! failure, retry, truncation, delivery-conflict, correction, and recurring-tool
//! patterns, and materializes an inspectable `/evidence` bundle.

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use ansi_dispatch::Dispatch;
use ansi_journal::{Event, EventFilter};
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::host::project_revision::ProjectRevisionStore;
use crate::host::session_index::{Selection, select_session, session_index};

use super::LEARN_SESSION_PREFIX;

const MAX_SNIPPET_CHARS: usize = 300;
const MAX_EVENTS_PER_SESSION_FILE: usize = 500;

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
    /// Category of friction detected.
    pub kind: FrictionKind,
    /// Session where the friction occurred.
    pub session_id: String,
    /// Event ID citing the exact durable fact.
    pub event_id: String,
    /// Journal cursor of the cited event.
    pub cursor: u64,
    /// Timestamp (Unix ms) of the cited event.
    pub timestamp_ms: i64,
    /// Concise one-line description.
    pub summary: String,
    /// Optional bounded evidence snippet (stderr, command, conflict paths).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub detail: Option<String>,
}

/// Summary of one inspected session included in the friction report.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct SessionDigest {
    /// Session identifier.
    pub session_id: String,
    /// Human-assigned session name when present.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    /// Agent slug that ran the session.
    pub agent: String,
    /// Workspace path when known from the pinned revision.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub workspace: Option<PathBuf>,
    /// Number of user turns in the session.
    pub turns: usize,
    /// Latest journal cursor observed in this session.
    pub latest_cursor: u64,
    /// Number of friction signals attributed to this session.
    pub friction_count: usize,
}

/// Summary of a previous `ansi learn` session recovered from the journal.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct PriorLearnSession {
    /// Session identifier.
    pub session_id: String,
    /// Outcome label (`discarded`, `applied`, or `recorded`).
    pub outcome: String,
    /// Short preview of the learn session's conclusion or user steering.
    pub summary: String,
}

/// Complete deterministic friction digest produced for one `ansi learn` run.
#[derive(Clone, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
pub struct FrictionReport {
    /// Sessions analyzed in this run.
    pub sessions: Vec<SessionDigest>,
    /// Extracted friction signals ordered by severity and cursor.
    pub items: Vec<FrictionItem>,
    /// Prior `ansi learn` sessions discovered in the journal.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub prior_learn_sessions: Vec<PriorLearnSession>,
    /// Highest journal cursor seen across inspected sessions.
    pub highest_cursor: u64,
    /// Most frequent non-`interactive` agent among inspected sessions.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub inferred_agent: Option<String>,
}

/// Materialized read-only `/evidence` files kept alive for the learn session.
pub struct EvidenceBundle {
    /// Host read-only fallback directory (for test shell controller / inspection).
    pub dir: tempfile::TempDir,
    /// Relative path -> raw UTF-8 bytes for mounting read-only over 9P at `/agent/evidence`.
    pub ninep_files: BTreeMap<String, Arc<[u8]>>,
}

/// Parses a human lookback duration like `7d`, `24h`, `30m`, or `90s`.
///
/// # Errors
///
/// Returns an error if the string is empty, zero, or has an unknown suffix.
pub fn parse_since_duration(raw: &str) -> Result<Duration, String> {
    let trimmed = raw.trim();
    if trimmed.len() < 2 {
        return Err(format!(
            "invalid --since duration {raw:?}; use e.g. 7d, 24h, 30m, or 60s"
        ));
    }
    let (digits, unit) = trimmed.split_at(trimmed.len() - 1);
    let value: u64 = digits.parse().map_err(|_| {
        format!("invalid --since duration {raw:?}; expected positive integer with d/h/m/s suffix")
    })?;
    if value == 0 {
        return Err("--since duration must be positive".to_owned());
    }
    let multiplier = match unit {
        "s" => 1_u64,
        "m" => 60,
        "h" => 3_600,
        "d" => 86_400,
        _ => {
            return Err(format!(
                "invalid --since unit {unit:?} in {raw:?}; expected d, h, m, or s"
            ));
        }
    };
    value
        .checked_mul(multiplier)
        .map(Duration::from_secs)
        .ok_or_else(|| format!("--since duration {raw:?} overflows"))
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

struct CommandOccurrence {
    session_id: String,
    event_id: String,
    cursor: u64,
    timestamp_ms: i64,
    command: String,
}

type CommandCounts = BTreeMap<String, Vec<CommandOccurrence>>;

/// Extracts a deterministic friction report from `dispatch` without mutating it.
///
/// # Errors
///
/// Returns an error when the journal cannot be queried or an explicit
/// `--session` selector matches no session or is ambiguous.
pub fn extract_friction(
    dispatch: &Dispatch,
    revision_store: &ProjectRevisionStore,
    filter: &LearnFilter,
) -> Result<FrictionReport, String> {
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
    })
    .map_err(|error| format!("cannot read session index: {error}"))?;

    // Separate prior `ansi learn` sessions so we can report them without
    // treating them as target friction sessions.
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

    // Resolve explicit `--session` selectors if provided.
    let selected_ids: Option<BTreeSet<String>> = if filter.sessions.is_empty() {
        None
    } else {
        let pairs: Vec<(&str, Option<&str>)> = candidates
            .iter()
            .map(|e| (e.id.as_str(), e.name.as_deref()))
            .collect();
        let mut ids = BTreeSet::new();
        for selector in &filter.sessions {
            match select_session(pairs.iter().copied(), selector) {
                Selection::Unique(id) => {
                    ids.insert(id);
                }
                Selection::Ambiguous => {
                    return Err(format!("session selector {selector:?} is ambiguous"));
                }
                Selection::None => {
                    return Err(format!("no session matches {selector:?}"));
                }
            }
        }
        Some(ids)
    };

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

    // Sort newest first if `--last`, otherwise chronological by latest_cursor.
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
        let events = dispatch
            .list_events(&EventFilter {
                session_id: Some(entry.id.clone()),
                ..EventFilter::default()
            })
            .map_err(|error| format!("cannot read events for session {}: {error}", entry.id))?;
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

    // Emit recurring multi-step commands or repeated pipelines as tool-forging candidates.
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

fn extract_session_friction(
    session_id: &str,
    events: &[&Event],
    items: &mut Vec<FrictionItem>,
    command_counts: &mut CommandCounts,
) {
    let mut user_turns = 0_usize;
    let mut saw_model_reply = false;

    for event in events {
        let cursor = event.cursor.unwrap_or(0);
        let etype = event.event_type.as_str();

        if etype == ansi_dispatch::event_types::SESSION_MESSAGE_REQUESTED {
            user_turns += 1;
            if user_turns >= 2
                && saw_model_reply
                && let Some(msg) = event.payload.get("message").and_then(Value::as_str)
                && !msg.trim().is_empty()
            {
                items.push(FrictionItem {
                    kind: FrictionKind::UserCorrection,
                    session_id: session_id.to_owned(),
                    event_id: event.id.clone(),
                    cursor,
                    timestamp_ms: event.timestamp_ms,
                    summary: format!(
                        "follow-up user turn #{user_turns}: {}",
                        truncate_snippet(msg.trim(), 120)
                    ),
                    detail: Some(truncate_snippet(msg.trim(), MAX_SNIPPET_CHARS)),
                });
            }
            continue;
        }

        if etype == "ansi.model_call.completed" {
            saw_model_reply = true;
            continue;
        }

        if etype == "ansi.turn.failed" {
            let reason = event
                .payload
                .get("reason")
                .or_else(|| event.payload.get("content"))
                .and_then(Value::as_str)
                .unwrap_or("turn failed");
            items.push(FrictionItem {
                kind: FrictionKind::MechanicalFailure,
                session_id: session_id.to_owned(),
                event_id: event.id.clone(),
                cursor,
                timestamp_ms: event.timestamp_ms,
                summary: format!("turn failed/aborted: {}", truncate_snippet(reason, 120)),
                detail: Some(truncate_snippet(reason, MAX_SNIPPET_CHARS)),
            });
            continue;
        }

        if etype == ansi_agent::PRE_FINISH_REJECTED_EVENT {
            let attempt = event
                .payload
                .get("attempt")
                .and_then(Value::as_u64)
                .unwrap_or(1);
            let feedback = event
                .payload
                .get("feedback")
                .and_then(Value::as_str)
                .unwrap_or("");
            items.push(FrictionItem {
                kind: FrictionKind::MechanicalFailure,
                session_id: session_id.to_owned(),
                event_id: event.id.clone(),
                cursor,
                timestamp_ms: event.timestamp_ms,
                summary: format!("pre-finish hook rejected answer (attempt {attempt})"),
                detail: (!feedback.is_empty())
                    .then(|| truncate_snippet(feedback, MAX_SNIPPET_CHARS)),
            });
            continue;
        }

        if etype == "runtime.attempt.failed" {
            let detail = event
                .payload
                .get("error")
                .or_else(|| event.payload.get("detail"))
                .and_then(Value::as_str)
                .unwrap_or("attempt failed");
            items.push(FrictionItem {
                kind: FrictionKind::MechanicalFailure,
                session_id: session_id.to_owned(),
                event_id: event.id.clone(),
                cursor,
                timestamp_ms: event.timestamp_ms,
                summary: format!("runtime attempt failed: {}", truncate_snippet(detail, 120)),
                detail: Some(truncate_snippet(detail, MAX_SNIPPET_CHARS)),
            });
            continue;
        }

        if etype == "runtime.delivery.conflicted" {
            let err = event
                .payload
                .get("error")
                .and_then(Value::as_str)
                .unwrap_or("delivery conflicted");
            let paths = event
                .payload
                .get("conflict_paths")
                .and_then(Value::as_array)
                .map(|arr| {
                    arr.iter()
                        .filter_map(Value::as_str)
                        .collect::<Vec<_>>()
                        .join(", ")
                })
                .unwrap_or_default();
            let summary = if paths.is_empty() {
                format!("delivery conflicted: {}", truncate_snippet(err, 120))
            } else {
                format!("delivery conflicted on [{paths}]")
            };
            items.push(FrictionItem {
                kind: FrictionKind::DeliveryFailure,
                session_id: session_id.to_owned(),
                event_id: event.id.clone(),
                cursor,
                timestamp_ms: event.timestamp_ms,
                summary,
                detail: Some(truncate_snippet(err, MAX_SNIPPET_CHARS)),
            });
            continue;
        }

        if etype == "runtime.delivery.aborted" {
            let reason = event
                .payload
                .get("reason")
                .and_then(Value::as_str)
                .unwrap_or("delivery aborted");
            items.push(FrictionItem {
                kind: FrictionKind::DeliveryFailure,
                session_id: session_id.to_owned(),
                event_id: event.id.clone(),
                cursor,
                timestamp_ms: event.timestamp_ms,
                summary: format!("delivery aborted: {}", truncate_snippet(reason, 120)),
                detail: Some(truncate_snippet(reason, MAX_SNIPPET_CHARS)),
            });
            continue;
        }

        if etype == "ansi.tool_call.failed" || etype == "ansi.tool_call.completed" {
            let result = event.payload.get("result");
            let ok = result
                .and_then(|r| r.get("ok"))
                .and_then(Value::as_bool)
                .unwrap_or(etype == "ansi.tool_call.completed");
            let name = event
                .payload
                .get("name")
                .and_then(Value::as_str)
                .unwrap_or("tool");
            let metadata = result.and_then(|r| r.get("metadata"));
            let command = metadata
                .and_then(|m| m.get("command"))
                .and_then(Value::as_str)
                .unwrap_or("");
            if !command.is_empty() {
                let sig = normalize_command_signature(command);
                command_counts
                    .entry(sig)
                    .or_default()
                    .push(CommandOccurrence {
                        session_id: session_id.to_owned(),
                        event_id: event.id.clone(),
                        cursor,
                        timestamp_ms: event.timestamp_ms,
                        command: command.to_owned(),
                    });
            }
            if metadata
                .and_then(|m| m.get("timed_out"))
                .and_then(Value::as_bool)
                == Some(true)
            {
                items.push(FrictionItem {
                    kind: FrictionKind::MechanicalFailure,
                    session_id: session_id.to_owned(),
                    event_id: event.id.clone(),
                    cursor,
                    timestamp_ms: event.timestamp_ms,
                    summary: format!("command timed out: {}", truncate_snippet(command, 100)),
                    detail: extract_tool_text(result),
                });
            } else if !ok {
                let err_msg = result
                    .and_then(|r| r.get("error"))
                    .and_then(|e| e.get("message"))
                    .and_then(Value::as_str)
                    .or_else(|| event.payload.get("error").and_then(Value::as_str))
                    .unwrap_or("tool call failed");
                items.push(FrictionItem {
                    kind: FrictionKind::ToolRetry,
                    session_id: session_id.to_owned(),
                    event_id: event.id.clone(),
                    cursor,
                    timestamp_ms: event.timestamp_ms,
                    summary: format!(
                        "{name} failed: {}",
                        truncate_snippet(if command.is_empty() { err_msg } else { command }, 100)
                    ),
                    detail: extract_tool_text(result)
                        .or_else(|| Some(truncate_snippet(err_msg, MAX_SNIPPET_CHARS))),
                });
            }
            let stdout_trunc = metadata
                .and_then(|m| m.get("stdout_truncated"))
                .and_then(Value::as_bool)
                == Some(true);
            let stderr_trunc = metadata
                .and_then(|m| m.get("stderr_truncated"))
                .and_then(Value::as_bool)
                == Some(true);
            if stdout_trunc || stderr_trunc {
                items.push(FrictionItem {
                    kind: FrictionKind::OutputTruncation,
                    session_id: session_id.to_owned(),
                    event_id: event.id.clone(),
                    cursor,
                    timestamp_ms: event.timestamp_ms,
                    summary: format!(
                        "command output truncated: {}",
                        truncate_snippet(command, 100)
                    ),
                    detail: extract_tool_text(result),
                });
            }
            continue;
        }

        if etype == "ansi.shell.command" {
            let outcome = event
                .payload
                .get("outcome")
                .and_then(Value::as_str)
                .unwrap_or("");
            let command = event
                .payload
                .get("command")
                .and_then(Value::as_str)
                .unwrap_or("");
            if outcome == "timed_out" {
                items.push(FrictionItem {
                    kind: FrictionKind::MechanicalFailure,
                    session_id: session_id.to_owned(),
                    event_id: event.id.clone(),
                    cursor,
                    timestamp_ms: event.timestamp_ms,
                    summary: format!(
                        "shell command timed out: {}",
                        truncate_snippet(command, 100)
                    ),
                    detail: event
                        .payload
                        .get("output")
                        .and_then(|o| o.get("stdout"))
                        .and_then(Value::as_str)
                        .map(|s| truncate_snippet(s, MAX_SNIPPET_CHARS)),
                });
            } else if outcome == "completed"
                && let Some(exit_code) = event.payload.get("exit_code").and_then(Value::as_i64)
                && exit_code != 0
            {
                let snippet = event
                    .payload
                    .get("output")
                    .and_then(|o| o.get("stderr").or_else(|| o.get("stdout")))
                    .and_then(Value::as_str)
                    .map(|s| truncate_snippet(s, MAX_SNIPPET_CHARS));
                items.push(FrictionItem {
                    kind: FrictionKind::ToolRetry,
                    session_id: session_id.to_owned(),
                    event_id: event.id.clone(),
                    cursor,
                    timestamp_ms: event.timestamp_ms,
                    summary: format!(
                        "shell command exited {exit_code}: {}",
                        truncate_snippet(command, 100)
                    ),
                    detail: snippet,
                });
            }
        }
    }
}

fn summarize_prior_learn(
    dispatch: &Dispatch,
    session_id: &str,
    session_name: Option<&str>,
) -> Result<Option<PriorLearnSession>, String> {
    let events = dispatch
        .list_events(&EventFilter {
            session_id: Some(session_id.to_owned()),
            ..EventFilter::default()
        })
        .map_err(|error| format!("cannot read prior learn session {session_id}: {error}"))?;
    let mut outcome = match session_name {
        Some(name) if name.contains("-discarded-") => "discarded".to_owned(),
        Some(name) if name.contains("-applied-") => "applied".to_owned(),
        Some(name) if name.contains("-invalid-") => "invalid".to_owned(),
        _ => "recorded".to_owned(),
    };
    let mut last_note = String::new();
    for event in &events {
        if event.event_type == "ansi.learn.outcome" {
            if let Some(status) = event.payload.get("outcome").and_then(Value::as_str) {
                outcome = status.to_owned();
            }
            if let Some(note) = event.payload.get("summary").and_then(Value::as_str) {
                last_note = note.to_owned();
            }
        } else if event.event_type == "ansi.model_call.completed"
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
) -> Result<bool, String> {
    let events = dispatch
        .list_events(&EventFilter {
            session_id: Some(session_id.to_owned()),
            ..EventFilter::default()
        })
        .map_err(|error| format!("cannot inspect session {session_id}: {error}"))?;
    Ok(events.iter().any(|event| {
        event
            .payload
            .get("model")
            .and_then(Value::as_str)
            .is_some_and(|m| m == model_filter)
    }))
}

/// Materializes `friction.json` and per-session `sessions/<id>.jsonl` read-only
/// for both `/agent/evidence` (9P) and the host fallback directory.
///
/// # Errors
///
/// Returns an error when temporary evidence files cannot be created or written.
pub fn write_evidence_bundle(
    dispatch: &Dispatch,
    report: &FrictionReport,
) -> Result<EvidenceBundle, String> {
    let dir = tempfile::Builder::new()
        .prefix("ansi-learn-evidence-")
        .tempdir()
        .map_err(|error| format!("cannot create evidence directory: {error}"))?;
    let sessions_dir = dir.path().join("sessions");
    fs::create_dir_all(&sessions_dir)
        .map_err(|error| format!("cannot create evidence sessions directory: {error}"))?;

    let mut ninep_files: BTreeMap<String, Arc<[u8]>> = BTreeMap::new();
    let mut friction_bytes = serde_json::to_vec_pretty(report)
        .map_err(|error| format!("cannot encode friction report: {error}"))?;
    friction_bytes.push(b'\n');
    let friction_path = dir.path().join("friction.json");
    fs::write(&friction_path, &friction_bytes)
        .map_err(|error| format!("cannot write friction.json: {error}"))?;
    let _ = fs::set_permissions(&friction_path, fs::Permissions::from_mode(0o444));
    ninep_files.insert("friction.json".to_owned(), Arc::from(friction_bytes));

    for session in &report.sessions {
        let events = dispatch
            .list_events(&EventFilter {
                session_id: Some(session.session_id.clone()),
                ..EventFilter::default()
            })
            .map_err(|error| format!("cannot export session {}: {error}", session.session_id))?;
        let mut lines = Vec::new();
        for event in events.iter().take(MAX_EVENTS_PER_SESSION_FILE) {
            if let Ok(line) = serde_json::to_string(event) {
                lines.push(line);
            }
        }
        let mut body = lines.join("\n").into_bytes();
        if !body.is_empty() {
            body.push(b'\n');
        }
        let safe_name = sanitize_filename(&session.session_id);
        let rel = format!("sessions/{safe_name}.jsonl");
        let file_path = sessions_dir.join(format!("{safe_name}.jsonl"));
        fs::write(&file_path, &body).map_err(|error| format!("cannot write {rel}: {error}"))?;
        let _ = fs::set_permissions(&file_path, fs::Permissions::from_mode(0o444));
        ninep_files.insert(rel, Arc::from(body));
    }
    Ok(EvidenceBundle { dir, ninep_files })
}

fn sanitize_filename(id: &str) -> String {
    id.chars()
        .map(|ch| {
            if ch.is_ascii_alphanumeric() || matches!(ch, '-' | '_') {
                ch
            } else {
                '_'
            }
        })
        .collect()
}

fn normalize_command_signature(command: &str) -> String {
    command
        .split_whitespace()
        .take(6)
        .collect::<Vec<_>>()
        .join(" ")
}

fn extract_tool_text(result: Option<&Value>) -> Option<String> {
    let text = result?
        .get("content")?
        .as_array()?
        .first()?
        .get("text")?
        .as_str()?;
    let trimmed = text.trim();
    if trimmed.is_empty() {
        None
    } else {
        Some(truncate_snippet(trimmed, MAX_SNIPPET_CHARS))
    }
}

fn truncate_snippet(text: &str, max_chars: usize) -> String {
    let count = text.chars().count();
    if count <= max_chars {
        return text.to_owned();
    }
    let mut out: String = text.chars().take(max_chars).collect();
    out.push('…');
    out
}
