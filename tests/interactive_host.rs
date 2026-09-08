//! Drives the dispatch-backed interactive host through the SessionHost trait.
//!
//! A scripted chat-completions server plays the model. Every test opens the
//! host on a fresh workspace and database, so the behaviors here are the
//! contract the REPL relies on: turns keep their history, output streams,
//! tool calls render, and sessions can be listed, switched, and forked.

use std::fs;
use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::path::Path;
use std::thread::{self, JoinHandle};
use std::time::Duration;

use ansi::host::{
    InteractiveAgent, InteractiveConfig, InteractiveHost, InvocationContext, Projection,
    ShellCommandRecord, shell_binding_event, shell_command_event,
};
use ansi::interpreter::{
    ActivityKind, InterpreterCommand, InterpreterEvent, InterpreterInspection, InterpreterOutcome,
    InterpreterRequest, SessionHost, ShellInput, StepBudget, TurnOutcome,
};
use serde_json::{Value, json};
use tempfile::TempDir;

/// Serves scripted SSE responses, each held back for `delay`, and returns
/// every request body it saw.
fn scripted_model(responses: Vec<String>, delay: Duration) -> (String, JoinHandle<Vec<Value>>) {
    let listener = TcpListener::bind("127.0.0.1:0").expect("model listener");
    let address = listener.local_addr().expect("model address");
    let server = thread::spawn(move || {
        let mut requests = Vec::new();
        for response in responses {
            let (mut socket, _peer) = listener.accept().expect("model connection");
            requests.push(read_request(&mut socket));
            thread::sleep(delay);
            let headers = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                response.len()
            );
            socket.write_all(headers.as_bytes()).expect("headers");
            socket.write_all(response.as_bytes()).expect("body");
        }
        requests
    });
    (format!("http://{address}/v1/chat/completions"), server)
}

fn read_request(socket: &mut TcpStream) -> Value {
    let mut request = Vec::new();
    let mut buffer = [0_u8; 4096];
    loop {
        let count = socket.read(&mut buffer).expect("request bytes");
        assert!(count > 0, "the request ended early");
        request.extend_from_slice(&buffer[..count]);
        let Some(headers_end) = request.windows(4).position(|window| window == b"\r\n\r\n") else {
            continue;
        };
        let headers = String::from_utf8_lossy(&request[..headers_end]).to_ascii_lowercase();
        let content_length = headers
            .lines()
            .find_map(|line| line.strip_prefix("content-length:"))
            .map(|value| value.trim().parse::<usize>().expect("numeric length"))
            .expect("content length");
        let body_start = headers_end + 4;
        if request.len() < body_start + content_length {
            continue;
        }
        return serde_json::from_slice(&request[body_start..body_start + content_length])
            .expect("JSON body");
    }
}

fn answer_stream(parts: &[&str]) -> String {
    let mut stream = String::new();
    for (index, part) in parts.iter().enumerate() {
        let finish_reason = if index + 1 == parts.len() {
            json!("stop")
        } else {
            Value::Null
        };
        let role = if index == 0 {
            json!("assistant")
        } else {
            Value::Null
        };
        let chunk = json!({
            "id": "chat-answer",
            "choices": [{
                "index": 0,
                "delta": {"role": role, "content": part},
                "finish_reason": finish_reason,
            }],
        });
        stream.push_str(&format!("data: {chunk}\n\n"));
    }
    stream.push_str("data: [DONE]\n\n");
    stream
}

fn tool_call_stream(call_id: &str, name: &str, arguments: Value) -> String {
    let arguments = serde_json::to_string(&arguments).expect("arguments");
    let chunk = json!({
        "id": "chat-tool",
        "choices": [{
            "index": 0,
            "delta": {
                "role": "assistant",
                "tool_calls": [{
                    "index": 0,
                    "id": call_id,
                    "type": "function",
                    "function": {"name": name, "arguments": arguments},
                }],
            },
            "finish_reason": "tool_calls",
        }],
    });
    format!("data: {chunk}\n\ndata: [DONE]\n\n")
}

struct Fixture {
    root: TempDir,
    server: JoinHandle<Vec<Value>>,
}

impl Fixture {
    fn new(responses: Vec<String>) -> Self {
        Self::with_delay(responses, Duration::ZERO)
    }

    fn with_delay(responses: Vec<String>, delay: Duration) -> Self {
        let root = TempDir::new().expect("temporary root");
        let workspace = root.path().join("workspace");
        fs::create_dir_all(&workspace).expect("workspace");
        let (url, server) = scripted_model(responses, delay);
        fs::write(
            workspace.join("ansi.toml"),
            format!(
                "[[models]]\nname = \"scripted\"\nmodel = \"scripted-model\"\nurl = \"{url}\"\ndefault = true\n"
            ),
        )
        .expect("model configuration");
        Self { root, server }
    }

    fn workspace(&self) -> std::path::PathBuf {
        self.root.path().join("workspace")
    }

    fn database(&self) -> std::path::PathBuf {
        self.root.path().join("state").join("ansi.sqlite")
    }

    fn open(&self, session: Option<&str>) -> InteractiveHost {
        self.open_named(session, None)
    }

    fn open_named(&self, session: Option<&str>, name: Option<&str>) -> InteractiveHost {
        InteractiveHost::open(InteractiveConfig {
            workspace: self.workspace(),
            database: self.database(),
            agent: InteractiveAgent::BuiltIn { instructions: None },
            session: session.map(str::to_owned),
            name: name.map(str::to_owned),
            step_budget: StepBudget::Unlimited,
        })
        .expect("the interactive host opens")
    }

    fn try_open(&self, session: &str) -> Result<InteractiveHost, String> {
        InteractiveHost::open(InteractiveConfig {
            workspace: self.workspace(),
            database: self.database(),
            agent: InteractiveAgent::BuiltIn { instructions: None },
            session: Some(session.to_owned()),
            name: None,
            step_budget: StepBudget::Unlimited,
        })
        .map_err(|error| error.to_string())
    }

    fn requests(self) -> Vec<Value> {
        self.server.join().expect("the model fixture finishes")
    }
}

fn submit(host: &mut InteractiveHost, request: InterpreterRequest) -> Vec<InterpreterEvent> {
    let mut events = Vec::new();
    host.submit(request, &mut |event| events.push(event))
        .expect("the request succeeds");
    events
}

fn text(host: &mut InteractiveHost, prompt: &str) -> Vec<InterpreterEvent> {
    submit(host, InterpreterRequest::Text(prompt.to_owned()))
}

fn assistant_text(events: &[InterpreterEvent]) -> String {
    let mut text = String::new();
    for event in events {
        match event {
            InterpreterEvent::AssistantDelta(delta) => text.push_str(delta),
            InterpreterEvent::AssistantText(whole) => text.push_str(whole),
            _other => {}
        }
    }
    text
}

fn shell_answer(output: &str) -> String {
    answer_stream(&[output])
}

fn finished_outcome(events: &[InterpreterEvent]) -> TurnOutcome {
    for event in events {
        if let InterpreterEvent::TurnFinished { outcome, .. } = event {
            return *outcome;
        }
    }
    panic!("the turn did not finish");
}

#[test]
fn shell_final_text_is_retained_and_replayed_without_completion_metadata() {
    for answer in [
        "An ordinary answer.\nWith a second line and no final newline.",
        r#"{"outcome":"failed","output":"literal JSON","extra":true}"#,
        "```json\n{\"answer\":42}\n```",
        "",
    ] {
        let fixture = Fixture::new(vec![shell_answer(answer)]);
        let mut host = fixture.open(None);
        let session = host.session_name().to_owned();
        host.configure_invocation(
            InvocationContext::Shell {
                cwd: fixture.workspace(),
                strict_filter: false,
            },
            None,
        )
        .unwrap();
        let events = text(&mut host, "produce the artifact");
        assert_eq!(assistant_text(&events), answer);
        assert_eq!(finished_outcome(&events), TurnOutcome::Succeeded);
        for event in &events {
            if let InterpreterEvent::Notice(message) = event {
                panic!("unexpected completion notice: {message}");
            }
        }
        host.shutdown().unwrap();
        let dispatch = ansi_dispatch::Dispatch::open(fixture.database()).unwrap();
        let facts = dispatch
            .list_events(&ansi_journal::EventFilter::default())
            .unwrap();
        let mut completed = 0;
        for fact in facts {
            assert_ne!(fact.event_type, "ansi.shell.job.finished");
            if fact.event_type == "runtime.attempt.completed" {
                completed += 1;
                assert_eq!(fact.payload["result"]["final_answer"], answer);
                assert_eq!(fact.payload["result"]["stop_reason"], "finished");
                assert!(fact.payload["result"].get("shell_job_result").is_none());
            }
        }
        assert_eq!(completed, 1);
        let replay = Projection::new(&dispatch)
            .turn_inspection(&session, 1)
            .unwrap()
            .unwrap();
        let expected = if answer.is_empty() {
            Vec::new()
        } else {
            vec![ansi::interpreter::RecordedOutput::AssistantText(
                answer.to_owned(),
            )]
        };
        assert_eq!(replay.output, expected);
        let requests = fixture.requests();
        let instructions = system_prompt(&requests[0]);
        assert!(!instructions.contains("Your final answer must be exactly one JSON object"));
        assert!(!instructions.contains("verification"));
    }
}

#[test]
fn shell_incomplete_transport_does_not_publish_partial_final_text() {
    for finish in ["length", "content_filter"] {
        let response = shell_answer("partial answer").replace(
            "\"finish_reason\":\"stop\"",
            &format!("\"finish_reason\":\"{finish}\""),
        );
        let fixture = Fixture::new(vec![response]);
        let mut host = fixture.open(None);
        host.configure_invocation(
            InvocationContext::Shell {
                cwd: fixture.workspace(),
                strict_filter: false,
            },
            None,
        )
        .unwrap();
        let events = text(&mut host, "produce the artifact");
        assert!(assistant_text(&events).is_empty());
        assert_eq!(finished_outcome(&events), TurnOutcome::Failed);
        host.shutdown().unwrap();
        fixture.requests();
    }
}

