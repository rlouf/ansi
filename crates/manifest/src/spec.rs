//! Defines authored agent declaration values.

use std::collections::BTreeMap;
use std::fmt;
use std::path::PathBuf;
use std::str::FromStr;

use ansi_substrate::Hash;
use serde::de::Error as _;
use serde::{Deserialize, Deserializer, Serialize};
use serde_json::{Map, Value};

pub use crate::connector::{ConnectorOperation, ConnectorSpec, parse_connector};
use crate::error::{ManifestError, ManifestErrorKind};
pub use crate::event::{EventRegistry, scheduled_event_type};
pub use crate::manifest::{
    EXECUTION_MANIFEST_SCHEMA, EXECUTION_MANIFEST_VERSION, ExecutionManifest, ExecutionManifestId,
    PROJECT_MANIFEST_SCHEMA, PROJECT_MANIFEST_VERSION, ProjectManifest, ProjectRevisionId,
    execution_manifest, project_manifest, restore_execution_manifest, restore_project_manifest,
    verify_execution_manifest, verify_project_manifest,
};
pub use crate::project::{
    AgentProject, AgentProjectInput, AgentValidationContext, compile_project, validate_agent,
};

/// Identifies the exact implementation behind one host-supplied declaration.
///
/// The host decides which bytes define an implementation and supplies their
/// plain content address. Authoring records the value without inspecting a
/// process, package, or filesystem path.
///
/// # Examples
///
/// ```
/// let fingerprint = ansi_manifest::ImplementationFingerprint::new(
///     ansi_substrate::hash_bytes(b"implementation"),
/// );
/// assert_eq!(fingerprint.as_hash(), ansi_substrate::hash_bytes(b"implementation"));
/// ```
#[derive(Clone, Debug, Deserialize, PartialEq, Eq, PartialOrd, Ord, Serialize)]
#[serde(transparent)]
pub struct ImplementationFingerprint(Hash);

impl ImplementationFingerprint {
    /// Creates a fingerprint from a plain content address.
    ///
    /// # Examples
    ///
    /// ```
    /// let hash = ansi_substrate::hash_bytes(b"implementation");
    /// let fingerprint = ansi_manifest::ImplementationFingerprint::new(hash);
    /// assert_eq!(fingerprint.as_hash(), hash);
    /// ```
    pub fn new(hash: Hash) -> Self {
        ImplementationFingerprint(hash)
    }

    /// Returns the plain implementation content address.
    ///
    /// # Examples
    ///
    /// ```
    /// let hash = ansi_substrate::hash_bytes(b"implementation");
    /// let fingerprint = ansi_manifest::ImplementationFingerprint::new(hash);
    /// assert_eq!(fingerprint.as_hash(), hash);
    /// ```
    pub fn as_hash(&self) -> Hash {
        self.0
    }
}

/// Names how an effect may be retried after an interrupted call.
///
/// # Examples
///
/// ```
/// let semantics = ansi_manifest::DeliverySemantics::IdempotentWithKey;
/// assert_eq!(
///     serde_json::to_value(semantics).unwrap(),
///     serde_json::json!("idempotent_with_key")
/// );
/// ```
#[derive(Clone, Copy, Debug, Deserialize, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum DeliverySemantics {
    /// Requires a retry-stable key at the capability boundary.
    IdempotentWithKey,
    /// Delegates deduplication to the external connector.
    ConnectorDeduplicated,
    /// Allows another attempt with the same stable effect identity.
    AtLeastOnce,
    /// Treats an interrupted operation as ambiguous.
    UnsafeToRetry,
}

/// Declares one schedule attached to an agent.
///
/// # Examples
///
/// ```
/// let schedule = ansi_manifest::ScheduleEntry {
///     cron: "0 18 * * 0".to_owned(),
///     timezone: Some("Europe/Paris".to_owned()),
///     catchup: Some("latest".to_owned()),
/// };
/// assert_eq!(schedule.timezone.as_deref(), Some("Europe/Paris"));
/// ```
#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct ScheduleEntry {
    /// Carries the cron expression.
    pub cron: String,
    /// Names the schedule timezone when one is authored.
    pub timezone: Option<String>,
    /// Names the requested catch-up rule.
    pub catchup: Option<String>,
}

