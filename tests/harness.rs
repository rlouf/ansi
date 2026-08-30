use ansi::Harness;
use ansi::capability::builtin::FS_READ;
use ansi::capability::{Capability, CapabilityId, CapabilityOutcome, SessionContext, ToolContract};
use ansi::provider::conversation::{AssistantMessage, ToolCall};
use ansi::provider::model::{
    CancellationToken, ConversationModel, ModelError, ModelEventSink, ModelGeneration, ModelOutput,
    ModelRequest, ModelRequestMetadata, ModelRequestMode, ModelToolDefinition,
};
use ansi::runtime::agent::CodingStepOutcome;
use ansi::runtime::context::{Prompt, PromptTransform};
use ansi::runtime::harness::HarnessError;
use ansi::surface::presentation::StructuredTool;
use ansi::surface::profile::{ModelProfile, pi};
use ansi::world::filesystem::FilesystemProvider;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use tempfile::TempDir;

fn profile(name: &str) -> ModelProfile {
    ModelProfile::new(name.to_owned(), "Use read to inspect the workspace.").bind(pi::read())
}

#[test]
fn sole_profile_is_automatically_the_default() {
    let harness = Harness::builder()
        .world(FilesystemProvider)
        .profile(profile("only"))
        .build()
        .unwrap();

    assert_eq!(harness.default_profile(), Some("only"));
}

#[test]
fn multiple_profiles_require_selection_unless_an_object_is_the_default() {
    let selectable = Harness::builder()
        .world(FilesystemProvider)
        .profile(profile("one"))
        .profile(profile("two"))
        .build()
        .unwrap();
    assert_eq!(selectable.default_profile(), None);

    let defaulted = Harness::builder()
        .world(FilesystemProvider)
        .default_profile(profile("one"))
        .profile(profile("two"))
        .build()
        .unwrap();
    assert_eq!(defaulted.default_profile(), Some("one"));
}

#[test]
fn multiple_world_providers_are_rejected_before_a_session() {
    let result = Harness::builder()
        .world(FilesystemProvider)
        .world(FilesystemProvider)
        .profile(profile("agent"))
        .build();
    let Err(HarnessError::MultipleWorlds) = result else {
        panic!("multiple world providers must be rejected");
    };
}

struct CountingCapability(Arc<AtomicUsize>);

impl Capability for CountingCapability {
    fn contract(&self) -> ToolContract {
        ToolContract::new(
            CapabilityId::new("test.count"),
            serde_json::json!({"type": "object"}),
        )
    }

    fn execute(
        &self,
        _context: &SessionContext,
        _arguments: serde_json::Value,
    ) -> CapabilityOutcome {
        self.0.fetch_add(1, Ordering::SeqCst);
        CapabilityOutcome::success("counted")
    }
}

struct NamedCountingCapability {
    id: &'static str,
    executions: Arc<AtomicUsize>,
}

impl Capability for NamedCountingCapability {
    fn contract(&self) -> ToolContract {
        ToolContract::new(
            CapabilityId::new(self.id),
            serde_json::json!({"type": "object"}),
        )
    }

    fn execute(
        &self,
        _context: &SessionContext,
        _arguments: serde_json::Value,
    ) -> CapabilityOutcome {
        self.executions.fetch_add(1, Ordering::SeqCst);
        CapabilityOutcome::success("counted")
    }
}

struct ShadowRead;

impl Capability for ShadowRead {
    fn contract(&self) -> ToolContract {
        ToolContract::new(
            CapabilityId::new(FS_READ),
            serde_json::json!({"type": "object"}),
        )
    }

    fn execute(
        &self,
        _context: &SessionContext,
        _arguments: serde_json::Value,
    ) -> CapabilityOutcome {
        CapabilityOutcome::success("unreachable")
    }
}

#[test]
fn world_and_capability_contracts_share_one_validated_registry() {
    let result = Harness::builder()
        .world(FilesystemProvider)
        .capability(ShadowRead)
        .profile(profile("agent"))
        .build();
    let Err(HarnessError::DuplicateToolContract { tool }) = result else {
        panic!("duplicate tool contracts must be rejected");
    };
    assert_eq!(tool.as_str(), FS_READ);
}

