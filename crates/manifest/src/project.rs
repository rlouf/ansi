//! Compiles authored declarations into normalized agent projects.

use std::collections::{BTreeMap, BTreeSet};

use ansi_substrate::hash_bytes;
use serde::{Deserialize, Serialize};

use crate::error::{ManifestError, ManifestErrorKind};
use crate::event::{EventRegistry, validate_schema};
use crate::parse::{SkillResource, SkillSpec, validate_prompt};
use crate::spec::{
    AgentSpec, CapabilityId, CapabilitySpec, ExecutorProviderSpec, ImplementationFingerprint,
    ModelSelectionSpec,
};

/// Collects already-discovered declarations for pure project compilation.
///
/// The host supplies exact values and retains filesystem discovery, process
/// metadata, credentials, and runtime state.
#[derive(Clone, Debug, PartialEq)]
pub struct AgentProjectInput {
    /// Carries parsed authored agents.
    pub agents: Vec<AgentSpec>,
    /// Carries local event declarations.
    pub events: EventRegistry,
    /// Carries flat project skill resources.
    pub skill_resources: Vec<SkillResource>,
    /// Carries parsed `SKILL.md` declarations.
    pub skill_specs: Vec<SkillSpec>,
    /// Carries host-supplied capabilities.
    pub capabilities: Vec<CapabilitySpec>,
    /// Carries host-supplied executor providers.
    pub executor_providers: Vec<ExecutorProviderSpec>,
    /// Carries the selected model declaration when one exists.
    pub model: Option<ModelSelectionSpec>,
    /// Identifies the native runtime implementation.
    pub runtime_fingerprint: ImplementationFingerprint,
}

/// Holds one validated and deterministically normalized authored project.
#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct AgentProject {
    /// Maps agent slugs to normalized declarations.
    pub agents: BTreeMap<String, AgentSpec>,
    /// Holds the complete merged event vocabulary.
    pub events: EventRegistry,
    /// Maps flat skill names to content-addressed resources.
    pub skill_resources: BTreeMap<String, SkillResource>,
    /// Maps parsed `SKILL.md` names to declarations.
    pub skill_specs: BTreeMap<String, SkillSpec>,
    /// Maps canonical capability identities to declarations.
    pub capabilities: BTreeMap<String, CapabilitySpec>,
    /// Maps executor-provider identities to declarations.
    pub executor_providers: BTreeMap<String, ExecutorProviderSpec>,
    /// Carries the host-resolved model selection.
    pub model: Option<ModelSelectionSpec>,
    /// Identifies the runtime implementation used for compilation.
    pub runtime_fingerprint: ImplementationFingerprint,
}

/// Supplies optional vocabularies for validating one agent declaration.
///
/// An absent vocabulary disables only its corresponding reference checks.
/// Project compilation supplies every vocabulary and is always strict.
#[derive(Clone, Copy, Debug, Default)]
pub struct AgentValidationContext<'a> {
    /// Supplies known events when event references should be checked.
    pub events: Option<&'a EventRegistry>,
    /// Supplies known skill names when skill references should be checked.
    pub skill_names: Option<&'a BTreeSet<String>>,
    /// Supplies known executor providers when provider references should be checked.
    pub executor_providers: Option<&'a BTreeMap<String, ExecutorProviderSpec>>,
}