/// Bounds the delegated job tree rooted at one agent.
///
/// Each limit is a positive integer; an absent limit leaves the host default.
///
/// # Examples
///
/// ```
/// let jobs = ansi_manifest::JobsSpec {
///     max_depth: Some(2),
///     max_outstanding: None,
///     max_executing: Some(1),
/// };
/// assert_eq!(jobs.max_depth, Some(2));
/// ```
#[derive(Clone, Copy, Debug, Deserialize, PartialEq, Eq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct JobsSpec {
    /// Bounds how deep delegated jobs may nest.
    pub max_depth: Option<u64>,
    /// Bounds queued, waiting, and executing jobs together.
    pub max_outstanding: Option<u64>,
    /// Bounds concurrently executing jobs.
    pub max_executing: Option<u64>,
}

/// Declares the repository-relative path scope an isolated agent may modify.
///
/// This is strictly a path-scope constraint; how accepted changes land in Git
/// is governed separately by [`LandingPolicySpec`].
///
/// # Examples
///
/// ```
/// let spec = ansi_manifest::parse_agent(
///     "docs",
///     b"---\nwrites: docs/*.md\n---\nUpdate docs.\n",
/// )?;
/// assert_eq!(
///     spec.writes,
///     Some(ansi_manifest::WritesSpec::Paths(vec!["docs/*.md".to_owned()]))
/// );
/// # Ok::<(), ansi_manifest::AgentSpecError>(())
/// ```
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum WritesSpec {
    /// Forbids all workspace modifications (`writes: none`).
    None,
    /// Permits modifications only to paths matching these repository-relative globs.
    Paths(Vec<String>),
}

/// Declares an optional per-agent override for how an isolated worktree lands.
///
/// When omitted, the project's workspace landing policy applies.
///
/// # Examples
///
/// ```
/// let spec = ansi_manifest::parse_agent(
///     "reports",
///     b"---\nwrites: reports/*.md\nlanding:\n  mode: branch\n  branch: reports/weekly\n---\nWrite report.\n",
/// )?;
/// assert_eq!(
///     spec.landing,
///     Some(ansi_manifest::LandingPolicySpec::Branch {
///         branch: "reports/weekly".to_owned(),
///         commit_message: None,
///         push: false,
///     })
/// );
/// # Ok::<(), ansi_manifest::AgentSpecError>(())
/// ```
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(tag = "mode", rename_all = "snake_case")]
pub enum LandingPolicySpec {
    /// Keep the isolated stage/worktree for human review or a downstream agent.
    Worktree,
    /// Land directly into the live workspace via `stagefs` three-way merge
    /// (works on both Git and non-Git workspaces).
    Apply,
    /// Squash and cherry-pick onto the target branch (optionally pushing).
    Commit {
        /// Overrides the project's default target branch when present.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        target_branch: Option<String>,
        /// Optional commit message template.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        commit_message: Option<String>,
        /// Whether to push the target branch to `origin` after cherry-picking.
        #[serde(default)]
        push: bool,
    },
    /// Squash and publish to a named branch (optionally pushing).
    Branch {
        /// Named branch to create or update.
        branch: String,
        /// Optional commit message template.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        commit_message: Option<String>,
        /// Whether to push `branch` to `origin`.
        #[serde(default)]
        push: bool,
    },
}