struct SingleCallModel;

impl ConversationModel for SingleCallModel {
    fn prepare_request(
        &self,
        prompt: Arc<Prompt>,
        mode: ModelRequestMode,
    ) -> Result<ModelRequest, ModelError> {
        let metadata =
            ModelRequestMetadata::new("single-call", "test", serde_json::json!({"mode": mode}));
        let payload = serde_json::json!({
            "system_prompt": prompt.system_prompt(),
            "conversation": prompt.conversation(),
            "tools": prompt.tools(),
            "mode": mode,
        });
        Ok(ModelRequest::new(metadata, mode, prompt, payload))
    }

    fn generate<'a>(
        &'a mut self,
        _request: &'a ModelRequest,
        _events: &'a mut dyn ModelEventSink,
        _cancellation: CancellationToken,
    ) -> ModelGeneration<'a> {
        Box::pin(async {
            Ok(ModelOutput {
                message: AssistantMessage::new("", vec![ToolCall::new("call_1", "count", "{}")]),
                usage: None,
                timing: None,
                provider_response: None,
            })
        })
    }
}

#[test]
fn capability_owns_its_contract_and_execution() {
    let executions = Arc::new(AtomicUsize::new(0));
    let binding = StructuredTool::new(
        CapabilityId::new("test.count"),
        ModelToolDefinition::new(
            "count",
            "Count one invocation.",
            serde_json::json!({"type": "object"}),
        ),
    );
    let harness = Harness::builder()
        .capability(CountingCapability(Arc::clone(&executions)))
        .profile(ModelProfile::new("counter", "Use count.").bind(binding))
        .build()
        .unwrap();
    assert_eq!(executions.load(Ordering::SeqCst), 0);

    let workspace = TempDir::new().unwrap();
    let session = harness.session(workspace.path(), None).unwrap();
    assert_eq!(executions.load(Ordering::SeqCst), 0);
    assert_eq!(session.profile().identity().as_str(), "counter");
    assert_eq!(
        session.workspace_root(),
        workspace.path().canonicalize().unwrap()
    );

    let mut agent = session.into_agent(SingleCallModel, "Count once.").unwrap();
    assert_eq!(
        agent.step().unwrap(),
        CodingStepOutcome::Continue {
            tool_results: 1,
            tool_errors: 0,
        }
    );
    assert_eq!(executions.load(Ordering::SeqCst), 1);
}

#[test]
fn capability_routes_remain_attached_to_their_provider() {
    let first = Arc::new(AtomicUsize::new(0));
    let second = Arc::new(AtomicUsize::new(0));
    let binding = StructuredTool::new(
        CapabilityId::new("test.second"),
        ModelToolDefinition::new(
            "count",
            "Count one invocation.",
            serde_json::json!({"type": "object"}),
        ),
    );
    let harness = Harness::builder()
        .capability(NamedCountingCapability {
            id: "test.first",
            executions: Arc::clone(&first),
        })
        .capability(NamedCountingCapability {
            id: "test.second",
            executions: Arc::clone(&second),
        })
        .profile(ModelProfile::new("counter", "Use count.").bind(binding))
        .build()
        .unwrap();
    let workspace = TempDir::new().unwrap();
    let session = harness.session(workspace.path(), None).unwrap();

    let mut agent = session.into_agent(SingleCallModel, "Count once.").unwrap();
    assert_eq!(
        agent.step().unwrap(),
        CodingStepOutcome::Continue {
            tool_results: 1,
            tool_errors: 0,
        }
    );
    assert_eq!(first.load(Ordering::SeqCst), 0);
    assert_eq!(second.load(Ordering::SeqCst), 1);
}

