//! Provider-neutral conversation types and model adapters.

#[cfg(feature = "http")]
pub mod codex;
pub mod conversation;
pub mod model;
#[cfg(feature = "http")]
pub(crate) mod transport;
