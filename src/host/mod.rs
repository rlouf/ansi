//! Composes operating-system services for the native ansi application: the
//! runtime actor and its lanes, the scheduler, the interactive host, the
//! server that serves the namespace, project revisions, the Codex login
//! store, and plugins. The journal vocabulary the runtime appends is the
//! appendix of `spec/journal-v0.md`; the `ansi.*` event types there are
//! format identities and keep their names.

use std::fmt;

use ansi_agent::{AgentProposal, AgentRunResult, RunStopReason};
use ansi_dispatch::{AttemptCompletion, AttemptCompletionDisposition, AttemptControl};
use serde_json::{Map, Value};

mod agents;
pub mod backend;
mod builtin_agent;
mod codex_auth;
pub(in crate::host) mod context_state;
mod documents;
mod environment;
pub(crate) mod event_types;
pub mod filesystem;
mod host_model;
pub mod interactive;
mod io_runtime;
pub mod journal_read;
pub mod learn;
pub mod local_server;
pub mod mcp;
pub mod observation;
pub mod owned_runtime;
pub mod plugins;
pub(crate) mod project_config;
pub mod project_revision;
pub mod projection;
mod root;
mod root_client;
pub mod runtime;
pub mod runtime_services;
pub mod server;
pub mod services;
mod session_facts;
pub mod session_index;
pub mod session_request;
mod shell_backend;
mod skills;
mod subagents;
pub(crate) mod terminal;
mod timeline;

pub use backend::{Backend, BackendError, ProgressSource, RootClient, SubmittedTurn, TurnProgress};
pub use builtin_agent::INTERACTIVE_AGENT;
pub use codex_auth::{CodexAuthError, CredentialStore, codex_credentials};
pub use environment::{configure_session_evidence, namespace_actor, namespace_socket};
pub use interactive::{
    FollowedTurn, InteractiveAgent, InteractiveConfig, InteractiveHost, InvocationContext,
};
pub use journal_read::JournalRead;
pub use local_server::LocalServer;
pub use mcp::{McpError, McpPluginClient};
pub use owned_runtime::{OwnedRuntime, OwnedRuntimeStart, OwnershipError};
pub use project_config::{ProjectConfig, WorkspaceConfig};
pub use project_revision::{
    ActiveAgent, ActiveProjectStatus, ExecutorProfile, ExecutorReuse, Project, ProjectError,
    ProjectRevision, ProjectRevisionStore,
};
pub use projection::Projection;
pub use runtime::AgentProgress;
pub use runtime::{IngressResult, Runtime, RuntimeError, RuntimeStatus, RuntimeWake};
pub use runtime_services::{
    CallbackDraftRecorder, CallbackObserver, CancellationToken, ExecutorSelection,
    InvocationInputs, PrepareAgentError, PrepareAgentErrorKind, PreparedAgent, ScheduleStatus,
    Scheduler, SchedulerError, SchedulerErrorKind, SystemClock, UuidIdSource, prepare_agent,
};
pub use server::{ApplicationState, Server};
pub use session_facts::{
    ShellCommandRecord, append_session_event, session_name_event, shell_binding_event,
    shell_command_event, validate_session_name,
};
pub use session_index::{Selection, SessionIndexEntry, select_session, session_index};
pub use session_request::{SessionEnvelope, SessionRequest};
pub use shell_backend::configure_shell_controller;
pub use skills::instructions_with_skills;

/// Checks model profiles and verifies their endpoints before runtime startup.
pub async fn check_project_models(revision: &ProjectRevision) -> Result<Vec<String>, String> {
    host_model::check_project(revision).await
}

/// Classifies a failure while handing an agent result to Dispatch.
///
/// # Examples
///
/// ```
/// let kind = ansi::host::CompletionHandoffErrorKind::MalformedUsage;
/// assert_eq!(kind.reason(), "malformed_usage");
/// ```
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum CompletionHandoffErrorKind {
    /// A platform-sized request position does not fit Dispatch's durable type.
    ControlPositionOverflow,
    /// Agent telemetry carries a non-object usage value.
    MalformedUsage,
}

impl CompletionHandoffErrorKind {
    /// Returns a stable machine-readable reason.
    pub fn reason(self) -> &'static str {
        match self {
            CompletionHandoffErrorKind::ControlPositionOverflow => "control_position_overflow",
            CompletionHandoffErrorKind::MalformedUsage => "malformed_usage",
        }
    }
}

/// Reports why an agent result cannot become a Dispatch completion.
///
/// # Examples
///
/// ```
/// # fn inspect(error: &ansi::host::CompletionHandoffError) {
/// assert!(!error.detail().is_empty());
/// let _kind = error.kind();
/// # }
/// ```
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct CompletionHandoffError {
    kind: CompletionHandoffErrorKind,
    detail: String,
}

impl CompletionHandoffError {
    fn new(kind: CompletionHandoffErrorKind, detail: impl Into<String>) -> Self {
        CompletionHandoffError {
            kind,
            detail: detail.into(),
        }
    }

    /// Returns the stable failure class.
    pub fn kind(&self) -> CompletionHandoffErrorKind {
        self.kind
    }

    /// Returns the stable machine-readable reason.
    pub fn reason(&self) -> &'static str {
        self.kind.reason()
    }

    /// Returns the human-readable failure detail.
    pub fn detail(&self) -> &str {
        &self.detail
    }
}

