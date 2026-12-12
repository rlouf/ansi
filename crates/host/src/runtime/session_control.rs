//! Handles child lifecycle operations within the runtime actor.

use super::{
    ActorState, BTreeMap, BTreeSet, Dispatch, DraftEvent, Event, EventFilter, InvocationContext,
    Map, Path, RuntimeError, Value, current_time_ms, format_timestamp, next_event_id, next_uuid,
    runtime_identity,
};

use crate::session_request::{Admission, Message, SessionEnvelope, SessionRequest};

mod reply;
use ansi_session::delegation::session_summary;
use reply::Queued;
pub(super) use reply::{Rejection, Reply};
mod admit;
use admit::{AdmissionOrigin, admit_child, tree_outstanding};
mod cancel;
use cancel::{CancellationPlan, cancel, cancel_child_turns};
mod facts;
use facts::{bind_shell, fork_session, name_session, record_shell_command};
mod recover;
pub(super) use recover::{recover_interrupted_children, recover_open_calls};
mod results;
mod send;
use results::completed_parent_brief;
pub(super) use results::{append_child_fact, record_child_results};

mod tree;
use tree::Tree;
mod policy;
use ansi_dispatch::SessionId;
use policy::{Caller, Scope};

#[derive(Clone, Copy)]
pub(crate) enum Selector<'a> {
    Existing(&'a str),
    Named(&'a str),
}

impl<'a> Selector<'a> {
    fn text(self) -> &'a str {
        match self {
            Self::Existing(text) | Self::Named(text) => text,
        }
    }

    /// Publishing and cancellation accept names. Status and follow-ups
    /// retain the narrower ID and prefix lookup.
    pub(crate) fn select(
        self,
        dispatch: &Dispatch,
    ) -> Result<crate::Selection, ansi_dispatch::DispatchError> {
        let mut ids = BTreeSet::new();
        for session in dispatch.list_sessions()? {
            ids.insert(session.session_id().as_str().to_owned());
        }
        let mut names = BTreeMap::new();
        if matches!(self, Self::Named(_)) {
            let projection = crate::Projection::new(dispatch);
            names = projection.session_names()?;
            for id in projection.first_turns()?.keys() {
                ids.insert(id.clone());
            }
        }
        let candidates = ids
            .iter()
            .map(|id| (id.as_str(), names.get(id).map(String::as_str)));
        Ok(crate::select_session(candidates, self.text()))
    }

    fn resolve(self, dispatch: &Dispatch) -> Result<SessionId, RuntimeError> {
        match self.select(dispatch)? {
            crate::Selection::Unique(id) => Ok(id.parse()?),
            crate::Selection::Ambiguous => Err(Rejection::Ambiguous(self.text().to_owned()).into()),
            crate::Selection::None => Err(Rejection::Unknown(self.text().to_owned()).into()),
        }
    }
}

/// Answers a read-only request from the journal.
///
/// The actor and the server's reader pool both call this, so a read sees
/// the same thing whichever path it took.
pub(super) fn session_read(
    dispatch: &Dispatch,
    children: &[crate::runtime_services::Delegation],
    request: &SessionRequest,
) -> Result<Reply, RuntimeError> {
    match request {
        SessionRequest::List => {
            let mut result = Vec::new();
            for session in dispatch.list_sessions()? {
                let id = session.session_id().as_str();
                result.push(session_summary(
                    dispatch,
                    id,
                    children.iter().find(|child| child.session_id == id),
                )?);
            }
            Ok(Reply::List { sessions: result })
        }
        SessionRequest::Show { id } => {
            let resolved = Selector::Existing(id).resolve(dispatch)?;
            let id = resolved.as_str();
            let delegation = children.iter().find(|child| child.session_id == id);
            Reply::status(dispatch, id, delegation)
        }
        _write => Err(RuntimeError::new("this session action changes state")),
    }
}

pub(super) fn session_control(
    dispatch: &mut Dispatch,
    state: &mut ActorState,
    envelope: SessionEnvelope,
) -> Result<Reply, RuntimeError> {
    let children = state.children(dispatch)?;
    if envelope.request.is_read() {
        return session_read(dispatch, &children, &envelope.request);
    }
    let caller = Caller::writer(
        envelope.origin.as_deref(),
        envelope.caller_session.as_deref(),
    )?;
    let is_guest = matches!(caller, Caller::Guest(_));
    let request = envelope.request;
    match request {
        SessionRequest::Admit(admission) => {
            if state.stopping.is_some() {
                return Err(Rejection::Stopping.into());
            }
            let origin = caller.admission(&admission.parent)?;
            admit_child(dispatch, state, &admission, origin, &children)
        }
        SessionRequest::Cancel {
            id,
            run,
            reason,
            cascade,
        } => {
            let resolved = Selector::Named(&id).resolve(dispatch)?;
            let id = resolved.as_str();
            let delegation = children.iter().find(|child| child.session_id == id);
            caller.cancel(&resolved, delegation.map(|d| d.parent_session.as_str()))?;
            let scope = Scope::from_wire(run.as_deref(), cascade)?;
            cancel(
                dispatch,
                state,
                &children,
                &resolved,
                scope,
                reason.as_deref(),
            )?;
            Reply::status(dispatch, id, delegation)
        }
        request @ (SessionRequest::Show { .. } | SessionRequest::List) => {
            session_read(dispatch, &children, &request)
        }
        SessionRequest::Name { .. }
        | SessionRequest::Fork { .. }
        | SessionRequest::Bind { .. }
        | SessionRequest::Command { .. }
            if is_guest =>
        {
            Err(Rejection::Forbidden(
                "a fact about a session is stated by its frontend, not by an agent",
            )
            .into())
        }
        SessionRequest::Name { id, name } => name_session(dispatch, &id, name.as_deref()),
        SessionRequest::Fork { id, turn } => fork_session(dispatch, &id, turn),
        SessionRequest::Bind { id, workspace } => bind_shell(dispatch, &id, &workspace),
        SessionRequest::Command { id, record } => record_shell_command(dispatch, &id, &record),
        SessionRequest::Send(message) => send::submit(dispatch, state, &caller, message, &children),
    }
}

/// Inputs are data, never execution context. The first direct invocation
/// must satisfy its pinned declaration; text-only follow-ups remain valid.
fn validate_turn_input(
    agent: &ansi_manifest::AgentSpec,
    input: Option<&Map<String, Value>>,
    first: bool,
) -> Result<(), RuntimeError> {
    let Some(contract) = &agent.input else {
        return Ok(());
    };
    if !first && input.is_none() {
        return Ok(());
    }
    let validator = jsonschema::options()
        .with_draft(jsonschema::Draft::Draft202012)
        .build(&Value::Object(contract.schema.clone()))
        .map_err(|error| RuntimeError::new(format!("invalid agent input schema: {error}")))?;
    let value = Value::Object(input.cloned().unwrap_or_default());
    validator
        .validate(&value)
        .map_err(|error| RuntimeError::new(format!("invalid agent input: {error}")))
}