/// Compiles supplied declarations into one validated normalized project.
///
/// # Errors
///
/// Returns [`ManifestError`] for conflicting declarations, invalid schemas,
/// unknown references, invalid bindings, or unsupported extensions.
pub fn compile_project(input: AgentProjectInput) -> Result<AgentProject, ManifestError> {
    let AgentProjectInput {
        agents,
        events: local_events,
        skill_resources,
        skill_specs,
        capabilities,
        executor_providers,
        model,
        runtime_fingerprint,
    } = input;

    let mut events = EventRegistry::new();
    for (event_type, schema) in local_events.iter() {
        events.register(event_type, schema.clone())?;
    }

    let mut agents_by_slug = BTreeMap::new();
    for agent in agents {
        validate_agent_declaration(&agent)?;
        verify_authored_agent(&agent)?;
        if agents_by_slug.contains_key(&agent.slug) {
            return Err(duplicate_declaration("agent", &agent.slug));
        }
        agents_by_slug.insert(agent.slug.clone(), agent);
    }

    let mut skill_resources_by_name = BTreeMap::new();
    for skill in skill_resources {
        validate_skill_resource(&skill)?;
        if skill_resources_by_name.contains_key(&skill.name) {
            return Err(duplicate_declaration("skill", &skill.name));
        }
        skill_resources_by_name.insert(skill.name.clone(), skill);
    }
    let mut skill_specs_by_name = BTreeMap::new();
    for skill in skill_specs {
        validate_skill_spec(&skill)?;
        if skill_resources_by_name.contains_key(&skill.name)
            || skill_specs_by_name.contains_key(&skill.name)
        {
            return Err(duplicate_declaration("skill", &skill.name));
        }
        skill_specs_by_name.insert(skill.name.clone(), skill);
    }
    let mut skill_names = BTreeSet::new();
    for name in skill_resources_by_name.keys() {
        skill_names.insert(name.clone());
    }
    for name in skill_specs_by_name.keys() {
        skill_names.insert(name.clone());
    }

    let mut capabilities_by_id = BTreeMap::new();
    for capability in capabilities {
        validate_capability(&capability, &agents_by_slug)?;
        let id = capability.id.as_str().to_owned();
        if capabilities_by_id.contains_key(&id) {
            return Err(duplicate_declaration("capability", &id));
        }
        capabilities_by_id.insert(id, capability);
    }

    let mut executor_providers_by_id = BTreeMap::new();
    for provider in executor_providers {
        validate_executor_provider(&provider)?;
        if executor_providers_by_id.contains_key(&provider.id) {
            return Err(duplicate_declaration("executor provider", &provider.id));
        }
        executor_providers_by_id.insert(provider.id.clone(), provider);
    }
    if let Some(model) = &model {
        validate_model_selection(model)?;
    }

    for agent in agents_by_slug.values() {
        if !agent.schedules.is_empty() {
            events.register_scheduled(&agent.slug)?;
        }
        // Opt-in event schemas: any event referenced by an agent is valid
        // without pre-registration; local `events/` or adapter schemas enrich it
        // when supplied.
        for event_type in agent
            .subscribes
            .iter()
            .map(|sub| &sub.event)
            .chain(&agent.publishes)
        {
            if !events.knows(event_type) {
                events.register(event_type, None)?;
            }
        }
    }

    for agent in agents_by_slug.values_mut() {
        normalize_agent_skills(agent, &skill_names)?;
        let context = AgentValidationContext {
            events: Some(&events),
            skill_names: Some(&skill_names),
            executor_providers: Some(&executor_providers_by_id),
        };
        validate_agent(agent, &context)?;
    }
    validate_mount_graph(&agents_by_slug)?;

    Ok(AgentProject {
        agents: agents_by_slug,
        events,
        skill_resources: skill_resources_by_name,
        skill_specs: skill_specs_by_name,
        capabilities: capabilities_by_id,
        executor_providers: executor_providers_by_id,
        model,
        runtime_fingerprint,
    })
}

