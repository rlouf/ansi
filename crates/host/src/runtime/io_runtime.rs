//! The runtime the host's worker threads block on for async I/O.
//!
//! A turn's model calls and a web search are async, but they run on plain
//! worker threads the actor started, which block until the call is done.
//! They share this one runtime, built on first use, rather than each
//! building and tearing down a runtime of its own. Services whose runtime
//! is also their lifetime, the plugin service and the namespace servers,
//! own theirs, because dropping it is how they stop.

use std::io;
use std::sync::OnceLock;

use tokio::runtime::{Builder, Runtime};

static RUNTIME: OnceLock<Runtime> = OnceLock::new();

/// Returns the shared runtime, building it on first use. Block on it only
/// from a thread that is not already inside a runtime.
///
/// # Errors
///
/// Returns the error when the runtime's threads cannot be started.
pub(crate) fn io_runtime() -> io::Result<&'static Runtime> {
    if let Some(runtime) = RUNTIME.get() {
        return Ok(runtime);
    }
    let built = Builder::new_multi_thread()
        .worker_threads(2)
        .thread_name("ansi-io")
        .enable_all()
        .build()?;
    // Two threads may build one each; the loser's is dropped unused.
    Ok(RUNTIME.get_or_init(|| built))
}
