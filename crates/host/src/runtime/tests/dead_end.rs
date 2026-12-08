//! A turn that waits for a child inside itself is told at once when the
//! child can never start while the turn runs, and can park instead.

use std::sync::OnceLock;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Instant;

use ansi_ninep::{Entry, Reader};

use super::*;
use crate::agents::Directories;
use crate::journal_read::SharedReaders;
use crate::services::events::{arms_for_children, child_states};

const PATIENCE: Duration = Duration::from_secs(10);

/// What a test's agents reach the runtime through, set once it has started.
#[derive(Default)]
struct Reach(OnceLock<(Arc<Directories>, Arc<SharedReaders>)>);

impl Reach {
    fn set(&self, runtime: &Runtime) {
        let _first = self
            .0
            .set((runtime.session_directories(), runtime.readers()));
    }

    fn get(&self) -> &(Arc<Directories>, Arc<SharedReaders>) {
        let deadline = Instant::now() + PATIENCE;
        loop {
            if let Some(reach) = self.0.get() {
                return reach;
            }
            assert!(Instant::now() < deadline, "the runtime never started");
            thread::sleep(Duration::from_millis(1));
        }
    }

    /// Admits a child of `session` named `name` the way the session's own
    /// shell does: one record written to `/sessions/new`.
    fn spawn(&self, session: &str, name: &str) {
        let Entry::Directory(sessions) = self.get().0.mount(session) else {
            panic!("/sessions is a directory");
        };
        let Some(Entry::Control(new)) = sessions.lookup("new").expect("lookup") else {
            panic!("/sessions/new is a control file");
        };
        let record = serde_json::json!({"objective": format!("do {name}"), "name": name});
        new.write_with_trust(record.to_string().as_bytes(), false)
            .expect("spawn");
    }

    /// Opens a file of `session`'s child `name`, as the session's own shell
    /// when `trusted` is false and as a frontend otherwise.
    fn open(&self, session: &str, name: &str, file: &[&str], trusted: bool) -> Box<dyn Reader> {
        let mut entry = self.get().0.mount(session);
        for step in std::iter::once(&name).chain(file) {
            let Entry::Directory(directory) = entry else {
                panic!("{step} is not inside a directory");
            };
            entry = directory
                .lookup(step)
                .expect("lookup")
                .unwrap_or_else(|| panic!("no {step}"));
        }
        let Entry::Stream(stream) = entry else {
            panic!("the file is a stream");
        };
        stream.open_with_trust(trusted).expect("open")
    }

    /// The arms of a wait on every child of `session`.
    fn children_of(&self, session: &str, cursor: u64) -> Vec<ansi_dispatch::WaitArm> {
        let session = session.to_owned();
        let known = self
            .get()
            .1
            .read(move |dispatch| child_states(dispatch, &session))
            .expect("children");
        arms_for_children(&known, cursor)
    }
}

/// How a read went: it was refused as a dead end, it was answered, or it
/// was still waiting when patience ran out.
fn outcome(reader: &mut dyn Reader, patience: Duration) -> &'static str {
    let deadline = Instant::now() + patience;
    loop {
        match reader.read(0, 65_536) {
            Err(error) if error.kind() == std::io::ErrorKind::Deadlock => return "refused",
            Err(error) => panic!("unexpected read error: {error}"),
            Ok(Some(_bytes)) => return "answered",
            Ok(None) if Instant::now() >= deadline => return "waiting",
            Ok(None) => thread::sleep(Duration::from_millis(2)),
        }
    }
}

fn one_middle_child(extra: &str) -> (TempDir, String) {
    one_middle_child_in(extra, None)
}

/// A store with one child of `parent` admitted, in a job tree that may run
/// `max_executing` turns at a time when that is given.
fn one_middle_child_in(extra: &str, max_executing: Option<u64>) -> (TempDir, String) {
    let (temporary, runtime, mut request) = child_runtime_with_front_matter(extra);
    if let Some(max_executing) = max_executing {
        runtime
            .mutate(move |dispatch| {
                append_child_fact(
                    dispatch,
                    "limits",
                    "parent",
                    "parent",
                    serde_json::json!({"limits": {
                        "max_depth": 2,
                        "max_outstanding": 8,
                        "max_executing": max_executing,
                    }}),
                    Some("job-limits:parent".to_owned()),
                )
            })
            .unwrap()
            .unwrap();
    }
    request["key"] = Value::String("middle".to_owned());
    let middle = runtime
        .session_control(request.as_object().unwrap().clone())
        .unwrap()["id"]
        .as_str()
        .unwrap()
        .to_owned();
    runtime.shutdown().unwrap();
    (temporary, middle)
}