/// Validates one agent against the supplied declaration vocabularies.
///
/// # Errors
///
/// Returns [`ManifestError`] when the prompt, references, extensions, or
/// connector bindings are invalid.
pub fn validate_agent(
    spec: &AgentSpec,
    context: &AgentValidationContext<'_>,
) -> Result<(), ManifestError> {
    validate_prompt(spec)?;
    if let Some((extension, _value)) = spec.extensions.iter().next() {
        return Err(ManifestError::new(
            ManifestErrorKind::UnknownExtension,
            Some(&spec.slug),
            Some(extension),
            format!("unknown authored extension {extension:?}"),
        ));
    }

    if let Some(skill_names) = context.skill_names {
        for name in &spec.skills {
            if !skill_names.contains(name) {
                return Err(ManifestError::new(
                    ManifestErrorKind::UnknownSkill,
                    Some(&spec.slug),
                    Some("skills"),
                    format!("lists unknown skill {name:?}"),
                ));
            }
        }
    }
    if let Some(providers) = context.executor_providers
        && !providers.contains_key(&spec.executor.provider)
    {
        return Err(ManifestError::new(
            ManifestErrorKind::UnknownExecutorProvider,
            Some(&spec.slug),
            Some("executor"),
            format!(
                "selects unknown executor provider {:?}",
                spec.executor.provider
            ),
        ));
    }
    if let Some(events) = context.events {
        validate_event_references(spec, events)?;
    }
    Ok(())
}

fn duplicate_declaration(kind: &str, id: &str) -> ManifestError {
    ManifestError::new(
        ManifestErrorKind::DuplicateDeclaration,
        Some(id),
        None,
        format!("duplicate {kind} declaration"),
    )
}

fn validate_skill_resource(skill: &SkillResource) -> Result<(), ManifestError> {
    if skill.name.is_empty() {
        return Err(ManifestError::new(
            ManifestErrorKind::InvalidSkill,
            Some(&skill.name),
            Some("name"),
            "skill name must be non-empty",
        ));
    }
    let expected = SkillResource::new(&skill.name, skill.body.as_bytes())?;
    if expected.object_id != skill.object_id {
        return Err(ManifestError::new(
            ManifestErrorKind::InvalidIdentity,
            Some(&skill.name),
            Some("object_id"),
            "flat skill content address does not match its body",
        ));
    }
    Ok(())
}

fn validate_skill_spec(skill: &SkillSpec) -> Result<(), ManifestError> {
    if !valid_skill_declaration_name(&skill.name) || skill.description.trim().is_empty() {
        return Err(ManifestError::new(
            ManifestErrorKind::InvalidSkill,
            Some(&skill.name),
            None,
            "parsed skill requires a non-empty name and description",
        ));
    }
    Ok(())
}

fn validate_capability(
    capability: &CapabilitySpec,
    agents: &BTreeMap<String, AgentSpec>,
) -> Result<(), ManifestError> {
    capability.id.as_str().parse::<CapabilityId>()?;
    if capability.name.is_empty() || capability.description.trim().is_empty() {
        return Err(ManifestError::new(
            ManifestErrorKind::InvalidCapability,
            Some(capability.id.as_str()),
            None,
            "capability name and description must be non-empty",
        ));
    }
    validate_schema(capability.id.as_str(), &capability.input_schema)?;
    let Some(owner) = &capability.owner else {
        return Ok(());
    };
    if !agents.contains_key(owner) {
        return Err(ManifestError::new(
            ManifestErrorKind::UnknownAgent,
            Some(owner),
            Some("owner"),
            format!("capability {:?} has an unknown owner", capability.id),
        ));
    }
    let prefix = format!("agent.{owner}.");
    if !capability.id.as_str().starts_with(&prefix) {
        return Err(ManifestError::new(
            ManifestErrorKind::InvalidCapability,
            Some(capability.id.as_str()),
            Some("owner"),
            format!("agent-owned capability must start with {prefix:?}"),
        ));
    }
    Ok(())
}