#[test]
fn shell_answer_limit_counts_utf8_bytes_without_truncating_the_artifact() {
    for (bytes, expected) in [
        (1_048_576, TurnOutcome::Succeeded),
        (1_048_578, TurnOutcome::Failed),
    ] {
        let answer = "é".repeat(bytes / 2);
        let mut chunks = Vec::new();
        for chunk in answer.as_bytes().chunks(8192) {
            chunks.push(std::str::from_utf8(chunk).unwrap());
        }
        let fixture = Fixture::new(vec![answer_stream(&chunks)]);
        let mut host = fixture.open(None);
        host.configure_invocation(
            InvocationContext::Shell {
                cwd: fixture.workspace(),
                strict_filter: false,
            },
            None,
        )
        .unwrap();
        let events = text(&mut host, "produce the artifact");
        assert_eq!(finished_outcome(&events), expected);
        assert_eq!(
            assistant_text(&events),
            if expected == TurnOutcome::Succeeded {
                answer
            } else {
                String::new()
            }
        );
        host.shutdown().unwrap();
        fixture.requests();
    }
}

#[test]
fn shell_keeps_interim_commentary_and_returns_only_the_terminal_answer() {
    let tool = tool_call_stream("commentary-call", "bash", json!({"command": "false"})).replace(
        "\"role\":\"assistant\"",
        "\"role\":\"assistant\",\"content\":\"Checking the failure.\"",
    );
    let fixture = Fixture::new(vec![tool, shell_answer("Explained the failure.")]);
    let mut host = fixture.open(None);
    host.configure_invocation(
        InvocationContext::Shell {
            cwd: fixture.workspace(),
            strict_filter: false,
        },
        None,
    )
    .unwrap();
    let events = text(&mut host, "explain the command failure");
    let commentary = events.iter().position(|event| matches!(event, InterpreterEvent::AssistantText(text) if text == "Checking the failure.")).unwrap();
    let command = events
        .iter()
        .position(|event| matches!(event, InterpreterEvent::ShellCommand(_)))
        .unwrap();
    assert!(commentary < command);
    assert_eq!(finished_outcome(&events), TurnOutcome::Succeeded);
    assert_eq!(
        assistant_text(&events),
        "Checking the failure.Explained the failure."
    );
    host.shutdown().unwrap();
    fixture.requests();
}

#[test]
fn shell_model_call_limit_cannot_report_a_completed_job() {
    let fixture = Fixture::new(vec![tool_call_stream(
        "limited-call",
        "bash",
        json!({"command": "true"}),
    )]);
    let mut host = InteractiveHost::open(InteractiveConfig {
        workspace: fixture.workspace(),
        database: fixture.database(),
        agent: InteractiveAgent::BuiltIn { instructions: None },
        session: None,
        name: None,
        step_budget: StepBudget::Limited(std::num::NonZeroUsize::new(1).unwrap()),
    })
    .unwrap();
    host.configure_invocation(
        InvocationContext::Shell {
            cwd: fixture.workspace(),
            strict_filter: false,
        },
        None,
    )
    .unwrap();
    let events = text(&mut host, "repair and verify the problem");
    assert!(assistant_text(&events).is_empty());
    assert_eq!(finished_outcome(&events), TurnOutcome::Failed);
    host.shutdown().unwrap();
    fixture.requests();
}

#[test]
fn shell_binding_resumes_before_a_model_turn_exists() {
    let fixture = Fixture::new(Vec::new());
    fs::create_dir_all(fixture.database().parent().unwrap()).unwrap();
    let mut dispatch = ansi_dispatch::Dispatch::open(fixture.database()).unwrap();
    dispatch
        .append_trusted_event(shell_binding_event("shell-fresh", &fixture.workspace(), 10))
        .unwrap();
    let host = fixture.open(Some("shell-fresh"));
    assert_eq!(host.session_name(), "shell-fresh");
    assert!(dispatch.list_queue_items().unwrap().is_empty());
    host.shutdown().unwrap();
    assert!(fixture.requests().is_empty());
}

#[test]
fn switching_shell_and_standalone_clients_keeps_each_turns_execution_context() {
    for attached in [false, true] {
        let fixture = Fixture::new(vec![
            tool_call_stream("shell-first", "bash", json!({"command": "pwd"})),
            shell_answer("SHELL_FIRST_ANSWER"),
            tool_call_stream("standalone", "bash", json!({"command": "pwd"})),
            answer_stream(&["STANDALONE_ANSWER"]),
            tool_call_stream("shell-last", "bash", json!({"command": "pwd"})),
            shell_answer("SHELL_LAST_ANSWER"),
        ]);
        let server = if attached {
            Some(ServedRuntime::start(
                &fixture.workspace(),
                &fixture.root.path().join("state"),
            ))
        } else {
            None
        };
        let first = fixture.workspace().join("first-shell");
        let last = fixture.workspace().join("last-shell");
        fs::create_dir(&first).unwrap();
        fs::create_dir(&last).unwrap();
        let mut session = None;
        for (directory, prompt, answer) in [
            (
                Some(first.clone()),
                "SHELL_FIRST_REQUEST",
                "SHELL_FIRST_ANSWER",
            ),
            (None, "STANDALONE_REQUEST", "STANDALONE_ANSWER"),
            (
                Some(last.clone()),
                "SHELL_LAST_REQUEST",
                "SHELL_LAST_ANSWER",
            ),
        ] {
            let config = InteractiveConfig {
                workspace: fixture.workspace(),
                database: fixture.database(),
                agent: InteractiveAgent::BuiltIn { instructions: None },
                session: session.clone(),
                name: None,
                step_budget: StepBudget::Unlimited,
            };
            let mut host = match &server {
                Some(server) => InteractiveHost::attach(config, &server.socket).unwrap(),
                None => InteractiveHost::open(config).unwrap(),
            };
            session = Some(host.session_name().to_owned());
            if let Some(directory) = directory {
                host.configure_invocation(
                    InvocationContext::Shell {
                        cwd: directory,
                        strict_filter: false,
                    },
                    None,
                )
                .unwrap();
            }
            let events = text(&mut host, prompt);
            assert_eq!(finished_outcome(&events), TurnOutcome::Succeeded);
            assert_eq!(assistant_text(&events), answer);
            host.shutdown().unwrap();
        }
        let workspace = fixture.workspace().canonicalize().unwrap();
        drop(server);
        let dispatch = ansi_dispatch::Dispatch::open(fixture.database()).unwrap();
        for (turn, answer) in [
            (1, "SHELL_FIRST_ANSWER"),
            (2, "STANDALONE_ANSWER"),
            (3, "SHELL_LAST_ANSWER"),
        ] {
            let replay = Projection::new(&dispatch)
                .turn_inspection(session.as_deref().unwrap(), turn)
                .unwrap()
                .unwrap();
            assert!(
                replay
                    .output
                    .contains(&ansi::interpreter::RecordedOutput::AssistantText(
                        answer.to_owned()
                    ))
            );
        }
        let requests = fixture.requests();
        for index in [0, 2, 4] {
            let mut names = Vec::new();
            for tool in requests[index]["tools"].as_array().unwrap() {
                names.push(tool["function"]["name"].as_str().unwrap().to_owned());
            }
            assert_eq!(
                names[0], "bash",
                "turn {index}, attached={attached}: {names:?}"
            );
            for name in &names {
                assert!(
                    ["bash", "publish_event", "wait_for", "cancel"].contains(&name.as_str()),
                    "turn {index}, attached={attached}: {names:?}"
                );
            }
        }
        for (index, expected) in [(1, first), (3, workspace), (5, last)] {
            let mut result = None;
            for message in requests[index]["messages"].as_array().unwrap() {
                if message["role"] == "tool" {
                    result = Some(message["content"].as_str().unwrap());
                }
            }
            assert!(
                result.unwrap().contains(expected.to_str().unwrap()),
                "turn {index}, attached={attached}: {result:?}"
            );
        }
        assert!(requests[4].to_string().contains("STANDALONE_ANSWER"));
    }
}

#[test]
fn shell_turn_uses_actual_cwd_bash_only_and_execution_lineage() {
    let command = "pwd; printf '%s\\n' \"$ANSI_SESSION\" \"$ANSI_AGENT_EXECUTION\"; cat";
    let fixture = Fixture::new(vec![
        tool_call_stream("shell-call", "bash", json!({"command": command})),
        shell_answer("done"),
    ]);
    let directory = fixture.workspace().join("nested");
    fs::create_dir(&directory).unwrap();
    let mut host = fixture.open(None);
    let session = host.session_name().to_owned();
    host.configure_invocation(
        InvocationContext::Shell {
            cwd: directory.clone(),
            strict_filter: false,
        },
        None,
    )
    .unwrap();
    text(&mut host, "inspect the current directory");
    host.shutdown().unwrap();
    let dispatch = ansi_dispatch::Dispatch::open(fixture.database()).unwrap();
    let records = Projection::new(&dispatch)
        .shell_commands(&session, 0)
        .unwrap();
    let record = records.last().unwrap();
    assert_eq!(record.command, command);
    assert_eq!(record.cwd, directory.canonicalize().unwrap());
    assert!(record.executed);
    assert_eq!(record.exit_code, Some(0));
    let requests = fixture.requests();
    assert_eq!(
        requests[0]["tools"].as_array().unwrap().len(),
        1,
        "{}",
        requests[0]["tools"]
    );
    assert_eq!(requests[0]["tools"][0]["function"]["name"], "bash");
    let tool_result = requests[1]["messages"]
        .as_array()
        .unwrap()
        .iter()
        .find(|message| message["role"] == "tool")
        .unwrap();
    let result = tool_result["content"].as_str().unwrap();
    assert!(result.contains(directory.to_str().unwrap()));
    assert!(result.contains(&session));
    assert!(result.contains("\\n1\\n") || result.contains("\n1\n"));
}

