use super::*;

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
        system_prompt: &str,
        conversation: &Conversation,
        tools: &[ModelToolDefinition],
        mode: ModelRequestMode,
    ) -> Result<ProviderRequest, ModelError> {
        match self {
            Self::Codex(model) => model.prepare_request(system_prompt, conversation, tools, mode),
            Self::OpenAi(model) => model.prepare_request(system_prompt, conversation, tools, mode),
        }
    }

    fn generate<'a>(
        &'a mut self,
        request: &'a ProviderRequest,
        events: &'a mut dyn ModelEventSink,
        cancellation: CancellationToken,
    ) -> ModelGeneration<'a> {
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
}

pub(super) type CliAgent = CodingAgent<CliModel, SessionEnvironment>;

impl ModelArgs {
    pub(super) fn resolve(self) -> Result<AgentLaunch, CliError> {
        let Self {
            provider,
            base_url,
            model,
            reasoning_effort,
            constraints,
            profile,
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
                    return Err(CliError::Usage {
                        message: String::from(
                            "--bearer-token-env is only valid with --provider openai",
                        ),
                    });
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
                    return Err(CliError::Usage {
                        message: "--base-url or ANSI_BASE_URL is required for --provider openai"
                            .to_owned(),
                    });
                };
                let Some(model) = model else {
                    return Err(CliError::Usage {
                        message: "--model or ANSI_MODEL is required for --provider openai"
                            .to_owned(),
                    });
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
        Ok(AgentLaunch {
            config,
            constraints: constraints.unwrap_or(SchemaConstraintMode::Baseline),
            profile,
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