/// Selects a model profile and optional sampling/reasoning parameters for an
/// authored agent.
///
/// Serializes as a plain profile string when only `profile` is set, preserving
/// compatibility with shorthand `model: <profile>` declarations and existing
/// conformance vectors, and as an object whenever additional fields are set.
///
/// # Examples
///
/// ```
/// let model = ansi_manifest::ModelSpec::new("fast-local");
/// assert_eq!(model.profile(), Some("fast-local"));
/// ```
#[derive(Clone, Debug, Default, PartialEq)]
pub struct ModelSpec {
    /// Names the configured model profile when specified.
    pub profile: Option<String>,
    /// Sampling temperature override (0.0..=2.0).
    pub temperature: Option<f64>,
    /// Reasoning/thinking budget override (e.g. `none`, `low`, `medium`, `high`).
    pub thinking: Option<String>,
    /// Maximum output tokens per model call.
    pub max_tokens: Option<u64>,
}

impl ModelSpec {
    /// Creates a named model profile reference with default tuning options.
    pub fn new(profile: impl Into<String>) -> Self {
        Self {
            profile: Some(profile.into()),
            temperature: None,
            thinking: None,
            max_tokens: None,
        }
    }

    /// Returns the authored profile name when set.
    pub fn profile(&self) -> Option<&str> {
        self.profile.as_deref()
    }

    /// Returns whether every model field is absent.
    pub fn is_empty(&self) -> bool {
        self.profile.is_none()
            && self.temperature.is_none()
            && self.thinking.is_none()
            && self.max_tokens.is_none()
    }

    /// Returns a copy with `profile` replaced while preserving other tuning options.
    pub fn with_profile(&self, profile: impl Into<String>) -> Self {
        Self {
            profile: Some(profile.into()),
            temperature: self.temperature,
            thinking: self.thinking.clone(),
            max_tokens: self.max_tokens,
        }
    }
}

#[derive(Serialize)]
struct ModelSpecObject {
    #[serde(skip_serializing_if = "Option::is_none")]
    profile: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    temperature: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    thinking: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    max_tokens: Option<u64>,
}

impl Serialize for ModelSpec {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        if let Some(profile) = &self.profile
            && self.temperature.is_none()
            && self.thinking.is_none()
            && self.max_tokens.is_none()
        {
            return serializer.serialize_str(profile);
        }
        ModelSpecObject {
            profile: self.profile.clone(),
            temperature: self.temperature,
            thinking: self.thinking.clone(),
            max_tokens: self.max_tokens,
        }
        .serialize(serializer)
    }
}

impl<'de> Deserialize<'de> for ModelSpec {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct ModelSpecVisitor;

        impl<'de> serde::de::Visitor<'de> for ModelSpecVisitor {
            type Value = ModelSpec;

            fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
                formatter.write_str("a model profile name string or model configuration object")
            }

            fn visit_str<E: serde::de::Error>(self, value: &str) -> Result<Self::Value, E> {
                Ok(ModelSpec::new(value))
            }

            fn visit_string<E: serde::de::Error>(self, value: String) -> Result<Self::Value, E> {
                Ok(ModelSpec::new(value))
            }

            fn visit_map<A: serde::de::MapAccess<'de>>(
                self,
                mut map: A,
            ) -> Result<Self::Value, A::Error> {
                let mut profile = None;
                let mut temperature = None;
                let mut thinking = None;
                let mut max_tokens = None;
                while let Some(key) = map.next_key::<String>()? {
                    match key.as_str() {
                        "profile" => {
                            if profile.is_some() {
                                return Err(A::Error::duplicate_field("profile"));
                            }
                            profile = map.next_value()?;
                        }
                        "temperature" => {
                            if temperature.is_some() {
                                return Err(A::Error::duplicate_field("temperature"));
                            }
                            temperature = map.next_value()?;
                        }
                        "thinking" => {
                            if thinking.is_some() {
                                return Err(A::Error::duplicate_field("thinking"));
                            }
                            thinking = map.next_value()?;
                        }
                        "max_tokens" => {
                            if max_tokens.is_some() {
                                return Err(A::Error::duplicate_field("max_tokens"));
                            }
                            max_tokens = map.next_value()?;
                        }
                        other => {
                            return Err(A::Error::unknown_field(
                                other,
                                &["profile", "temperature", "thinking", "max_tokens"],
                            ));
                        }
                    }
                }
                Ok(ModelSpec {
                    profile,
                    temperature,
                    thinking,
                    max_tokens,
                })
            }
        }

        deserializer.deserialize_any(ModelSpecVisitor)
    }
}