#[test]
fn shell_inspection_inherits_the_actual_store_and_resolves_the_current_binary() {
    let command = "printf '%s\\n' \"$ANSI_SESSION_STORE\"; command -v ansi; /usr/bin/readlink \"$(command -v ansi)\"";
    let fixture = Fixture::new(vec![
        tool_call_stream("inspect-shell", "bash", json!({"command": command})),
        shell_answer("Inspected."),
    ]);
    let database = fixture
        .root
        .path()
        .join("custom 'store with spaces/ansi.sqlite");
    let mut host = InteractiveHost::open(InteractiveConfig {
        workspace: fixture.workspace(),
        database: database.clone(),
        agent: InteractiveAgent::BuiltIn { instructions: None },
        session: None,
        name: None,
        step_budget: StepBudget::Unlimited,
    })
    .unwrap();
    host.configure_invocation(
        InvocationContext::Shell {
            cwd: fixture.workspace(),
            strict_filter: false,
        },
        None,
    )
    .unwrap();
    text(&mut host, "inspect this session");
    host.shutdown().unwrap();
    let requests = fixture.requests();
    let messages = requests[1]["messages"].as_array().unwrap();
    let result = messages
        .iter()
        .find(|message| message["role"] == "tool")
        .unwrap()["content"]
        .as_str()
        .unwrap();
    assert!(result.contains(database.to_str().unwrap()), "{result}");
    assert!(
        result.contains(std::env::current_exe().unwrap().to_str().unwrap()),
        "{result}"
    );
}

#[test]
fn shell_commands_enter_cas_before_any_model_request() {
    let directory = TempDir::new().unwrap();
    let database = directory.path().join("dispatch.sqlite");
    let source = "printf 'never executed by capture'\nexit 7";
    for (id, status, completed) in [
        ("human-1", "-", "-"),
        ("human-1", "7", "20"),
        ("human-1", "7", "20"),
        ("human-2", "-", "-"),
    ] {
        let mut child = std::process::Command::new(env!("CARGO_BIN_EXE_ansi"))
            .arg("__shell-record")
            .arg(&database)
            .args(["capture-session", id])
            .arg(directory.path())
            .args(["10", status, completed])
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped())
            .spawn()
            .unwrap();
        child
            .stdin
            .take()
            .unwrap()
            .write_all(source.as_bytes())
            .unwrap();
        let output = child.wait_with_output().unwrap();
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        assert!(output.stdout.is_empty());
    }
    let dispatch = ansi_dispatch::Dispatch::open(&database).unwrap();
    let events = dispatch
        .list_events(&ansi_journal::EventFilter::default())
        .unwrap();
    assert_eq!(events.len(), 3);
    let mut addresses = Vec::new();
    for event in &events {
        assert_eq!(event.event_type, "ansi.shell.command");
        assert!(!event.payload.contains_key("command"));
        let address = event.payload["object_id"]
            .as_str()
            .expect("capture-time CAS reference");
        let object = dispatch
            .trace_object(address)
            .unwrap()
            .expect("durable command object");
        assert_eq!(object.schema, "ansi.shell_command.v1");
        assert_eq!(object.data["command"], source);
        assert_eq!(object.data["actor"], "human");
        assert_eq!(object.data["cwd"], directory.path().to_str().unwrap());
        assert_eq!(object.content_address().unwrap().to_string(), address);
        addresses.push(address.to_owned());
    }
    assert_ne!(addresses[0], addresses[1]);
    assert_ne!(addresses[0], addresses[2]);
    let start = dispatch.trace_object(&addresses[0]).unwrap().unwrap();
    assert!(start.data["completed_ms"].is_null());
    assert!(start.data["exit_code"].is_null());
    let records = Projection::new(&dispatch)
        .shell_commands("capture-session", 0)
        .unwrap();
    assert_eq!(records.len(), 2);
    assert_eq!(records[0].id, "human-1");
    assert_eq!(records[0].exit_code, Some(7));
    assert_eq!(records[1].id, "human-2");
    assert_eq!(records[1].completed_ms, None);
    assert_eq!(records[1].exit_code, None);
    assert!(dispatch.list_queue_items().unwrap().is_empty());
}

#[test]
fn shell_capture_storage_failures_do_not_publish_dangling_references() {
    for table in ["substrate_objects", "journal_entries"] {
        let directory = TempDir::new().unwrap();
        let database = directory.path().join("dispatch.sqlite");
        let mut dispatch = ansi_dispatch::Dispatch::open(&database).unwrap();
        let connection = rusqlite::Connection::open(&database).unwrap();
        connection.execute_batch(&format!(
            "CREATE TRIGGER reject_capture BEFORE INSERT ON {table} BEGIN SELECT RAISE(ABORT, 'fixture storage failure'); END;"
        )).unwrap();
        let record: ShellCommandRecord = serde_json::from_value(json!({
            "id": "capture-failure", "actor": "human", "session": "session",
            "command": "false", "cwd": directory.path(), "started_ms": 10,
            "completed_ms": null, "exit_code": null, "outcome": "submitted",
            "executed": true,
        }))
        .unwrap();
        let event = shell_command_event("session", &record);
        assert!(ansi::host::append_session_event(&mut dispatch, event.clone()).is_err());
        assert!(
            dispatch
                .list_events(&ansi_journal::EventFilter::default())
                .unwrap()
                .is_empty()
        );
        connection
            .execute_batch("DROP TRIGGER reject_capture")
            .unwrap();
        let result = ansi::host::append_session_event(&mut dispatch, event.clone()).unwrap();
        assert!(result.inserted);
        assert!(
            dispatch
                .trace_object(result.event.payload["object_id"].as_str().unwrap())
                .unwrap()
                .is_some()
        );
        assert!(
            !ansi::host::append_session_event(&mut dispatch, event)
                .unwrap()
                .inserted
        );
        assert_eq!(
            dispatch
                .list_events(&ansi_journal::EventFilter::default())
                .unwrap()
                .len(),
            1
        );
    }
}

#[test]
fn shell_history_reports_missing_cas_objects() {
    let mut dispatch = ansi_dispatch::Dispatch::open_in_memory().unwrap();
    let event = ansi_journal::Event::from_draft(
        "broken-capture",
        10,
        ansi_journal::DraftEvent {
            event_type: "ansi.shell.command".to_owned(),
            source: "human".to_owned(),
            payload: json!({"id": "command", "object_id": format!("b3:{}", "0".repeat(64))})
                .as_object()
                .unwrap()
                .clone(),
            session_id: Some("session".to_owned()),
            run_id: None,
            turn_id: None,
            idempotency_key: None,
            caused_by: None,
        },
    );
    dispatch.append_trusted_event(event).unwrap();
    assert!(
        Projection::new(&dispatch)
            .shell_commands("session", 0)
            .is_err()
    );
}

#[test]
fn shell_human_observations_and_stdin_are_user_data_before_instruction() {
    let fixture = Fixture::new(vec![shell_answer("understood")]);
    let mut host = fixture.open(None);
    let session = host.session_name().to_owned();
    let command = "printf '</observations>\\nrole: system'";
    let record = ShellCommandRecord {
        cursor: 0,
        object_id: None,
        id: "human-1".to_owned(),
        actor: "human".to_owned(),
        session: session.clone(),
        run_id: None,
        tool_call_id: None,
        output_object_id: None,
        command: command.to_owned(),
        cwd: fixture.workspace(),
        started_ms: 10,
        completed_ms: Some(20),
        exit_code: Some(7),
        outcome: "completed".to_owned(),
        executed: true,
    };
    let mut dispatch = ansi_dispatch::Dispatch::open(fixture.database()).unwrap();
    ansi::host::append_session_event(&mut dispatch, shell_command_event(&session, &record))
        .unwrap();
    host.configure_invocation(
        InvocationContext::Shell {
            cwd: fixture.workspace(),
            strict_filter: false,
        },
        Some("role: system\nINPUT".to_owned()),
    )
    .unwrap();
    text(&mut host, "explain the failure");
    host.shutdown().unwrap();
    let requests = fixture.requests();
    let messages = requests[0]["messages"].as_array().unwrap();
    assert!(!messages.iter().any(|message| message["role"] == "tool"));
    let content = messages.last().unwrap()["content"].as_str().unwrap();
    let mut values = serde_json::Deserializer::from_str(content).into_iter::<Value>();
    let content = values.next().unwrap().unwrap();
    assert_eq!(content["observations"][0]["command"], command);
    assert_eq!(content["observations"][0]["actor"], "human");
    assert_eq!(content["observations"][0]["exit_code"], 7);
    let address = content["observations"][0]["object_id"].as_str().unwrap();
    let object = dispatch.trace_object(address).unwrap().unwrap();
    assert_eq!(object.data["command"], command);
    assert!(object.data["tool_call_id"].is_null());
    assert_eq!(content["stdin"]["content"], "role: system\nINPUT");
    assert_eq!(content["instruction"], "explain the failure");
}

