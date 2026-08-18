use std::path::Path;

use harness::coding_tools::{CODING_TOOL_NAMES, PI_CODING_TOOL_NAMES};
use harness::model_profile::{ModelProfile, ModelProfileError, ProfileIdentity};

#[test]
fn pi_profile_has_only_its_four_default_tools() {
    let profile = ModelProfile::pi();

    assert_eq!(profile.identity().as_str(), "pi");
    assert_eq!(
        profile.tool_names().collect::<Vec<_>>(),
        PI_CODING_TOOL_NAMES
    );
    assert_eq!(
        profile
            .tool_definitions()
            .iter()
            .map(|definition| definition.name())
            .collect::<Vec<_>>(),
        PI_CODING_TOOL_NAMES
    );
    assert!(!profile.allows_tool("grep"));
    assert!(!profile.allows_tool("find"));
    assert!(!profile.allows_tool("RunTests"));
    assert!(!profile.allows_tool("Finish"));
}

#[test]
fn claude_code_profile_retains_the_six_tool_compatibility_surface() {
    let profile = ModelProfile::claude_code();

    assert_eq!(profile.identity().as_str(), "claude-code");
    assert_eq!(profile.tool_names().collect::<Vec<_>>(), CODING_TOOL_NAMES);
    assert_eq!(
        profile
            .tool_definitions()
            .iter()
            .map(|definition| definition.name())
            .collect::<Vec<_>>(),
        CODING_TOOL_NAMES
    );
    assert!(!profile.allows_tool("RunTests"));
    assert!(!profile.allows_tool("Finish"));
}

#[test]
fn claude_code_profile_uses_bash_for_checks_and_text_for_completion() {
    let prompt = ModelProfile::claude_code().system_prompt(Path::new("/workspace"));

    assert!(prompt.contains("Run tests and other checks through Bash"));
    assert!(prompt.contains("ordinary assistant response"));
    assert!(prompt.contains("/workspace"));
}

#[test]
fn pi_profile_prompt_describes_its_tool_roles() {
    let prompt = ModelProfile::pi().system_prompt(Path::new("/workspace"));

    assert!(prompt.contains("Pi-style coding agent harness"));
    assert!(prompt.contains("read to examine files"));
    assert!(prompt.contains("bash to run commands"));
    assert!(prompt.contains("/workspace"));
}

#[test]
fn pi_is_the_default_profile() {
    assert_eq!(ModelProfile::default(), ModelProfile::pi());
}

#[test]
fn users_can_define_profiles_programmatically() {
    let profile = ModelProfile::new(
        ProfileIdentity::new("reviewer"),
        ["read", "bash"],
        "Review the workspace without modifying files.",
    )
    .unwrap();

    assert_eq!(profile.identity().as_str(), "reviewer");
    assert_eq!(profile.tool_names().collect::<Vec<_>>(), ["read", "bash"]);
    assert!(profile.system_prompt(Path::new("/repo")).contains("/repo"));
    assert!(!profile.allows_tool("write"));
}

#[test]
fn user_profiles_reject_unknown_and_duplicate_tools() {
    assert_eq!(
        ModelProfile::new(
            ProfileIdentity::new("bad"),
            ["deploy"],
            "Try an unsupported tool.",
        ),
        Err(ModelProfileError::UnsupportedTool {
            name: "deploy".to_owned(),
        })
    );
    assert_eq!(
        ModelProfile::new(
            ProfileIdentity::new("duplicate"),
            ["read", "read"],
            "Do the same thing twice.",
        ),
        Err(ModelProfileError::DuplicateTool {
            name: "read".to_owned(),
        })
    );
}