/// Selects how oversized Bash command output is truncated before entering context.
#[derive(Clone, Copy, Debug, Default, Deserialize, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum BashTruncationSpec {
    /// Preserves equal head and tail portions (the default).
    #[default]
    HeadTail,
    /// Preserves the leading characters.
    Head,
    /// Preserves the trailing characters.
    Tail,
}

/// Configures how much of each Bash command's stdout/stderr enters context.
#[derive(Clone, Copy, Debug, Deserialize, PartialEq, Eq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct BashOutputSpec {
    /// Truncation policy applied when output exceeds `max_chars`.
    #[serde(default)]
    pub truncation: BashTruncationSpec,
    /// Maximum characters retained per stream (stdout / stderr).
    pub max_chars: usize,
}

/// Configures prompt context windowing, compaction, and Bash output capture.
#[derive(Clone, Debug, Default, Deserialize, PartialEq, Eq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct ContextSpec {
    /// Maximum historical timeline items retained in prompt construction.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub keep_turns: Option<usize>,
    /// Replaces historical tool outputs larger than this character count with stubs.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub trim_large_outputs: Option<usize>,
    /// Drops the oldest historical exchanges until approximate tokens fit this budget.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub drop_oldest_tokens: Option<usize>,
    /// Overrides per-stream Bash output capture limits.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub bash_output: Option<BashOutputSpec>,
}

/// Configures per-turn execution limits for an authored agent.
#[derive(Clone, Debug, Default, Deserialize, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct LimitsSpec {
    /// Bounds model calls per invocation (aliases top-level `max_model_calls`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub steps: Option<u64>,
    /// Default Bash command timeout in seconds (1.0..=600.0).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub command_timeout_seconds: Option<f64>,
    /// Maximum pre-finish hook rejections allowed per turn.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub hook_retries: Option<u64>,
}

/// Overrides the retry policy for one agent.
///
/// # Examples
///
/// ```
/// let retry = ansi_manifest::RetrySpec {
///     max_attempts: Some(3),
///     backoff_seconds: Some(1.5),
/// };
/// assert_eq!(retry.max_attempts, Some(3));
/// ```
#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct RetrySpec {
    /// Bounds the total number of attempts when present.
    pub max_attempts: Option<u64>,
    /// Carries the delay before another attempt when present.
    pub backoff_seconds: Option<f64>,
}

/// Selects a tool executor profile and its legacy JSON configuration.
///
/// # Examples
///
/// ```
/// let executor = ansi_manifest::ExecutorSpec::default();
/// assert_eq!(executor.provider, "local");
/// assert!(executor.config.is_empty());
/// ```
#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct ExecutorSpec {
    /// Names the selected executor profile.
    ///
    /// This field retains its historical name during the profile migration.
    pub provider: String,
    /// Carries legacy provider-specific JSON configuration.
    pub config: Map<String, Value>,
}

impl Default for ExecutorSpec {
    fn default() -> Self {
        ExecutorSpec {
            provider: "local".to_owned(),
            config: Map::new(),
        }
    }
}

/// Declares how an external event enters an agent.
///
/// Adapter ownership is inferred from the event type; bindings carry only
/// optional filter values and an optional idempotency key template.
///
/// # Examples
///
/// ```
/// let binding = ansi_manifest::IngressBinding {
///     event: "message.received".to_owned(),
///     filter: serde_json::Map::new(),
///     idempotency_key: Some("message:{id}".to_owned()),
/// };
/// assert_eq!(binding.event, "message.received");
/// ```
#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct IngressBinding {
    /// Names the accepted event.
    pub event: String,
    /// Carries adapter-specific filter values.
    pub filter: Map<String, Value>,
    /// Defines the stable external idempotency identity.
    pub idempotency_key: Option<String>,
}

