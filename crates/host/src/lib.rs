#![warn(missing_docs)]
//! Composes operating-system services for the native ansi application: the
//! runtime actor and its lanes, the scheduler, the interactive host, the
//! server that serves the namespace, project revisions, model profiles and
//! Codex login, and plugins. The journal vocabulary the runtime appends is the
//! appendix of `spec/journal-v0.md`; the `ansi.*` event types there are
//! format identities and keep their names.

mod broker;
use ansi_frontend as client;
use ansi_frontend::fs_util;
mod http_util;
mod journal;
mod namespace;
pub mod plugins;
use ansi_frontend::project;
pub mod runtime;
pub mod server;

// Internal and public module aliases preserving the flat host API surface.
pub use ansi_oci as oci;
pub use client::{backend, interactive, observation, session_control};
use journal::{context_state, session_facts, timeline};
pub use journal::{event_types, journal_read, projection, session_index, session_request};
use namespace::{environment, shell_backend};
pub use namespace::{llm_proxy, services, terminal, vm};
pub use plugins::mcp;
use project::skills;
pub use project::{config as project_config, model, revision as project_revision};
pub use runtime::runtime_services;
use runtime::{builtin_agent, io_runtime};
use server::{agents, documents};

pub use backend::{Backend, BackendError, ProgressSource, RootClient, SubmittedTurn, TurnProgress};
pub use builtin_agent::INTERACTIVE_AGENT;
pub use interactive::{FollowedTurn, InteractiveAgent, InteractiveConfig, InvocationContext};
pub use journal_read::JournalRead;
pub use mcp::{McpError, McpPluginClient, McpServerMetadata, McpToolDescriptor};
pub use model::codex_auth::{CodexAuthError, CredentialStore, codex_credentials};
pub use project_config::{ProjectConfig, VmConfig};
pub use project_revision::{
    ActiveAgent, ActiveProjectStatus, Project, ProjectError, ProjectRevision, ProjectRevisionStore,
};
pub use projection::Projection;
pub use runtime::{
    AgentProgress, CompletionHandoffError, CompletionHandoffErrorKind, IngressResult,
    PLAN9_RUNNER_GUIDE, Runtime, RuntimeError, RuntimeStatus, RuntimeWake, attempt_completion,
};
pub use runtime_services::{
    CancellationToken, ScheduleStatus, Scheduler, SchedulerError, SchedulerErrorKind, SystemClock,
    UuidIdSource,
};
pub use server::{
    ApplicationState, DaemonStatus, LocalServer, OwnedRuntime, OwnedRuntimeStart, OwnershipError,
    ReloadReport, Server, StatusReport, ensure_runtime, ensure_runtime_with_exe, lease_is_held,
    probe_runtime, reload_runtime, runtime_status, served_socket, status_report, stop_runtime,
    wait_for_shutdown,
};
pub use services::WebSearchConfig;
pub use services::mcp::{GuardAlreadyConfigured, configure_call_guard};
pub use session_control::{SessionControlClient, SessionReply};
pub use session_facts::{
    ShellCommandRecord, append_session_event, session_name_event, shell_binding_event,
    shell_command_event, validate_session_name,
};
pub use session_index::{Selection, SessionIndexEntry, select_session};
pub use session_request::{SessionEnvelope, SessionRequest};
pub use shell_backend::configure_shell_controller;
pub use skills::{SkillCatalog, discover_skills, instructions_with_skills};
pub use vm::{VmLaunchConfig, configure_vm_launch, vm_launch_config};

/// Checks model profiles and verifies their endpoints before runtime startup.
pub async fn check_project_models(revision: &ProjectRevision) -> Result<Vec<String>, String> {
    model::check_models(
        revision.project_root(),
        revision
            .agents()
            .filter(|agent| agent.enabled && agent.runner_kind().is_native())
            .map(|agent| (agent.slug.as_str(), agent.model.as_ref())),
    )
    .await
}

/// Runs an interactive namespace client with optional in-process ownership.
pub type InteractiveHost = interactive::InteractiveHost<LocalServer>;
