//! A turn that waits for work it delegated lends its lane slot and its
//! locks until the answer exists.

use std::collections::BTreeSet;
use std::sync::OnceLock;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Instant;

use ansi_ninep::{Entry, Reader};

use super::*;
use crate::agents::Directories;
use crate::journal_read::SharedReaders;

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
        let deadline = Instant::now() + Duration::from_secs(5);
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

    /// Opens `turns/1/answer` of `session`'s child `name`, as the session's
    /// own shell when `trusted` is false and as a frontend otherwise.
    fn open_answer(&self, session: &str, name: &str, trusted: bool) -> Box<dyn Reader> {
        let mut entry = self.get().0.mount(session);
        for step in [name, "turns", "1", "answer"] {
            let Entry::Directory(directory) = entry else {
                panic!("{step} is not inside a directory");
            };
            entry = directory
                .lookup(step)
                .expect("lookup")
                .unwrap_or_else(|| panic!("no {step}"));
        }
        let Entry::Stream(answer) = entry else {
            panic!("answer is a stream");
        };
        answer.open_with_trust(trusted).expect("open")
    }

    /// The claim tokens that own a lock now, by lock key.
    fn locks(&self) -> BTreeMap<String, String> {
        self.get()
            .1
            .read(|dispatch| {
                Ok(dispatch
                    .list_locks()
                    .map_err(std::io::Error::other)?
                    .into_iter()
                    .map(|lock| (lock.key().to_owned(), lock.owner().as_str().to_owned()))
                    .collect())
            })
            .expect("locks")
    }
}

/// Reads until the answer exists, as a parked 9P read does, or gives up.
fn wait_for_answer(reader: &mut dyn Reader, patience: Duration) -> Option<Vec<u8>> {
    let deadline = Instant::now() + patience;
    loop {
        if let Some(bytes) = reader.read(0, 65_536).expect("read") {
            return Some(bytes);
        }
        if Instant::now() >= deadline {
            return None;
        }
        thread::sleep(Duration::from_millis(2));
    }
}

fn wait_until(flag: &AtomicBool) {
    let deadline = Instant::now() + Duration::from_secs(10);
    while !flag.load(Ordering::SeqCst) && Instant::now() < deadline {
        thread::sleep(Duration::from_millis(2));
    }
}

/// Admits `count` children of `parent` and returns their session ids.
fn admit(runtime: &Runtime, request: &mut Value, count: usize) -> Vec<String> {
    (0..count)
        .map(|index| {
            request["key"] = Value::String(format!("middle-{index}"));
            runtime
                .session_control(request.as_object().unwrap().clone())
                .unwrap()["id"]
                .as_str()
                .unwrap()
                .to_owned()
        })
        .collect()
}

fn lanes(delegated: usize) -> Lanes {
    Lanes {
        delegated,
        ..Lanes::server()
    }
}

const PATIENCE: Duration = Duration::from_secs(10);
/// Long enough for the actor to have started anything it was going to.
const SETTLE: Duration = Duration::from_millis(300);

#[test]
fn children_that_each_wait_for_a_child_finish_when_they_fill_the_lane() {
    let (temporary, runtime, mut request) = child_runtime();
    let middle: BTreeSet<String> = admit(&runtime, &mut request, 2).into_iter().collect();
    runtime.shutdown().unwrap();

    let reach = Arc::new(Reach::default());
    let agents = Arc::clone(&reach);
    let (report, reports) = mpsc::channel();
    let waiting = middle.clone();
    let runtime = Runtime::start_with_test_lanes(
        temporary.path().join("ansi.sqlite"),
        project(&temporary.path().join("repository")),
        Arc::new(move |task, _cancellation| {
            if waiting.contains(&task.session_id) {
                // A session name is unique in the store, so each names its own.
                let leaf = format!("leaf-of-{}", task.session_id);
                agents.spawn(&task.session_id, &leaf);
                let mut answer = agents.open_answer(&task.session_id, &leaf, false);
                let joined = wait_for_answer(answer.as_mut(), PATIENCE).is_some();
                report.send(("middle", joined)).unwrap();
            } else {
                report.send(("leaf", true)).unwrap();
            }
            completed_agent_execution()
        }),
        lanes(2),
    )
    .unwrap();
    reach.set(&runtime);

    // Both slots are held by turns that wait, and what they wait for runs.
    let mut seen = Vec::new();
    for _ in 0..4 {
        seen.push(reports.recv_timeout(PATIENCE).unwrap());
    }
    seen.sort_unstable();
    assert_eq!(
        seen,
        [
            ("leaf", true),
            ("leaf", true),
            ("middle", true),
            ("middle", true)
        ]
    );
    runtime.shutdown().unwrap();
}

