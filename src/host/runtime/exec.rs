//! Runs mounted command requests through the existing claim and attempt lane.

use std::io;
use std::panic::{self, AssertUnwindSafe};
use std::path::{Path, PathBuf};
use std::sync::{Arc, mpsc};
use std::thread;
use std::time::Duration;

use ansi_dispatch::{
    Attempt, AttemptCompletion, AttemptCompletionDisposition, AttemptFailureCode,
    CancellationIdentities, Dispatch, QueueClaim, QueueItemStatus, QueueLane, RetryPolicy, RunId,
    RuntimeEventIdentity, SessionId, SessionMessageIdentities, SessionMessageRequest,
    queue_item_id,
};
use ansi_executor::{CommandRunner, ShellContext, SystemCommandRunner};
use ansi_journal::EventFilter;
use ansi_substrate::Object;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::host::CancellationToken;

use super::{
    AGENT_HEARTBEAT_MS, ActiveAgent, ActorState, AgentEventSink, AgentExecution,
    AgentExecutionError, Runtime, RuntimeCommand, RuntimeError, current_time_ms,
    fail_claimed_agent, format_timestamp, runtime_identity,
};

const TARGET: &str = "__ansi_exec";

#[derive(Clone)]
pub(crate) struct Scope {
    cwd: PathBuf,
    revision: String,
}

impl Scope {
    pub(crate) fn new(cwd: &Path, revision: &str) -> io::Result<Self> {
        let cwd = cwd.canonicalize()?;
        if !cwd.is_dir() || cwd.to_str().is_none() || revision.is_empty() {
            return Err(io::ErrorKind::InvalidInput.into());
        }
        Ok(Self {
            cwd,
            revision: revision.to_owned(),
        })
    }

    fn identity(&self, id: &str) -> String {
        let value = json!([self.cwd, id]).to_string();
        format!("exec-{}", blake3::hash(value.as_bytes()).to_hex())
    }
}

#[derive(Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct CommandRequest {
    pub(crate) request_id: String,
    command: String,
    #[serde(default = "default_timeout")]
    timeout_ms: u64,
}

fn default_timeout() -> u64 {
    120_000
}

pub(crate) fn validate_id(id: &str) -> io::Result<()> {
    let mut contains_control = false;
    for character in id.chars() {
        contains_control |= character.is_control();
    }
    if id.is_empty() || id.len() > 128 || contains_control {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "request_id must contain 1..128 bytes without control characters",
        ));
    }
    Ok(())
}

impl CommandRequest {
    pub(crate) fn validate(&self) -> io::Result<()> {
        validate_id(&self.request_id)?;
        if self.command.trim().is_empty()
            || self.command.contains('\0')
            || self.timeout_ms == 0
            || self.timeout_ms > 600_000
        {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "command must be nonempty and timeout_ms must be 1..600000",
            ));
        }
        Ok(())
    }
}

impl Runtime {
    pub(crate) fn submit_exec(&self, scope: Scope, command: CommandRequest) -> io::Result<String> {
        command.validate()?;
        let id = command.request_id.clone();
        let identity = scope.identity(&id);
        let object = Object {
            kind: "ansi.exec.request".to_owned(),
            schema: "ansi.exec.request.v1".to_owned(),
            data: json!({"command": command, "cwd": scope.cwd})
                .as_object()
                .unwrap()
                .clone(),
            links: Vec::new(),
        };
        let address = object.content_address().map_err(storage)?.to_string();
        self.mutate(move |dispatch| -> io::Result<()> {
            if let Some(event) = dispatch.get_event(&identity).map_err(storage)? {
                if event
                    .payload
                    .get("context")
                    .and_then(|context| context.get("exec_object"))
                    .and_then(Value::as_str)
                    != Some(address.as_str())
                {
                    return Err(io::Error::new(
                        io::ErrorKind::AlreadyExists,
                        "request_id was already used with different arguments",
                    ));
                }
                return Ok(());
            }
            dispatch
                .persist_trace(&[(&address, &object)], &[])
                .map_err(storage)?;
            let now = current_time_ms().map_err(storage)?;
            let request = SessionMessageRequest::new(
                "Execute command",
                TARGET,
                identity.parse::<SessionId>().map_err(storage)?,
                &scope.revision,
                format!("run-{identity}")
                    .parse::<RunId>()
                    .map_err(storage)?,
            )
            .with_context(json!({"exec_object": address}).as_object().unwrap().clone())
            .with_idempotency_key(&identity);
            dispatch
                .submit_session_message(
                    &request,
                    SessionMessageIdentities::new(
                        runtime_identity(now),
                        RuntimeEventIdentity::new(&identity, now).map_err(storage)?,
                        runtime_identity(now),
                    ),
                )
                .map_err(storage)?;
            Ok(())
        })
        .map_err(storage)??;
        Ok(id)
    }

