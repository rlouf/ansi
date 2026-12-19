//! Where a policy engine plugs into mounted MCP tool calls. The runtime
//! knows when a call is about to leave the host and who makes it; what the
//! call is allowed to do is the engine's business. Without this seam the
//! only check after grants would be a hook program started for every call,
//! which cannot keep history, explain a denial, or hear how a call ended.
//!
//! Policies belong to agents, not to plugins: a plugin is a connector any
//! agent may be granted, and what an agent may do with it is said in
//! `agents/`. The runtime holds no policy semantics. It hands the guard the
//! policies that govern a caller when it mounts the caller's tools, asks
//! before each dispatch, and reports every outcome, including the ones it
//! knows nothing about.

use super::{Caller, Outcome, failure};
use serde_json::{Map, Value};
use std::collections::BTreeMap;
use std::fmt;
use std::path::Path;
use std::sync::{Arc, OnceLock};

static CONFIGURED: OnceLock<Arc<dyn CallGuard>> = OnceLock::new();

/// Names the policy engine for every runtime this process starts.
///
/// A binary that links an engine calls this once, at the process boundary,
/// before it starts a runtime. The first caller wins; later calls change
/// nothing. A process that never calls it has no guard, and a caller that
/// a policy governs gets no plugin tools.
///
/// # Errors
///
/// [`GuardAlreadyConfigured`] when a guard was named earlier. That guard
/// stays, and `guard` is dropped. A binary that gets this error should
/// stop: the runtime it would start enforces another engine than the one
/// it chose.
///
/// # Examples
///
/// ```no_run
/// # use ansi_host::services::mcp::CallGuard;
/// # fn engine() -> std::sync::Arc<dyn CallGuard> { unimplemented!() }
/// if let Err(error) = ansi_host::configure_call_guard(engine()) {
///     eprintln!("error: {error}");
///     std::process::exit(1);
/// }
/// ```
pub fn configure_call_guard(guard: Arc<dyn CallGuard>) -> Result<(), GuardAlreadyConfigured> {
    CONFIGURED.set(guard).map_err(|_| GuardAlreadyConfigured)
}

/// A guard was already named for this process, and it stays in place.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct GuardAlreadyConfigured;

impl fmt::Display for GuardAlreadyConfigured {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("a policy guard is already configured for this process")
    }
}

impl std::error::Error for GuardAlreadyConfigured {}

/// The engine named at the process boundary, if any.
pub(crate) fn configured_call_guard() -> Option<Arc<dyn CallGuard>> {
    CONFIGURED.get().cloned()
}

/// The policy engine of one runtime.
///
/// # Examples
///
/// ```
/// use ansi_host::services::mcp::{
///     CallGuard, CallOutcome, CallPolicy, Denial, GuardError, GuardedCall, Permit, PolicySource,
/// };
/// use std::sync::Arc;
///
/// /// Allows reads and nothing else.
/// #[derive(Debug)]
/// struct ReadOnly;
///
/// impl CallGuard for ReadOnly {
///     fn load(&self, _source: &PolicySource<'_>) -> Result<Arc<dyn CallPolicy>, GuardError> {
///         Ok(Arc::new(ReadOnly))
///     }
/// }
///
/// impl CallPolicy for ReadOnly {
///     fn before_call(&self, call: &GuardedCall<'_>) -> Result<Permit, Denial> {
///         if call.tool.starts_with("get_") {
///             Ok(Permit::new(format!("{}.{}", call.plugin, call.tool)))
///         } else {
///             Err(Denial::denied("Only reads are allowed here."))
///         }
///     }
///     fn after_call(&self, _call: &GuardedCall<'_>, _permit: &Permit, _outcome: CallOutcome<'_>) {}
/// }
/// ```
pub trait CallGuard: fmt::Debug + Send + Sync {
    /// Loads the policies that govern one caller, checked against the
    /// tools the caller is about to be given. Called each time a caller's
    /// tools are mounted, so a changed catalogue is seen at the next mount.
    ///
    /// # Errors
    ///
    /// Policies that cannot be loaded leave the caller without plugin
    /// tools. The message is shown to the person and the agent.
    fn load(&self, source: &PolicySource<'_>) -> Result<Arc<dyn CallPolicy>, GuardError>;
}

/// The loaded policies of one caller.
///
/// Both methods run on the runtime's I/O threads between the host's checks
/// and the dispatch. Keep them short and off the network.
pub trait CallPolicy: Send + Sync {
    /// Decides a call after grants, schema checks and the before-call hook,
    /// and before the server sees it. A permitted call is dispatched once,
    /// and [`CallPolicy::after_call`] hears how it ended.
    ///
    /// # Errors
    ///
    /// A [`Denial`] stops the call. The server never sees it.
    fn before_call(&self, call: &GuardedCall<'_>) -> Result<Permit, Denial>;

    /// Reports how a permitted call ended. Called exactly once per permit.
    ///
    /// [`CallOutcome::Unknown`] is reported from a `Drop`: the call was
    /// cancelled or its transport failed, and the report runs
    /// synchronously while the call is being torn down. An implementation
    /// must not block on I/O there and must not panic. A slow step, such
    /// as saving the outcome, would delay the cancellation that caused the
    /// report, and a panic in a drop that runs during another panic aborts
    /// the process. Note in memory that the outcome is unknown, and leave
    /// anything slower to the next [`CallPolicy::before_call`].
    fn after_call(&self, call: &GuardedCall<'_>, permit: &Permit, outcome: CallOutcome<'_>);
}

/// What a guard is given to load a caller's policies.
#[derive(Clone, Copy, Debug)]
pub struct PolicySource<'a> {
    /// The policies a call must pass, outermost first: the project's, then
    /// the agent's own. A call runs only when every layer allows it, so a
    /// layer nearer the agent can restrict further and never widen.
    pub layers: &'a [PolicyLayer<'a>],
    /// Every plugin tool mounted for the caller, as its server lists it now.
    pub tools: &'a [PolicyTool<'a>],
}