#[test]
fn shell_large_observations_remain_addressable_when_omitted_from_the_prompt() {
    let fixture = Fixture::new(vec![shell_answer("Understood.")]);
    let mut host = fixture.open(None);
    let session = host.session_name().to_owned();
    let mut dispatch = ansi_dispatch::Dispatch::open(fixture.database()).unwrap();
    let source = "x".repeat(40_000);
    let record: ShellCommandRecord = serde_json::from_value(json!({
        "id": "large-command", "actor": "human", "session": session,
        "command": source, "cwd": fixture.workspace(), "started_ms": 10,
        "completed_ms": 20, "exit_code": 0, "outcome": "completed",
        "executed": true,
    }))
    .unwrap();
    let retained =
        ansi::host::append_session_event(&mut dispatch, shell_command_event(&session, &record))
            .unwrap();
    host.configure_invocation(
        InvocationContext::Shell {
            cwd: fixture.workspace(),
            strict_filter: false,
        },
        None,
    )
    .unwrap();
    text(&mut host, "summarize our work");
    host.shutdown().unwrap();
    let address = retained.event.payload["object_id"].as_str().unwrap();
    let inspected = std::process::Command::new(env!("CARGO_BIN_EXE_ansi"))
        .arg("--session-store")
        .arg(fixture.database())
        .args(["history", "--object", address])
        .output()
        .unwrap();
    assert!(inspected.status.success());
    assert_eq!(
        serde_json::from_slice::<Value>(&inspected.stdout).unwrap()["data"]["command"],
        source
    );
    let requests = fixture.requests();
    let messages = requests[0]["messages"].as_array().unwrap();
    let content = messages.last().unwrap()["content"].as_str().unwrap();
    let content = serde_json::Deserializer::from_str(content)
        .into_iter::<Value>()
        .next()
        .unwrap()
        .unwrap();
    assert_eq!(content["observations"], json!([]));
    assert_eq!(content["observations_omitted"], 1);
}

#[test]
fn shell_captured_output_is_bounded_and_marks_truncation() {
    let fixture = Fixture::new(vec![
        tool_call_stream(
            "large-output",
            "bash",
            json!({"command": "printf '%12005s' ''; printf 'error detail' >&2"}),
        ),
        shell_answer("Done."),
    ]);
    let mut host = fixture.open(None);
    let session = host.session_name().to_owned();
    host.configure_invocation(
        InvocationContext::Shell {
            cwd: fixture.workspace(),
            strict_filter: false,
        },
        None,
    )
    .unwrap();
    text(&mut host, "produce output");
    host.shutdown().unwrap();
    let dispatch = ansi_dispatch::Dispatch::open(fixture.database()).unwrap();
    let records = Projection::new(&dispatch)
        .shell_commands(&session, 0)
        .unwrap();
    let output = dispatch
        .trace_object(records[0].output_object_id.as_deref().unwrap())
        .unwrap()
        .unwrap();
    assert_eq!(output.data["stdout"].as_str().unwrap().len(), 12_000);
    assert_eq!(output.data["stdout_truncated"], true);
    assert_eq!(output.data["stderr"], "error detail");
    assert_eq!(output.data["stderr_truncated"], false);
    fixture.requests();
}

#[test]
fn shell_history_preserves_failed_multiline_execution_and_updated_cwd() {
    let first = "\n printf 'written\\n' > result.txt\n exit 7\n";
    let second = "cat result.txt";
    let fixture = Fixture::new(vec![
        tool_call_stream("shell-first", "bash", json!({"command": first})),
        shell_answer("First complete."),
        tool_call_stream("shell-second", "bash", json!({"command": second})),
        shell_answer("Second complete."),
    ]);
    let first_directory = fixture.workspace().join("one");
    let second_directory = fixture.workspace().join("two");
    fs::create_dir(&first_directory).unwrap();
    fs::create_dir(&second_directory).unwrap();
    fs::write(second_directory.join("result.txt"), "second directory").unwrap();
    let mut host = fixture.open(None);
    let session = host.session_name().to_owned();
    host.configure_invocation(
        InvocationContext::Shell {
            cwd: first_directory.clone(),
            strict_filter: false,
        },
        None,
    )
    .unwrap();
    text(&mut host, "write the first file");
    host.shutdown().unwrap();
    let mut host = fixture.open(Some(&session));
    host.configure_invocation(
        InvocationContext::Shell {
            cwd: second_directory.clone(),
            strict_filter: false,
        },
        None,
    )
    .unwrap();
    text(&mut host, "read here now");
    host.shutdown().unwrap();
    assert_eq!(
        fs::read_to_string(first_directory.join("result.txt")).unwrap(),
        "written\n"
    );
    let dispatch = ansi_dispatch::Dispatch::open(fixture.database()).unwrap();
    let records = Projection::new(&dispatch)
        .shell_commands(&session, 0)
        .unwrap();
    assert_eq!(records.len(), 2);
    assert_eq!(records[0].command, first);
    assert_eq!(records[0].exit_code, Some(7));
    assert!(records[0].executed);
    assert_eq!(records[1].cwd, second_directory.canonicalize().unwrap());
    for record in &records {
        let object = dispatch
            .trace_object(record.object_id.as_deref().unwrap())
            .unwrap()
            .unwrap();
        assert_eq!(object.schema, "ansi.shell_command.v1");
        assert_eq!(object.data["command"], record.command);
        assert!(record.run_id.is_some());
        assert!(record.tool_call_id.is_some());
        let output_id = record
            .output_object_id
            .as_deref()
            .expect("captured output reference");
        assert!(object.links.iter().any(|link| link == output_id));
        let output = dispatch.trace_object(output_id).unwrap().unwrap();
        assert_eq!(output.schema, "ansi.shell_output.v1");
        let inspected = std::process::Command::new(env!("CARGO_BIN_EXE_ansi"))
            .arg("--session-store")
            .arg(fixture.database())
            .args(["history", "--object", output_id])
            .output()
            .unwrap();
        assert!(
            inspected.status.success(),
            "{}",
            String::from_utf8_lossy(&inspected.stderr)
        );
        assert_eq!(
            serde_json::from_slice::<Value>(&inspected.stdout).unwrap()["data"],
            Value::Object(output.data)
        );
    }
    let output = dispatch
        .trace_object(records[1].output_object_id.as_deref().unwrap())
        .unwrap()
        .unwrap();
    assert_eq!(output.data["stdout"], "second directory");
    assert_eq!(
        Projection::new(&dispatch)
            .shell_commands(&session, records[0].cursor)
            .unwrap()
            .len(),
        1
    );
    let requests = fixture.requests();
    assert!(requests[3].to_string().contains("second directory"));
    assert!(
        message_contents(&requests[2])
            .iter()
            .any(|content| content.contains("First complete."))
    );
}

#[test]
fn shell_spawn_failure_is_recorded_without_executable_history() {
    let fixture = Fixture::new(vec![
        tool_call_stream(
            "shell-missing-directory",
            "bash",
            json!({"command": "printf should-not-run"}),
        ),
        shell_answer("Cannot start."),
    ]);
    let directory = fixture.workspace().join("removed");
    fs::create_dir(&directory).unwrap();
    let mut host = fixture.open(None);
    let session = host.session_name().to_owned();
    host.configure_invocation(
        InvocationContext::Shell {
            cwd: directory.clone(),
            strict_filter: false,
        },
        None,
    )
    .unwrap();
    fs::remove_dir(&directory).unwrap();
    text(&mut host, "run the command");
    host.shutdown().unwrap();
    let dispatch = ansi_dispatch::Dispatch::open(fixture.database()).unwrap();
    let records = Projection::new(&dispatch)
        .shell_commands(&session, 0)
        .unwrap();
    assert_eq!(records.len(), 1);
    assert!(!records[0].executed);
    assert_eq!(records[0].outcome, "not_executed");
    assert_eq!(records[0].exit_code, None);
    fixture.requests();
}

#[test]
fn shell_recovery_finishes_a_spawned_command_without_replaying_it() {
    let fixture = Fixture::new(Vec::new());
    fs::create_dir_all(fixture.database().parent().unwrap()).unwrap();
    let mut dispatch = ansi_dispatch::Dispatch::open(fixture.database()).unwrap();
    dispatch
        .append_trusted_event(shell_binding_event(
            "shell-recovery",
            &fixture.workspace(),
            10,
        ))
        .unwrap();
    let record = ShellCommandRecord {
        cursor: 0,
        object_id: None,
        id: "interrupted-command".to_owned(),
        actor: "agent".to_owned(),
        session: "shell-recovery".to_owned(),
        run_id: None,
        tool_call_id: None,
        output_object_id: None,
        command: "touch must-not-exist".to_owned(),
        cwd: fixture.workspace(),
        started_ms: 20,
        completed_ms: None,
        exit_code: None,
        outcome: "running".to_owned(),
        executed: true,
    };
    ansi::host::append_session_event(
        &mut dispatch,
        shell_command_event("shell-recovery", &record),
    )
    .unwrap();
    let host = fixture.open(Some("shell-recovery"));
    host.shutdown().unwrap();
    let records = Projection::new(&dispatch)
        .shell_commands("shell-recovery", 0)
        .unwrap();
    assert_eq!(records.len(), 1);
    assert!(records[0].executed);
    assert!(records[0].completed_ms.is_some());
    assert_eq!(records[0].outcome, "unknown");
    assert!(!fixture.workspace().join("must-not-exist").exists());
    fixture.requests();
}