impl fmt::Display for CompletionHandoffError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(formatter, "{}: {}", self.reason(), self.detail)
    }
}

impl std::error::Error for CompletionHandoffError {}

/// Converts one successful agent result into a typed Dispatch completion.
///
/// # Examples
///
/// ```
/// let result = ansi_agent::AgentRunResult {
///     final_answer: "done".to_owned(),
///     ..ansi_agent::AgentRunResult::default()
/// };
/// let completion = ansi::host::attempt_completion("2026-08-12T10:00:01Z", &result)?;
/// assert_eq!(completion.metadata()["final_answer"], "done");
/// # Ok::<(), ansi::host::CompletionHandoffError>(())
/// ```
///
/// # Errors
///
/// Returns [`CompletionHandoffError`] when usage telemetry is not an object, a
/// control position does not fit Dispatch's durable `u64`, or the result
/// contains a content-promotion proposal that Dispatch cannot commit atomically.
pub fn attempt_completion(
    finished_at: impl Into<String>,
    result: &AgentRunResult,
) -> Result<AttemptCompletion, CompletionHandoffError> {
    let mut metadata = Map::new();
    metadata.insert(
        "final_answer".to_owned(),
        Value::String(result.final_answer.clone()),
    );
    if let Some(final_object_id) = &result.final_object_id {
        metadata.insert(
            "final_object_id".to_owned(),
            Value::String(final_object_id.clone()),
        );
    }
    if let Some(stop_reason) = result.stop_reason {
        let stop_reason = match stop_reason {
            RunStopReason::Finished => "finished",
            RunStopReason::ToolStop => "tool_stop",
            RunStopReason::MaxModelCalls => "max_model_calls",
        };
        metadata.insert(
            "stop_reason".to_owned(),
            Value::String(stop_reason.to_owned()),
        );
    }
    if let Some(usage) = result.telemetry.get("usage") {
        let Value::Object(usage) = usage else {
            return Err(CompletionHandoffError::new(
                CompletionHandoffErrorKind::MalformedUsage,
                "telemetry.usage must be a JSON object",
            ));
        };
        metadata.insert("usage".to_owned(), Value::Object(usage.clone()));
    }

    let mut controls = Vec::new();
    for proposal in &result.proposals {
        match proposal {
            AgentProposal::Publish {
                handle,
                event_type,
                payload,
                at,
                position,
            } => {
                let position = completion_position(*position)?;
                controls.push(AttemptControl::publish(
                    handle,
                    event_type,
                    payload.clone(),
                    at.clone(),
                    position,
                ));
            }
            AgentProposal::Wait {
                handle,
                event_type,
                fields,
                deadline,
                position,
            } => {
                let position = completion_position(*position)?;
                controls.push(AttemptControl::wait(
                    handle,
                    event_type,
                    fields.clone(),
                    deadline.clone(),
                    position,
                ));
            }
            AgentProposal::Cancel {
                handle,
                reason,
                source_agent_id,
                source_session_id,
                position,
            } => {
                let position = completion_position(*position)?;
                controls.push(AttemptControl::cancel(
                    handle,
                    reason.clone(),
                    source_agent_id,
                    source_session_id,
                    position,
                ));
            }
        }
    }

    Ok(AttemptCompletion::new(
        finished_at,
        AttemptCompletionDisposition::Succeeded,
        metadata,
        controls,
    ))
}

fn completion_position(position: usize) -> Result<u64, CompletionHandoffError> {
    u64::try_from(position).map_err(|_error| {
        CompletionHandoffError::new(
            CompletionHandoffErrorKind::ControlPositionOverflow,
            format!("control position {position} does not fit u64"),
        )
    })
}

/// Converts a verified authored project into deterministic runtime routes.
///
/// Disabled agents are omitted. The manifest's slug order becomes the stable
/// route order, and authored accepted event types retain exact-match semantics.
///
/// # Examples
///
/// ```
/// # fn convert(
/// #     manifest: &ansi_manifest::ProjectManifest,
/// # ) -> Result<(), ansi_manifest::ManifestError> {
/// let routes = ansi::host::routes_from_project(manifest)?;
/// assert!(routes.iter().all(|route| !route.agent_id().is_empty()));
/// # Ok(())
/// # }
/// ```
///
/// # Errors
///
/// Returns [`ansi_manifest::ManifestError`] when the manifest body does not
/// match its canonical project revision or violates its schema contract.
pub fn routes_from_project(
    manifest: &ansi_manifest::ProjectManifest,
) -> Result<Vec<ansi_dispatch::Route>, ansi_manifest::ManifestError> {
    ansi_manifest::verify_project_manifest(manifest)?;
    let mut routes = Vec::new();
    for spec in manifest.agents.values() {
        if !spec.enabled {
            continue;
        }
        let mut accepts = Vec::new();
        for event_type in &spec.accepts {
            accepts.push(ansi_dispatch::EventPattern::exact(event_type));
        }
        let session = if spec.session == "shared" {
            ansi_dispatch::SessionRule::Shared
        } else if spec.session == "per-event" {
            ansi_dispatch::SessionRule::PerEvent
        } else {
            ansi_dispatch::SessionRule::Template(spec.session.clone())
        };
        routes.push(ansi_dispatch::Route::new(
            &spec.slug,
            accepts,
            session,
            spec.locks.clone(),
            Some(manifest.id.to_string()),
        ));
    }
    Ok(routes)
}
