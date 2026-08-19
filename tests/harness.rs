use harness::Harness;
use harness::capability::opaque::{
    CapabilityContract, CapabilityId, CapabilitySetupError, OpaqueFunction, OpaqueFunctionExecutor,
    OpaqueOutcome, SessionContext,
};
use harness::provider::model::ModelToolDefinition;
use harness::runtime::harness::HarnessError;
use harness::surface::presentation::StructuredTool;
use harness::surface::profile::{ModelProfile, pi};
use harness::world::filesystem::FilesystemProvider;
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

struct CountingFunction(Arc<AtomicUsize>);

impl OpaqueFunction for CountingFunction {
    fn contract(&self) -> CapabilityContract {
        CapabilityContract::new(
            CapabilityId::new("test.count"),
            serde_json::json!({"type": "object"}),
        )
    }

    fn start(
        &self,
        _context: &SessionContext,
    ) -> Result<Box<dyn OpaqueFunctionExecutor>, CapabilitySetupError> {
        self.0.fetch_add(1, Ordering::SeqCst);
        Ok(Box::new(CountingExecutor))
    }
}

struct CountingExecutor;

impl OpaqueFunctionExecutor for CountingExecutor {
    fn execute(&mut self, _arguments: serde_json::Value) -> OpaqueOutcome {
        OpaqueOutcome::success("counted")
    }
}

#[test]
fn function_executors_are_created_only_when_a_workspace_session_starts() {
    let starts = Arc::new(AtomicUsize::new(0));
    let binding = StructuredTool::new(
        CapabilityId::new("test.count"),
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
