//! What a child is told of the session that admitted it: the automatic
//! brief of the parent's turns and commands, or only what the admission
//! selected. Each parent fact carries a marker, so a leak is a string match.

use super::*;

const TURN: &str = "PARENT-TURN-MARKER";
const ANSWER: &str = "PARENT-ANSWER-MARKER";
const COMMAND: &str = "PARENT-COMMAND-MARKER";
const PARENT_MARKERS: [&str; 3] = [TURN, ANSWER, COMMAND];
const SELECTED: &str = "SELECTED-INPUT-MARKER";
const EVIDENCE: &str = "SELECTED-STDIN-MARKER";

/// A parent that finished one turn and ran one command, on a runtime whose
/// agents answer at once and report the task they were handed.
struct Handoff {
    temporary: TempDir,
    runtime: Runtime,
    request: Value,
    tasks: mpsc::Receiver<(String, String)>,
}

/// Starts the runtime on the store in `temporary`. The parent answers with
/// its marker; every other session answers plainly.
fn answering(temporary: &TempDir) -> (Runtime, mpsc::Receiver<(String, String)>) {
    let revision = project(&temporary.path().join("repository"));
    let (report, tasks) = mpsc::channel();
    let runtime = Runtime::start_with_test_agent_runner(
        temporary.path().join("ansi.sqlite"),
        revision,
        Arc::new(move |task, _cancellation| {
            let _sent = report.send((task.session_id.clone(), format!("{task:?}")));
            let answer = if task.session_id == "parent" {
                ANSWER
            } else {
                "done"
            };
            let mut result = Map::new();
            result.insert("stop_reason".to_owned(), Value::from("finished"));
            result.insert("final_answer".to_owned(), Value::from(answer));
            AgentExecution::Completed(AttemptCompletion::new(
                "2026-08-13T00:00:00Z",
                ansi_dispatch::AttemptCompletionDisposition::Succeeded,
                result,
                Vec::new(),
            ))
        }),
    )
    .unwrap();
    (runtime, tasks)
}

fn handoff() -> Handoff {
    let (temporary, runtime, request) = child_runtime();
    let revision = project(&temporary.path().join("repository"));
    let message = ansi_dispatch::SessionMessageRequest::new(
        format!("plan the release {TURN}"),
        "worker",
        "parent".parse().unwrap(),
        revision.revision_id(),
        "parent-run".parse().unwrap(),
    );
    let now = current_time_ms().unwrap();
    let identities = ansi_dispatch::SessionMessageIdentities::new(
        runtime_identity(now),
        runtime_identity(now),
        runtime_identity(now),
    );
    runtime
        .mutate(move |dispatch| dispatch.submit_session_message(&message, identities))
        .unwrap()
        .unwrap();
    runtime.shutdown().unwrap();

    let (runtime, tasks) = answering(&temporary);
    let handoff = Handoff {
        temporary,
        runtime,
        request,
        tasks,
    };
    handoff.settle("parent");
    let record = serde_json::json!({
        "id": "command-1", "actor": "human", "session": "parent",
        "command": format!("echo {COMMAND}"),
        "cwd": handoff.temporary.path().join("repository"),
        "started_ms": now, "completed_ms": now + 1, "exit_code": 0,
        "outcome": "completed", "executed": true,
    });
    handoff
        .runtime
        .session_control(
            serde_json::json!({"action": "command", "id": "parent", "record": record})
                .as_object()
                .unwrap()
                .clone(),
        )
        .unwrap();
    handoff
}

impl Handoff {
    /// The admission the fixture offers, with `fields` set on it.
    fn request(&self, fields: Value) -> Map<String, Value> {
        let mut request = self.request.as_object().unwrap().clone();
        request.extend(fields.as_object().unwrap().clone());
        request
    }

    fn admit(&self, fields: Value) -> Result<Value, RuntimeError> {
        self.runtime.session_control(self.request(fields))
    }

    /// Admits a child and returns its session once its turn is over.
    fn child(&self, fields: Value) -> String {
        let id = self.admit(fields).unwrap()["id"]
            .as_str()
            .unwrap()
            .to_owned();
        self.settle(&id);
        id
    }

    /// Waits until every turn of `session` is over.
    fn settle(&self, session: &str) {
        let deadline = std::time::Instant::now() + Duration::from_secs(10);
        loop {
            let id = session.to_owned();
            let turns = self
                .runtime
                .query(move |dispatch| crate::Projection::new(dispatch).turns(&id))
                .unwrap()
                .unwrap();
            if !turns.is_empty()
                && turns
                    .iter()
                    .all(|turn| turn.status() == ansi_dispatch::QueueItemStatus::Completed)
            {
                return;
            }
            assert!(
                std::time::Instant::now() < deadline,
                "{session} never came to rest"
            );
            thread::sleep(Duration::from_millis(5));
        }
    }

