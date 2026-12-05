//! Parses and validates authored agent declarations, skills, and event schemas.

#[cfg(doctest)]
#[doc = include_str!("../README.md")]
pub struct ReadmeDoctests;

mod error;
mod event;
mod parse;
mod project;
mod runner;
mod spec;

pub use error::{AgentSpecError, ManifestError, ManifestErrorKind, SpecErrorKind};
pub use parse::{SkillSpec, load_agent, merge_agent_specs, parse_agent, parse_skill};
pub use project::{validate_agent, validate_mount_graph};
pub use runner::{RunnerKind, RunnerSpec};
pub use spec::{
    AgentMountResource, AgentSpec, BashOutputSpec, BashTruncationSpec, CapabilityId, ContextSpec,
    DeliverySemantics, EventRegistry, ExecutorSpec, InputSpec, JobsSpec, LimitsSpec, ModelSpec,
    MountMode, MountSpec, OutputSpec, RetrySpec, ScheduleEntry, SubscriptionSpec,
    agent_subscribes_to, scheduled_event_type,
};