#[test]
fn a_frontend_that_watches_a_childs_answer_lends_nothing() {
    let (temporary, runtime, mut request) = child_runtime();
    let middle = admit(&runtime, &mut request, 1).remove(0);
    runtime.shutdown().unwrap();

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
                // A trusted client reads the same file the turn would.
                let mut watched = agents.open_answer(&task.session_id, "leaf", true);
                let early = wait_for_answer(watched.as_mut(), SETTLE).is_some();
                report.send(("watched", early)).unwrap();
                drop(watched);
                let mut answer = agents.open_answer(&task.session_id, "leaf", false);
                let joined = wait_for_answer(answer.as_mut(), PATIENCE).is_some();
                report.send(("joined", joined)).unwrap();
            } else {
                report.send(("leaf", true)).unwrap();
            }
            completed_agent_execution()
        }),
        lanes(1),
    )
    .unwrap();
    reach.set(&runtime);

    // The one slot stays taken while only a frontend watches.
    assert_eq!(reports.recv_timeout(PATIENCE).unwrap(), ("watched", false));
    assert_eq!(reports.recv_timeout(PATIENCE).unwrap(), ("leaf", true));
    assert_eq!(reports.recv_timeout(PATIENCE).unwrap(), ("joined", true));
    runtime.shutdown().unwrap();
}

#[test]
fn a_read_left_behind_by_an_earlier_command_stops_lending_the_slot() {
    let (temporary, runtime, mut request) = child_runtime();
    let admitted = admit(&runtime, &mut request, 2);
    let (middle, blocker) = (admitted[0].clone(), admitted[1].clone());
    runtime.shutdown().unwrap();

    let reach = Arc::new(Reach::default());
    let agents = Arc::clone(&reach);
    let (report, reports) = mpsc::channel();
    let unblock = Arc::new(AtomicBool::new(false));
    let release = Arc::new(AtomicBool::new(false));
    let (unblocked, released) = (Arc::clone(&unblock), Arc::clone(&release));
    let (waiting, blocking) = (middle.clone(), blocker.clone());
    let runtime = Runtime::start_with_test_lanes(
        temporary.path().join("ansi.sqlite"),
        project(&temporary.path().join("repository")),
        Arc::new(move |task, cancellation| {
            if task.session_id == blocking {
                // Holds the lane's other slot until the first child runs.
                wait_until(&unblocked);
                report.send("blocker done".to_owned()).unwrap();
                return completed_agent_execution();
            }
            if task.session_id != waiting {
                report.send(task.session_id.clone()).unwrap();
                wait_until(&released);
                return completed_agent_execution();
            }
            // The first command reads a child's answer and leaves the read
            // behind. The lane is full, so the child runs in the slot the
            // turn lends.
            agents.spawn(&task.session_id, "first");
            let mut answer = agents.open_answer(&task.session_id, "first", false);
            assert!(wait_for_answer(answer.as_mut(), SETTLE).is_none());
            // The next command starts: the turn is working again.
            task.event_sink
                .as_ref()
                .expect("sink")
                .hold_locks(&task.session_id, &cancellation)
                .expect("locks");
            agents.spawn(&task.session_id, "second");
            report.send("working".to_owned()).unwrap();
            wait_until(&released);
            drop(answer);
            completed_agent_execution()
        }),
        lanes(2),
    )
    .unwrap();
    reach.set(&runtime);

    let first = reports.recv_timeout(PATIENCE).unwrap();
    assert!(first != middle && first != blocker, "{first}");
    assert_eq!(reports.recv_timeout(PATIENCE).unwrap(), "working");
    unblock.store(true, Ordering::SeqCst);
    assert_eq!(reports.recv_timeout(PATIENCE).unwrap(), "blocker done");
    // The turn and its first child work in a lane of two, so the second
    // child waits although the read is still parked.
    assert!(reports.recv_timeout(SETTLE).is_err());
    release.store(true, Ordering::SeqCst);
    let second = reports.recv_timeout(PATIENCE).unwrap();
    assert!(second != first && second != middle && second != blocker);
    runtime.shutdown().unwrap();
}