    pub(crate) fn exec_result(&self, scope: Scope, id: String) -> io::Result<Option<Arc<[u8]>>> {
        let identity = scope.identity(&id);
        self.query(move |dispatch| -> io::Result<Option<Arc<[u8]>>> {
            let item = dispatch
                .queue_item(&queue_item_id(&identity, TARGET))
                .map_err(storage)?
                .ok_or_else(|| {
                    io::Error::new(io::ErrorKind::NotFound, "unknown command request")
                })?;
            match item.status() {
                QueueItemStatus::Pending
                | QueueItemStatus::Available
                | QueueItemStatus::Claimed
                | QueueItemStatus::RetryScheduled => Ok(None),
                QueueItemStatus::Cancelled => Err(io::Error::new(
                    io::ErrorKind::Interrupted,
                    "command cancelled",
                )),
                QueueItemStatus::Failed
                | QueueItemStatus::DeadLettered
                | QueueItemStatus::Unhandled => Err(io::Error::other(
                    item.last_error().unwrap_or("command execution failed"),
                )),
                QueueItemStatus::Completed => {
                    let events = dispatch
                        .list_events(&EventFilter {
                            event_type: Some("runtime.attempt.completed".to_owned()),
                            caused_by: Some(identity),
                            ..EventFilter::default()
                        })
                        .map_err(storage)?;
                    let Some(event) = events.last() else {
                        return Err(io::Error::other("completed command has no outcome"));
                    };
                    let address = event
                        .payload
                        .get("result")
                        .and_then(|result| result.get("exec_result"))
                        .and_then(Value::as_str)
                        .ok_or_else(|| {
                            io::Error::other("completed command has no result object")
                        })?;
                    let object = dispatch
                        .trace_object(address)
                        .map_err(storage)?
                        .ok_or_else(|| io::Error::other("command result object is missing"))?;
                    let mut bytes = serde_json::to_vec(&object.data).map_err(storage)?;
                    bytes.push(b'\n');
                    Ok(Some(Arc::from(bytes)))
                }
            }
        })
        .map_err(storage)?
    }

    pub(crate) fn cancel_exec(&self, scope: Scope, id: String) -> io::Result<Arc<[u8]>> {
        let identity = scope.identity(&id);
        let item = queue_item_id(&identity, TARGET);
        let cancel_item = item.clone();
        let bytes = self
            .mutate(move |dispatch| -> io::Result<Vec<u8>> {
                if dispatch
                    .queue_item(&cancel_item)
                    .map_err(storage)?
                    .is_none()
                {
                    return Err(io::ErrorKind::NotFound.into());
                }
                let now = current_time_ms().map_err(storage)?;
                let outcome = dispatch
                    .cancel_queue_item(
                        &cancel_item,
                        Some(&identity),
                        Some("cancelled through exec service"),
                        CancellationIdentities::new(runtime_identity(now), runtime_identity(now)),
                    )
                    .map_err(storage)?;
                serde_json::to_vec(&json!({"status": format!("{:?}", outcome.status())}))
                    .map_err(storage)
            })
            .map_err(storage)??;
        self.cancel_active_run(&item).map_err(storage)?;
        Ok(Arc::from(bytes))
    }
}