#[test]
fn a_turn_that_leaves_its_child_no_slot_is_refused_at_once_and_can_park() {
    let (temporary, middle) = one_middle_child("");
    let reach = Arc::new(Reach::default());
    let agents = Arc::clone(&reach);
    let (report, reports) = mpsc::channel();
    let waiting = middle.clone();
    let runtime = Runtime::start_with_test_lanes(
        temporary.path().join("ansi.sqlite"),
        project(&temporary.path().join("repository")),
        Arc::new(move |task, _cancellation| {
            if task.session_id != waiting {
                report.send("the child ran".to_owned()).unwrap();
                return completed_agent_execution();
            }
            if task.event.event_type.starts_with("runtime.wait.") {
                report.send("the parent resumed".to_owned()).unwrap();
                return completed_agent_execution();
            }
            // The turn holds the one delegated slot, spawns a child, and
            // reads its answer and its result: neither can ever arrive.
            agents.spawn(&task.session_id, "leaf");
            let started = Instant::now();
            for file in [&["turns", "1", "answer"][..], &["result"][..]] {
                let mut reader = agents.open(&task.session_id, "leaf", file, false);
                report
                    .send(format!(
                        "{} {}",
                        file[file.len() - 1],
                        outcome(reader.as_mut(), PATIENCE)
                    ))
                    .unwrap();
            }
            assert!(started.elapsed() < Duration::from_secs(5), "told at once");
            // Told so, it parks instead, which frees the slot.
            let qid: QueueItemId = task.queue_item_id.parse().unwrap();
            AgentExecution::Completed(AttemptCompletion::new(
                "2026-08-13T00:00:00Z",
                ansi_dispatch::AttemptCompletionDisposition::Succeeded,
                Map::new(),
                vec![ansi_dispatch::AttemptControl::wait_set(
                    ansi_dispatch::wait_handle(&qid, 0).to_string(),
                    agents.children_of(&task.session_id, task.event.cursor.unwrap()),
                    ansi_dispatch::WaitMode::All,
                    None,
                    0,
                )],
            ))
        }),
        Lanes::server().with_delegated_slots(1),
    )
    .unwrap();
    reach.set(&runtime);

    let seen: Vec<String> = (0..4)
        .map(|_| reports.recv_timeout(PATIENCE).unwrap())
        .collect();
    assert_eq!(
        seen,
        [
            "answer refused",
            "result refused",
            "the child ran",
            "the parent resumed"
        ]
    );
    runtime.shutdown().unwrap();
}

#[test]
fn a_turn_with_a_slot_to_spare_for_its_child_waits_and_is_answered() {
    let (temporary, middle) = one_middle_child("");
    let reach = Arc::new(Reach::default());
    let agents = Arc::clone(&reach);
    let (report, reports) = mpsc::channel();
    let waiting = middle.clone();
    let runtime = Runtime::start_with_test_lanes(
        temporary.path().join("ansi.sqlite"),
        project(&temporary.path().join("repository")),
        Arc::new(move |task, _cancellation| {
            if task.session_id == waiting {
                agents.spawn(&task.session_id, "leaf");
                let mut answer =
                    agents.open(&task.session_id, "leaf", &["turns", "1", "answer"], false);
                report.send(outcome(answer.as_mut(), PATIENCE)).unwrap();
            }
            completed_agent_execution()
        }),
        Lanes::server().with_delegated_slots(2),
    )
    .unwrap();
    reach.set(&runtime);
    assert_eq!(reports.recv_timeout(PATIENCE).unwrap(), "answered");
    runtime.shutdown().unwrap();
}