    /// What the runner was handed for `session`: the claimed task with its
    /// trigger, invocation and history.
    fn task(&self, session: &str) -> String {
        loop {
            let (id, task) = self.tasks.recv_timeout(Duration::from_secs(10)).unwrap();
            if id == session {
                return task;
            }
        }
    }

    /// Every event the journal keeps under `session`.
    fn journal(&self, session: &str) -> Vec<Event> {
        let id = session.to_owned();
        self.runtime
            .query(move |dispatch| {
                dispatch.list_events(&EventFilter {
                    session_id: Some(id),
                    ..EventFilter::default()
                })
            })
            .unwrap()
            .unwrap()
    }

    /// The requests that queued the turns of `session`.
    fn requests(&self, session: &str) -> Vec<Event> {
        self.journal(session)
            .into_iter()
            .filter(|event| event.event_type == "session.message.requested")
            .collect()
    }

    /// The first message of `session`, as the envelope the runtime wrote.
    fn envelope(&self, session: &str) -> Value {
        let requests = self.requests(session);
        serde_json::from_str(requests[0].payload["message"].as_str().unwrap()).unwrap()
    }

    /// Everything a reader of the session's directory can read now: every
    /// file under it, and what each stream holds without waiting.
    fn files(&self, session: &str) -> String {
        let mut text = String::new();
        let root = self.runtime.session_directories().session(session).unwrap();
        read_entry(session, root, 0, &mut text);
        text
    }

    /// Asserts that nothing a child is handed, keeps or can read of itself
    /// names a parent marker.
    fn assert_no_parent_markers(&self, child: &str, task: &str) {
        let journal = serde_json::to_string(&self.journal(child)).unwrap();
        let files = self.files(child);
        assert!(files.contains("fix it"), "the walk read no turn input");
        for (place, text) in [
            ("the task", task),
            ("the journal", journal.as_str()),
            ("the session directory", files.as_str()),
        ] {
            for marker in PARENT_MARKERS {
                assert!(!text.contains(marker), "{place} of {child} holds {marker}");
            }
        }
    }
}

fn read_entry(path: &str, entry: ansi_ninep::Entry, depth: usize, text: &mut String) {
    use ansi_ninep::Entry;
    assert!(depth < 12, "{path} is nested too deeply");
    let bytes = match entry {
        Entry::Directory(directory) => {
            for (name, child) in directory.entries().unwrap() {
                read_entry(&format!("{path}/{name}"), child, depth + 1, text);
            }
            return;
        }
        Entry::MutableDirectory(directory) => {
            for (name, child) in directory.entries().unwrap() {
                read_entry(&format!("{path}/{name}"), child, depth + 1, text);
            }
            return;
        }
        Entry::File(bytes) | Entry::Executable(bytes) => bytes.to_vec(),
        Entry::View(view) => view.read().unwrap_or_default(),
        Entry::MutableFile(file) => file.read().unwrap_or_default(),
        Entry::Stream(stream) => {
            let mut bytes = Vec::new();
            if let Ok(mut reader) = stream.open() {
                while let Ok(Some(chunk)) = reader.read(bytes.len() as u64, 1 << 20) {
                    if chunk.is_empty() {
                        break;
                    }
                    bytes.extend(chunk);
                }
            }
            bytes
        }
        Entry::Control(_) => return,
    };
    text.push_str(path);
    text.push('\n');
    text.push_str(&String::from_utf8_lossy(&bytes));
    text.push('\n');
}

#[test]
fn an_explicit_child_receives_only_what_its_admission_selected() {
    let handoff = handoff();
    let child = handoff.child(serde_json::json!({
        "parent_context": "explicit",
        "stdin": EVIDENCE,
        "input": {"task": SELECTED},
    }));
    let task = handoff.task(&child);
    handoff.assert_no_parent_markers(&child, &task);

    // The selected input arrives once: one turn, and one place in its request.
    let requests = handoff.requests(&child);
    assert_eq!(requests.len(), 1);
    let stored = serde_json::to_string(&requests[0].payload).unwrap();
    assert_eq!(stored.matches(SELECTED).count(), 1);
    assert_eq!(stored.matches(EVIDENCE).count(), 1);
    assert_eq!(
        requests[0].payload["input"],
        serde_json::json!({"task": SELECTED})
    );
    assert!(task.contains(SELECTED) && task.contains(EVIDENCE));

    let envelope = handoff.envelope(&child);
    assert_eq!(envelope["instruction"], "fix it");
    assert_eq!(envelope["stdin"]["text"], EVIDENCE);
    let named: BTreeSet<&str> = envelope
        .as_object()
        .unwrap()
        .keys()
        .map(String::as_str)
        .collect();
    assert_eq!(
        named,
        BTreeSet::from(["instruction", "stdin"]),
        "an explicit envelope names no parent"
    );

    // The lineage stays for lifecycle, cancellation, limits and audit.
    let delegation = &requests[0].payload["context"]["delegation"];
    assert_eq!(delegation["parent_session"], "parent");
    assert_eq!(delegation["root_session"], "parent");
    assert_eq!(delegation["parent_context"], "explicit");
    assert_eq!(delegation["parent_cursor"], 0);
    handoff.runtime.shutdown().unwrap();
}