/// One policy, as the project revision pinned it. Sandboxed agents cannot
/// write to `agents/`, and an edit there applies only after a reload.
#[derive(Clone, Copy, Debug)]
pub struct PolicyLayer<'a> {
    /// Where the policy was read from, for messages: `agents/policy.rbr`.
    pub name: &'a str,
    /// The file the policy starts from, a key of `files`.
    pub entry: &'a str,
    /// The policy's files by their path from its directory.
    pub files: &'a BTreeMap<String, String>,
}

/// One tool a policy may govern.
#[derive(Clone, Copy, Debug)]
pub struct PolicyTool<'a> {
    /// The plugin that serves the tool, the `<plugin>` of
    /// `/tools/<plugin>/<tool>`.
    pub plugin: &'a str,
    /// The MCP tool name.
    pub name: &'a str,
    /// The server's description, when it gives one.
    pub description: Option<&'a str>,
    /// The JSON Schema of the tool's arguments.
    pub input_schema: &'a Map<String, Value>,
}

/// One mounted tool call as its policies see it.
#[derive(Clone, Copy, Debug)]
pub struct GuardedCall<'a> {
    /// The plugin that serves the tool.
    pub plugin: &'a str,
    /// The MCP tool name.
    pub tool: &'a str,
    /// The arguments that will be sent, without the reserved `_meta`.
    pub arguments: &'a Value,
    /// Who calls, as the host established it. The model cannot set it.
    /// Absent for a call made outside any session.
    pub caller: Option<&'a Caller>,
    /// The database the caller's session is journaled in. Session names are
    /// unique within one database and not across two, so a guard that keeps
    /// state on disk keeps it per database. Absent with `caller`.
    pub store: Option<&'a Path>,
}

/// Names one permitted call, so its outcome finds its decision. The
/// identifier is the policy's own and never leaves the host.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Permit {
    id: String,
    record: Option<Value>,
}

impl Permit {
    /// Wraps the policy's identifier for the call.
    pub fn new(id: impl Into<String>) -> Self {
        Self {
            id: id.into(),
            record: None,
        }
    }

    /// Adds what the journal should say about this decision, such as the
    /// policy's digest and the rule that allowed the call. The record is
    /// public: keep the policy's private state out of it.
    #[must_use]
    pub fn with_record(mut self, record: Value) -> Self {
        self.record = Some(record);
        self
    }

    /// The identifier the policy chose.
    #[must_use]
    pub fn id(&self) -> &str {
        &self.id
    }

    /// What the journal says about the decision, if anything.
    #[must_use]
    pub fn record(&self) -> Option<&Value> {
        self.record.as_ref()
    }
}

