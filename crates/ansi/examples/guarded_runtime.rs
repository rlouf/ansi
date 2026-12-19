//! A runtime with a policy guard, built from outside the released binary.
//!
//! ansi enforces no policy language of its own. A crate that links an
//! engine configures it and reuses the runtime's entry point, as this file
//! does with a toy engine: the policy is a list of tool names, one per
//! line, and every other tool is denied. Install the binary as
//! `ansi-runtime` beside `ansi`, then name a policy in an installed
//! plugin's `plugin.yaml`:
//!
//! ```yaml
//! policy: allowed.txt
//! ```

use ansi::host::services::mcp::{
    CallGuard, CallOutcome, CallPolicy, Denial, GuardError, GuardedCall, Permit, PolicySource,
};
use std::collections::BTreeSet;
use std::process::ExitCode;
use std::sync::Arc;

/// Reads allow lists.
#[derive(Debug)]
struct AllowLists;

/// The tools one plugin's policy allows.
struct AllowList(BTreeSet<String>);

impl CallGuard for AllowLists {
    fn load(&self, source: &PolicySource<'_>) -> Result<Arc<dyn CallPolicy>, GuardError> {
        let path = source.directory.join(source.policy);
        let text = std::fs::read_to_string(&path)
            .map_err(|error| GuardError::new(format!("{}: {error}", path.display())))?;
        let allowed: BTreeSet<String> = text
            .lines()
            .map(str::trim)
            .filter(|line| !line.is_empty())
            .map(str::to_owned)
            .collect();
        // A name the plugin cannot call is a mistake in the policy. Refuse
        // it now instead of silently allowing nothing.
        if let Some(unknown) = allowed
            .iter()
            .find(|name| source.tools.iter().all(|tool| tool.name != name.as_str()))
        {
            return Err(GuardError::new(format!(
                "`{unknown}` is not a tool of {}",
                source.plugin
            )));
        }
        Ok(Arc::new(AllowList(allowed)))
    }
}

impl CallPolicy for AllowList {
    fn before_call(&self, call: &GuardedCall<'_>) -> Result<Permit, Denial> {
        if self.0.contains(call.tool) {
            Ok(Permit::new(call.tool))
        } else {
            Err(Denial::denied(format!(
                "`{}` is not on this plugin's allow list.",
                call.tool
            )))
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
