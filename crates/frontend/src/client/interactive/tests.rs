use super::*;
use crate::INTERACTIVE_AGENT;
use crate::skills::{instructions_with_skills, unknown_skills};

#[test]
fn invocation_context_requires_an_explicit_mode_and_absolute_directory() {
    assert_eq!(InvocationContext::from_value(None), Ok(None));
    for value in [
        json!(null),
        json!({}),
        json!({"cwd": "/workspace"}),
        json!({"mode": "shell", "cwd": "relative"}),
        json!({"mode": "unknown", "cwd": "/workspace"}),
        json!({"mode": "shell", "cwd": "/workspace", "extra": true}),
    ] {
        assert!(
            InvocationContext::from_value(Some(&value)).is_err(),
            "{value}"
        );
    }
    for mode in ["shell", "standalone"] {
        let context = InvocationContext::from_value(Some(&json!({
            "mode": mode, "cwd": "/workspace",
        })))
        .unwrap()
        .unwrap();
        assert_eq!(context.is_shell(), mode == "shell");
        assert_eq!(context.cwd(), Path::new("/workspace"));
    }
}

#[test]
fn stored_execution_contexts_accept_legacy_flags_and_preserve_client_policy() {
    for enabled in [false, true] {
        let context = InvocationContext::from_value(Some(&json!({
            "mode": "shell", "cwd": "/workspace", "staged": enabled,
        })))
        .unwrap()
        .unwrap();
        assert_eq!(context.external_execution().is_some(), enabled);
    }
    let value = json!({
        "mode": "shell", "cwd": "/workspace",
        "external_execution": {"instructions": "Execute in the remote notebook."},
    });
    let context = InvocationContext::from_value(Some(&value))
        .unwrap()
        .unwrap();
    assert_eq!(serde_json::to_value(context).unwrap(), value);
}

fn workspace_with_skill() -> tempfile::TempDir {
    let workspace = tempfile::tempdir().expect("workspace");
    let release = workspace.path().join("skills").join("release");
    fs::create_dir_all(&release).expect("skill directory");
    fs::write(
        release.join("SKILL.md"),
        "---\nname: release\ndescription: Cuts a release.\n---\nTag and push.\n",
    )
    .expect("skill file");
    workspace
}

#[test]
fn the_built_in_agent_sees_every_workspace_skill() {
    let workspace = workspace_with_skill();
    let agent = built_in_agent(Some("Be brief."), StepBudget::Unlimited).expect("agent parses");

    assert_eq!(agent.slug, INTERACTIVE_AGENT);
    assert!(agent.skills_inherit);
    let instructions = instructions_with_skills(&agent, workspace.path());
    assert!(instructions.starts_with("Be brief."));
    assert!(
        instructions.contains("- release: Cuts a release. (/skills/release/SKILL.md)"),
        "{instructions}"
    );
    assert!(
        !instructions.contains(&workspace.path().display().to_string()),
        "prompt must not leak host workspace paths: {instructions}"
    );
}

#[test]
fn a_declared_agent_sees_only_the_skills_it_names() {
    let workspace = workspace_with_skill();
    let listed = parse_agent(
        "map",
        b"---\nname: Map\ndescription: Maps.\nskills: [release]\n---\nDraw maps.\n",
    )
    .expect("agent parses");
    let none = parse_agent(
        "plain",
        b"---\nname: Plain\ndescription: Plain.\nskills: []\n---\nDo plain things.\n",
    )
    .expect("agent parses");

    assert!(instructions_with_skills(&listed, workspace.path()).contains("release:"));
    assert_eq!(
        instructions_with_skills(&none, workspace.path()),
        "Do plain things."
    );
    let mut agents = BTreeMap::new();
    let typo = parse_agent(
        "typo",
        b"---\nname: Typo\ndescription: Typo.\nskills: [relaese]\n---\nOops.\n",
    )
    .expect("agent parses");
    agents.insert("typo".to_owned(), typo);
    let unknown = unknown_skills(workspace.path(), &agents);
    assert_eq!(unknown.len(), 1);
    assert!(unknown[0].contains("relaese"), "{unknown:?}");
}

#[test]
fn built_in_agent_is_uncapped_by_default_and_honors_explicit_step_limits() {
    let unlimited = built_in_agent(None, StepBudget::Unlimited).expect("unlimited agent parses");
    assert_eq!(unlimited.effective_max_model_calls(), None);

    let limited = built_in_agent(
        None,
        StepBudget::Limited(std::num::NonZeroUsize::new(7).unwrap()),
    )
    .expect("limited agent parses");
    assert_eq!(limited.effective_max_model_calls(), Some(7));
}
