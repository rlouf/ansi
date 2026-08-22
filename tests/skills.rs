use std::collections::VecDeque;
use std::fs;
use std::path::Path;

use ansi::Harness;
use ansi::provider::conversation::{AssistantMessage, ConversationMessage, ToolCall};
use ansi::provider::model::{
    CancellationToken, ConversationModel, ConversationModelOutput, ModelError, ModelEventSink,
    ModelGeneration, ProviderRequest,
};
use ansi::runtime::agent::CodingStepOutcome;
use ansi::skill::{SkillDiscoveryPolicy, SkillSelector, discover_skills, read_skill_resource};
use ansi::surface::profile::ModelProfile;
use ansi::world::filesystem::FilesystemProvider;
use tempfile::TempDir;

struct RecordingModel {
    outputs: VecDeque<AssistantMessage>,
    requests: Vec<ProviderRequest>,
}

impl RecordingModel {
    fn new(outputs: Vec<AssistantMessage>) -> Self {
        Self {
            outputs: outputs.into(),
            requests: Vec::new(),
        }
    }
}

impl ConversationModel for RecordingModel {
    fn generate<'a>(
        &'a mut self,
        request: &'a ProviderRequest,
        _events: &'a mut dyn ModelEventSink,
        _cancellation: CancellationToken,
    ) -> ModelGeneration<'a> {
        Box::pin(async move {
            self.requests.push(request.clone());
            let Some(message) = self.outputs.pop_front() else {
                return Err(ModelError::InvalidResponse {
                    message: "script exhausted".to_owned(),
                });
            };
            Ok(ConversationModelOutput {
                message,
                usage: None,
                timing: None,
            })
        })
    }
}

fn write_skill(root: &Path) {
    let directory = root.join("review");
    fs::create_dir_all(directory.join("references")).expect("skill directory");
    fs::write(
        directory.join("SKILL.md"),
        "---\nname: review\ndescription: Review code carefully\n---\nSECRET REVIEW BODY\n",
    )
    .expect("skill manifest");
    fs::write(directory.join("references/guide.md"), "RESOURCE CONTENT\n").expect("skill resource");
}

fn harness(skills: &Path) -> Harness {
    Harness::builder()
        .world(FilesystemProvider)
        .default_profile(ModelProfile::pi())
        .skill_discovery(SkillDiscoveryPolicy::explicit(vec![skills.to_path_buf()]))
        .build()
        .expect("harness")
}

fn call(id: &str, name: &str, arguments: serde_json::Value) -> ToolCall {
    ToolCall::new(
        id,
        name,
        serde_json::to_string(&arguments).expect("arguments"),
    )
}

fn has_tool(request: &ProviderRequest, name: &str) -> bool {
    for definition in request.tools() {
        if definition.name() == name {
            return true;
        }
    }
    false
}

#[test]
fn inactive_skill_exposes_catalog_enum_without_body() {
    let temporary = TempDir::new().expect("temporary directory");
    let skills = temporary.path().join("skills");
    write_skill(&skills);
    let harness = harness(&skills);
    let session = harness
        .session_with_skills(temporary.path(), None, SkillSelector::All, Vec::new())
        .expect("session");
    let model = RecordingModel::new(vec![AssistantMessage::text("done")]);
    let mut agent = session.into_agent(model, "inspect").expect("agent");

    let CodingStepOutcome::Finished { .. } = agent.step().expect("step") else {
        panic!("expected a finished step");
    };
    let request = &agent.model().requests[0];
    assert!(!request.system_prompt().contains("SECRET REVIEW BODY"));
    let mut activation = None;
    for definition in request.tools() {
        if definition.name() == "activate_skill" {
            activation = Some(definition);
        }
    }
    let activation = activation.expect("activation definition");
    assert!(activation.description().contains("Review code carefully"));
    assert_eq!(
        activation.parameters()["properties"]["name"]["enum"],
        serde_json::json!(["review"])
    );
    assert!(!has_tool(request, "read_skill_resource"));
}

#[test]
fn explicit_mention_activates_before_first_request_without_rewriting_user_text() {
    let temporary = TempDir::new().expect("temporary directory");
    let skills = temporary.path().join("skills");
    write_skill(&skills);
    let harness = harness(&skills);
    let session = harness
        .session_with_skills(temporary.path(), None, SkillSelector::All, Vec::new())
        .expect("session");
    let model = RecordingModel::new(vec![AssistantMessage::text("done")]);
    let mut agent = session.into_interactive_agent(model);

    agent
        .submit_user("$review inspect this")
        .expect("submission");
    agent.step().expect("step");

    let request = &agent.model().requests[0];
    assert!(request.system_prompt().contains("SECRET REVIEW BODY"));
    assert!(has_tool(request, "read_skill_resource"));
    let Some(ConversationMessage::User(message)) = request.conversation().messages().last() else {
        panic!("exact user message must be present");
    };
    assert_eq!(message.content(), "$review inspect this");
}

#[test]
fn model_activation_changes_the_next_request_without_external_effects() {
    let temporary = TempDir::new().expect("temporary directory");
    let skills = temporary.path().join("skills");
    write_skill(&skills);
    let harness = harness(&skills);
    let session = harness
        .session_with_skills(temporary.path(), None, SkillSelector::All, Vec::new())
        .expect("session");
    let outputs = vec![
        AssistantMessage::new(
            "activating",
            vec![call(
                "activate-1",
                "activate_skill",
                serde_json::json!({"name": "review"}),
            )],
        ),
        AssistantMessage::text("done"),
    ];
    let mut agent = session
        .into_agent(RecordingModel::new(outputs), "inspect")
        .expect("agent");

    let CodingStepOutcome::Continue { .. } = agent.step().expect("activation step") else {
        panic!("expected a continuing step");
    };
    let CodingStepOutcome::Finished { .. } = agent.step().expect("terminal step") else {
        panic!("expected a finished step");
    };

    assert!(
        !agent.model().requests[0]
            .system_prompt()
            .contains("SECRET REVIEW BODY")
    );
    assert!(
        agent.model().requests[1]
            .system_prompt()
            .contains("SECRET REVIEW BODY")
    );
    assert!(agent.effect_events().is_empty());
    assert_eq!(agent.active_skills()[0].name, "review");
}