/// How a permitted call ended.
#[derive(Clone, Copy, Debug)]
pub enum CallOutcome<'a> {
    /// The server returned this result.
    Returned(&'a Value),
    /// The server returned this result and marked it as a tool error.
    ToolError(&'a Value),
    /// Nothing is known: the transport failed, the call was cancelled, or
    /// the runtime stopped waiting. The remote action may have happened.
    Unknown,
}

/// Why a policy stopped a call. The agent sees the code and the message.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Denial {
    /// What kind of stop this is.
    pub code: DenialCode,
    /// What the agent should know or do next.
    pub message: String,
    /// What the journal should say about this decision, as for a
    /// [`Permit`]. The agent does not see it.
    pub record: Option<Value>,
}

impl Denial {
    fn new(code: DenialCode, message: impl Into<String>) -> Self {
        Self {
            code,
            message: message.into(),
            record: None,
        }
    }

    /// The policy forbids the call.
    pub fn denied(message: impl Into<String>) -> Self {
        Self::new(DenialCode::Denied, message)
    }

    /// The policy allows the call only after a person approves it.
    pub fn approval_required(message: impl Into<String>) -> Self {
        Self::new(DenialCode::ApprovalRequired, message)
    }

    /// The policy could not decide, so the call does not run.
    pub fn unavailable(message: impl Into<String>) -> Self {
        Self::new(DenialCode::Unavailable, message)
    }

    /// Adds what the journal should say about this decision.
    #[must_use]
    pub fn with_record(mut self, record: Value) -> Self {
        self.record = Some(record);
        self
    }

    pub(super) fn into_outcome(self) -> Outcome {
        Outcome::Failed(failure(self.code.name(), &self.message))
    }
}

/// The kinds of stop a policy can report.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DenialCode {
    /// The policy forbids the call.
    Denied,
    /// A person must approve the call first.
    ApprovalRequired,
    /// The policy could not decide.
    Unavailable,
}

impl DenialCode {
    /// The stable name in a failed call's `error.code`.
    ///
    /// # Examples
    ///
    /// ```
    /// use ansi_host::services::mcp::DenialCode;
    /// assert_eq!(DenialCode::Denied.name(), "policy_denied");
    /// ```
    #[must_use]
    pub fn name(self) -> &'static str {
        match self {
            DenialCode::Denied => "policy_denied",
            DenialCode::ApprovalRequired => "approval_required",
            DenialCode::Unavailable => "policy_unavailable",
        }
    }
}

/// Why a policy could not be loaded.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct GuardError {
    message: String,
}

impl GuardError {
    /// Describes the failure for the person who installed the policy.
    pub fn new(message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
        }
    }
}

impl fmt::Display for GuardError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(&self.message)
    }
}

impl std::error::Error for GuardError {}

/// A permitted call whose policy has not heard its outcome. Dropping it,
/// as a cancelled or failed dispatch does, reports that nothing is known,
/// so no path out of a call leaves the policy waiting. That report runs
/// inside the drop, which is why [`CallPolicy::after_call`] must be quick
/// and must not panic for [`CallOutcome::Unknown`].
pub(super) struct Permitted<'a> {
    policy: &'a dyn CallPolicy,
    call: GuardedCall<'a>,
    permit: Option<Permit>,
}

impl<'a> Permitted<'a> {
    /// Asks the policy.
    pub(super) fn ask(policy: &'a dyn CallPolicy, call: GuardedCall<'a>) -> Result<Self, Denial> {
        policy.before_call(&call).map(|permit| Self {
            policy,
            call,
            permit: Some(permit),
        })
    }

    /// What the journal says about the decision, if anything.
    pub(super) fn record(&self) -> Option<&Value> {
        self.permit.as_ref().and_then(Permit::record)
    }

    /// Tells the policy how the call ended.
    pub(super) fn report(mut self, outcome: CallOutcome<'_>) {
        if let Some(permit) = self.permit.take() {
            self.policy.after_call(&self.call, &permit, outcome);
        }
    }
}

impl Drop for Permitted<'_> {
    fn drop(&mut self) {
        if let Some(permit) = self.permit.take() {
            self.policy
                .after_call(&self.call, &permit, CallOutcome::Unknown);
        }
    }
}