#[test]
fn session_environment_is_shared_with_the_bash_description() {
    let workspace = TempDir::new().unwrap();
    let harness = Harness::builtin().unwrap();
    let session = harness.session(workspace.path(), Some("pi")).unwrap();
    let environment = session.execution_environment().unwrap();
    let operating_system = environment.platform().operating_system().to_owned();
    let architecture = environment.platform().architecture().to_owned();
    let commands = environment
        .cli_tools()
        .iter()
        .map(|tool| tool.command().to_owned())
        .collect::<Vec<_>>();

    let mut agent = session.into_interactive_agent(SingleCallModel);
    let preview = agent.preview_prompt().unwrap();
    let bash = preview
        .prompt()
        .tools()
        .iter()
        .find(|tool| tool.name() == "bash")
        .expect("Pi Bash definition");

    assert!(bash.description().contains(&operating_system));
    assert!(bash.description().contains(&architecture));
    assert!(
        bash.description().contains(
            &workspace
                .path()
                .canonicalize()
                .unwrap()
                .display()
                .to_string()
        )
    );
    for command in commands {
        assert!(
            bash.description().contains(&format!("`{command}`")),
            "Bash description omitted discovered command {command}"
        );
    }
}

#[test]
fn harness_can_disable_environment_discovery() {
    let workspace = TempDir::new().unwrap();
    let harness = Harness::builder()
        .world(FilesystemProvider)
        .default_profile(ModelProfile::pi())
        .environment_discovery(false)
        .build()
        .unwrap();
    assert!(!harness.environment_discovery_enabled());
    let session = harness.session(workspace.path(), None).unwrap();
    assert!(session.execution_environment().is_none());

    let mut agent = session.into_interactive_agent(SingleCallModel);
    let preview = agent.preview_prompt().unwrap();
    let bash = preview
        .prompt()
        .tools()
        .iter()
        .find(|tool| tool.name() == "bash")
        .expect("Pi Bash definition");

    assert_eq!(
        bash.description(),
        "Execute a Bash command in the workspace."
    );
}

#[test]
fn harness_prompt_transform_is_propagated_to_coding_agents() {
    let transform = PromptTransform::StructuralTrim {
        max_content_chars: 256,
    };
    let workspace = TempDir::new().unwrap();
    let harness = Harness::builder()
        .world(FilesystemProvider)
        .default_profile(ModelProfile::pi())
        .prompt_transform(transform)
        .build()
        .unwrap();
    let session = harness.session(workspace.path(), None).unwrap();
    let agent = session.into_interactive_agent(SingleCallModel);

    assert_eq!(agent.prompt_transform(), &transform);
}

#[test]
fn coding_agent_prompt_transform_can_be_overridden() {
    let transform = PromptTransform::DropOldest { max_tokens: 4096 };
    let workspace = TempDir::new().unwrap();
    let harness = Harness::builder()
        .world(FilesystemProvider)
        .default_profile(ModelProfile::pi())
        .build()
        .unwrap();
    let session = harness.session(workspace.path(), None).unwrap();
    let agent = session
        .into_interactive_agent(SingleCallModel)
        .with_prompt_transform(transform);

    assert_eq!(agent.prompt_transform(), &transform);
}

#[test]
fn harness_rejects_zero_prompt_transform_limits() {
    for transform in [
        PromptTransform::StructuralTrim {
            max_content_chars: 0,
        },
        PromptTransform::DropOldest { max_tokens: 0 },
    ] {
        let result = Harness::builder()
            .world(FilesystemProvider)
            .default_profile(ModelProfile::pi())
            .prompt_transform(transform)
            .build();
        let Err(HarnessError::InvalidPromptTransform { .. }) = result else {
            panic!("a zero prompt-transform limit should be rejected");
        };
    }
}

#[test]
fn builtin_profiles_present_parallel_web_tools() {
    let harness = Harness::builtin().unwrap();
    let workspace = TempDir::new().unwrap();

    for profile in ["pi", "claude-code", "shell-command"] {
        let session = harness.session(workspace.path(), Some(profile)).unwrap();
        let mut agent = session.into_interactive_agent(SingleCallModel);
        let preview = agent.preview_prompt().unwrap();
        let mut search = false;
        let mut fetch = false;
        for tool in preview.prompt().tools() {
            if tool.name() == "search_web" {
                search = true;
            }
            if tool.name() == "fetch_url" {
                fetch = true;
            }
        }
        assert!(search, "{profile} omitted search_web");
        assert!(fetch, "{profile} omitted fetch_url");
    }
}