#[test]
fn none_selector_omits_all_runtime_skill_behavior() {
    let temporary = TempDir::new().expect("temporary directory");
    let skills = temporary.path().join("skills");
    write_skill(&skills);
    let harness = harness(&skills);
    let session = harness
        .session_with_skills(temporary.path(), None, SkillSelector::None, Vec::new())
        .expect("session");
    let mut agent = session
        .into_agent(
            RecordingModel::new(vec![AssistantMessage::text("done")]),
            "inspect",
        )
        .expect("agent");

    agent.step().expect("step");
    let request = &agent.model().requests[0];
    assert!(!request.system_prompt().contains("SECRET REVIEW BODY"));
    assert!(!has_tool(request, "activate_skill"));
}

#[test]
fn resource_reads_are_contained_and_protected_in_later_requests() {
    let temporary = TempDir::new().expect("temporary directory");
    let skills = temporary.path().join("skills");
    write_skill(&skills);
    let harness = harness(&skills);
    let session = harness
        .session_with_skills(temporary.path(), None, SkillSelector::All, Vec::new())
        .expect("session");
    let outputs = vec![
        AssistantMessage::new(
            "activate",
            vec![call(
                "activate-1",
                "activate_skill",
                serde_json::json!({"name": "review"}),
            )],
        ),
        AssistantMessage::new(
            "read",
            vec![call(
                "read-1",
                "read_skill_resource",
                serde_json::json!({
                    "skill": "review",
                    "path": "references/guide.md"
                }),
            )],
        ),
        AssistantMessage::text("done"),
    ];
    let mut agent = session
        .into_agent(RecordingModel::new(outputs), "inspect")
        .expect("agent");

    let CodingStepOutcome::Continue { .. } = agent.step().expect("activation step") else {
        panic!("expected activation to continue");
    };
    let CodingStepOutcome::Continue { .. } = agent.step().expect("resource step") else {
        panic!("expected resource read to continue");
    };
    let CodingStepOutcome::Finished { .. } = agent.step().expect("terminal step") else {
        panic!("expected terminal response");
    };

    assert!(
        agent.model().requests[2]
            .system_prompt()
            .contains("RESOURCE CONTENT")
    );
    assert_eq!(
        agent.skill_resource_reads()[0].contents,
        "RESOURCE CONTENT\n"
    );
    assert!(agent.effect_events().is_empty());

    let manifest = agent.active_skills()[0].clone();
    assert!(read_skill_resource(&manifest, Path::new("../outside.md")).is_err());
}

#[cfg(unix)]
#[test]
fn resource_symlink_cannot_escape_the_skill_root() {
    use std::os::unix::fs::symlink;

    let temporary = TempDir::new().expect("temporary directory");
    let skills = temporary.path().join("skills");
    write_skill(&skills);
    let outside = temporary.path().join("outside.md");
    fs::write(&outside, "outside").expect("outside resource");
    symlink(&outside, skills.join("review/references/outside.md")).expect("resource symlink");
    let catalog = discover_skills(
        temporary.path(),
        &SkillDiscoveryPolicy::explicit(vec![skills]),
        &SkillSelector::All,
    )
    .expect("catalog");

    assert!(
        read_skill_resource(&catalog.effective[0], Path::new("references/outside.md")).is_err()
    );
}

#[test]
fn replay_keeps_the_activated_manifest_after_disk_changes() {
    let temporary = TempDir::new().expect("temporary directory");
    let skills = temporary.path().join("skills");
    write_skill(&skills);
    let harness = harness(&skills);
    let session = harness
        .session_with_skills(temporary.path(), None, SkillSelector::All, Vec::new())
        .expect("session");
    let mut original =
        session.into_interactive_agent(RecordingModel::new(vec![AssistantMessage::text("done")]));
    original.submit_user("$review inspect").expect("submission");
    original.step().expect("step");
    let events = original.session_events().to_vec();

    fs::write(
        skills.join("review/SKILL.md"),
        "---\nname: review\ndescription: Changed\n---\nNEW BODY\n",
    )
    .expect("changed manifest");
    let session = harness
        .session_with_skills(temporary.path(), None, SkillSelector::All, Vec::new())
        .expect("replayed session");
    let mut replayed = session.into_interactive_agent(RecordingModel::new(Vec::new()));
    replayed
        .apply_session_events(&events)
        .expect("replay events");
    let preview = replayed.preview_model_invocation().expect("preview");

    assert!(preview.system_prompt().contains("SECRET REVIEW BODY"));
    assert!(!preview.system_prompt().contains("NEW BODY"));
}

#[test]
fn exact_selector_rejects_unknown_names() {
    let selector = SkillSelector::parse("only:review,missing").expect("selector");
    let temporary = TempDir::new().expect("temporary directory");
    let skills = temporary.path().join("skills");
    write_skill(&skills);

    assert!(
        discover_skills(
            temporary.path(),
            &SkillDiscoveryPolicy::explicit(vec![skills]),
            &selector,
        )
        .is_err()
    );
}