#[test]
fn a_child_takes_the_lock_its_waiting_parent_holds_and_gives_it_back() {
    let (temporary, runtime, mut request) = child_runtime_with_front_matter("locks: [repo]\n");
    let middle = admit(&runtime, &mut request, 1).remove(0);
    runtime.shutdown().unwrap();

    let reach = Arc::new(Reach::default());
    let agents = Arc::clone(&reach);
    let (report, reports) = mpsc::channel();
    let waiting = middle.clone();
    let runtime = Runtime::start_with_test_lanes(
        temporary.path().join("ansi.sqlite"),
        project_with_front_matter(&temporary.path().join("repository"), "locks: [repo]\n"),
        Arc::new(move |task, _cancellation| {
            if task.session_id == waiting {
                let before = agents.locks();
                agents.spawn(&task.session_id, "leaf");
                let mut answer = agents.open_answer(&task.session_id, "leaf", false);
                let joined = wait_for_answer(answer.as_mut(), PATIENCE).is_some();
                report
                    .send(("joined", joined, before, agents.locks()))
                    .unwrap();
            } else {
                let held = agents.locks();
                report.send(("leaf", true, held.clone(), held)).unwrap();
            }
            completed_agent_execution()
        }),
        lanes(2),
    )
    .unwrap();
    reach.set(&runtime);

    let (who, _ran, during, _same) = reports.recv_timeout(PATIENCE).unwrap();
    assert_eq!(who, "leaf");
    let (who, joined, before, after) = reports.recv_timeout(PATIENCE).unwrap();
    assert_eq!((who, joined), ("joined", true));
    // One owner at a time: the parent, then its child, then the parent again.
    assert_eq!(before.keys().collect::<Vec<_>>(), ["repo"]);
    assert_eq!(during.keys().collect::<Vec<_>>(), ["repo"]);
    assert_ne!(during["repo"], before["repo"]);
    assert_eq!(after, before);
    runtime.shutdown().unwrap();
}

