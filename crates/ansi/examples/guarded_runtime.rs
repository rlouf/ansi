//! A runtime with a policy guard, built from outside the released binary.
//!
//! ansi enforces no policy language of its own. A crate that links an
//! engine configures it and reuses the runtime's entry point, as this file
//! does with a toy engine: a policy is a list of tools, one `plugin.tool`
//! per line, and every other tool is denied. Install the binary as
//! `ansi-runtime` beside `ansi`, then write policies beside the agents
//! they govern:
//!
//! ```text
//! agents/policy.rbr            every agent, and a person's own sessions
//! agents/liaison/policy.rbr    the agent `liaison`, on top of the first
//! ```
//!
//! A call runs only when every policy that governs its caller allows it,
//! so the agent's own policy can take tools away and cannot add any.

use ansi::host::services::mcp::{
    CallGuard, CallOutcome, CallPolicy, Denial, GuardError, GuardedCall, Permit, PolicySource,
};
use std::collections::BTreeSet;
use std::process::ExitCode;
use std::sync::Arc;

/// Reads allow lists.
#[derive(Debug)]
struct AllowLists;

/// What each policy that governs one caller allows, outermost first.
struct Allowed(Vec<(String, BTreeSet<String>)>);

impl CallGuard for AllowLists {
    fn load(&self, source: &PolicySource<'_>) -> Result<Arc<dyn CallPolicy>, GuardError> {
        let mut layers = Vec::new();
        for layer in source.layers {
            let text = layer
                .files
                .get(layer.entry)
                .ok_or_else(|| GuardError::new(format!("{} is missing", layer.name)))?;
            let allowed: BTreeSet<String> = text
                .lines()
                .map(str::trim)
                .filter(|line| !line.is_empty())
                .map(str::to_owned)
                .collect();
            layers.push((layer.name.to_owned(), allowed));
        }
        // The caller's tools are known here, so a real engine checks its
        // policies against them and refuses a mistake before any call.
        let _mounted = source.tools;
        Ok(Arc::new(Allowed(layers)))
    }
}

impl CallPolicy for Allowed {
    fn before_call(&self, call: &GuardedCall<'_>) -> Result<Permit, Denial> {
        let name = format!("{}.{}", call.plugin, call.tool);
        match self.0.iter().find(|(_, allowed)| !allowed.contains(&name)) {
            None => Ok(Permit::new(name)),
            Some((policy, _)) => Err(Denial::denied(format!(
                "`{name}` is not on the allow list in {policy}."
            ))),
        }
    }

    fn after_call(&self, _call: &GuardedCall<'_>, _permit: &Permit, _outcome: CallOutcome<'_>) {}
}

fn main() -> ExitCode {
    // Stop instead of serving under another engine than the one linked here.
    if let Err(error) = ansi::host::configure_call_guard(Arc::new(AllowLists)) {
        eprintln!("error: {error}");
        return ExitCode::FAILURE;
    }
    ansi::runtime_main()
}