#[test]
fn a_frontend_that_reads_the_same_file_is_never_refused() {
    let (temporary, middle) = one_middle_child("");
    let reach = Arc::new(Reach::default());
    let agents = Arc::clone(&reach);
    let (report, reports) = mpsc::channel();
    let release = Arc::new(AtomicBool::new(false));
    let (released, waiting) = (Arc::clone(&release), middle.clone());
    let runtime = Runtime::start_with_test_lanes(
        temporary.path().join("ansi.sqlite"),
        project(&temporary.path().join("repository")),
        Arc::new(move |task, _cancellation| {
            if task.session_id == waiting {
                // The turn holds the one slot and does not read anything.
                agents.spawn(&task.session_id, "leaf");
                report.send(()).unwrap();
                let deadline = Instant::now() + PATIENCE;
                while !released.load(Ordering::SeqCst) && Instant::now() < deadline {
                    thread::sleep(Duration::from_millis(2));
                }
            }
            completed_agent_execution()
        }),
        Lanes::server().with_delegated_slots(1),
    )
    .unwrap();
    reach.set(&runtime);
    reports.recv_timeout(PATIENCE).unwrap();

    // A person watching the child's answer holds nothing the child needs:
    // the read waits, and is answered once the child has run.
    let mut answer = reach.open(&middle, "leaf", &["turns", "1", "answer"], true);
    assert_eq!(
        outcome(answer.as_mut(), Duration::from_millis(300)),
        "waiting"
    );
    release.store(true, Ordering::SeqCst);
    assert_eq!(outcome(answer.as_mut(), PATIENCE), "answered");
    runtime.shutdown().unwrap();
}

#[test]
fn a_turn_that_holds_a_lock_its_child_needs_is_refused_at_once() {
    let locked = "locks: [repo]\n";
    let (temporary, middle) = one_middle_child(locked);
    let reach = Arc::new(Reach::default());
    let agents = Arc::clone(&reach);
    let (report, reports) = mpsc::channel();
    let waiting = middle.clone();
    // Slots are plentiful: the lock alone stands in the child's way.
    let runtime = Runtime::start_with_test_lanes(
        temporary.path().join("ansi.sqlite"),
        project_with_front_matter(&temporary.path().join("repository"), locked),
        Arc::new(move |task, _cancellation| {
            if task.session_id == waiting {
                agents.spawn(&task.session_id, "leaf");
                let mut result = agents.open(&task.session_id, "leaf", &["result"], false);
                report
                    .send(format!("result {}", outcome(result.as_mut(), PATIENCE)))
                    .unwrap();
            } else {
                report.send("the child ran".to_owned()).unwrap();
            }
            completed_agent_execution()
        }),
        Lanes::server(),
    )
    .unwrap();
    reach.set(&runtime);
    assert_eq!(reports.recv_timeout(PATIENCE).unwrap(), "result refused");
    // The turn ends, the lock is free, and the child runs.
    assert_eq!(reports.recv_timeout(PATIENCE).unwrap(), "the child ran");
    runtime.shutdown().unwrap();
}

#[test]
fn a_turn_whose_job_tree_runs_all_it_may_is_refused_at_once() {
    // The tree may run one turn at a time, and the reading turn is it.
    let (temporary, middle) = one_middle_child_in("", Some(1));
    let reach = Arc::new(Reach::default());
    let agents = Arc::clone(&reach);
    let (report, reports) = mpsc::channel();
    let waiting = middle.clone();
    let runtime = Runtime::start_with_test_lanes(
        temporary.path().join("ansi.sqlite"),
        project(&temporary.path().join("repository")),
        Arc::new(move |task, _cancellation| {
            if task.session_id == waiting {
                agents.spawn(&task.session_id, "leaf");
                let mut answer =
                    agents.open(&task.session_id, "leaf", &["turns", "1", "answer"], false);
                report
                    .send(format!("answer {}", outcome(answer.as_mut(), PATIENCE)))
                    .unwrap();
            } else {
                report.send("the child ran".to_owned()).unwrap();
            }
            completed_agent_execution()
        }),
        Lanes::server(),
    )
    .unwrap();
    reach.set(&runtime);
    assert_eq!(reports.recv_timeout(PATIENCE).unwrap(), "answer refused");
    assert_eq!(reports.recv_timeout(PATIENCE).unwrap(), "the child ran");
    runtime.shutdown().unwrap();
}
