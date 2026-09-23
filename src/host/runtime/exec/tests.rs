use std::io::{Read, Write};
use std::time::Instant;

use crate::host::filesystem::{File, Limits, Namespace};
use ansi_dispatch::ClaimToken;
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