pub(super) fn start(
    dispatch: &mut Dispatch,
    state: &mut ActorState,
    sender: &mpsc::Sender<RuntimeCommand>,
    claim: &QueueClaim,
    attempt: &Attempt,
    lane: QueueLane,
    now_ms: i64,
) -> Result<bool, RuntimeError> {
    if attempt.target_agent() != TARGET || !attempt.event_id().starts_with("exec-") {
        return Ok(false);
    }
    let retry =
        RetryPolicy::new(1, 0.0, 1.0, 0.0).map_err(|error| RuntimeError::new(error.to_string()))?;
    let prepared = prepare(dispatch, attempt);
    let (command, cwd, input_address) = match prepared {
        Ok(prepared) => prepared,
        Err(error) => {
            fail_claimed_agent(dispatch, claim, retry, error.to_string())?;
            return Ok(true);
        }
    };
    let cancellation = CancellationToken::new();
    let worker_cancellation = cancellation.clone();
    let worker_sender = sender.clone();
    let worker_claim = claim.clone();
    let sink = AgentEventSink {
        sender: sender.clone(),
    };
    let thread = thread::Builder::new()
        .name("ansi-exec".to_owned())
        .spawn(move || {
            let result = panic::catch_unwind(AssertUnwindSafe(|| {
                execute(command, cwd, input_address, &worker_cancellation, sink)
            }));
            let execution = match result {
                Ok(Ok(completion)) => AgentExecution::Completed(completion),
                Ok(Err(error)) => AgentExecution::Failed(AgentExecutionError::new(
                    error.to_string(),
                    AttemptFailureCode::AgentExecutionFailed,
                )),
                Err(_) => AgentExecution::Failed(AgentExecutionError::new(
                    "command worker panicked",
                    AttemptFailureCode::AgentExecutionFailed,
                )),
            };
            let _sent = worker_sender.send(RuntimeCommand::AgentFinished {
                claim: worker_claim,
                execution,
                retry_policy: retry,
            });
        });
    let thread = match thread {
        Ok(thread) => thread,
        Err(error) => {
            fail_claimed_agent(dispatch, claim, retry, error.to_string())?;
            return Ok(true);
        }
    };
    state.active_agents.insert(
        claim.token().as_str().to_owned(),
        ActiveAgent {
            claim: claim.clone(),
            cancellation,
            heartbeat_at_ms: now_ms.saturating_add(AGENT_HEARTBEAT_MS),
            thread,
            lane,
            session: attempt
                .session_id()
                .map(ToString::to_string)
                .unwrap_or_default(),
            run: attempt
                .run_id()
                .map(ToString::to_string)
                .unwrap_or_default(),
            paused: false,
        },
    );
    Ok(true)
}

fn prepare(
    dispatch: &Dispatch,
    attempt: &Attempt,
) -> io::Result<(CommandRequest, PathBuf, String)> {
    if attempt.attempt_number() != 1 {
        return Err(io::Error::other(
            "previous command attempt lost its execution lease; outcome is uncertain, so the command was not repeated",
        ));
    }
    let event = dispatch
        .get_event(attempt.event_id())
        .map_err(storage)?
        .ok_or_else(|| io::Error::other("command request is missing"))?;
    let address = event
        .payload
        .get("context")
        .and_then(|context| context.get("exec_object"))
        .and_then(Value::as_str)
        .ok_or_else(|| io::Error::other("command input reference is missing"))?;
    let object = dispatch
        .trace_object(address)
        .map_err(storage)?
        .ok_or_else(|| io::Error::other("command input object is missing"))?;
    if object.kind != "ansi.exec.request" || object.schema != "ansi.exec.request.v1" {
        return Err(io::Error::other("invalid command input schema"));
    }
    let command = object
        .data
        .get("command")
        .ok_or_else(|| io::Error::other("command is missing"))?;
    let command: CommandRequest = serde_json::from_value(command.clone()).map_err(storage)?;
    command.validate()?;
    let cwd = object
        .data
        .get("cwd")
        .and_then(Value::as_str)
        .ok_or_else(|| io::Error::other("command workspace is missing"))?;
    Ok((command, PathBuf::from(cwd), address.to_owned()))
}