fn validate_agent_declaration(spec: &AgentSpec) -> Result<(), ManifestError> {
    if !valid_agent_slug(&spec.slug) || spec.name.is_empty() {
        return Err(invalid_agent(
            spec,
            None,
            "agent requires a valid slug and non-empty name",
        ));
    }
    if spec.session != "shared" && spec.session != "per-event" && !spec.session.contains('{') {
        return Err(invalid_agent(
            spec,
            Some("session"),
            "session must be shared, per-event, or a template",
        ));
    }
    if let Some(model) = &spec.model
        && let Some(profile) = model.profile()
        && profile.trim().is_empty()
    {
        return Err(invalid_agent(
            spec,
            Some("model"),
            "agent model profile must be non-empty",
        ));
    }
    if spec.executor.provider.is_empty() {
        return Err(invalid_agent(
            spec,
            Some("executor"),
            "executor provider must be non-empty",
        ));
    }
    if let Some(runner) = &spec.runner {
        if runner.kind == crate::RunnerKind::Native && !runner.command.is_empty() {
            return Err(invalid_agent(
                spec,
                Some("runner"),
                "native runner does not accept a custom command",
            ));
        }
        if runner.kind == crate::RunnerKind::Acp && runner.command.is_empty() {
            return Err(invalid_agent(
                spec,
                Some("runner"),
                "acp runner requires a non-empty command list",
            ));
        }
        if runner.command.iter().any(|part| part.trim().is_empty()) {
            return Err(invalid_agent(
                spec,
                Some("runner"),
                "runner command entries must be non-empty",
            ));
        }
    }
    let lists = [
        ("publishes", spec.publishes.as_slice()),
        ("skills", spec.skills.as_slice()),
        ("locks", spec.locks.as_slice()),
    ];
    for (field, values) in lists {
        for value in values {
            if value.is_empty() {
                return Err(invalid_agent(
                    spec,
                    Some(field),
                    "declaration list values must be non-empty",
                ));
            }
        }
    }
    for sub in &spec.subscribes {
        if sub.event.is_empty() {
            return Err(invalid_agent(
                spec,
                Some("subscribes"),
                "declaration list values must be non-empty",
            ));
        }
        if let Err(message) = crate::parse::validate_where_filter(&sub.filter) {
            return Err(invalid_agent(spec, Some("subscribes"), message));
        }
    }
    for schedule in &spec.schedules {
        if schedule.cron.is_empty() || schedule.timezone.as_deref() == Some("") {
            return Err(invalid_agent(
                spec,
                Some("schedules"),
                "schedule values do not match the authored profile",
            ));
        }
        if let Some(catchup) = &schedule.catchup
            && catchup != "latest"
        {
            return Err(invalid_agent(
                spec,
                Some("schedules"),
                "schedule values do not match the authored profile",
            ));
        }
    }
    if let Some(retry) = &spec.retry {
        if retry.max_attempts == Some(0) {
            return Err(invalid_agent(
                spec,
                Some("retry"),
                "retry values do not match the authored profile",
            ));
        }
        if let Some(backoff) = retry.backoff_seconds
            && (!backoff.is_finite() || backoff < 0.0)
        {
            return Err(invalid_agent(
                spec,
                Some("retry"),
                "retry values do not match the authored profile",
            ));
        }
    }
    if let Some(base_dir) = &spec.base_dir {
        let Some(base_dir) = base_dir.to_str() else {
            return Err(invalid_agent(
                spec,
                Some("base_dir"),
                "base directory must be UTF-8",
            ));
        };
        if base_dir.trim().is_empty() {
            return Err(invalid_agent(
                spec,
                Some("base_dir"),
                "base directory must be non-empty",
            ));
        }
    }
    let mut seen_mounts = BTreeSet::new();
    for mount in &spec.mounts {
        if mount.agent.is_empty()
            || !mount.agent.bytes().all(|byte| {
                byte.is_ascii_lowercase() || byte.is_ascii_digit() || byte == b'-' || byte == b'_'
            })
            || matches!(mount.agent.as_str(), "help" | "new" | "self")
        {
            return Err(invalid_agent(
                spec,
                Some("mounts"),
                format!("mount targets invalid agent slug {:?}", mount.agent),
            ));
        }
        if mount.resource == crate::spec::AgentMountResource::Sessions
            && mount.mode == crate::spec::MountMode::Rw
        {
            return Err(invalid_agent(
                spec,
                Some("mounts"),
                format!("mount {:?} cannot be writable", mount.path()),
            ));
        }
        if mount.agent == spec.slug && mount.mode == crate::spec::MountMode::Rw {
            return Err(invalid_agent(
                spec,
                Some("mounts"),
                format!(
                    "mount {:?} cannot grant read-write access to the agent itself",
                    mount.path()
                ),
            ));
        }
        if !seen_mounts.insert((mount.agent.as_str(), mount.resource)) {
            return Err(invalid_agent(
                spec,
                Some("mounts"),
                format!("duplicate mount {:?}", mount.path()),
            ));
        }
    }
    Ok(())
}