#[test]
fn a_parent_whose_lock_another_session_took_waits_until_it_is_free() {
    let (temporary, runtime, mut request) = child_runtime_with_front_matter("locks: [repo]\n");
    let middle = admit(&runtime, &mut request, 1).remove(0);
    runtime.shutdown().unwrap();

    let repository = temporary.path().join("repository");
    let revision = project_with_front_matter(&repository, "locks: [repo]\n");
    let reach = Arc::new(Reach::default());
    let agents = Arc::clone(&reach);
    let (report, reports) = mpsc::channel();
    let proceed = Arc::new(AtomicBool::new(false));
    let release = Arc::new(AtomicBool::new(false));
    let (may_wait, rival_done) = (Arc::clone(&proceed), Arc::clone(&release));
    let waiting = middle.clone();
    let runtime = Runtime::start_with_test_lanes(
        temporary.path().join("ansi.sqlite"),
        revision.clone(),
        Arc::new(move |task, _cancellation| {
            if task.session_id == waiting {
                let before = agents.locks();
                report.send(("parent", before.clone())).unwrap();
                wait_until(&may_wait);
                agents.spawn(&task.session_id, "leaf");
                let mut answer = agents.open_answer(&task.session_id, "leaf", false);
                assert!(wait_for_answer(answer.as_mut(), PATIENCE).is_some());
                assert_eq!(agents.locks(), before);
                report.send(("joined", before)).unwrap();
            } else if task.session_id == "rival" {
                report.send(("rival", agents.locks())).unwrap();
                wait_until(&rival_done);
            } else {
                report.send(("leaf", agents.locks())).unwrap();
            }
            completed_agent_execution()
        }),
        lanes(2),
    )
    .unwrap();
    reach.set(&runtime);

    let (who, held) = reports.recv_timeout(PATIENCE).unwrap();
    assert_eq!(who, "parent");
    // Another session wants the same lock and queues behind the parent.
    let rival = ansi_dispatch::SessionMessageRequest::new(
        "hello",
        "worker",
        "rival".parse().unwrap(),
        revision.revision_id(),
        "rival-run".parse().unwrap(),
    )
    .with_lock_keys(vec!["repo".to_owned()]);
    let now = current_time_ms().unwrap();
    let identities = ansi_dispatch::SessionMessageIdentities::new(
        runtime_identity(now),
        runtime_identity(now),
        runtime_identity(now),
    );
    runtime
        .mutate(move |dispatch| dispatch.submit_session_message(&rival, identities))
        .unwrap()
        .unwrap();
    assert!(reports.recv_timeout(SETTLE).is_err());

    // The parent waits for its child, and the rival is first to the lock.
    proceed.store(true, Ordering::SeqCst);
    let (who, taken) = reports.recv_timeout(PATIENCE).unwrap();
    assert_eq!(who, "rival");
    assert_ne!(taken["repo"], held["repo"]);
    assert!(reports.recv_timeout(SETTLE).is_err());

    // Once the rival is done the child runs, and only then the parent.
    release.store(true, Ordering::SeqCst);
    assert_eq!(reports.recv_timeout(PATIENCE).unwrap().0, "leaf");
    assert_eq!(reports.recv_timeout(PATIENCE).unwrap(), ("joined", held));
    runtime.shutdown().unwrap();
}

#[test]
fn a_command_waits_for_the_locks_its_turn_gave_up() {
    let (temporary, runtime, mut request) = child_runtime_with_front_matter("locks: [repo]\n");
    let middle = admit(&runtime, &mut request, 1).remove(0);
    runtime.shutdown().unwrap();

    let reach = Arc::new(Reach::default());
    let agents = Arc::clone(&reach);
    let (report, reports) = mpsc::channel();
    let release = Arc::new(AtomicBool::new(false));
    let released = Arc::clone(&release);
    let waiting = middle.clone();
    let runtime = Runtime::start_with_test_lanes(
        temporary.path().join("ansi.sqlite"),
        project_with_front_matter(&temporary.path().join("repository"), "locks: [repo]\n"),
        Arc::new(move |task, cancellation| {
            if task.session_id != waiting {
                report.send("leaf").unwrap();
                wait_until(&released);
                return completed_agent_execution();
            }
            let before = agents.locks();
            agents.spawn(&task.session_id, "leaf");
            // The read is left behind, as by a timeout or `cat ... &`, with
            // the child now holding the lock.
            let mut answer = agents.open_answer(&task.session_id, "leaf", false);
            assert!(wait_for_answer(answer.as_mut(), SETTLE).is_none());
            report.send("next command").unwrap();
            task.event_sink
                .as_ref()
                .expect("sink")
                .hold_locks(&task.session_id, &cancellation)
                .expect("locks");
            assert_eq!(agents.locks(), before);
            report.send("running").unwrap();
            completed_agent_execution()
        }),
        lanes(2),
    )
    .unwrap();
    reach.set(&runtime);

    assert_eq!(reports.recv_timeout(PATIENCE).unwrap(), "leaf");
    assert_eq!(reports.recv_timeout(PATIENCE).unwrap(), "next command");
    // The command does not start while the child has the lock.
    assert!(reports.recv_timeout(SETTLE).is_err());
    release.store(true, Ordering::SeqCst);
    assert_eq!(reports.recv_timeout(PATIENCE).unwrap(), "running");
    runtime.shutdown().unwrap();
}
