use std::path::Path;

use harness::Harness;
use harness::capability::CapabilityId;
use harness::capability::builtin::FS_READ;
use harness::provider::conversation::ToolCall;
use harness::provider::model::ModelToolDefinition;
use harness::surface::presentation::{StructuredTool, SurfaceError, ToolPresentation};
use harness::surface::profile::{ModelProfile, claude, pi, shell};
use harness::world::filesystem::FilesystemProvider;

#[test]
fn packaged_profiles_keep_their_identity_and_prompt_roles() {
    let pi = ModelProfile::pi();
    assert_eq!(pi.identity().as_str(), "pi");
    let prompt = pi.system_prompt(Path::new("/workspace"));
    assert!(prompt.contains("Pi-style coding agent harness"));
    assert!(prompt.contains("bash to run commands"));
    assert!(prompt.contains("/workspace"));

    let claude = ModelProfile::claude_code();
    assert_eq!(claude.identity().as_str(), "claude-code");
    assert!(
        claude
            .system_prompt(Path::new("/workspace"))
            .contains("Run tests and other checks through Bash")
    );
    assert_eq!(ModelProfile::default().identity().as_str(), "pi");
}

#[test]
fn pi_and_claude_read_presentations_lower_to_the_same_capability() {
    let pi = pi::read();
    let pi_call = ToolCall::new("pi", "read", r#"{"path":"src/lib.rs","limit":10}"#);
    let pi_invocation = pi.decode_call(&pi_call).unwrap().unwrap();

    let claude = claude::read();
    let claude_call = ToolCall::new("claude", "Read", r#"{"file_path":"src/lib.rs","limit":10}"#);
    let claude_invocation = claude.decode_call(&claude_call).unwrap().unwrap();

    assert_eq!(pi_invocation.capability_id().as_str(), FS_READ);
    assert_eq!(
        claude_invocation.capability_id(),
        pi_invocation.capability_id()
    );
    assert_eq!(
        claude_invocation.arguments()["path"],
        pi_invocation.arguments()["path"]
    );
    assert_eq!(
        claude_invocation.arguments()["limit"],
        pi_invocation.arguments()["limit"]
    );
}

#[test]
fn constrained_commands_lower_without_executing_a_shell() {
    let cat = shell::cat_read();
    let read = cat.decode_text("cat src/lib.rs").unwrap().unwrap();
    assert_eq!(read.capability_id().as_str(), FS_READ);
    assert_eq!(read.arguments(), &serde_json::json!({"path": "src/lib.rs"}));
    assert!(cat.decode_text("cat").is_err());

    let rg = shell::rg_search();
    let search = rg.decode_text("rg retry").unwrap().unwrap();
    assert_eq!(search.capability_id().as_str(), "fs.search");
    assert_eq!(
        search.arguments(),
        &serde_json::json!({"pattern": "retry", "output_mode": "content"})
    );
}

#[test]
fn users_author_profiles_by_binding_presentations() {
    let lookup = StructuredTool::new(
        CapabilityId::new("project.lookup"),
        ModelToolDefinition::new(
            "lookup",
            "Look up a value.",
            serde_json::json!({"type": "object"}),
        ),
    );
    let profile = ModelProfile::new("reviewer", "Review the workspace.").bind(lookup);
    assert_eq!(profile.identity().as_str(), "reviewer");
    assert!(profile.system_prompt(Path::new("/repo")).contains("/repo"));
}

#[test]
fn harness_rejects_unknown_targets_and_duplicate_model_names() {
    let missing =
        ModelProfile::new("missing", "Use one missing capability.").bind(StructuredTool::new(
            CapabilityId::new("missing"),
            ModelToolDefinition::new("missing", "Missing.", serde_json::json!({"type":"object"})),
        ));
    assert!(matches!(
        Harness::builder()
            .provider(FilesystemProvider)
            .profile(missing)
            .build(),
        Err(harness::runtime::harness::HarnessError::Profile {
            source: SurfaceError::UnknownTarget { .. },
            ..
        })
    ));

    let duplicate = ModelProfile::new("duplicate", "Duplicate names.")
        .bind(pi::read())
        .bind(StructuredTool::new(
            CapabilityId::new(FS_READ),
            ModelToolDefinition::new("read", "Again.", serde_json::json!({"type":"object"})),
        ));
    assert!(matches!(
        Harness::builder()
            .provider(FilesystemProvider)
            .profile(duplicate)
            .build(),
        Err(harness::runtime::harness::HarnessError::Profile {
            source: SurfaceError::DuplicateStructuredName { .. },
            ..
        })
    ));
}
