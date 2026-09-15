use std::io;
use std::path::Path;
use std::sync::Arc;

use ansi_filesystem::{Namespace, Request, RequestId, Service};
use serde::Deserialize;

use crate::host::Runtime;
use crate::host::runtime::exec::{CommandRequest, Scope};

#[derive(Clone, Copy)]
enum Operation {
    Run,
    Result,
    Cancel,
}

struct ExecService {
    runtime: Arc<Runtime>,
    scope: Scope,
    operation: Operation,
}

struct Execution {
    runtime: Arc<Runtime>,
    scope: Scope,
    id: RequestId,
}

struct Receipt {
    id: RequestId,
    bytes: Arc<[u8]>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Identity {
    request_id: String,
}

/// Mounts command execution, recovery, and cancellation in one bound workspace.
///
/// The caller grants command execution in `cwd`; this is not an OS sandbox.
/// Keep the runtime alive independently of the mount to retain running work
/// when the last filesystem client detaches.
///
/// # Errors
///
/// Returns an error if the workspace is unavailable or the namespace is invalid.
pub fn exec_namespace(runtime: Arc<Runtime>, cwd: &Path, revision: &str) -> io::Result<Namespace> {
    let scope = Scope::new(cwd, revision)?;
    let mut namespace = Namespace::default();
    for (path, operation) in [
        ("/tools/exec/run", Operation::Run),
        ("/tools/exec/result", Operation::Result),
        ("/tools/exec/cancel", Operation::Cancel),
    ] {
        namespace.mount(
            path,
            Arc::new(ExecService {
                runtime: Arc::clone(&runtime),
                scope: scope.clone(),
                operation,
            }),
        )?;
    }
    Ok(namespace)
}

impl Service for ExecService {
    fn help(&self) -> &str {
        match self.operation {
            Operation::Run => {
                "Write JSON {\"request_id\":\"unique-key\",\"command\":\"pwd\",\"timeout_ms\":120000}, then read to submit. Reply: stdout, stderr, status, timed_out, duration_ms. Timeout: 1..600000 ms. Workspace is fixed by the mount. Reusing a key with identical arguments recovers existing work; different arguments fail.\n"
            }
            Operation::Result => {
                "Write JSON {\"request_id\":\"unique-key\"}, then read the committed command result. Reads wait while work is pending. Unknown, failed, or cancelled requests return a read error.\n"
            }
            Operation::Cancel => {
                "Write JSON {\"request_id\":\"unique-key\"}, then read to durably request cancellation. Closing an rpc handle never requests cancellation.\n"
            }
        }
    }

    fn submit(&self, input: &[u8]) -> io::Result<Box<dyn Request>> {
        let id = match self.operation {
            Operation::Run => {
                let command: CommandRequest = serde_json::from_slice(input).map_err(invalid)?;
                command.validate()?;
                self.runtime.submit_exec(self.scope.clone(), command)?
            }
            Operation::Result | Operation::Cancel => {
                let Identity { request_id } = serde_json::from_slice(input).map_err(invalid)?;
                crate::host::runtime::exec::validate_id(&request_id)?;
                if let Operation::Cancel = self.operation {
                    let bytes = self
                        .runtime
                        .cancel_exec(self.scope.clone(), request_id.clone())?;
                    return Ok(Box::new(Receipt {
                        id: RequestId(request_id),
                        bytes,
                    }));
                }
                request_id
            }
        };
        Ok(Box::new(Execution {
            runtime: Arc::clone(&self.runtime),
            scope: self.scope.clone(),
            id: RequestId(id),
        }))
    }
}

impl Request for Execution {
    fn id(&self) -> &RequestId {
        &self.id
    }

    fn poll(&mut self) -> io::Result<Option<Arc<[u8]>>> {
        self.runtime
            .exec_result(self.scope.clone(), self.id.0.clone())
    }
}

impl Request for Receipt {
    fn id(&self) -> &RequestId {
        &self.id
    }

    fn poll(&mut self) -> io::Result<Option<Arc<[u8]>>> {
        Ok(Some(Arc::clone(&self.bytes)))
    }
}

fn invalid(error: serde_json::Error) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidInput, error)
}