/// Validates that every `mounts:` declaration targets a declared agent and that
/// read-write mounts across agents form an acyclic graph.
///
/// # Errors
///
/// Returns [`ManifestError`] when a mount references an unknown agent or when
/// read-write mounts form a cycle.
pub fn validate_mount_graph(agents: &BTreeMap<String, AgentSpec>) -> Result<(), ManifestError> {
    let mut edges: BTreeMap<&str, BTreeSet<&str>> = BTreeMap::new();
    for (slug, spec) in agents {
        for mount in &spec.mounts {
            if !agents.contains_key(&mount.agent) {
                return Err(invalid_agent(
                    spec,
                    Some("mounts"),
                    format!(
                        "mount {:?} references unknown agent {:?}",
                        mount.path(),
                        mount.agent
                    ),
                ));
            }
            if mount.mode == crate::spec::MountMode::Rw {
                edges
                    .entry(slug.as_str())
                    .or_default()
                    .insert(mount.agent.as_str());
            }
        }
    }

    let mut state: BTreeMap<&str, u8> = BTreeMap::new();
    let mut stack: Vec<&str> = Vec::new();
    for &start in edges.keys() {
        if state.get(start).copied().unwrap_or(0) != 0 {
            continue;
        }
        check_mount_cycle(start, &edges, &mut state, &mut stack)?;
    }
    Ok(())
}

fn check_mount_cycle<'a>(
    node: &'a str,
    edges: &BTreeMap<&'a str, BTreeSet<&'a str>>,
    state: &mut BTreeMap<&'a str, u8>,
    stack: &mut Vec<&'a str>,
) -> Result<(), ManifestError> {
    state.insert(node, 1);
    stack.push(node);
    if let Some(neighbors) = edges.get(node) {
        for &next in neighbors {
            match state.get(next).copied().unwrap_or(0) {
                1 => {
                    let pos = stack.iter().position(|&n| n == next).unwrap_or(0);
                    let mut cycle: Vec<&str> = stack[pos..].to_vec();
                    cycle.push(next);
                    return Err(ManifestError::new(
                        ManifestErrorKind::InvalidAgent,
                        Some(node),
                        Some("mounts"),
                        format!("read-write mount cycle detected: {}", cycle.join(" -> ")),
                    ));
                }
                0 => check_mount_cycle(next, edges, state, stack)?,
                _ => {}
            }
        }
    }
    stack.pop();
    state.insert(node, 2);
    Ok(())
}

fn verify_authored_agent(spec: &AgentSpec) -> Result<(), ManifestError> {
    if hash_bytes(spec.source.as_bytes()) != spec.content_address {
        return Err(ManifestError::new(
            ManifestErrorKind::InvalidIdentity,
            Some(&spec.slug),
            Some("content_address"),
            "agent source content address does not match its exact source",
        ));
    }
    let parsed =
        crate::parse::parse_agent(&spec.slug, spec.source.as_bytes()).map_err(|error| {
            ManifestError::new(
                ManifestErrorKind::InvalidAgent,
                Some(&spec.slug),
                Some("source"),
                error.to_string(),
            )
        })?;
    if &parsed != spec {
        return Err(ManifestError::new(
            ManifestErrorKind::InvalidAgent,
            Some(&spec.slug),
            Some("source"),
            "typed agent declaration does not match its exact source",
        ));
    }
    Ok(())
}

