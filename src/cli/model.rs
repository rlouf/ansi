//! Selects and configures the provider model behind one interactive agent.

use std::env;
use std::num::NonZeroUsize;
use std::sync::Arc;

use clap::{Args, ValueEnum};

use crate::capability::CancellationToken;
use crate::provider::codex::{ChatGptCodexConfig, ChatGptCodexModel};
use crate::provider::model::openai::{OpenAiChatCompletionsConfig, OpenAiChatCompletionsModel};
use crate::provider::model::{
    BearerToken, ConversationModel, ModelError, ModelEventSink, ModelOutput, ModelRequest,
    ModelRequestMode, Prompt, ReasoningEffort,
};
use crate::runtime::agent::CodingAgent;
use crate::runtime::context::PromptTransform;
use crate::runtime::harness::HarnessSession;
use crate::surface::compiler::{
    BaselineSchemaCompiler, DynamicSchemaCompiler, SchemaConstraintMode, StaticSchemaCompiler,
};

use super::{CliError, usage_error};

#[derive(Debug, Args)]
pub(super) struct ModelArgs {
    #[arg(
        long,
        value_enum,
        env = "ANSI_PROVIDER",
        help_heading = "Model selection",
        help = "Model transport; defaults to codex unless OpenAI endpoint flags are supplied"
    )]
    provider: Option<ModelProvider>,
    #[arg(
        long,
        env = "ANSI_BASE_URL",
        help_heading = "Model selection",
        help = "Provider API base URL"
    )]
    base_url: Option<String>,
    #[arg(
        long,
        env = "ANSI_MODEL",
        help_heading = "Model selection",
        help = "Model identifier; Codex defaults to gpt-5.6-sol"
    )]
    model: Option<String>,
    #[arg(
        long,
        value_enum,
        help_heading = "Model selection",
        help = "Reasoning budget requested from models that support it"
    )]
    reasoning_effort: Option<ReasoningEffort>,
    #[arg(
        long,
        value_enum,
        help_heading = "Agent behavior",
        help = "Tool-schema constraint mode [default: baseline]"
    )]
    constraints: Option<SchemaConstraintMode>,
    #[arg(
        long,
        help_heading = "Agent behavior",
        help = "Compiled behavior profile; defaults to this ANSI build's default"
    )]
    profile: Option<String>,
    #[arg(
        long,
        value_name = "CHARS",
        conflicts_with = "max_prompt_tokens",
        help_heading = "Agent behavior",
        help = "Trim oversized successful historical read and search results"
    )]
    trim_historical_tool_results_over: Option<NonZeroUsize>,
    #[arg(
        long,
        value_name = "TOKENS",
        conflicts_with = "trim_historical_tool_results_over",
        help_heading = "Agent behavior",
        help = "Drop complete oldest exchanges until the estimated prompt fits"
    )]
    max_prompt_tokens: Option<NonZeroUsize>,
    #[arg(
        long,
        value_name = "ENV",
        help_heading = "Environment and integrations",
        help = "Environment variable containing an OpenAI-compatible token"
    )]
    bearer_token_env: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
enum ModelProvider {
    Codex,
    #[value(name = "openai")]
    OpenAi,
}

#[derive(Clone)]
enum CliModelConfig {
    Codex(ChatGptCodexConfig),
    OpenAi(OpenAiChatCompletionsConfig),
}

pub(super) enum CliModel {
    Codex(ChatGptCodexModel),
    OpenAi(OpenAiChatCompletionsModel),
}

impl ConversationModel for CliModel {
    fn prepare_request(
        &self,
        prompt: Arc<Prompt>,
        mode: ModelRequestMode,
    ) -> Result<ModelRequest, ModelError> {
        match self {
            Self::Codex(model) => model.prepare_request(prompt, mode),
            Self::OpenAi(model) => model.prepare_request(prompt, mode),
        }
    }

    fn generate(
        &mut self,
        request: &ModelRequest,
        events: &mut dyn ModelEventSink,
        cancellation: CancellationToken,
    ) -> Result<ModelOutput, ModelError> {
        match self {
            Self::Codex(model) => model.generate(request, events, cancellation),
            Self::OpenAi(model) => model.generate(request, events, cancellation),
        }
    }
}

#[derive(Clone)]
pub(super) struct AgentLaunch {
    config: CliModelConfig,
    constraints: SchemaConstraintMode,
    profile: Option<String>,
    prompt_transform: Option<PromptTransform>,
}

pub(super) type CliAgent = CodingAgent<CliModel>;