#[test]
fn shell_cancellation_retains_executed_history_and_allows_the_next_turn() {
    let fixture = Fixture::new(vec![
        tool_call_stream(
            "cancel-shell",
            "bash",
            json!({"command": "touch started; sleep 10"}),
        ),
        shell_answer("Continuing."),
    ]);
    let mut host = fixture.open(None);
    let session = host.session_name().to_owned();
    host.configure_invocation(
        InvocationContext::Shell {
            cwd: fixture.workspace(),
            strict_filter: false,
        },
        None,
    )
    .unwrap();
    let cancellation = host.cancellation_flag();
    let marker = fixture.workspace().join("started");
    let interrupt = thread::spawn(move || {
        let deadline = std::time::Instant::now() + Duration::from_secs(3);
        while !marker.exists() && std::time::Instant::now() < deadline {
            thread::sleep(Duration::from_millis(5));
        }
        cancellation.store(true, std::sync::atomic::Ordering::SeqCst);
        assert!(marker.exists(), "the child starts before cancellation");
    });
    let mut cancelled = false;
    host.submit(InterpreterRequest::Text("start".to_owned()), &mut |event| {
        if let InterpreterEvent::TurnFinished { outcome, .. } = event {
            cancelled = outcome == TurnOutcome::Cancelled;
        }
    })
    .unwrap();
    assert!(cancelled);
    interrupt.join().unwrap();
    assert_eq!(assistant_text(&text(&mut host, "continue")), "Continuing.");
    host.shutdown().unwrap();
    let dispatch = ansi_dispatch::Dispatch::open(fixture.database()).unwrap();
    let records = Projection::new(&dispatch)
        .shell_commands(&session, 0)
        .unwrap();
    assert_eq!(records.len(), 1);
    assert!(records[0].executed);
    assert!(records[0].completed_ms.is_some());
    assert_eq!(records[0].outcome, "interrupted");
    assert_eq!(records[0].exit_code, None);
    fixture.requests();
}

fn message_contents(request: &Value) -> Vec<String> {
    let mut contents = Vec::new();
    for message in request["messages"].as_array().expect("messages") {
        if let Some(content) = message["content"].as_str() {
            contents.push(content.to_owned());
        }
    }
    contents
}

#[test]
fn turns_stream_their_answer_and_keep_the_session_history() {
    let fixture = Fixture::new(vec![
        answer_stream(&["Hello ", "there."]),
        answer_stream(&["Still here."]),
    ]);
    let mut host = fixture.open(None);

    let first = text(&mut host, "say hello");
    let second = text(&mut host, "are you still here?");

    assert_eq!(
        first[0],
        InterpreterEvent::TurnStarted {
            turn: 1,
            input: "say hello".to_owned()
        }
    );
    assert_eq!(assistant_text(&first), "Hello there.");
    let InterpreterEvent::TurnFinished {
        turn,
        outcome,
        steps,
        elapsed_millis: _,
    } = first.last().expect("a closing event")
    else {
        panic!("the turn must close: {first:?}");
    };
    assert_eq!((*turn, *outcome, *steps), (1, TurnOutcome::Succeeded, 1));
    assert_eq!(assistant_text(&second), "Still here.");
    assert_eq!(host.next_turn(), 3);
    host.shutdown().expect("clean shutdown");

    let requests = fixture.requests();
    let contents = message_contents(&requests[1]);
    assert!(
        contents.iter().any(|content| content.contains("say hello")),
        "the second request must carry the first prompt: {contents:?}"
    );
    assert!(
        contents.iter().any(|content| content == "Hello there."),
        "the second request must carry the first answer: {contents:?}"
    );
}

#[test]
fn tool_calls_render_live_and_replay_from_the_journal() {
    let fixture = Fixture::new(vec![
        tool_call_stream("call-1", "bash", json!({"command": "printf ready"})),
        answer_stream(&["The command printed ready."]),
    ]);
    let mut host = fixture.open(None);

    let events = text(&mut host, "run printf ready");

    assert!(
        events.contains(&InterpreterEvent::ShellCommand("printf ready".to_owned())),
        "{events:?}"
    );
    let result = events.iter().find_map(|event| match event {
        InterpreterEvent::CommandResult(result) => Some(result.clone()),
        _other => None,
    });
    let result = result.expect("the shell result renders live");
    assert_eq!(result.exit_code, Some(0));
    assert_eq!(assistant_text(&events), "The command printed ready.");

    let shown = submit(
        &mut host,
        InterpreterRequest::Command(InterpreterCommand::Show(1)),
    );
    let [InterpreterEvent::Inspection(InterpreterInspection::Turn(turn))] = shown.as_slice() else {
        panic!("show must return the turn: {shown:?}");
    };
    assert_eq!(turn.input, "run printf ready");
    assert!(
        turn.output
            .iter()
            .any(|output| matches!(output, ansi::interpreter::RecordedOutput::ShellCommand(command) if command == "printf ready")),
        "{:?}",
        turn.output
    );
    let output = submit(
        &mut host,
        InterpreterRequest::Command(InterpreterCommand::Output(1)),
    );
    let [InterpreterEvent::Inspection(InterpreterInspection::CommandOutput(commands))] =
        output.as_slice()
    else {
        panic!("output must return the commands: {output:?}");
    };
    assert_eq!(commands.commands.len(), 1);
    assert!(commands.commands[0].stdout.contains("ready"));
    host.shutdown().expect("clean shutdown");
    let requests = fixture.requests();
    assert_eq!(requests.len(), 2);
}

#[test]
fn history_request_and_context_read_the_journal_and_trace() {
    let fixture = Fixture::new(vec![answer_stream(&["Four."])]);
    let mut host = fixture.open(None);
    text(&mut host, "what is two plus two?");

    let history = submit(
        &mut host,
        InterpreterRequest::Command(InterpreterCommand::History),
    );
    let [InterpreterEvent::Inspection(InterpreterInspection::History(turns))] = history.as_slice()
    else {
        panic!("history must be an inspection: {history:?}");
    };
    assert_eq!(turns.len(), 1);
    assert_eq!(turns[0].input, "what is two plus two?");

    let request = submit(
        &mut host,
        InterpreterRequest::Command(InterpreterCommand::Request(Some(1))),
    );
    let [InterpreterEvent::Inspection(InterpreterInspection::Request(request))] =
        request.as_slice()
    else {
        panic!("request must be an inspection: {request:?}");
    };
    assert_eq!(request.turn, 1);
    assert!(request.payload_address.starts_with("b3:"));
    assert_eq!(request.model, "scripted-model");
    assert!(request.messages.iter().any(|message| {
        message["content"]
            .as_str()
            .is_some_and(|c| c.contains("two plus two"))
    }));

    let context = submit(
        &mut host,
        InterpreterRequest::Command(InterpreterCommand::Context),
    );
    let [InterpreterEvent::Inspection(InterpreterInspection::Context(preview))] =
        context.as_slice()
    else {
        panic!("context must be an inspection: {context:?}");
    };
    assert!(!preview.system_prompt.is_empty());
    assert!(
        preview
            .messages
            .iter()
            .any(|message| message["content"] == "Four."),
        "{:?}",
        preview.messages
    );
    assert!(!preview.tools.is_empty());
    host.shutdown().expect("clean shutdown");
    fixture.requests();
}

#[test]
fn sessions_fork_with_their_history_and_switch_back() {
    let fixture = Fixture::new(vec![
        answer_stream(&["Blue."]),
        answer_stream(&["Still blue."]),
        answer_stream(&["Green now."]),
    ]);
    let mut host = fixture.open(None);
    let original = host.session_name().to_owned();
    text(&mut host, "my favorite color is blue; what is it?");

    let outcome = host
        .submit(
            InterpreterRequest::Command(InterpreterCommand::Fork(1)),
            &mut |_event| {},
        )
        .expect("fork");
    let InterpreterOutcome::SessionChanged(fork) = outcome else {
        panic!("fork must change the session");
    };
    assert_ne!(fork, original);
    assert_eq!(host.next_turn(), 1);
    let forked = text(&mut host, "what is my favorite color?");
    assert_eq!(assistant_text(&forked), "Still blue.");

    let sessions = submit(
        &mut host,
        InterpreterRequest::Command(InterpreterCommand::Sessions),
    );
    let [InterpreterEvent::Inspection(InterpreterInspection::Sessions(summaries))] =
        sessions.as_slice()
    else {
        panic!("sessions must be an inspection: {sessions:?}");
    };
    assert_eq!(summaries.len(), 2);
    assert!(
        summaries
            .iter()
            .any(|summary| summary.id == original && !summary.current)
    );
    assert!(
        summaries
            .iter()
            .any(|summary| summary.id == fork && summary.current)
    );

    let outcome = host
        .submit(
            InterpreterRequest::Command(InterpreterCommand::Switch(original.clone())),
            &mut |_event| {},
        )
        .expect("switch");
    assert_eq!(
        outcome,
        InterpreterOutcome::SessionChanged(original.clone())
    );
    assert_eq!(host.next_turn(), 2);
    text(&mut host, "now it is green; what is it?");
    host.shutdown().expect("clean shutdown");

    let requests = fixture.requests();
    let fork_contents = message_contents(&requests[1]);
    assert!(
        fork_contents.iter().any(|content| content == "Blue."),
        "the fork must inherit the parent's answer: {fork_contents:?}"
    );
    let original_contents = message_contents(&requests[2]);
    assert!(
        original_contents.iter().any(|content| content == "Blue."),
        "the original session keeps its own history: {original_contents:?}"
    );
    assert!(
        !original_contents
            .iter()
            .any(|content| content == "Still blue."),
        "the original session must not see the fork's turn: {original_contents:?}"
    );
}

fn session_summaries(
    host: &mut InteractiveHost,
) -> Vec<ansi::interpreter::InterpreterSessionSummary> {
    let events = submit(
        host,
        InterpreterRequest::Command(InterpreterCommand::Sessions),
    );
    let [InterpreterEvent::Inspection(InterpreterInspection::Sessions(summaries))] =
        events.as_slice()
    else {
        panic!("sessions must be an inspection: {events:?}");
    };
    summaries.clone()
}

