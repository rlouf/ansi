use std::collections::VecDeque;
use std::fs;
use std::path::Path;
use std::sync::Arc;

use ansi::Harness;
use ansi::provider::conversation::{AssistantMessage, ConversationMessage, ToolCall};
use ansi::provider::model::{
    CancellationToken, ConversationModel, ModelError, ModelEventSink, ModelGeneration, ModelOutput,
    ModelRequest, ModelRequestMetadata, ModelRequestMode,
};
use ansi::runtime::agent::{CodingStepOutcome, PromptPreview};
use ansi::runtime::context::Prompt;
use ansi::runtime::session::SessionEvent;
use ansi::skill::{SkillDiscoveryPolicy, SkillSelector, discover_skills, read_skill_resource};
use ansi::surface::profile::ModelProfile;
use ansi::world::filesystem::FilesystemProvider;
use tempfile::TempDir;

struct RecordingModel {
    outputs: VecDeque<AssistantMessage>,
    requests: Vec<ModelRequest>,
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
    fn prepare_request(
        &self,
        prompt: Arc<Prompt>,
        mode: ModelRequestMode,
    ) -> Result<ModelRequest, ModelError> {
        let metadata =
            ModelRequestMetadata::new("recording", "test", serde_json::json!({"mode": mode}));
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
        request: &'a ModelRequest,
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
            Ok(ModelOutput {
                message,
                usage: None,
                timing: None,
                provider_response: None,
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

fn has_tool(request: &ModelRequest, name: &str) -> bool {
    for definition in request.prompt().tools() {
        if definition.name() == name {
            return true;
        }
    }
    false
}

fn tool_names(prompt: &Prompt) -> Vec<String> {
    let mut names = Vec::new();
    for definition in prompt.tools() {
        names.push(definition.name().to_owned());
    }
    names
}

fn appears_once(value: &str, needle: &str) -> bool {
    let first = value.find(needle);
    first.is_some() && first == value.rfind(needle)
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
    assert!(
        !request
            .prompt()
            .system_prompt()
            .contains("SECRET REVIEW BODY")
    );
    let mut activation = None;
    for definition in request.prompt().tools() {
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
    assert!(
        request
            .prompt()
            .system_prompt()
            .contains("SECRET REVIEW BODY")
    );
    assert!(has_tool(request, "read_skill_resource"));
    let Some(ConversationMessage::User(message)) =
        request.prompt().conversation().messages().last()
    else {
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
            .prompt()
            .system_prompt()
            .contains("SECRET REVIEW BODY")
    );
    assert!(
        agent.model().requests[1]
            .prompt()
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
    assert!(
        !request
            .prompt()
            .system_prompt()
            .contains("SECRET REVIEW BODY")
    );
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
    let knowledge = agent.knowledge().clone();
    let conversation = agent.conversation().clone();
    let model_conversation = agent.model_conversation().clone();
    let events = agent.session_events().to_vec();
    let state = agent.state();
    let active_skills = agent.active_skills().to_vec();
    let resource_reads = agent.skill_resource_reads().to_vec();
    let preview: PromptPreview = agent.preview_prompt().expect("preview");
    let repeated: PromptPreview = agent.preview_prompt().expect("repeated preview");

    assert_eq!(preview, repeated);
    assert_eq!(agent.knowledge(), &knowledge);
    assert_eq!(agent.conversation(), &conversation);
    assert_eq!(agent.model_conversation(), &model_conversation);
    assert_eq!(agent.session_events(), events.as_slice());
    assert_eq!(agent.state(), state);
    assert_eq!(agent.active_skills(), active_skills.as_slice());
    assert_eq!(agent.skill_resource_reads(), resource_reads.as_slice());

    let CodingStepOutcome::Finished { .. } = agent.step().expect("terminal step") else {
        panic!("expected terminal response");
    };

    let activation_prompt = agent.model().requests[1].prompt();
    let resource_prompt = agent.model().requests[2].prompt();
    assert_eq!(preview.prompt(), resource_prompt);
    assert_eq!(
        tool_names(activation_prompt),
        [
            "read",
            "bash",
            "edit",
            "write",
            "activate_skill",
            "read_skill_resource",
        ]
        .map(String::from)
    );
    assert_eq!(tool_names(resource_prompt), tool_names(activation_prompt));
    assert!(appears_once(
        activation_prompt.system_prompt(),
        "SECRET REVIEW BODY"
    ));
    assert!(
        !activation_prompt
            .system_prompt()
            .contains("RESOURCE CONTENT")
    );
    assert!(appears_once(
        resource_prompt.system_prompt(),
        "SECRET REVIEW BODY"
    ));
    assert!(appears_once(
        resource_prompt.system_prompt(),
        "RESOURCE CONTENT"
    ));
    assert_eq!(
        agent.skill_resource_reads()[0].contents,
        "RESOURCE CONTENT\n"
    );
    assert!(agent.effect_events().is_empty());

    let manifest = agent.active_skills()[0].clone();
    assert!(read_skill_resource(&manifest, Path::new("../outside.md")).is_err());
}

#[test]
fn repeated_resource_reads_replace_current_projection_without_reordering_it() {
    let temporary = TempDir::new().expect("temporary directory");
    let skills = temporary.path().join("skills");
    write_skill(&skills);
    fs::write(skills.join("review/references/other.md"), "OTHER\n").expect("other resource");
    let session = harness(&skills)
        .session_with_skills(temporary.path(), None, SkillSelector::All, Vec::new())
        .expect("session");
    let resource_call = |id: &str, path: &str| {
        AssistantMessage::new(
            "read",
            vec![call(
                id,
                "read_skill_resource",
                serde_json::json!({"skill": "review", "path": path}),
            )],
        )
    };
    let outputs = vec![
        AssistantMessage::new(
            "activate",
            vec![call(
                "activate",
                "activate_skill",
                serde_json::json!({"name": "review"}),
            )],
        ),
        resource_call("guide-1", "references/guide.md"),
        resource_call("other", "references/other.md"),
        resource_call("guide-2", "references/guide.md"),
        AssistantMessage::text("done"),
    ];
    let mut agent = session
        .into_agent(RecordingModel::new(outputs), "inspect")
        .expect("agent");

    agent.step().expect("activation");
    agent.step().expect("first guide read");
    agent.step().expect("other read");
    fs::write(
        skills.join("review/references/guide.md"),
        "UPDATED RESOURCE\n",
    )
    .expect("updated resource");
    agent.step().expect("second guide read");

    let reads = agent.skill_resource_reads();
    assert_eq!(reads.len(), 2);
    assert_eq!(reads[0].path, Path::new("references/guide.md"));
    assert_eq!(reads[0].contents, "UPDATED RESOURCE\n");
    assert_eq!(reads[1].path, Path::new("references/other.md"));
    assert_eq!(reads[0].manifest_digest, agent.active_skills()[0].digest);
    agent.step().expect("terminal response");
    let prompt = agent.model().requests.last().unwrap().prompt();
    assert!(appears_once(prompt.system_prompt(), "UPDATED RESOURCE"));
    assert!(!prompt.system_prompt().contains("RESOURCE CONTENT"));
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
    let preview: PromptPreview = replayed.preview_prompt().expect("preview");

    assert!(
        preview
            .prompt()
            .system_prompt()
            .contains("SECRET REVIEW BODY")
    );
    assert!(!preview.prompt().system_prompt().contains("NEW BODY"));
}

#[test]
fn prompt_excludes_resources_read_under_a_different_manifest() {
    let temporary = TempDir::new().expect("temporary directory");
    let skills = temporary.path().join("skills");
    write_skill(&skills);
    let original = discover_skills(
        temporary.path(),
        &SkillDiscoveryPolicy::explicit(vec![skills.clone()]),
        &SkillSelector::All,
    )
    .expect("original catalog");
    let stale = read_skill_resource(&original.effective[0], Path::new("references/guide.md"))
        .expect("original resource");
    fs::write(
        skills.join("review/SKILL.md"),
        "---\nname: review\ndescription: Changed\n---\nNEW BODY\n",
    )
    .expect("changed manifest");
    let session = harness(&skills)
        .session_with_skills(temporary.path(), None, SkillSelector::All, Vec::new())
        .expect("session");
    let mut agent =
        session.into_interactive_agent(RecordingModel::new(vec![AssistantMessage::text("done")]));
    agent.submit_user("$review inspect").expect("submission");
    agent
        .apply_session_events(&[SessionEvent::SkillResourceRead(stale)])
        .expect("stale resource fact");

    let preview = agent.preview_prompt().expect("preview");
    assert!(preview.prompt().system_prompt().contains("NEW BODY"));
    assert!(
        !preview
            .prompt()
            .system_prompt()
            .contains("RESOURCE CONTENT")
    );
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