fn execute(
    command: CommandRequest,
    cwd: PathBuf,
    input_address: String,
    cancellation: &CancellationToken,
    sink: AgentEventSink,
) -> io::Result<AttemptCompletion> {
    let output = SystemCommandRunner.run_shell(
        &command.command,
        &cwd,
        &ShellContext::default(),
        Duration::from_millis(command.timeout_ms),
        cancellation,
    )?;
    let object = Object {
        kind: "ansi.exec.result".to_owned(), schema: "ansi.exec.result.v1".to_owned(),
        data: json!({"request_id": command.request_id, "stdout": output.stdout, "stderr": output.stderr,
            "status": output.status, "timed_out": output.timed_out, "duration_ms": output.duration_ms}).as_object().unwrap().clone(),
        links: vec![input_address],
    };
    let address = object.content_address().map_err(storage)?.to_string();
    sink.record_trace(&ansi_agent::TraceBatch {
        objects: vec![ansi_agent::AddressedObject {
            id: address.clone(),
            object,
        }],
        derivations: Vec::new(),
    })
    .map_err(storage)?;
    let now = current_time_ms().map_err(storage)?;
    Ok(AttemptCompletion::new(
        format_timestamp(now).map_err(storage)?,
        AttemptCompletionDisposition::Succeeded,
        json!({"exec_result": address}).as_object().unwrap().clone(),
        Vec::new(),
    ))
}

fn storage(error: impl std::fmt::Display) -> io::Error {
    io::Error::other(error.to_string())
}

#[cfg(test)]
mod tests {
    use std::io::{Read, Write};
    use std::time::Instant;

    use ansi_dispatch::ClaimToken;
    use ansi_filesystem::{File, Limits, Namespace};
    use tempfile::TempDir;

    use crate::host::ProjectRevision;

    use super::*;

    fn revision(root: &Path) -> ProjectRevision {
        std::fs::create_dir_all(root.join("agents")).unwrap();
        std::fs::write(
            root.join("agents/worker.md"),
            "---\nname: Worker\ndescription: Test agent.\naccepts: [example.created]\n---\nWork.\n",
        )
        .unwrap();
        ProjectRevision::load(root).unwrap()
    }

    fn start_runtime(database: &Path, revision: ProjectRevision) -> Arc<Runtime> {
        Arc::new(
            Runtime::start_with_test_agent_runner(
                database,
                revision,
                Arc::new(|_, _| panic!("exec must never invoke a model")),
            )
            .unwrap(),
        )
    }

    fn prepare(namespace: &Namespace, operation: &str, request: Value) -> File {
        let mut file = namespace
            .open(&format!("/tools/exec/{operation}/rpc"), Limits::default())
            .unwrap();
        file.write_all(&serde_json::to_vec(&request).unwrap())
            .unwrap();
        file
    }

    fn answer(file: &mut File) -> io::Result<Value> {
        let deadline = Instant::now() + Duration::from_secs(5);
        let mut bytes = Vec::new();
        loop {
            let mut buffer = [0; 128];
            match file.read(&mut buffer) {
                Ok(0) => return serde_json::from_slice(&bytes).map_err(storage),
                Ok(count) => bytes.extend_from_slice(&buffer[..count]),
                Err(error) if error.kind() == io::ErrorKind::WouldBlock => {
                    assert!(Instant::now() < deadline, "command result timed out");
                    thread::sleep(Duration::from_millis(5));
                }
                Err(error) => return Err(error),
            }
        }
    }

