use harness::Harness;
use harness::coding_tools::FilesystemTools;
use harness::harness::HarnessError;
use harness::model::ModelToolDefinition;
use harness::model_profile::{ModelProfile, pi};
use harness::presentation::StructuredTool;
use harness::tool::{
    Function, FunctionExecutor, SessionContext, ToolContract, ToolId, ToolOutcome, ToolSetupError,
};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use tempfile::TempDir;

fn profile(name: &str) -> ModelProfile {
    ModelProfile::new(name.to_owned(), "Use read to inspect the workspace.").bind(pi::read())
}

#[test]
fn sole_profile_is_automatically_the_default() {
    let harness = Harness::builder()
        .provider(FilesystemTools)
        .profile(profile("only"))
        .build()
        .unwrap();

    assert_eq!(harness.default_profile(), Some("only"));
}

#[test]
fn multiple_profiles_require_selection_unless_an_object_is_the_default() {
    let selectable = Harness::builder()
        .provider(FilesystemTools)
        .profile(profile("one"))
        .profile(profile("two"))
        .build()
        .unwrap();
    assert_eq!(selectable.default_profile(), None);

    let defaulted = Harness::builder()
        .provider(FilesystemTools)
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
            .provider(FilesystemTools)
            .provider(FilesystemTools)
            .profile(profile("agent"))
            .build(),
        Err(HarnessError::DuplicateTool { .. })
    ));
}

struct CountingFunction(Arc<AtomicUsize>);

impl Function for CountingFunction {
    fn contract(&self) -> ToolContract {
        ToolContract::new(
            ToolId::new("test.count"),
            serde_json::json!({"type": "object"}),
        )
    }

    fn start(
        &self,
        _context: &SessionContext,
    ) -> Result<Box<dyn FunctionExecutor>, ToolSetupError> {
        self.0.fetch_add(1, Ordering::SeqCst);
        Ok(Box::new(CountingExecutor))
    }
}

struct CountingExecutor;

impl FunctionExecutor for CountingExecutor {
    fn execute(&mut self, _arguments: serde_json::Value) -> ToolOutcome {
        ToolOutcome::success("counted")
    }
}

#[test]
fn function_executors_are_created_only_when_a_workspace_session_starts() {
    let starts = Arc::new(AtomicUsize::new(0));
    let binding = StructuredTool::new(
        ToolId::new("test.count"),
        ModelToolDefinition::new(
            "count",
            "Count one invocation.",
            serde_json::json!({"type": "object"}),
        ),
    );
    let harness = Harness::builder()
        .function(CountingFunction(Arc::clone(&starts)))
        .profile(ModelProfile::new("counter", "Use count.").bind(binding))
        .build()
        .unwrap();
    assert_eq!(starts.load(Ordering::SeqCst), 0);

    let workspace = TempDir::new().unwrap();
    let session = harness.session(workspace.path(), None).unwrap();
    assert_eq!(starts.load(Ordering::SeqCst), 1);
    assert_eq!(session.profile().identity().as_str(), "counter");
    assert_eq!(
        session.workspace_root(),
        workspace.path().canonicalize().unwrap()
    );
}
