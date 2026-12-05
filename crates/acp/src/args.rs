//! Options shared by both ACP entry points.
use crate::AcpConfig;
use ansi_frontend::InteractiveAgent;
use ansi_interpreter::StepBudget;
use clap::Args;
use std::{num::NonZeroUsize, path::PathBuf};

/// `ansi acp`: run an Agent Client Protocol (ACP v1) server on stdio.
#[derive(Debug, Args)]
pub struct AcpArgs {
    /// Selects the declared agent for new sessions.
    #[arg(
        long,
        value_name = "AGENT",
        help = "Default declared agent for new ACP sessions"
    )]
    pub agent: Option<String>,
    /// Overrides the model profile.
    #[arg(
        long,
        value_name = "PROFILE",
        help = "Override the agent or default model profile for new ACP sessions"
    )]
    pub model: Option<String>,
    /// Caps model calls per turn.
    #[arg(
        long,
        value_name = "N",
        help = "Limit each turn to at most N model calls"
    )]
    pub max_steps: Option<NonZeroUsize>,
    /// Isolates the runtime in temporary storage.
    #[arg(
        long,
        help = "Run in a temporary database isolated from ~/.ansi/ansi.sqlite"
    )]
    pub ephemeral: bool,
}

impl AcpArgs {
    /// Resolves client options without opening a database or starting a runtime.
    pub fn config(
        self,
        default_workspace: PathBuf,
        database: PathBuf,
    ) -> Result<AcpConfig, &'static str> {
        let args = self;
        let agent = match args.agent {
            Some(slug) => InteractiveAgent::Declared(slug),
            None => InteractiveAgent::BuiltIn { instructions: None },
        };
        let model = match args.model {
            Some(profile) => {
                let trimmed = profile.trim();
                if trimmed.is_empty() {
                    return Err("invalid --model profile: name cannot be empty");
                }
                Some(ansi_manifest::ModelSpec::new(trimmed.to_owned()))
            }
            None => None,
        };
        let step_budget = match args.max_steps {
            Some(limit) => StepBudget::Limited(limit),
            None => StepBudget::Unlimited,
        };

        Ok(AcpConfig {
            default_workspace,
            database,
            ephemeral: args.ephemeral,
            agent,
            model,
            step_budget,
            daemon_executable: None,
        })
    }
}
