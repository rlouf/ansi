//! The guard a binary names at the process boundary is the guard its
//! plugin service enforces. This file holds one test because the name is
//! set once per process.

use ansi::host::plugins::ServiceConfig;
use ansi::host::services::mcp::{CallGuard, CallPolicy, GuardError, PolicySource};
use std::sync::Arc;

#[derive(Debug)]
struct Named(&'static str);

impl CallGuard for Named {
    fn load(&self, _source: &PolicySource<'_>) -> Result<Arc<dyn CallPolicy>, GuardError> {
        Err(GuardError::new(self.0))
    }
}

#[test]
fn the_first_guard_named_for_the_process_reaches_its_plugin_service() {
    assert!(ServiceConfig::for_this_process().unwrap().guard.is_none());

    assert_eq!(
        ansi::host::configure_call_guard(Arc::new(Named("first"))),
        Ok(())
    );
    // The second caller is told that its guard was not installed.
    let refused = ansi::host::configure_call_guard(Arc::new(Named("second"))).unwrap_err();
    assert_eq!(refused, ansi::host::GuardAlreadyConfigured);
    assert_eq!(
        refused.to_string(),
        "a policy guard is already configured for this process"
    );

    let guard = ServiceConfig::for_this_process().unwrap().guard.unwrap();
    assert_eq!(format!("{guard:?}"), r#"Named("first")"#);
}