fn invalid_agent(
    spec: &AgentSpec,
    field: Option<&str>,
    detail: impl Into<String>,
) -> ManifestError {
    ManifestError::new(
        ManifestErrorKind::InvalidAgent,
        Some(&spec.slug),
        field,
        detail,
    )
}

fn valid_agent_slug(slug: &str) -> bool {
    if slug.is_empty() {
        return false;
    }
    for byte in slug.bytes() {
        if !byte.is_ascii_lowercase() && !byte.is_ascii_digit() && byte != b'_' && byte != b'-' {
            return false;
        }
    }
    true
}

fn valid_skill_declaration_name(name: &str) -> bool {
    if name.is_empty() {
        return false;
    }
    for byte in name.bytes() {
        if !byte.is_ascii_lowercase() && !byte.is_ascii_digit() && byte != b'-' {
            return false;
        }
    }
    true
}

fn validate_executor_provider(provider: &ExecutorProviderSpec) -> Result<(), ManifestError> {
    let mut contains_whitespace = false;
    for character in provider.id.chars() {
        if character.is_whitespace() {
            contains_whitespace = true;
        }
    }
    if provider.id.is_empty() || contains_whitespace {
        return Err(ManifestError::new(
            ManifestErrorKind::InvalidExecutorProvider,
            Some(&provider.id),
            Some("id"),
            "executor provider id must be non-empty and contain no whitespace",
        ));
    }
    Ok(())
}

fn validate_model_selection(model: &ModelSelectionSpec) -> Result<(), ManifestError> {
    let fields = [
        ("profile", model.profile.as_str()),
        ("model", model.model.as_str()),
        ("url", model.url.as_str()),
        ("api", model.api.as_str()),
    ];
    for (field, value) in fields {
        if value.trim().is_empty() {
            return Err(ManifestError::new(
                ManifestErrorKind::InvalidModel,
                Some(&model.profile),
                Some(field),
                format!("model selection {field} must be non-empty"),
            ));
        }
    }
    if model.api != "chat-completions" && model.api != "codex-responses" {
        return Err(ManifestError::new(
            ManifestErrorKind::InvalidModel,
            Some(&model.profile),
            Some("api"),
            format!("unsupported model API {:?}", model.api),
        ));
    }
    Ok(())
}

fn normalize_agent_skills(
    spec: &mut AgentSpec,
    skill_names: &BTreeSet<String>,
) -> Result<(), ManifestError> {
    if spec.skills_inherit {
        spec.skills = skill_names.iter().cloned().collect();
        spec.skills_inherit = false;
        return Ok(());
    }
    for name in &spec.skills {
        if !skill_names.contains(name) {
            return Err(ManifestError::new(
                ManifestErrorKind::UnknownSkill,
                Some(&spec.slug),
                Some("skills"),
                format!("lists unknown skill {name:?}"),
            ));
        }
    }
    Ok(())
}

fn validate_event_references(
    spec: &AgentSpec,
    events: &EventRegistry,
) -> Result<(), ManifestError> {
    for sub in &spec.subscribes {
        if !events.knows(&sub.event) {
            return Err(ManifestError::new(
                ManifestErrorKind::UnknownEvent,
                Some(&spec.slug),
                Some("subscribes"),
                format!("references unknown event {:?}", sub.event),
            ));
        }
    }
    for event_type in &spec.publishes {
        if !events.knows(event_type) {
            return Err(ManifestError::new(
                ManifestErrorKind::UnknownEvent,
                Some(&spec.slug),
                Some("publishes"),
                format!("references unknown event {event_type:?}"),
            ));
        }
    }
    Ok(())
}
