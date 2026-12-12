//! Check caller authority against the resolved target, never a prefix.
//! Socket callers cannot supply origin fields. The namespace supplies them
//! from its connection before sending an envelope.
use super::{AdmissionOrigin, Rejection, RuntimeError};
use ansi_dispatch::{RunId, SessionId};

pub(super) enum Caller {
    Frontend,
    Namespace,
    Guest(SessionId),
}

impl Caller {
    pub(super) fn writer(origin: Option<&str>, caller: Option<&str>) -> Result<Self, RuntimeError> {
        match (origin, caller) {
            (None, None) => Ok(Self::Frontend),
            (Some("namespace"), None) => Ok(Self::Namespace),
            (Some("guest"), Some(id)) => Ok(Self::Guest(id.parse()?)),
            _ => Err(Rejection::Forbidden("invalid session caller").into()),
        }
    }

    pub(super) fn admission(&self, parent: &str) -> Result<AdmissionOrigin, RuntimeError> {
        match self {
            Self::Frontend => Ok(AdmissionOrigin::Shell),
            Self::Guest(id) if id.as_str() != parent => Err(Rejection::Forbidden(
                "an agent can spawn children only under its own session",
            )
            .into()),
            _ => Ok(AdmissionOrigin::Namespace),
        }
    }

    pub(super) fn cancel(
        &self,
        target: &SessionId,
        parent: Option<&str>,
    ) -> Result<(), RuntimeError> {
        if let Self::Guest(id) = self
            && id != target
            && Some(id.as_str()) != parent
        {
            return Err(Rejection::Forbidden(
                "an agent can cancel only itself or its direct children",
            )
            .into());
        }
        Ok(())
    }

    pub(super) fn send(&self, parent: Option<&str>) -> Result<(), RuntimeError> {
        if let Self::Guest(id) = self
            && Some(id.as_str()) != parent
        {
            return Err(Rejection::Forbidden(
                "an agent can send follow-ups only to its direct children",
            )
            .into());
        }
        Ok(())
    }
}

pub(super) enum Scope {
    Run(RunId),
    Session,
    Subtree,
}

impl Scope {
    pub(super) fn from_wire(run: Option<&str>, cascade: bool) -> Result<Self, RuntimeError> {
        match run {
            Some(run) => Ok(Self::Run(run.parse()?)),
            None if cascade => Ok(Self::Subtree),
            None => Ok(Self::Session),
        }
    }
}