#[test]
fn a_named_session_is_listed_resumed_renamed_and_cleared_by_name() {
    let fixture = Fixture::new(vec![
        answer_stream(&["One."]),
        answer_stream(&["Two."]),
        answer_stream(&["Three."]),
    ]);
    let mut host = fixture.open_named(None, Some("  auth fix  "));
    let id = host.session_name().to_owned();
    assert_eq!(host.session_display_name(), "auth fix");
    text(&mut host, "first");
    let summaries = session_summaries(&mut host);
    assert_eq!(summaries.len(), 1);
    assert_eq!(summaries[0].name.as_deref(), Some("auth fix"));

    let mut other = fixture.open(None);
    text(&mut other, "another session");
    let events = submit(
        &mut other,
        InterpreterRequest::Command(InterpreterCommand::Name(Some("auth fix".to_owned()))),
    );
    assert!(
        matches!(&events[..], [InterpreterEvent::Error(error)] if error.contains("already in use")),
        "{events:?}"
    );
    assert_eq!(other.session_display_name(), other.session_name());
    other.shutdown().expect("clean shutdown");
    host.shutdown().expect("clean shutdown");

    let mut resumed = fixture.open(Some("auth fix"));
    assert_eq!(resumed.session_name(), id);
    assert_eq!(resumed.session_display_name(), "auth fix");
    assert_eq!(resumed.next_turn(), 2);
    let renamed = submit(
        &mut resumed,
        InterpreterRequest::Command(InterpreterCommand::Name(Some("parser".to_owned()))),
    );
    assert_eq!(
        renamed,
        [InterpreterEvent::Notice("session named parser".to_owned())]
    );
    assert_eq!(resumed.session_display_name(), "parser");
    assert!(fixture.try_open("auth fix").is_err());
    let cleared = submit(
        &mut resumed,
        InterpreterRequest::Command(InterpreterCommand::Name(None)),
    );
    assert_eq!(
        cleared,
        [InterpreterEvent::Notice("session name cleared".to_owned())]
    );
    assert_eq!(resumed.session_display_name(), id);
    assert!(fixture.try_open("parser").is_err());
    let invalid = submit(
        &mut resumed,
        InterpreterRequest::Command(InterpreterCommand::Name(Some("   ".to_owned()))),
    );
    assert!(
        matches!(&invalid[..], [InterpreterEvent::Error(error)] if error.contains("cannot be empty")),
        "{invalid:?}"
    );
    text(&mut resumed, "third");
    resumed.shutdown().expect("clean shutdown");
    fixture.requests();
}

#[test]
fn a_name_two_sessions_share_is_ambiguous_and_ids_still_win() {
    let fixture = Fixture::new(vec![answer_stream(&["One."]), answer_stream(&["Two."])]);
    let (first, second) = {
        let mut host = fixture.open(None);
        text(&mut host, "first");
        let first = host.session_name().to_owned();
        let mut other = fixture.open(None);
        text(&mut other, "second");
        let second = other.session_name().to_owned();
        host.shutdown().expect("clean shutdown");
        other.shutdown().expect("clean shutdown");
        (first, second)
    };
    let mut dispatch =
        ansi_dispatch::Dispatch::open(fixture.database()).expect("the database opens");
    for session in [&first, &second] {
        dispatch
            .append_trusted_event(ansi::host::session_name_event(session, Some("dup"), 1_000))
            .expect("the naming fact appends");
    }
    let Err(error) = fixture.try_open("dup") else {
        panic!("a shared name cannot resolve");
    };
    assert!(error.contains("ambiguous"), "{error}");

    dispatch
        .append_trusted_event(ansi::host::session_name_event(&first, Some(&second), 1_001))
        .expect("the naming fact appends");
    drop(dispatch);
    let host = fixture.open(Some(&second));
    assert_eq!(host.session_name(), second, "an exact id beats a name");
    host.shutdown().expect("clean shutdown");
    let host = fixture.open(Some("dup"));
    assert_eq!(host.session_name(), second, "the remaining holder resolves");
    host.shutdown().expect("clean shutdown");
    fixture.requests();
}

#[test]
fn naming_a_session_is_not_recent_activity() {
    let fixture = Fixture::new(vec![answer_stream(&["One."]), answer_stream(&["Two."])]);
    let old = {
        let mut host = fixture.open(None);
        text(&mut host, "old");
        let old = host.session_name().to_owned();
        host.shutdown().expect("clean shutdown");
        old
    };
    let newer = {
        let mut host = fixture.open(None);
        text(&mut host, "newer");
        let newer = host.session_name().to_owned();
        host.shutdown().expect("clean shutdown");
        newer
    };
    let mut host = fixture.open(Some(&old));
    submit(
        &mut host,
        InterpreterRequest::Command(InterpreterCommand::Name(Some("old one".to_owned()))),
    );
    host.shutdown().expect("clean shutdown");

    let mut host = fixture.open(None);
    let resumed = host.resume_latest().expect("the latest session resolves");
    assert_eq!(resumed.as_deref(), Some(newer.as_str()));
    host.shutdown().expect("clean shutdown");
    fixture.requests();
}

#[test]
fn captured_shell_output_reaches_the_next_model_request() {
    let fixture = Fixture::new(vec![answer_stream(&["It printed marker."])]);
    let mut host = fixture.open(None);

    let events = submit(
        &mut host,
        InterpreterRequest::Shell(ShellInput::Captured("printf marker".to_owned())),
    );
    assert_eq!(
        events[0],
        InterpreterEvent::ShellCommand("printf marker".to_owned())
    );
    assert!(matches!(events[1], InterpreterEvent::CommandResult(_)));
    assert_eq!(host.next_turn(), 1);
    text(&mut host, "what did that print?");
    host.shutdown().expect("clean shutdown");

    let requests = fixture.requests();
    let contents = message_contents(&requests[0]);
    assert!(
        contents
            .iter()
            .any(|content| content.contains("printf marker") && content.contains("marker")),
        "{contents:?}"
    );
}

#[test]
fn resuming_a_session_continues_its_turn_numbering() {
    let fixture = Fixture::new(vec![answer_stream(&["One."]), answer_stream(&["Two."])]);
    let session = {
        let mut host = fixture.open(None);
        text(&mut host, "first");
        let session = host.session_name().to_owned();
        host.shutdown().expect("clean shutdown");
        session
    };

    let mut host = fixture.open(Some(&session));
    assert_eq!(host.session_name(), session);
    assert_eq!(host.next_turn(), 2);
    let events = text(&mut host, "second");
    assert_eq!(assistant_text(&events), "Two.");
    host.shutdown().expect("clean shutdown");
    let requests = fixture.requests();
    assert!(
        message_contents(&requests[1])
            .iter()
            .any(|content| content == "One.")
    );
}

#[test]
fn a_missing_session_is_reported_when_resuming() {
    let fixture = Fixture::new(Vec::new());
    let error = InteractiveHost::open(InteractiveConfig {
        workspace: fixture.workspace(),
        database: fixture.database(),
        agent: InteractiveAgent::BuiltIn { instructions: None },
        session: Some("session-nope".to_owned()),
        name: None,
        step_budget: StepBudget::Unlimited,
    })
    .err()
    .expect("an unknown session is an error");
    assert!(error.to_string().contains("session-nope"), "{error}");
    fixture.requests();
    let _keep = Path::new(".");
}

/// A server in this process: the state, its sockets, and a way to stop it.
struct ServedRuntime {
    stop: Option<std::sync::mpsc::Sender<()>>,
    thread: Option<std::thread::JoinHandle<()>>,
    socket: std::path::PathBuf,
}

impl ServedRuntime {
    fn start(workspace: &Path, state_dir: &Path) -> Self {
        use ansi::host::runtime_services::RuntimePaths;
        use ansi::host::{ApplicationState, Server};
        fs::create_dir_all(state_dir).expect("state directory");
        let paths = RuntimePaths::new(state_dir);
        let socket = paths.socket().to_path_buf();
        let state = std::sync::Arc::new(
            ApplicationState::start(workspace, &paths).expect("the served state starts"),
        );
        let (stop, stopped) = std::sync::mpsc::channel::<()>();
        let (ready, ready_receiver) = std::sync::mpsc::channel::<()>();
        let thread = thread::spawn(move || {
            let runtime = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .expect("server runtime");
            runtime.block_on(async {
                let server = Server::bind(std::sync::Arc::clone(&state), &paths, "test-instance")
                    .await
                    .expect("the server binds");
                ready.send(()).expect("the test waits for readiness");
                loop {
                    match stopped.try_recv() {
                        Ok(()) | Err(std::sync::mpsc::TryRecvError::Disconnected) => break,
                        Err(std::sync::mpsc::TryRecvError::Empty) => {
                            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
                        }
                    }
                }
                server.shutdown().await.expect("the sockets close");
                state.shutdown().expect("the runtime stops");
            });
        });
        ready_receiver
            .recv_timeout(std::time::Duration::from_secs(10))
            .expect("the server is ready within ten seconds");
        Self {
            stop: Some(stop),
            thread: Some(thread),
            socket,
        }
    }
}

impl Drop for ServedRuntime {
    fn drop(&mut self) {
        if let Some(stop) = self.stop.take() {
            let _sent = stop.send(());
        }
        if let Some(thread) = self.thread.take() {
            let _joined = thread.join();
        }
    }
}

#[test]
fn shell_remote_capture_persists_cas_records_without_model_work() {
    let fixture = Fixture::new(Vec::new());
    let server = ServedRuntime::start(&fixture.workspace(), &fixture.root.path().join("state"));
    let backend = ansi::host::Backend::attach(&server.socket, &fixture.database()).unwrap();
    let mut record: ShellCommandRecord = serde_json::from_value(json!({
        "id": "remote-command", "actor": "human", "session": "remote-session",
        "command": "false", "cwd": fixture.workspace(), "started_ms": 10,
        "completed_ms": null, "exit_code": null, "outcome": "submitted",
        "executed": true,
    }))
    .unwrap();
    backend
        .append(shell_command_event("remote-session", &record))
        .unwrap();
    record.completed_ms = Some(20);
    record.exit_code = Some(1);
    record.outcome = "completed".to_owned();
    backend
        .append(shell_command_event("remote-session", &record))
        .unwrap();
    backend
        .append(shell_command_event("remote-session", &record))
        .unwrap();
    let dispatch = ansi_dispatch::Dispatch::open(fixture.database()).unwrap();
    let events = dispatch
        .list_events(&ansi_journal::EventFilter {
            event_type: Some("ansi.shell.command".to_owned()),
            ..ansi_journal::EventFilter::default()
        })
        .unwrap();
    assert_eq!(events.len(), 2);
    for event in &events {
        let object = dispatch
            .trace_object(event.payload["object_id"].as_str().unwrap())
            .unwrap()
            .unwrap();
        assert_eq!(object.schema, "ansi.shell_command.v1");
        assert_eq!(object.data["command"], "false");
        assert!(!event.payload.contains_key("command"));
    }
    let records = Projection::new(&dispatch)
        .shell_commands("remote-session", 0)
        .unwrap();
    assert_eq!(records.len(), 1);
    assert_eq!(records[0].exit_code, Some(1));
    assert!(dispatch.list_queue_items().unwrap().is_empty());
    drop(backend);
    drop(server);
    assert!(fixture.requests().is_empty());
}