/// Declares how an agent publishes an external event.
///
/// Adapter ownership is inferred from the event type; bindings carry only
/// optional delivery options and an optional idempotency key template.
///
/// # Examples
///
/// ```
/// let binding = ansi_manifest::EgressBinding {
///     event: "message.send".to_owned(),
///     options: serde_json::Map::new(),
///     idempotency_key: None,
/// };
/// assert_eq!(binding.event, "message.send");
/// ```
#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct EgressBinding {
    /// Names the published event.
    pub event: String,
    /// Carries adapter-specific delivery options.
    pub options: Map<String, Value>,
    /// Defines a caller-authored idempotency identity when present.
    pub idempotency_key: Option<String>,
}

/// Holds one validated authored agent declaration.
///
/// The content address identifies the exact source bytes independently of
/// where they were loaded.
///
/// # Examples
///
/// ```
/// let spec = ansi_manifest::parse_agent(
///     "worker",
///     b"---\ndescription: Does work.\n---\nWork.\n",
/// )?;
/// assert_eq!(spec.slug, "worker");
/// assert_eq!(spec.name, "worker");
/// # Ok::<(), ansi_manifest::AgentSpecError>(())
/// ```
#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct AgentSpec {
    /// Carries the validated lowercase agent identifier.
    pub slug: String,
    /// Carries the authored display name, defaulting to `slug`.
    pub name: String,
    /// Carries the authored summary (empty when omitted).
    pub description: String,
    /// Preserves the Markdown body after frontmatter.
    pub instructions: String,
    /// Preserves the exact validated UTF-8 source for identity verification.
    pub source: String,
    /// Identifies the exact source bytes with plain BLAKE3.
    pub content_address: Hash,
    /// Controls whether the agent may receive events.
    pub enabled: bool,
    /// Carries `shared`, `per-event`, or an authored session template.
    pub session: String,
    /// Selects a concrete model endpoint when authored.
    pub model: Option<ModelSpec>,
    /// Selects the tool executor.
    pub executor: ExecutorSpec,
    /// Lists event types the agent accepts.
    pub accepts: Vec<String>,
    /// Lists event types the agent may publish.
    pub publishes: Vec<String>,
    /// Lists explicitly selected skills.
    pub skills: Vec<String>,
    /// Records whether skills were omitted and should be inherited.
    pub skills_inherit: bool,
    /// Carries structural schedules.
    pub schedules: Vec<ScheduleEntry>,
    /// Overrides retry policy when authored.
    pub retry: Option<RetrySpec>,
    /// Carries the authored base directory.
    pub base_dir: Option<PathBuf>,
    /// Carries typed ingress bindings parsed from `accepts`.
    pub ingress: Vec<IngressBinding>,
    /// Carries typed egress bindings parsed from `publishes`.
    pub egress: Vec<EgressBinding>,
    /// Lists runtime lock identities required by one invocation.
    #[serde(default)]
    pub locks: Vec<String>,
    /// Grants external-service plugins by name, each with the classes the
    /// agent may run: `read`, `write`. Absent means no plugin at all.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub plugins: BTreeMap<String, Vec<String>>,
    /// Bounds the delegated job tree rooted at this agent when authored.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub jobs: Option<JobsSpec>,
    /// Bounds model calls per invocation when authored.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_model_calls: Option<u64>,
    /// Restricts which workspace paths an isolated agent may modify when authored.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub writes: Option<WritesSpec>,
    /// Overrides the project's workspace landing policy when authored.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub landing: Option<LandingPolicySpec>,
    /// Inherits configuration and instructions from another agent slug when authored.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub extends: Option<String>,
    /// Configures prompt context windowing, compaction, and Bash output capture.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub context: Option<ContextSpec>,
    /// Configures per-turn step, timeout, and hook-retry limits.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub limits: Option<LimitsSpec>,
    /// Preserves non-core frontmatter for later validation.
    pub extensions: Map<String, Value>,
}

