use crate::event_types;
use ansi_journal::Event;
const USER_MESSAGE_EVENT: &str = ansi_dispatch::event_types::SESSION_MESSAGE_REQUESTED;
/// Marks the first event of a forked session; its payload names the parent.
pub const FORK_EVENT: &str = event_types::SESSION_FORKED;
/// The fact that names a session, or clears its name with a null payload.
pub const NAME_EVENT: &str = event_types::SESSION_NAMED;
pub const SHELL_BINDING_EVENT: &str = event_types::SHELL_BOUND;
pub const SHELL_COMMAND_EVENT: &str = event_types::SHELL_COMMAND;

pub fn user_message(event: &Event) -> Option<&str> {
    if event.event_type != USER_MESSAGE_EVENT {
        return None;
    }
    event.payload.get("message").and_then(Value::as_str)
}

use serde_json::Value;