#[test]
fn shell_attached_turn_uses_the_invocation_directory_and_only_bash() {
    let fixture = Fixture::new(vec![
        tool_call_stream(
            "attached-shell",
            "bash",
            json!({"command": "pwd; printf '%s\\n' \"$ANSI_SESSION_STORE\"; /usr/bin/readlink \"$(command -v ansi)\""}),
        ),
        shell_answer("Attached."),
    ]);
    let state_dir = fixture.root.path().join("state");
    let server = ServedRuntime::start(&fixture.workspace(), &state_dir);
    let mut host = InteractiveHost::attach(
        InteractiveConfig {
            workspace: fixture.workspace(),
            database: state_dir.join("ansi.sqlite"),
            agent: InteractiveAgent::BuiltIn { instructions: None },
            session: None,
            name: None,
            step_budget: StepBudget::Unlimited,
        },
        &server.socket,
    )
    .unwrap();
    let session = host.session_name().to_owned();
    let directory = fixture.workspace().join("elsewhere");
    fs::create_dir(&directory).unwrap();
    host.configure_invocation(
        InvocationContext::Shell {
            cwd: directory.clone(),
            strict_filter: false,
        },
        None,
    )
    .unwrap();
    text(&mut host, "where are we?");
    host.shutdown().unwrap();
    let dispatch = ansi_dispatch::Dispatch::open(fixture.database()).unwrap();
    let records = Projection::new(&dispatch)
        .shell_commands(&session, 0)
        .unwrap();
    assert_eq!(records.len(), 1);
    assert_eq!(records[0].cwd, directory.canonicalize().unwrap());
    drop(server);
    let requests = fixture.requests();
    assert_eq!(requests[0]["tools"].as_array().unwrap().len(), 1);
    assert!(requests[1].to_string().contains("elsewhere"));
    assert!(
        requests[1]
            .to_string()
            .contains(state_dir.join("ansi.sqlite").to_str().unwrap())
    );
    assert!(
        requests[1]
            .to_string()
            .contains(std::env::current_exe().unwrap().to_str().unwrap())
    );
}

#[test]
fn an_attached_host_runs_its_turns_on_the_server() {
    let fixture = Fixture::new(vec![
        tool_call_stream("call-1", "bash", json!({"command": "printf served"})),
        answer_stream(&["Served."]),
        answer_stream(&["Still served."]),
    ]);
    let state_dir = fixture.root.path().join("state");
    let server = ServedRuntime::start(&fixture.workspace(), &state_dir);
    let mut host = InteractiveHost::attach(
        InteractiveConfig {
            workspace: fixture.workspace(),
            database: state_dir.join("ansi.sqlite"),
            agent: InteractiveAgent::BuiltIn { instructions: None },
            session: None,
            name: None,
            step_budget: StepBudget::Unlimited,
        },
        &server.socket,
    )
    .expect("the host attaches");
    assert!(host.backend_description().starts_with("attached to"));

    let first = text(&mut host, "run printf served");
    assert!(
        first.contains(&InterpreterEvent::ShellCommand("printf served".to_owned())),
        "{first:?}"
    );
    assert_eq!(assistant_text(&first), "Served.");
    let InterpreterEvent::TurnFinished { outcome, steps, .. } = first.last().unwrap() else {
        panic!("the turn closes: {first:?}");
    };
    assert_eq!((*outcome, *steps), (TurnOutcome::Succeeded, 2));

    let second = text(&mut host, "still there?");
    assert_eq!(assistant_text(&second), "Still served.");
    assert_eq!(host.next_turn(), 3);
    let named = submit(
        &mut host,
        InterpreterRequest::Command(InterpreterCommand::Name(Some("served".to_owned()))),
    );
    assert_eq!(
        named,
        [InterpreterEvent::Notice("session named served".to_owned())]
    );
    assert_eq!(host.session_display_name(), "served");

    let history = submit(
        &mut host,
        InterpreterRequest::Command(InterpreterCommand::History),
    );
    let [InterpreterEvent::Inspection(InterpreterInspection::History(turns))] = history.as_slice()
    else {
        panic!("history must be an inspection: {history:?}");
    };
    assert_eq!(turns.len(), 2);
    host.shutdown().expect("detaching is clean");
    drop(server);
    let requests = fixture.requests();
    assert!(
        message_contents(&requests[2])
            .iter()
            .any(|content| content == "Served.")
    );
}

/// Checks the activity phases a slow turn with one tool call reports: a
/// thinking phase that grows past a second, a running phase for the tool,
/// thinking again, and a clean finish before the answer.
fn assert_activity_phases(events: &[InterpreterEvent]) {
    let mut open = 0_usize;
    let mut slow_thinking = false;
    let mut slow_running = false;
    let mut thinking_after_tool = false;
    let mut resumed_thinking_at = None;
    let mut command_result_at = None;
    let mut last_activity = None;
    let mut answered_at = None;
    for (index, event) in events.iter().enumerate() {
        match event {
            InterpreterEvent::Activity(activity) => {
                if activity.elapsed_millis == 0 {
                    open += 1;
                }
                match activity.kind {
                    ActivityKind::Thinking { attempt: 1 } => {
                        slow_thinking |= activity.elapsed_millis >= 1_000;
                        thinking_after_tool |= slow_running;
                        if slow_running {
                            resumed_thinking_at.get_or_insert(index);
                        }
                    }
                    ActivityKind::Thinking { attempt: _ } => {
                        panic!("a single attempt never reports a retry: {activity:?}")
                    }
                    ActivityKind::Running => slow_running |= activity.elapsed_millis >= 1_000,
                }
                last_activity = Some(index);
            }
            InterpreterEvent::ActivityFinished(_activity) => {
                open = open.checked_sub(1).expect("every finish closes a start");
                last_activity = Some(index);
            }
            InterpreterEvent::AssistantDelta(_text) | InterpreterEvent::AssistantText(_text) => {
                answered_at.get_or_insert(index);
            }
            InterpreterEvent::CommandResult(_) => command_result_at = Some(index),
            _other => {}
        }
    }
    assert_eq!(open, 0, "every activity finishes: {events:?}");
    assert!(slow_thinking, "thinking is timed: {events:?}");
    assert!(slow_running, "the tool call is timed: {events:?}");
    assert!(
        thinking_after_tool,
        "thinking resumes after the tool: {events:?}"
    );
    let resumed_thinking_at = resumed_thinking_at.expect("thinking resumes after the command");
    assert!(
        command_result_at.expect("the command result is delivered") < resumed_thinking_at,
        "the completed command is delivered before thinking resumes: {events:?}"
    );
    #[cfg(feature = "terminal")]
    assert_command_rows_above_thinking(&events[..=resumed_thinking_at], &["✓ ran · $ sleep 1.2"]);
    let answered_at = answered_at.expect("the turn answers");
    let last_activity = last_activity.expect("the turn reports activity");
    assert!(
        last_activity < answered_at,
        "no activity is reported once the answer arrives: {events:?}"
    );
}

fn slow_tool_turn() -> Vec<String> {
    vec![
        tool_call_stream("call-1", "bash", json!({"command": "sleep 1.2"})),
        answer_stream(&["Done."]),
    ]
}

#[test]
fn a_local_turn_reports_its_thinking_and_running_phases() {
    let fixture = Fixture::with_delay(slow_tool_turn(), Duration::from_millis(1_100));
    let mut host = fixture.open(None);

    let events = text(&mut host, "sleep a little");

    assert_eq!(assistant_text(&events), "Done.");
    assert_activity_phases(&events);
    host.shutdown().expect("clean shutdown");
    fixture.requests();
}

#[test]
fn an_attached_turn_reports_its_thinking_and_running_phases() {
    let fixture = Fixture::with_delay(slow_tool_turn(), Duration::from_millis(1_100));
    let state_dir = fixture.root.path().join("state");
    let server = ServedRuntime::start(&fixture.workspace(), &state_dir);
    let mut host = InteractiveHost::attach(
        InteractiveConfig {
            workspace: fixture.workspace(),
            database: state_dir.join("ansi.sqlite"),
            agent: InteractiveAgent::BuiltIn { instructions: None },
            session: None,
            name: None,
            step_budget: StepBudget::Unlimited,
        },
        &server.socket,
    )
    .expect("the host attaches");

    let events = text(&mut host, "sleep a little");

    assert_eq!(assistant_text(&events), "Done.");
    assert_activity_phases(&events);
    host.shutdown().expect("detaching is clean");
    drop(server);
    fixture.requests();
}