impl AgentSpec {
    /// Returns the authored step budget from `limits.steps` or legacy `max_model_calls`.
    pub fn effective_max_model_calls(&self) -> Option<u64> {
        self.limits
            .as_ref()
            .and_then(|limits| limits.steps)
            .or(self.max_model_calls)
    }
}

/// Identifies one canonical capability declaration.
///
/// The identity can be unqualified or use a package namespace. It carries no
/// executable callback or language-specific import.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize)]
#[serde(transparent)]
pub struct CapabilityId(String);

impl CapabilityId {
    /// Returns the canonical provider-qualified identity.
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl fmt::Display for CapabilityId {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.0.fmt(formatter)
    }
}

impl FromStr for CapabilityId {
    type Err = ManifestError;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        if !valid_capability_id(value) {
            return Err(ManifestError::new(
                ManifestErrorKind::InvalidCapability,
                Some(value),
                Some("id"),
                "capability id must use lower-case names separated by dots",
            ));
        }
        Ok(CapabilityId(value.to_owned()))
    }
}

fn valid_capability_id(value: &str) -> bool {
    !value.is_empty()
        && value.split('.').all(|segment| {
            let mut bytes = segment.bytes();
            matches!(bytes.next(), Some(byte) if byte.is_ascii_lowercase())
                && bytes
                    .all(|byte| byte.is_ascii_lowercase() || byte.is_ascii_digit() || byte == b'_')
        })
}

impl<'de> Deserialize<'de> for CapabilityId {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let value = String::deserialize(deserializer)?;
        value
            .parse::<CapabilityId>()
            .map_err(|error| D::Error::custom(error.to_string()))
    }
}

/// Declares one host-supplied capability without an executable callback.
#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct CapabilitySpec {
    /// Carries the canonical provider-qualified identity.
    pub id: CapabilityId,
    /// Carries the model-facing name used by authored tool selections.
    pub name: String,
    /// Explains the operation to a model.
    pub description: String,
    /// Validates canonical JSON arguments.
    pub input_schema: Map<String, Value>,
    /// States the retry contract for an effectful operation.
    pub delivery_semantics: Option<DeliverySemantics>,
    /// Restricts an authored capability to one agent when present.
    pub owner: Option<String>,
    /// Identifies the implementation supplied by the host.
    pub implementation: ImplementationFingerprint,
}

/// Declares one host-supplied executor provider.
#[derive(Clone, Debug, Deserialize, PartialEq, Eq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct ExecutorProviderSpec {
    /// Names the provider selected from agent frontmatter.
    pub id: String,
    /// Identifies the provider implementation supplied by the host.
    pub implementation: ImplementationFingerprint,
}

/// Declares one host-resolved model selection.
#[derive(Clone, Debug, Deserialize, PartialEq, Eq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct ModelSelectionSpec {
    /// Names the configuration profile.
    pub profile: String,
    /// Names the provider model.
    pub model: String,
    /// Carries the provider endpoint.
    pub url: String,
    /// Carries an optional reasoning selection.
    pub thinking: Option<String>,
    /// Selects the provider protocol.
    pub api: String,
    /// Identifies the model adapter implementation.
    pub implementation: ImplementationFingerprint,
}

/// Returns whether an enabled agent accepts an exact event type.
///
/// # Examples
///
/// ```
/// let spec = ansi_manifest::parse_agent(
///     "worker",
///     b"---\naccepts: work.requested\n---\n",
/// )?;
/// assert!(ansi_manifest::agent_accepts_event(&spec, "work.requested"));
/// # Ok::<(), ansi_manifest::AgentSpecError>(())
/// ```
pub fn agent_accepts_event(spec: &AgentSpec, event_type: &str) -> bool {
    if !spec.enabled {
        return false;
    }
    for accepted in &spec.accepts {
        if accepted == event_type {
            return true;
        }
    }
    false
}
