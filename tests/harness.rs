use ansi::Harness;
use ansi::capability::{
    Capability, CapabilityDefinition, CapabilityId, CapabilityOutcome, SessionContext,
};
use ansi::provider::conversation::{AssistantMessage, Conversation, ToolCall};
use ansi::provider::model::{
    CancellationToken, ConversationModel, ConversationModelOutput, ModelEventSink, ModelGeneration,
    ModelRequestMode, ModelToolDefinition,
};
use ansi::runtime::agent::CodingStepOutcome;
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
        .provider(FilesystemProvider)
        .profile(profile("only"))
        .build()
        .unwrap();

    assert_eq!(harness.default_profile(), Some("only"));
}

#[test]
fn multiple_profiles_require_selection_unless_an_object_is_the_default() {
    let selectable = Harness::builder()
        .provider(FilesystemProvider)
        .profile(profile("one"))
        .profile(profile("two"))
        .build()
        .unwrap();
    assert_eq!(selectable.default_profile(), None);

    let defaulted = Harness::builder()
        .provider(FilesystemProvider)
        .default_profile(profile("one"))
        .profile(profile("two"))
        .build()
        .unwrap();
    assert_eq!(defaulted.default_profile(), Some("one"));
}

#[test]
fn duplicate_internal_capabilities_are_rejected_before_a_session() {
    assert!(matches!(
        Harness::builder()
            .provider(FilesystemProvider)
            .provider(FilesystemProvider)
            .profile(profile("agent"))
            .build(),
        Err(HarnessError::DuplicateCapability { .. })
    ));
}

struct CountingCapability(Arc<AtomicUsize>);

impl Capability for CountingCapability {
    fn definition(&self) -> CapabilityDefinition {
        CapabilityDefinition::new(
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

struct SingleCallModel;

impl ConversationModel for SingleCallModel {
    fn generate<'a>(
        &'a mut self,
        _system_prompt: &'a str,
        _conversation: &'a Conversation,
        _tools: &'a [ModelToolDefinition],
        _mode: ModelRequestMode,
        _events: &'a mut dyn ModelEventSink,
        _cancellation: CancellationToken,
    ) -> ModelGeneration<'a> {
        Box::pin(async {
            Ok(ConversationModelOutput {
                message: AssistantMessage::new("", vec![ToolCall::new("call_1", "count", "{}")]),
                usage: None,
                timing: None,
            })
        })
    }
}

#[test]
fn capability_owns_its_definition_and_execution() {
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
