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

use ansi::host::{InteractiveAgent, InteractiveConfig, InteractiveHost};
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
