//! Canonical typed action model shared across the ANSI namespace, guest
//! command interpreter (`ansi-invoke`), and host runtime.
//!
//! Without one shared action definition, tool schemas, CLI parsing, 9P control
//! protocols, and journal records drift apart. Every surface derives its
//! contract from [`ActionSpec`] and communicates through [`ActionRequest`] and
//! [`ActionReply`].

#![warn(missing_docs)]

pub mod cli;
mod envelope;
mod id;
mod spec;
mod validate;

pub use envelope::{ActionError, ActionErrorCode, ActionReply, ActionRequest, InvocationState};
pub use id::{ActionId, ActionIdError};
pub use spec::{
    ACTION_SPEC_VERSION, ActionSpec, DeliverySemantics, Effect, EffectKind, EffectScope,
};
pub use validate::validate_input;