impl ModelArgs {
    pub(super) fn resolve(self) -> Result<AgentLaunch, CliError> {
        let Self {
            provider,
            base_url,
            model,
            reasoning_effort,
            constraints,
            profile,
            trim_historical_tool_results_over,
            max_prompt_tokens,
            bearer_token_env,
        } = self;
        let provider = provider.unwrap_or_else(|| {
            if base_url.is_some() || bearer_token_env.is_some() {
                ModelProvider::OpenAi
            } else {
                ModelProvider::Codex
            }
        });
        let config = match provider {
            ModelProvider::Codex => {
                if bearer_token_env.is_some() {
                    return Err(usage_error(
                        "--bearer-token-env is only valid with --provider openai",
                    ));
                }
                let mut config =
                    ChatGptCodexConfig::subscription(base_url.as_deref(), model.as_deref())?;
                if let Some(effort) = reasoning_effort {
                    config = config.with_reasoning_effort(effort);
                }
                CliModelConfig::Codex(config)
            }
            ModelProvider::OpenAi => {
                let Some(base_url) = base_url else {
                    return Err(usage_error(
                        "--base-url or ANSI_BASE_URL is required for --provider openai",
                    ));
                };
                let Some(model) = model else {
                    return Err(usage_error(
                        "--model or ANSI_MODEL is required for --provider openai",
                    ));
                };
                let mut config = OpenAiChatCompletionsConfig::new(base_url, model)?;
                if let Some(effort) = reasoning_effort {
                    config = config.with_reasoning_effort(effort);
                }
                if let Some(name) = bearer_token_env {
                    let value = env::var(&name).map_err(|error| CliError::MissingBearerToken {
                        name,
                        message: error.to_string(),
                    })?;
                    config = config.with_bearer_token(BearerToken::new(value)?);
                }
                CliModelConfig::OpenAi(config)
            }
        };
        let prompt_transform = match (trim_historical_tool_results_over, max_prompt_tokens) {
            (Some(max_content_chars), None) => Some(PromptTransform::StructuralTrim {
                max_content_chars: max_content_chars.get(),
            }),
            (None, Some(max_tokens)) => Some(PromptTransform::DropOldest {
                max_tokens: max_tokens.get(),
            }),
            (None, None) => None,
            (Some(_max_content_chars), Some(_max_tokens)) => {
                unreachable!("clap rejects conflicting prompt transform options")
            }
        };
        Ok(AgentLaunch {
            config,
            constraints: constraints.unwrap_or(SchemaConstraintMode::Baseline),
            profile,
            prompt_transform,
        })
    }
}

impl AgentLaunch {
    pub(super) fn model_name(&self) -> &str {
        match &self.config {
            CliModelConfig::Codex(config) => config.model(),
            CliModelConfig::OpenAi(config) => config.model(),
        }
    }

    pub(super) fn profile(&self) -> Option<&str> {
        self.profile.as_deref()
    }

    fn model(&self) -> CliModel {
        match &self.config {
            CliModelConfig::Codex(config) => {
                CliModel::Codex(ChatGptCodexModel::new(config.clone()))
            }
            CliModelConfig::OpenAi(config) => {
                CliModel::OpenAi(OpenAiChatCompletionsModel::new(config.clone()))
            }
        }
    }

    fn configure_agent(&self, agent: CliAgent) -> CliAgent {
        let agent = match self.prompt_transform {
            Some(prompt_transform) => agent.with_prompt_transform(prompt_transform),
            None => agent,
        };
        match self.constraints {
            SchemaConstraintMode::Baseline => agent.with_compiler(BaselineSchemaCompiler::new()),
            SchemaConstraintMode::Static => agent.with_compiler(StaticSchemaCompiler::new()),
            SchemaConstraintMode::Dynamic => agent.with_compiler(DynamicSchemaCompiler::new()),
        }
    }

    pub(super) fn interactive_agent(&self, session: HarnessSession) -> CliAgent {
        let agent = session.into_interactive_agent(self.model());
        self.configure_agent(agent)
    }
}

#[cfg(test)]
mod tests {
    use tempfile::TempDir;

    use super::{ModelArgs, PromptTransform};
    use crate::runtime::harness::{Harness, SessionOptions};
    use crate::surface::profile::ModelProfile;
    use crate::world::filesystem::FilesystemProvider;

    #[test]
    fn absent_cli_transform_preserves_the_harness_transform() {
        let transform = PromptTransform::StructuralTrim {
            max_content_chars: 256,
        };
        let harness = Harness::builder()
            .world(FilesystemProvider)
            .default_profile(ModelProfile::pi())
            .prompt_transform(transform)
            .build()
            .unwrap();
        let workspace = TempDir::new().unwrap();
        let session = harness
            .session(workspace.path(), SessionOptions::new())
            .unwrap();
        let launch = ModelArgs {
            provider: None,
            base_url: None,
            model: None,
            reasoning_effort: None,
            constraints: None,
            profile: None,
            trim_historical_tool_results_over: None,
            max_prompt_tokens: None,
            bearer_token_env: None,
        }
        .resolve()
        .unwrap();

        let agent = launch.interactive_agent(session);

        assert_eq!(agent.prompt_transform(), &transform);
    }
}
