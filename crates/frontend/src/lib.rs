//! Interactive 9P clients and local configuration shared by ansi frontends.
use ansi_manifest::AgentSpec;
pub use ansi_session::*;
use std::path::{Path, PathBuf};
pub mod builtin_agent;
mod client;
pub mod fs_util;
pub mod io_runtime;
pub mod launcher;
pub mod lifecycle;
pub mod llm_proxy;
mod process;
pub mod project;
pub mod setup;
pub mod terminal;
mod vm;

pub use backend::{Backend, BackendError, ProgressSource, RootClient, SubmittedTurn, TurnProgress};
pub use builtin_agent::INTERACTIVE_AGENT;
pub use client::{backend, interactive, observation, session_control};
pub use interactive::{FollowedTurn, InteractiveAgent, InteractiveConfig};
pub use launcher::*;
pub use project::{config as project_config, model, revision as project_revision, skills};
pub use project_config::{ProjectConfig, SandboxConfig, VmConfig};
pub use project_revision::{
    ActiveAgent, ActiveProjectStatus, Project, ProjectError, ProjectRevision, ProjectRevisionStore,
};
pub use session_control::{SessionControlClient, SessionReply};
pub use skills::{SkillCatalog, discover_skills, instructions_with_skills};
pub mod runtime_services {
    pub use crate::lifecycle::*;
    pub use ansi_session::delegation::*;
}
pub use ansi_plugin_client as plugins;
pub use ansi_plugin_client::mcp::{McpError, McpPluginClient, McpToolDescriptor};

pub use vm::{VmLaunchConfig, configure_vm_launch, vm_launch_config};

pub use process::RuntimeProcess;
/// Drives sessions with a separate process for ephemeral runtime ownership.
pub type InteractiveHost = interactive::InteractiveHost<RuntimeProcess>;

pub const SOCKET_VARIABLE: &str = "ANSI_PLUGIN_SOCKET";
pub const TOKEN_VARIABLE: &str = "ANSI_PLUGIN_TOKEN";

/// Resolves the declared starting directory relative to the project or home.
pub fn agent_base_directory(agent: &AgentSpec, project_root: &Path) -> PathBuf {
    let Some(base_directory) = agent.base_dir.as_deref() else {
        return project_root.to_path_buf();
    };
    let base_directory = base_directory.to_string_lossy();
    if base_directory == "~" {
        return std::env::var_os("HOME")
            .map(PathBuf::from)
            .unwrap_or_else(|| project_root.to_path_buf());
    }
    if let Some(relative) = base_directory.strip_prefix("~/") {
        return std::env::var_os("HOME")
            .map(PathBuf::from)
            .map(|home| home.join(relative))
            .unwrap_or_else(|| project_root.join(relative));
    }
    let path = PathBuf::from(base_directory.as_ref());
    if path.is_absolute() {
        path
    } else {
        project_root.join(path)
    }
}
