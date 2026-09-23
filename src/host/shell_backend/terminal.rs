//! Coordinates shell handoff effects through a transport-independent connection.

use super::ownership::Event;
use super::{ShellBackend, expect};
use serde::{Deserialize, Serialize};
use serde_json::json;
use std::io;
use std::sync::Arc;
use std::time::Duration;

pub(in crate::host) struct Input {
    pub(in crate::host) data: Vec<u8>,
    pub(in crate::host) rows: u16,
    pub(in crate::host) columns: u16,
}

/// What a terminal frame asks of the VM's shell; the same words on the
/// frontend's socket and in the controller protocol.
#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub(in crate::host) enum Action {
    Attach,
    Poll,
    Detach,
}

pub(in crate::host) struct Request {
    pub(in crate::host) action: Action,
    pub(in crate::host) generation: u64,
    pub(in crate::host) input: Input,
}

pub(in crate::host) enum Reply {
    Attached {
        data: Vec<u8>,
        generation: u64,
        frontend: String,
    },
    Progress {
        data: Vec<u8>,
        detaching: bool,
    },
    Detached {
        data: Vec<u8>,
    },
}

pub(in crate::host) trait Connection {
    fn check_connected(&mut self) -> io::Result<()>;
    fn receive(&mut self) -> io::Result<Request>;
    fn send(&mut self, reply: Reply) -> io::Result<()>;
}

impl ShellBackend {
    pub(in crate::host) fn attach(
        &self,
        binding: &str,
        initial: Input,
        connection: &mut impl Connection,
    ) -> io::Result<()> {
        let (controller, session) = {
            let state = self.state.lock().map_err(super::poison)?;
            let state = state
                .as_ref()
                .ok_or_else(|| io::Error::other("VM is not running"))?;
            let session = state
                .sessions
                .get(binding)
                .ok_or_else(|| io::Error::other("session has no running Bash"))?;
            (Arc::clone(&state.controller), Arc::clone(session))
        };
        let ownership = &session.ownership;
        let frontend = format!("frontend-{}", uuid::Uuid::new_v4());
        let lease = ownership.claim(&frontend)?;
        let generation = lease.generation().wire();
        let result = (|| {
            let mut session = loop {
                ownership.transition(&lease, Event::Renew)?;
                connection.check_connected()?;
                match session.process.try_lock() {
                    Ok(session) => break session,
                    Err(std::sync::TryLockError::WouldBlock) => {
                        std::thread::sleep(Duration::from_millis(25))
                    }
                    Err(std::sync::TryLockError::Poisoned(error)) => {
                        return Err(super::poison(error));
                    }
                }
            };
            if !session.opened {
                return Err(io::Error::other(
                    "Bash has exited; run an agent command to reopen it",
                ));
            }
            let incarnation = session.incarnation.clone();
            let request = |action: Action, frame: &Input| -> io::Result<(Vec<u8>, bool)> {
                let response = expect(controller.request(json!({"type":"terminal", "session":incarnation,"action":action,"generation":generation,"data":frame.data,"rows":frame.rows,"columns":frame.columns}))?.wait(Duration::from_secs(5))?, "result")?;
                let bytes = serde_json::from_str(
                    response["output"]
                        .as_str()
                        .ok_or_else(|| io::Error::other("missing terminal output"))?,
                )
                .map_err(io::Error::other)?;
                Ok((bytes, response["exit_code"].as_i64() == Some(0)))
            };
            let action = if session.attached {
                Action::Poll
            } else {
                Action::Attach
            };
            let (data, _ready) = request(action, &initial)?;
            session.attached = true;
            ownership.transition(&lease, Event::Attached)?;
            connection.send(Reply::Attached {
                data,
                generation,
                frontend,
            })?;
            loop {
                let Request {
                    action,
                    generation: requested,
                    input,
                } = connection.receive()?;
                if requested != generation {
                    return Err(io::Error::other("stale shell ownership generation"));
                }
                ownership.transition(&lease, Event::Renew)?;
                if action == Action::Detach {
                    ownership.transition(&lease, Event::RequestDetach)?;
                }
                let (data, ready) = request(action, &input)?;
                if action == Action::Detach && ready {
                    session.attached = false;
                    ownership.transition(&lease, Event::Detached)?;
                    connection.send(Reply::Detached { data })?;
                    return Ok(());
                }
                connection.send(Reply::Progress {
                    data,
                    detaching: action == Action::Detach,
                })?;
            }
        })();
        if result.is_err() {
            let _released = ownership.transition(&lease, Event::Disconnected);
        }
        result
    }
}

#[cfg(test)]
pub(in crate::host) fn check_in_process_connection(shell: &ShellBackend, binding: &str) {
    struct Client {
        generation: u64,
        detached: bool,
    }
    impl Connection for Client {
        fn check_connected(&mut self) -> io::Result<()> {
            Ok(())
        }
        fn receive(&mut self) -> io::Result<Request> {
            Ok(Request {
                action: Action::Detach,
                generation: self.generation,
                input: Input {
                    data: Vec::new(),
                    rows: 24,
                    columns: 80,
                },
            })
        }
        fn send(&mut self, reply: Reply) -> io::Result<()> {
            match reply {
                Reply::Attached {
                    generation,
                    data: _,
                    frontend: _,
                } => self.generation = generation,
                Reply::Progress {
                    data: _,
                    detaching: _,
                } => {}
                Reply::Detached { data: _ } => self.detached = true,
            }
            Ok(())
        }
    }
    let mut client = Client {
        generation: 0,
        detached: false,
    };
    shell
        .attach(
            binding,
            Input {
                data: Vec::new(),
                rows: 24,
                columns: 80,
            },
            &mut client,
        )
        .unwrap();
    assert!(client.detached);
}