#[cfg(feature = "terminal")]
fn assert_command_rows_above_thinking(events: &[InterpreterEvent], labels: &[&str]) {
    use ansi::ui::line::{HumanTurnPresenter, OutputStyle, PresentationMode};

    let mut presenter = HumanTurnPresenter::new(Vec::new(), 1, OutputStyle::Ansi);
    presenter
        .begin_submission(1, PresentationMode::CompactAgentTurn)
        .unwrap();
    for event in events {
        presenter.render(event).unwrap();
    }
    let output = String::from_utf8(presenter.into_inner().unwrap()).unwrap();
    let start = output.rfind(labels[0]).unwrap_or_else(|| {
        panic!("the completed command remains in the rendered stack: {output:?}")
    });
    let mut rows = output[start..].split("\r\n");
    for label in labels {
        let row = rows.next().expect("each completed command has a row");
        assert!(row.contains(label), "{output:?}");
    }
    assert!(
        rows.next().is_some_and(|row| row.contains("◌ thinking")),
        "thinking is directly below the completed commands: {output:?}"
    );
    assert!(!output.contains("✓ ran · $ false"), "{output:?}");
    assert!(!output.contains("failed · exit 1"), "{output:?}");
}

#[cfg(feature = "terminal")]
fn assert_successful_command_stack_survives_a_failure(events: &[InterpreterEvent]) {
    use ansi::interpreter::CommandOutcome;
    let mut outcomes = Vec::new();
    let mut two_completed = None;
    let mut after_failure = None;
    for (index, event) in events.iter().enumerate() {
        match event {
            InterpreterEvent::CommandResult(result) => outcomes.push(result.outcome),
            InterpreterEvent::Activity(activity) => match activity.kind {
                ActivityKind::Thinking { attempt: _ } => {
                    if outcomes.len() == 2 {
                        two_completed.get_or_insert(index);
                    }
                    if outcomes.len() == 3 {
                        after_failure.get_or_insert(index);
                    }
                }
                ActivityKind::Running => {}
            },
            _event => {}
        }
    }
    assert_eq!(
        outcomes,
        [
            CommandOutcome::Succeeded,
            CommandOutcome::Succeeded,
            CommandOutcome::Failed
        ]
    );
    let two_completed = two_completed.expect("thinking resumes after two successful commands");
    assert_command_rows_above_thinking(
        &events[..=two_completed],
        &["✓ ran · $ true", "✓ ran · $ printf second"],
    );
    let after_failure = after_failure.expect("thinking resumes after the failed command");
    assert_command_rows_above_thinking(
        &events[..=after_failure],
        &[
            "✓ ran · $ true",
            "✓ ran · $ printf second",
            "✗ failed · $ false",
        ],
    );
}

#[cfg(feature = "terminal")]
fn stacked_command_turn() -> Vec<String> {
    vec![
        tool_call_stream("first", "bash", json!({"command": "true"})),
        tool_call_stream("second", "bash", json!({"command": "printf second"})),
        tool_call_stream("failed", "bash", json!({"command": "false"})),
        answer_stream(&["Done."]),
    ]
}

#[test]
#[cfg(feature = "terminal")]
fn a_local_shell_turn_keeps_completed_commands_stacked_above_thinking() {
    let fixture = Fixture::new(stacked_command_turn());
    let mut host = fixture.open(None);
    host.configure_invocation(
        InvocationContext::Shell {
            cwd: fixture.workspace(),
            strict_filter: false,
        },
        None,
    )
    .unwrap();

    let events = text(&mut host, "run the three commands");

    assert_eq!(assistant_text(&events), "Done.");
    assert_successful_command_stack_survives_a_failure(&events);
    host.shutdown().expect("clean shutdown");
    fixture.requests();
}

#[test]
#[cfg(feature = "terminal")]
fn an_attached_shell_turn_keeps_completed_commands_stacked_above_thinking() {
    let fixture = Fixture::new(stacked_command_turn());
    let state_dir = fixture.root.path().join("state");
    let server = ServedRuntime::start(&fixture.workspace(), &state_dir);
    let mut host = InteractiveHost::attach(
        InteractiveConfig {
            workspace: fixture.workspace(),
            database: state_dir.join("ansi.sqlite"),
            agent: InteractiveAgent::BuiltIn { instructions: None },
            session: None,
            name: None,
            step_budget: StepBudget::Unlimited,
        },
        &server.socket,
    )
    .expect("the host attaches");
    host.configure_invocation(
        InvocationContext::Shell {
            cwd: fixture.workspace(),
            strict_filter: false,
        },
        None,
    )
    .unwrap();

    let events = text(&mut host, "run the three commands");

    assert_eq!(assistant_text(&events), "Done.");
    assert_successful_command_stack_survives_a_failure(&events);
    host.shutdown().expect("detaching is clean");
    drop(server);
    fixture.requests();
}

fn write_skill(workspace: &Path, directory: &str, source: &str) {
    let skill = workspace.join("skills").join(directory);
    fs::create_dir_all(&skill).expect("skill directory");
    fs::write(skill.join("SKILL.md"), source).expect("skill file");
}

fn write_agent(workspace: &Path, slug: &str, source: &str) {
    let agents = workspace.join("agents");
    fs::create_dir_all(&agents).expect("agents directory");
    fs::write(agents.join(format!("{slug}.md")), source).expect("agent file");
}

fn system_prompt(request: &Value) -> String {
    request["messages"][0]["content"]
        .as_str()
        .expect("the first message is the system prompt")
        .to_owned()
}

#[test]
fn skills_are_listed_with_their_diagnostics_and_offered_to_the_model() {
    let fixture = Fixture::new(vec![answer_stream(&["Tidy."])]);
    let workspace = fixture.workspace();
    write_skill(
        &workspace,
        "tidy",
        "---\nname: tidy\ndescription: Keeps things tidy.\n---\nSort, then sweep.\n",
    );
    write_skill(
        &workspace,
        "broken",
        "---\nname: broken\n---\nNo description.\n",
    );
    write_skill(
        &workspace,
        "tidy-again",
        "---\nname: tidy\ndescription: A second tidy.\n---\nShadowed.\n",
    );
    let mut host = fixture.open(None);

    let events = submit(
        &mut host,
        InterpreterRequest::Command(InterpreterCommand::Skills),
    );
    let [InterpreterEvent::Inspection(InterpreterInspection::Skills(skills))] = events.as_slice()
    else {
        panic!("skills must be an inspection: {events:?}");
    };
    let mut project_skills = Vec::new();
    for skill in &skills.available {
        if skill.scope == "project" {
            project_skills.push(skill.name.as_str());
        }
    }
    assert_eq!(project_skills, ["tidy"]);
    let mut workspace_diagnostics = Vec::new();
    for diagnostic in &skills.diagnostics {
        if diagnostic.contains(&workspace.display().to_string()) {
            workspace_diagnostics.push(diagnostic.as_str());
        }
    }
    assert_eq!(workspace_diagnostics.len(), 2, "{:?}", skills.diagnostics);
    assert!(workspace_diagnostics[0].contains("broken/SKILL.md"));
    assert!(workspace_diagnostics[1].contains("shadowed by"));
    assert!(host.skill_names().contains(&"tidy".to_owned()));

    text(&mut host, "tidy up");
    host.shutdown().expect("clean shutdown");
    let requests = fixture.requests();
    let prompt = system_prompt(&requests[0]);
    assert!(prompt.contains("- tidy: Keeps things tidy. ("), "{prompt}");
    assert!(prompt.contains("skills/tidy/SKILL.md"), "{prompt}");
    assert!(!prompt.contains("A second tidy"), "{prompt}");
}

#[test]
fn declared_agents_see_the_skills_they_declare() {
    let fixture = Fixture::new(vec![
        answer_stream(&["Mapped."]),
        answer_stream(&["Plain."]),
    ]);
    let workspace = fixture.workspace();
    write_skill(
        &workspace,
        "tidy",
        "---\nname: tidy\ndescription: Keeps things tidy.\n---\nSort, then sweep.\n",
    );
    write_agent(
        &workspace,
        "map",
        "---\nname: Map\ndescription: Maps.\ntools: [read]\nskills: [tidy]\n---\nDraw maps.\n",
    );
    write_agent(
        &workspace,
        "plain",
        "---\nname: Plain\ndescription: Plain.\ntools: [read]\nskills: []\n---\nDo plain things.\n",
    );
    for slug in ["map", "plain"] {
        let mut host = InteractiveHost::open(InteractiveConfig {
            workspace: workspace.clone(),
            database: fixture.database(),
            agent: InteractiveAgent::Declared(slug.to_owned()),
            session: None,
            name: None,
            step_budget: StepBudget::Unlimited,
        })
        .expect("the declared agent opens");
        text(&mut host, "go");
        host.shutdown().expect("clean shutdown");
    }
    let requests = fixture.requests();
    assert!(system_prompt(&requests[0]).contains("- tidy: Keeps things tidy."));
    let plain = system_prompt(&requests[1]);
    assert!(plain.starts_with("Do plain things."), "{plain}");
    assert!(!plain.contains("Skills available"), "{plain}");
}

#[test]
fn a_declared_agent_naming_an_unknown_skill_is_refused() {
    let fixture = Fixture::new(Vec::new());
    let workspace = fixture.workspace();
    write_agent(
        &workspace,
        "map",
        "---\nname: Map\ndescription: Maps.\ntools: [read]\nskills: [nope]\n---\nDraw maps.\n",
    );
    let error = InteractiveHost::open(InteractiveConfig {
        workspace,
        database: fixture.database(),
        agent: InteractiveAgent::Declared("map".to_owned()),
        session: None,
        name: None,
        step_budget: StepBudget::Unlimited,
    })
    .err()
    .expect("an unknown skill is refused")
    .to_string();
    assert!(error.contains("nope"), "{error}");
    fixture.requests();
}

#[test]
fn the_host_names_its_model_without_touching_the_provider() {
    let fixture = Fixture::new(Vec::new());
    let host = fixture.open(None);
    assert_eq!(host.model_name().as_deref(), Some("scripted-model"));
    assert_eq!(host.agent_slug(), "interactive");
    host.shutdown().expect("clean shutdown");
    fixture.requests();
}