    #[test]
    fn filesystem_exec_recovers_cas_result_after_detach_and_runtime_restart() {
        let temporary = TempDir::new().unwrap();
        let revision = revision(temporary.path());
        let database = temporary.path().join("ansi.sqlite");
        let runtime = start_runtime(&database, revision.clone());
        let namespace = crate::host::filesystem::exec_namespace(
            Arc::clone(&runtime),
            temporary.path(),
            revision.revision_id(),
        )
        .unwrap();
        let request = json!({"request_id":"one", "command":"printf x >> marker; while [ ! -f release ]; do sleep 0.01; done; printf hello; printf diagnostic >&2; exit 7"});
        let mut file = prepare(&namespace, "run", request.clone());
        assert!(!temporary.path().join("marker").exists());
        assert_eq!(
            file.read(&mut [0]).unwrap_err().kind(),
            io::ErrorKind::WouldBlock
        );
        let mut duplicate = prepare(&namespace, "run", request.clone());
        assert_eq!(
            duplicate.read(&mut [0]).unwrap_err().kind(),
            io::ErrorKind::WouldBlock
        );
        drop(duplicate);
        drop(file);
        std::fs::write(temporary.path().join("release"), "").unwrap();
        let output = answer(&mut prepare(
            &namespace,
            "result",
            json!({"request_id":"one"}),
        ))
        .unwrap();
        assert_eq!(output["stdout"], "hello");
        assert_eq!(output["stderr"], "diagnostic");
        assert_eq!(output["status"], 7);
        assert_eq!(
            answer(&mut prepare(&namespace, "run", request.clone())).unwrap(),
            output
        );
        assert_eq!(
            std::fs::read(temporary.path().join("marker")).unwrap(),
            b"x"
        );
        let conflicting = json!({"request_id":"one", "command":"printf changed"});
        assert_eq!(
            answer(&mut prepare(&namespace, "run", conflicting))
                .unwrap_err()
                .kind(),
            io::ErrorKind::AlreadyExists
        );
        runtime.shutdown().unwrap();
        drop(namespace);
        drop(runtime);
        let runtime = start_runtime(&database, revision.clone());
        let namespace = crate::host::filesystem::exec_namespace(
            Arc::clone(&runtime),
            temporary.path(),
            revision.revision_id(),
        )
        .unwrap();
        assert_eq!(
            answer(&mut prepare(
                &namespace,
                "result",
                json!({"request_id":"one"})
            ))
            .unwrap(),
            output
        );
        assert_eq!(
            answer(&mut prepare(&namespace, "run", request)).unwrap(),
            output
        );
        assert_eq!(
            std::fs::read(temporary.path().join("marker")).unwrap(),
            b"x"
        );
        runtime.shutdown().unwrap();
    }

    #[test]
    fn filesystem_exec_cancels_explicitly_without_blocking_other_commands() {
        let temporary = TempDir::new().unwrap();
        let revision = revision(temporary.path());
        let runtime = start_runtime(&temporary.path().join("ansi.sqlite"), revision.clone());
        let namespace = crate::host::filesystem::exec_namespace(
            Arc::clone(&runtime),
            temporary.path(),
            revision.revision_id(),
        )
        .unwrap();
        let mut sleeping = prepare(
            &namespace,
            "run",
            json!({"request_id":"sleep", "command":"touch started; sleep 30; touch unwanted"}),
        );
        assert_eq!(
            sleeping.read(&mut [0]).unwrap_err().kind(),
            io::ErrorKind::WouldBlock
        );
        let deadline = Instant::now() + Duration::from_secs(5);
        while !temporary.path().join("started").exists() {
            assert!(Instant::now() < deadline);
            thread::sleep(Duration::from_millis(5));
        }
        let output = answer(&mut prepare(
            &namespace,
            "run",
            json!({"request_id":"parallel", "command":"printf independent"}),
        ))
        .unwrap();
        assert_eq!(output["stdout"], "independent");
        let cancelled = answer(&mut prepare(
            &namespace,
            "cancel",
            json!({"request_id":"sleep"}),
        ))
        .unwrap();
        assert!(cancelled.get("status").is_some());
        assert_eq!(
            answer(&mut sleeping).unwrap_err().kind(),
            io::ErrorKind::Interrupted
        );
        assert!(!temporary.path().join("unwanted").exists());
        runtime.shutdown().unwrap();
    }