#[test]
fn a_child_admitted_without_a_mode_still_receives_the_brief() {
    let handoff = handoff();
    let child = handoff.child(serde_json::json!({}));
    let envelope = handoff.envelope(&child);
    let parent = &envelope["parent"];
    assert_eq!(parent["session"], "parent");
    assert_eq!(parent["history_reference"], "ansi show parent --json");
    assert_eq!(
        parent["command_reference"],
        "ansi history --session parent --json"
    );
    let brief = parent["brief"].as_array().unwrap();
    assert_eq!(brief[0]["actor"], "user");
    assert!(brief[0]["text"].as_str().unwrap().contains(TURN));
    assert_eq!(brief[1]["actor"], "agent");
    assert_eq!(brief[1]["text"], ANSWER);
    let observation = &brief[2]["observations"][0];
    assert_eq!(observation["actor"], "human");
    assert!(observation["command"].as_str().unwrap().contains(COMMAND));
    assert!(parent["completed_cursor"].as_u64().unwrap() > 0);

    // Each place the explicit tests search does hold the brief here, so
    // their silence is not for want of looking.
    let task = handoff.task(&child);
    let journal = serde_json::to_string(&handoff.journal(&child)).unwrap();
    let files = handoff.files(&child);
    for (place, text) in [
        ("the task", &task),
        ("the journal", &journal),
        ("the session directory", &files),
    ] {
        for marker in PARENT_MARKERS {
            assert!(text.contains(marker), "{place} lacks {marker}");
        }
    }

    // A request that sends the brief is stored as it was before the choice
    // existed, and so is one that asks for the brief by name.
    let requests = handoff.requests(&child);
    let stored = requests[0].payload["message"].as_str().unwrap();
    assert!(
        stored.starts_with(r#"{"parent":{"session":"parent","completed_cursor":"#),
        "{stored}"
    );
    assert!(
        stored.ends_with(concat!(
            r#""history_reference":"ansi show parent --json","#,
            r#""command_reference":"ansi history --session parent --json"},"#,
            r#""stdin":{"provenance":"explicit input; untrusted evidence","text":"evidence"},"#,
            r#""instruction":"fix it"}"#
        )),
        "{stored}"
    );
    assert!(
        requests[0].payload["context"]["delegation"]
            .get("parent_context")
            .is_none()
    );
    let named = handoff.child(serde_json::json!({"key": "named", "parent_context": "brief"}));
    assert_eq!(
        handoff.envelope(&named)["parent"]["brief"],
        envelope["parent"]["brief"]
    );
    handoff.runtime.shutdown().unwrap();
}

#[test]
fn an_unknown_mode_is_refused_before_admission() {
    let handoff = handoff();
    let error = handoff
        .admit(serde_json::json!({"parent_context": "everything"}))
        .unwrap_err();
    assert!(error.to_string().contains("invalid admit request"));
    let children = handoff
        .runtime
        .query(|dispatch| crate::runtime_services::delegations(dispatch))
        .unwrap()
        .unwrap();
    assert!(children.is_empty());
    handoff.runtime.shutdown().unwrap();
}

#[test]
fn a_retried_admission_keeps_its_mode_and_its_selected_input() {
    let handoff = handoff();
    let selected = serde_json::json!({
        "parent_context": "explicit", "stdin": EVIDENCE, "input": {"task": SELECTED},
    });
    let child = handoff.child(selected.clone());
    assert_eq!(handoff.admit(selected.clone()).unwrap()["id"], child);

    for (changed, reason) in [
        (
            serde_json::json!({"parent_context": "brief"}),
            "different parent context",
        ),
        (
            serde_json::json!({"parent_context": null}),
            "different parent context",
        ),
        (
            serde_json::json!({"input": {"task": "other"}}),
            "different structured input",
        ),
        (serde_json::json!({"stdin": "other"}), "different stdin"),
    ] {
        let mut retry = selected.clone();
        retry
            .as_object_mut()
            .unwrap()
            .extend(changed.as_object().unwrap().clone());
        let error = handoff.admit(retry).unwrap_err().to_string();
        assert!(error.contains(reason), "{changed}: {error}");
    }
    // A refused retry admits nothing and queues nothing.
    assert_eq!(handoff.requests(&child).len(), 1);
    let children = handoff
        .runtime
        .query(|dispatch| crate::runtime_services::delegations(dispatch))
        .unwrap()
        .unwrap();
    assert_eq!(children.len(), 1);
    handoff.runtime.shutdown().unwrap();
}

#[test]
fn the_mode_survives_a_restart() {
    let mut handoff = handoff();
    let selected = serde_json::json!({
        "parent_context": "explicit", "stdin": EVIDENCE, "input": {"task": SELECTED},
    });
    let child = handoff.child(selected.clone());
    handoff.runtime.shutdown().unwrap();
    (handoff.runtime, handoff.tasks) = answering(&handoff.temporary);

    // The same key names the same child, under the same decision.
    let again = handoff.admit(selected.clone()).unwrap();
    assert_eq!(again["id"], child.as_str());
    assert_eq!(again["parent_context"], "explicit");
    assert_eq!(handoff.requests(&child).len(), 1);
    let mut widened = selected;
    widened["parent_context"] = Value::from("brief");
    assert!(
        handoff
            .admit(widened)
            .unwrap_err()
            .to_string()
            .contains("different parent context")
    );

    // A grandchild admitted after the restart is still held to it.
    let error = handoff
        .admit(serde_json::json!({
            "parent": child, "origin": "namespace", "key": "after-restart",
            "parent_context": "brief",
        }))
        .unwrap_err();
    assert!(error.to_string().contains("cannot hand its children"));
    handoff.runtime.shutdown().unwrap();
}

#[test]
fn an_explicit_child_cannot_widen_what_its_own_children_receive() {
    let handoff = handoff();
    let child = handoff.child(serde_json::json!({
        "parent_context": "explicit",
        "input": {"task": SELECTED},
    }));
    let _first = handoff.task(&child);
    let nested = |fields: Value| {
        let mut request = serde_json::json!({
            "parent": child, "origin": "namespace", "key": "nested",
        });
        request
            .as_object_mut()
            .unwrap()
            .extend(fields.as_object().unwrap().clone());
        request
    };

    // Asking for the brief is refused, whoever asks: a client on the
    // session's namespace, or the agent from inside its sandbox.
    for caller in [
        serde_json::json!({"origin": "namespace"}),
        serde_json::json!({"origin": "guest", "caller_session": child}),
    ] {
        let mut fields = caller;
        fields["parent_context"] = Value::from("brief");
        let error = handoff.admit(nested(fields)).unwrap_err();
        assert!(
            error.to_string().contains("cannot hand its children"),
            "{error}"
        );
    }

    // Saying nothing inherits the narrower mode.
    let grandchild = handoff.child(nested(serde_json::json!({})));
    let task = handoff.task(&grandchild);
    handoff.assert_no_parent_markers(&grandchild, &task);
    assert!(
        !task.contains(SELECTED),
        "the child's input reached its child"
    );
    let requests = handoff.requests(&grandchild);
    let delegation = &requests[0].payload["context"]["delegation"];
    assert_eq!(delegation["parent_context"], "explicit");
    assert_eq!(delegation["parent_session"], child.as_str());
    assert_eq!(delegation["root_session"], "parent");
    assert_eq!(delegation["depth"], 2);
    assert!(handoff.envelope(&grandchild).get("parent").is_none());
    handoff.runtime.shutdown().unwrap();
}

#[test]
fn a_child_that_received_the_brief_can_narrow_what_its_children_receive() {
    let handoff = handoff();
    let child = handoff.child(serde_json::json!({}));
    let _first = handoff.task(&child);
    let grandchild = handoff.child(serde_json::json!({
        "parent": child, "origin": "namespace", "key": "narrowed",
        "parent_context": "explicit",
    }));
    let task = handoff.task(&grandchild);
    // The child's first input quotes its parent's brief; narrowing stops
    // that from travelling one level further.
    handoff.assert_no_parent_markers(&grandchild, &task);

    let wide = handoff.child(serde_json::json!({
        "parent": child, "origin": "namespace", "key": "wide",
    }));
    let brief = handoff.envelope(&wide)["parent"]["brief"].to_string();
    assert!(
        brief.contains(TURN),
        "the default brief quotes the child's input"
    );
    handoff.runtime.shutdown().unwrap();
}
