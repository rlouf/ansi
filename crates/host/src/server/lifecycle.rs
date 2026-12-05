//! Runtime listener supervision and lifecycle clients.
use crate::Server;
pub use ansi_frontend::launcher::*;
use std::time::Duration;
/// How often the server checks that its socket listeners are still alive.
const LISTENER_CHECK_INTERVAL: Duration = Duration::from_millis(100);

/// Waits until a Unix termination signal, a client `shutdown` ctl request, or
/// unexpected listener termination ends the running server.
///
/// # Errors
///
/// Returns an error if signal handlers cannot be installed or a socket listener
/// exits unexpectedly.
pub async fn wait_for_shutdown(
    server: &Server,
    host_shutdown: &mut tokio::sync::watch::Receiver<bool>,
) -> Result<(), String> {
    let mut terminate = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())
        .map_err(|error| error.to_string())?;
    let mut interrupt = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::interrupt())
        .map_err(|error| error.to_string())?;
    let mut hangup = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::hangup())
        .map_err(|error| error.to_string())?;
    let mut listener_check = tokio::time::interval(LISTENER_CHECK_INTERVAL);
    if *host_shutdown.borrow() {
        return Ok(());
    }
    loop {
        tokio::select! {
            changed = host_shutdown.changed() => {
                changed.map_err(|error| error.to_string())?;
                if *host_shutdown.borrow() {
                    return Ok(());
                }
            }
            _signal = terminate.recv() => return Ok(()),
            _signal = interrupt.recv() => return Ok(()),
            _signal = hangup.recv() => return Ok(()),
            _instant = listener_check.tick() => {
                if server.is_finished() {
                    return Err("a lifecycle socket listener stopped unexpectedly".to_owned());
                }
            }
        }
    }
}