    #[test]
    fn filesystem_exec_validates_before_admission_and_scopes_recovery() {
        let temporary = TempDir::new().unwrap();
        let revision = revision(temporary.path());
        let runtime = start_runtime(&temporary.path().join("ansi.sqlite"), revision.clone());
        let namespace = crate::host::filesystem::exec_namespace(
            Arc::clone(&runtime),
            temporary.path(),
            revision.revision_id(),
        )
        .unwrap();
        for request in [
            json!({"request_id":"a","command":""}),
            json!({"request_id":"a","command":"true","timeout_ms":0}),
            json!({"request_id":"a","command":"true","cwd":"/"}),
            json!({"command":"true"}),
        ] {
            assert_eq!(
                answer(&mut prepare(&namespace, "run", request))
                    .unwrap_err()
                    .kind(),
                io::ErrorKind::InvalidInput
            );
        }
        assert!(
            runtime
                .query(|dispatch| dispatch.list_queue_items().unwrap())
                .unwrap()
                .is_empty()
        );
        answer(&mut prepare(
            &namespace,
            "run",
            json!({"request_id":"same", "command":"true"}),
        ))
        .unwrap();
        let other = temporary.path().join("other");
        std::fs::create_dir(&other).unwrap();
        let other = crate::host::filesystem::exec_namespace(
            Arc::clone(&runtime),
            &other,
            revision.revision_id(),
        )
        .unwrap();
        assert_eq!(
            answer(&mut prepare(&other, "result", json!({"request_id":"same"})))
                .unwrap_err()
                .kind(),
            io::ErrorKind::NotFound
        );
        assert_eq!(
            answer(&mut prepare(&other, "cancel", json!({"request_id":"same"})))
                .unwrap_err()
                .kind(),
            io::ErrorKind::NotFound
        );
        runtime.shutdown().unwrap();
    }

    #[test]
    fn filesystem_exec_does_not_repeat_an_attempt_after_lease_loss() {
        let temporary = TempDir::new().unwrap();
        let revision = revision(temporary.path());
        let database = temporary.path().join("ansi.sqlite");
        let runtime = Runtime::start_without_agents_for_test(&database, revision.clone()).unwrap();
        let scope = Scope::new(temporary.path(), revision.revision_id()).unwrap();
        runtime
            .submit_exec(
                scope.clone(),
                CommandRequest {
                    request_id: "lost".to_owned(),
                    command: "printf repeated >> marker".to_owned(),
                    timeout_ms: 1000,
                },
            )
            .unwrap();
        runtime.shutdown().unwrap();
        {
            let mut dispatch = Dispatch::open(&database).unwrap();
            let now = current_time_ms().unwrap();
            let claim = dispatch
                .claim_next_queue_item_in_lane(
                    "crashed",
                    ClaimToken::new("lost-claim").unwrap(),
                    20,
                    now,
                    QueueLane::Any,
                )
                .unwrap()
                .unwrap();
            dispatch
                .start_claimed_attempt(
                    &claim,
                    now,
                    runtime_identity(now),
                    runtime_identity(now),
                    &format_timestamp(now).unwrap(),
                    None,
                )
                .unwrap();
            std::fs::write(temporary.path().join("marker"), "already happened").unwrap();
        }
        thread::sleep(Duration::from_millis(30));
        let runtime = start_runtime(&database, revision.clone());
        let namespace = crate::host::filesystem::exec_namespace(
            Arc::clone(&runtime),
            temporary.path(),
            revision.revision_id(),
        )
        .unwrap();
        let error = answer(&mut prepare(
            &namespace,
            "result",
            json!({"request_id":"lost"}),
        ))
        .unwrap_err();
        assert!(error.to_string().contains("uncertain"), "{error}");
        assert_eq!(
            std::fs::read_to_string(temporary.path().join("marker")).unwrap(),
            "already happened"
        );
        runtime.shutdown().unwrap();
    }
}
