//! Compiles agent declarations into verified manifests for ansi agent systems.
//!
//! Callers supply exact agent and skill bytes plus immutable capability,
//! executor-provider, model, and implementation declarations. The
//! crate validates and normalizes the whole project, then constructs strict
//! content-addressed project and per-agent execution manifests. Filesystem
//! discovery, process launch, model calls, execution, and persistence remain
//! host concerns.

#[cfg(doctest)]
#[doc = include_str!("../README.md")]
pub struct ReadmeDoctests;

mod error;
mod event;
mod manifest;
mod parse;
mod project;
mod runner;
mod spec;

pub use error::{AgentSpecError, ManifestError, ManifestErrorKind, SpecErrorKind};
pub use parse::{
    SkillResource, SkillSpec, load_agent, merge_agent_specs, parse_agent, parse_skill,
    render_prompt, validate_prompt,
};
pub use project::validate_mount_graph;
pub use runner::{RunnerKind, RunnerSpec};
pub use spec::{
    AgentMountResource, AgentProject, AgentProjectInput, AgentSpec, AgentValidationContext,
    BashOutputSpec, BashTruncationSpec, CapabilityId, CapabilitySpec, ContextSpec,
    DeliverySemantics, EXECUTION_MANIFEST_SCHEMA, EXECUTION_MANIFEST_VERSION, EventRegistry,
    ExecutionManifest, ExecutionManifestId, ExecutorProviderSpec, ExecutorSpec,
    ImplementationFingerprint, JobsSpec, LimitsSpec, ModelSelectionSpec, ModelSpec, MountMode,
    MountSpec, OutputSpec, PROJECT_MANIFEST_SCHEMA, PROJECT_MANIFEST_VERSION, ProjectManifest,
    ProjectRevisionId, RetrySpec, ScheduleEntry, SubscriptionSpec, agent_subscribes_to,
    compile_project, execution_manifest, project_manifest, restore_execution_manifest,
    restore_project_manifest, scheduled_event_type, validate_agent, verify_execution_manifest,
    verify_project_manifest,
};
