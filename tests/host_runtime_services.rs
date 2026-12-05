use std::collections::{BTreeMap, VecDeque};
use std::fs;
use std::os::unix::fs::{MetadataExt, PermissionsExt, symlink};
use std::os::unix::net::UnixListener;
use std::path::Path;
use std::sync::{Arc, Barrier};
use std::thread;

use ansi::host::runtime_services::{
    RuntimeLease, RuntimeMetadata, RuntimeOwnerMode, RuntimePaths, RuntimePhase,
    RuntimeSocketDisposition,
};
use ansi::host::{
    CompletionHandoffErrorKind, ScheduleStatus, Scheduler, SchedulerErrorKind, attempt_completion,
};
use ansi_agent::{AgentRunResult, IdSource, RunStopReason};
use ansi_dispatch::Dispatch;
use ansi_journal::{Event, EventFilter};
use ansi_manifest::{AgentSpec, parse_agent};
use serde_json::{Value, json};
use tempfile::tempdir;

mod support;
use support::object;

fn scheduled_agents(declarations: &str) -> Vec<AgentSpec> {
    let source = format!(
        "---\nname: Worker\ndescription: Routes authored work.\n{declarations}---\nExecute the supplied objective.\n"
    );
    vec![parse_agent("worker", source.as_bytes()).expect("the test agent must parse")]
}

struct ScriptedIds {
    values: VecDeque<String>,
}

impl ScriptedIds {
    fn new(values: &[&str]) -> Self {
        let mut ids = VecDeque::new();
        for value in values {
            ids.push_back((*value).to_owned());
        }
        Self { values: ids }
    }
}

impl IdSource for ScriptedIds {
    fn next_id(&mut self) -> Result<String, ansi_agent::AgentError> {
        let Some(id) = self.values.pop_front() else {
            return Err(ansi_agent::AgentError::identity(
                "the scripted scheduler identity source is exhausted",
            ));
        };
        Ok(id)
    }
}

#[derive(Default)]
struct CountingIds {
    next: u64,
}

impl IdSource for CountingIds {
    fn next_id(&mut self) -> Result<String, ansi_agent::AgentError> {
        self.next += 1;
        Ok(format!("scheduler-event-{}", self.next))
    }
}

fn scheduling_vector_agents(case: &Value) -> Vec<AgentSpec> {
    let agent = case["agent_id"]
        .as_str()
        .expect("the vector agent id must be a string");
    let cron = case["schedule"]["cron"]
        .as_str()
        .expect("the vector cron must be a string");
    let enabled = case.get("enabled").and_then(Value::as_bool).unwrap_or(true);
    let mut schedule = format!(
        "enabled: {enabled}\nschedules:\n  - cron: {}\n",
        serde_json::to_string(cron).expect("the vector cron must serialize")
    );
    if let Some(timezone) = case["schedule"].get("timezone").and_then(Value::as_str) {
        schedule.push_str(&format!(
            "    timezone: {}\n",
            serde_json::to_string(timezone).expect("the vector timezone must serialize")
        ));
    }
    if let Some(catchup) = case["schedule"].get("catchup").and_then(Value::as_str) {
        schedule.push_str(&format!(
            "    catchup: {}\n",
            serde_json::to_string(catchup).expect("the vector catch-up value must serialize")
        ));
    }
    let source =
        format!("---\nname: Reporter\ndescription: Reports on schedule.\n{schedule}---\nReport.\n");
    vec![parse_agent(agent, source.as_bytes()).expect("the vector agent must parse")]
}

fn normalize_scheduler_aliases(value: &mut Value, aliases: &BTreeMap<String, String>) {
    match value {
        Value::Null | Value::Bool(_) | Value::Number(_) => {}
        Value::String(value) => {
            if let Some(alias) = aliases.get(value) {
                *value = alias.clone();
            }
        }
        Value::Array(values) => {
            for value in values {
                normalize_scheduler_aliases(value, aliases);
            }
        }
        Value::Object(values) => {
            for value in values.values_mut() {
                normalize_scheduler_aliases(value, aliases);
            }
        }
    }
}

#[test]
fn attempt_completion_records_metadata_and_rejects_malformed_usage() {
    let mut result = AgentRunResult {
        final_answer: "done".to_owned(),
        stop_reason: Some(RunStopReason::Finished),
        ..AgentRunResult::default()
    };
    result.telemetry.insert(
        "usage".to_owned(),
        json!({"prompt_tokens": 100, "completion_tokens": 20}),
    );
    result
        .telemetry
        .insert("model_context_tokens".to_owned(), json!(128_000));
    let completion = attempt_completion("2026-08-12T10:00:01Z", &result).unwrap();
    assert_eq!(completion.metadata()["final_answer"], "done");
    assert_eq!(completion.metadata()["stop_reason"], "finished");
    assert_eq!(completion.metadata()["context_window_tokens"], 128_000);
    assert!(completion.controls().is_empty());

    let mut bad_usage = AgentRunResult::default();
    bad_usage.telemetry.insert("usage".to_owned(), json!(12));
    let error = attempt_completion("2026-08-12T10:00:01Z", &bad_usage).unwrap_err();
    assert_eq!(error.kind(), CompletionHandoffErrorKind::MalformedUsage);
}

#[test]
fn scheduler_rejects_invalid_calendar_declarations_before_writing() {
    let cases = [
        (
            "schedules:\n  - cron: '* * * * * *'\n    timezone: UTC\n",
            SchedulerErrorKind::InvalidCron,
            "* * * * * *",
        ),
        (
            "schedules:\n  - cron: '61 * * * *'\n    timezone: UTC\n",
            SchedulerErrorKind::InvalidCron,
            "61 * * * *",
        ),
        (
            "schedules:\n  - cron: '* * * * *'\n    timezone: Mars/Olympus\n",
            SchedulerErrorKind::UnknownTimezone,
            "Mars/Olympus",
        ),
    ];

    for (declarations, expected_kind, expected_detail) in cases {
        let agents = scheduled_agents(declarations);
        let error = Scheduler::from_agents(&agents)
            .expect_err("the invalid calendar declaration must fail before a tick");

        assert_eq!(error.kind(), expected_kind);
        assert_eq!(error.reason(), expected_kind.reason());
        assert!(error.detail().contains(expected_detail));
    }
}

#[test]
fn scheduler_emits_the_current_utc_minute_and_exact_audit_fact() {
    let agents = scheduled_agents("schedules:\n  - cron: '* * * * *'\n    timezone: UTC\n");
    let scheduler = Scheduler::from_agents(&agents).expect("the schedule must compile");
    let mut dispatch = Dispatch::open_in_memory().expect("the journal must open");
    let mut ids = ScriptedIds::new(&["scheduled-current", "decision-current"]);
    let now_ms = 1_786_615_633_000;

    let requested = scheduler
        .tick(&mut dispatch, now_ms, &mut ids)
        .expect("the current minute must tick");

    assert_eq!(requested.len(), 1);
    let occurrence = &requested[0];
    assert_eq!(occurrence.id, "scheduled-current");
    assert_eq!(occurrence.event_type, "agent.worker.scheduled");
    assert_eq!(occurrence.source, "ansi:scheduler");
    assert_eq!(
        occurrence.payload,
        object(json!({
            "date": "2026-08-13",
            "timestamp": "2026-08-13T10:07:00+00:00",
        }))
    );
    assert_eq!(
        occurrence.idempotency_key.as_deref(),
        Some("schedule:worker:* * * * *:2026-08-13T10:07:00+00:00")
    );
    assert_eq!(occurrence.caused_by, None);
    assert_eq!(occurrence.timestamp_ms, now_ms);

    let events = dispatch
        .list_events(&EventFilter::default())
        .expect("the scheduler facts must be readable");
    assert_eq!(events.len(), 2);
    let decision = &events[1];
    assert_eq!(decision.id, "decision-current");
    assert_eq!(decision.event_type, "ansi.scheduler.tick.published");
    assert_eq!(decision.source, "ansi:scheduler");
    assert_eq!(decision.caused_by.as_deref(), Some("scheduled-current"));
    assert_eq!(
        decision.idempotency_key.as_deref(),
        Some("scheduler:published:worker:0:* * * * *:UTC:2026-08-13T10:07:00+00:00")
    );
    assert_eq!(
        decision.payload,
        object(json!({
            "agent": "worker",
            "schedule_index": 0,
            "event_type": "agent.worker.scheduled",
            "cron": "* * * * *",
            "timezone": "UTC",
            "scheduled_at": "2026-08-13T10:07:00+00:00",
            "observed_at": "2026-08-13T10:07:13+00:00",
            "next_at": "2026-08-13T10:08:00+00:00",
            "status": "published",
            "reason": "due now",
            "published_event_id": "scheduled-current",
        }))
    );
    assert_eq!(
        dispatch
            .unrouted_ingress_events()
            .expect("unrouted ingress must remain discoverable"),
        ["scheduled-current"]
    );
    assert_eq!(dispatch.list_queue_items().expect("queue items").len(), 1);
}

#[test]
fn latest_schedule_activates_before_publishing() {
    let agents = scheduled_agents(
        "schedules:\n  - cron: '* * * * *'\n    timezone: UTC\n    catchup: latest\n",
    );
    let scheduler = Scheduler::from_agents(&agents).expect("the schedule must compile");
    let mut dispatch = Dispatch::open_in_memory().expect("the journal must open");
    let mut ids = ScriptedIds::new(&["activation-first", "scheduled-first", "decision-first"]);

    let requested = scheduler
        .tick(&mut dispatch, 1_786_615_530_000, &mut ids)
        .expect("the latest schedule must tick");

    assert_eq!(requested.len(), 1);
    let events = dispatch
        .list_events(&EventFilter::default())
        .expect("the scheduler facts must be readable");
    let mut event_types = Vec::new();
    for event in &events {
        event_types.push(event.event_type.as_str());
    }
    assert_eq!(
        event_types,
        [
            "ansi.scheduler.tick.activated",
            "agent.worker.scheduled",
            "ansi.scheduler.tick.published",
        ]
    );
    let activation = &events[0];
    assert_eq!(
        activation.idempotency_key.as_deref(),
        Some("scheduler:activated:worker:0:* * * * *:UTC:latest")
    );
    assert_eq!(
        activation.payload,
        object(json!({
            "agent": "worker",
            "schedule_index": 0,
            "event_type": "agent.worker.scheduled",
            "cron": "* * * * *",
            "timezone": "UTC",
            "catchup": "latest",
            "observed_at": "2026-08-13T10:05:30+00:00",
            "status": "activated",
            "reason": "schedule first observed",
        }))
    );
}

#[test]
fn duplicate_scheduler_tick_records_one_skipped_decision() {
    let agents = scheduled_agents("schedules:\n  - cron: '* * * * *'\n    timezone: UTC\n");
    let scheduler = Scheduler::from_agents(&agents).expect("the schedule must compile");
    let mut dispatch = Dispatch::open_in_memory().expect("the journal must open");
    let mut ids = ScriptedIds::new(&[
        "scheduled-first",
        "published-first",
        "scheduled-retry",
        "skipped-retry",
        "scheduled-later-retry",
        "skipped-later-retry",
    ]);
    let now_ms = 1_786_615_633_000;

    let first = scheduler
        .tick(&mut dispatch, now_ms, &mut ids)
        .expect("the first tick must publish");
    let retry = scheduler
        .tick(&mut dispatch, now_ms, &mut ids)
        .expect("the retry must resolve its duplicate");
    let later_retry = scheduler
        .tick(&mut dispatch, now_ms, &mut ids)
        .expect("the complete retry must remain idempotent");

    assert_eq!(first.len(), 1);
    assert!(retry.is_empty());
    assert!(later_retry.is_empty());
    let events = dispatch
        .list_events(&EventFilter::default())
        .expect("the scheduler facts must be readable");
    assert_eq!(events.len(), 3);
    assert_eq!(events[2].event_type, "ansi.scheduler.tick.skipped");
    assert_eq!(events[2].caused_by.as_deref(), Some("scheduled-first"));
    assert_eq!(
        events[2].idempotency_key.as_deref(),
        Some("scheduler:skipped:worker:0:* * * * *:UTC:2026-08-13T10:07:00+00:00")
    );
    assert_eq!(events[2].payload["status"], "skipped");
    assert_eq!(events[2].payload["reason"], "already published");
    assert_eq!(events[2].payload["published_event_id"], "scheduled-first");
}

#[test]
fn two_scheduler_handles_resolve_one_occurrence_key() {
    let agents = scheduled_agents("schedules:\n  - cron: '* * * * *'\n    timezone: UTC\n");
    let scheduler = Scheduler::from_agents(&agents).expect("the schedule must compile");
    let directory = tempdir().expect("the scheduler directory must exist");
    let path = directory.path().join("scheduler-race.sqlite3");
    drop(Dispatch::open(&path).expect("the shared journal must initialize"));
    let barrier = Arc::new(Barrier::new(3));
    let mut threads = Vec::new();
    for number in 1..=2 {
        let scheduler = scheduler.clone();
        let path = path.clone();
        let barrier = Arc::clone(&barrier);
        threads.push(thread::spawn(move || {
            let mut dispatch = Dispatch::open(path).expect("the scheduler handle must open");
            let occurrence = format!("scheduled-race-{number}");
            let decision = format!("decision-race-{number}");
            let mut ids = ScriptedIds::new(&[&occurrence, &decision]);
            barrier.wait();
            scheduler
                .tick(&mut dispatch, 1_786_615_633_000, &mut ids)
                .expect("the concurrent tick must resolve")
        }));
    }
    barrier.wait();
    let mut published = 0;
    for thread in threads {
        published += thread
            .join()
            .expect("the concurrent scheduler must finish")
            .len();
    }

    assert_eq!(published, 1);
    let dispatch = Dispatch::open(&path).expect("the shared journal must reopen");
    let events = dispatch
        .list_events(&EventFilter::default())
        .expect("the scheduler facts must be readable");
    let occurrences: Vec<_> = events
        .iter()
        .filter(|event| event.event_type == "agent.worker.scheduled")
        .collect();
    let published_decisions: Vec<_> = events
        .iter()
        .filter(|event| event.event_type == "ansi.scheduler.tick.published")
        .collect();
    let skipped_decisions: Vec<_> = events
        .iter()
        .filter(|event| event.event_type == "ansi.scheduler.tick.skipped")
        .collect();
    assert_eq!(occurrences.len(), 1);
    assert_eq!(published_decisions.len(), 1);
    assert!(skipped_decisions.len() <= 1);
    for decision in published_decisions.iter().chain(&skipped_decisions) {
        assert_eq!(
            decision.caused_by.as_deref(),
            Some(occurrences[0].id.as_str())
        );
    }
    assert_eq!(dispatch.list_queue_items().expect("queue items").len(), 1);
}

#[test]
fn scheduler_reuses_a_retained_activation_after_interruption() {
    let agents = scheduled_agents(
        "schedules:\n  - cron: '* * * * *'\n    timezone: UTC\n    catchup: latest\n",
    );
    let scheduler = Scheduler::from_agents(&agents).expect("the schedule must compile");
    let mut dispatch = Dispatch::open_in_memory().expect("the journal must open");
    dispatch
        .append_trusted_event(Event {
            id: "activation-retained".to_owned(),
            event_type: "ansi.scheduler.tick.activated".to_owned(),
            source: "ansi:scheduler".to_owned(),
            payload: object(json!({
                "agent": "worker",
                "schedule_index": 0,
                "event_type": "agent.worker.scheduled",
                "cron": "* * * * *",
                "timezone": "UTC",
                "catchup": "latest",
                "observed_at": "2026-08-13T10:05:30+00:00",
                "status": "activated",
                "reason": "schedule first observed",
            })),
            idempotency_key: Some("scheduler:activated:worker:0:* * * * *:UTC:latest".to_owned()),
            caused_by: None,
            session_id: None,
            run_id: None,
            turn_id: None,
            timestamp_ms: 1_786_615_530_000,
            cursor: None,
        })
        .expect("the retained activation must be seeded");
    let mut ids = ScriptedIds::new(&[
        "activation-retry",
        "scheduled-after-activation",
        "decision-after-activation",
    ]);

    let requested = scheduler
        .tick(&mut dispatch, 1_786_615_570_000, &mut ids)
        .expect("the interrupted tick must resume");

    assert_eq!(requested.len(), 1);
    let events = dispatch
        .list_events(&EventFilter::default())
        .expect("the scheduler facts must be readable");
    assert_eq!(events.len(), 3);
    assert_eq!(events[0].id, "activation-retained");
    assert_eq!(events[1].event_type, "agent.worker.scheduled");
    assert_eq!(events[2].payload["status"], "published");
}

#[test]
fn scheduler_repairs_an_occurrence_without_a_decision() {
    let agents = scheduled_agents("schedules:\n  - cron: '* * * * *'\n    timezone: UTC\n");
    let scheduler = Scheduler::from_agents(&agents).expect("the schedule must compile");
    let mut dispatch = Dispatch::open_in_memory().expect("the journal must open");
    dispatch
        .ingest_event(Event {
            id: "scheduled-retained".to_owned(),
            event_type: "agent.worker.scheduled".to_owned(),
            source: "ansi:scheduler".to_owned(),
            payload: object(json!({
                "date": "2026-08-13",
                "timestamp": "2026-08-13T10:07:00+00:00",
            })),
            idempotency_key: Some("schedule:worker:* * * * *:2026-08-13T10:07:00+00:00".to_owned()),
            caused_by: None,
            session_id: None,
            run_id: None,
            turn_id: None,
            timestamp_ms: 1_786_615_620_000,
            cursor: None,
        })
        .expect("the retained occurrence must be seeded");
    let mut ids = ScriptedIds::new(&["scheduled-retry", "decision-repair"]);

    let requested = scheduler
        .tick(&mut dispatch, 1_786_615_633_000, &mut ids)
        .expect("the missing decision must be repaired");

    assert!(requested.is_empty());
    let events = dispatch
        .list_events(&EventFilter::default())
        .expect("the scheduler facts must be readable");
    assert_eq!(events.len(), 2);
    assert_eq!(events[1].id, "decision-repair");
    assert_eq!(events[1].event_type, "ansi.scheduler.tick.published");
    assert_eq!(events[1].caused_by.as_deref(), Some("scheduled-retained"));
    assert_eq!(
        events[1].payload["published_event_id"],
        "scheduled-retained"
    );
}

#[test]
fn scheduler_status_is_derived_from_retained_tick_facts() {
    let agents = scheduled_agents("schedules:\n  - cron: '* * * * *'\n    timezone: UTC\n");
    let scheduler = Scheduler::from_agents(&agents).expect("the schedule must compile");
    let mut dispatch = Dispatch::open_in_memory().expect("the journal must open");
    let now_ms = 1_786_615_633_000;

    let pending = scheduler
        .status(&dispatch, now_ms)
        .expect("pending status must be readable");
    assert_eq!(
        pending,
        [ScheduleStatus {
            agent: "worker".to_owned(),
            cron: "* * * * *".to_owned(),
            timezone: Some("UTC".to_owned()),
            status: "pending".to_owned(),
            last_published_at: None,
            next_at: "2026-08-13T10:08:00+00:00".to_owned(),
            reason: "next tick is in the future".to_owned(),
        }]
    );

    let mut ids = ScriptedIds::new(&["scheduled-status", "decision-status"]);
    scheduler
        .tick(&mut dispatch, now_ms, &mut ids)
        .expect("the current minute must publish");
    let published = scheduler
        .status(&dispatch, now_ms)
        .expect("published status must be readable");

    assert_eq!(
        published,
        [ScheduleStatus {
            agent: "worker".to_owned(),
            cron: "* * * * *".to_owned(),
            timezone: Some("UTC".to_owned()),
            status: "published".to_owned(),
            last_published_at: Some("2026-08-13T10:07:00+00:00".to_owned()),
            next_at: "2026-08-13T10:08:00+00:00".to_owned(),
            reason: "due now".to_owned(),
        }]
    );
}

#[test]
fn scheduler_runtime_vectors_match_the_python_ground_truth() {
    let document: Value =
        serde_json::from_str(include_str!("../spec/vectors/scheduling/runtime.json"))
            .expect("the scheduling runtime vector must be valid JSON");
    assert_eq!(document["format"], "ansi-scheduling-runtime-v0");
    let cases = document["recurring_schedules"]
        .as_array()
        .expect("the scheduling runtime cases must be an array");

    for case in cases {
        let name = case["name"]
            .as_str()
            .expect("the vector case name must be a string");
        let agents = scheduling_vector_agents(case);
        let scheduler = Scheduler::from_agents(&agents)
            .unwrap_or_else(|error| panic!("scheduler vector {name:?} must compile: {error}"));
        let mut dispatch = Dispatch::open_in_memory().expect("the vector journal must open");
        let mut ids = CountingIds::default();
        let ticks = case["ticks"]
            .as_array()
            .expect("the vector ticks must be an array");
        let mut published_per_tick = Vec::new();
        for tick in ticks {
            let tick = tick
                .as_str()
                .expect("the vector tick must be an RFC 3339 string");
            let tick: jiff::Timestamp = tick
                .parse()
                .expect("the vector tick must be valid RFC 3339");
            let published = scheduler
                .tick(&mut dispatch, tick.as_millisecond(), &mut ids)
                .unwrap_or_else(|error| panic!("scheduler vector {name:?} tick failed: {error}"));
            published_per_tick.push(published.len());
        }
        assert_eq!(
            serde_json::to_value(&published_per_tick).expect("the published counts must serialize"),
            case["expected"]["published_per_tick"],
            "scheduler vector {name:?} published counts diverged"
        );

        let events = dispatch
            .list_events(&EventFilter::default())
            .unwrap_or_else(|error| panic!("scheduler vector {name:?} journal failed: {error}"));
        let expected_events = case["expected"]["events"]
            .as_array()
            .expect("the expected scheduler events must be an array");
        assert_eq!(
            events.len(),
            expected_events.len(),
            "scheduler vector {name:?} event count diverged"
        );
        let mut aliases = BTreeMap::new();
        for (event, expected) in events.iter().zip(expected_events) {
            let alias = expected["alias"]
                .as_str()
                .expect("the expected scheduler alias must be a string");
            aliases.insert(event.id.clone(), alias.to_owned());
        }
        let mut contracts = Vec::new();
        for (event, expected) in events.iter().zip(expected_events) {
            let mut contract = json!({
                "alias": expected["alias"],
                "type": event.event_type,
                "idempotency_key": event.idempotency_key,
                "caused_by": event.caused_by,
                "payload": event.payload,
            });
            normalize_scheduler_aliases(&mut contract, &aliases);
            contracts.push(contract);
        }
        assert_eq!(
            Value::Array(contracts),
            case["expected"]["events"],
            "scheduler vector {name:?} event contract diverged"
        );

        let tick = ticks
            .last()
            .and_then(Value::as_str)
            .expect("the vector must have a final RFC 3339 tick");
        let tick: jiff::Timestamp = tick
            .parse()
            .expect("the final vector tick must be valid RFC 3339");
        let status = scheduler
            .status(&dispatch, tick.as_millisecond())
            .unwrap_or_else(|error| panic!("scheduler vector {name:?} status failed: {error}"));
        assert_eq!(
            serde_json::to_value(status).expect("the scheduler status must serialize"),
            case["expected"]["read_model"],
            "scheduler vector {name:?} status diverged"
        );
    }
}

fn runtime_metadata(
    paths: &RuntimePaths,
    project_root: &Path,
    instance_id: &str,
    phase: RuntimePhase,
) -> RuntimeMetadata {
    RuntimeMetadata::new(
        instance_id,
        42,
        RuntimeOwnerMode::Foreground,
        phase,
        project_root,
        paths,
        1_786_614_000_000,
    )
}

#[test]
fn runtime_sockets_do_not_grow_with_the_state_directory() {
    let directory = tempdir().expect("the runtime path directory must exist");
    let shallow = RuntimePaths::new(directory.path());
    let deep_dir = directory
        .path()
        .join("a-very-long-directory-name-that-keeps-going")
        .join("and-another-long-segment-beneath-it")
        .join("and-one-more-so-the-path-clearly-exceeds-the-limit");
    let deep = RuntimePaths::new(&deep_dir);

    assert_eq!(
        shallow.socket().as_os_str().len(),
        deep.socket().as_os_str().len()
    );
    assert_ne!(shallow.socket_dir(), deep.socket_dir());
    assert_eq!(
        RuntimePaths::new(directory.path()).socket_dir(),
        shallow.socket_dir()
    );
}

#[test]
fn runtime_sockets_share_a_directory_before_and_after_the_state_directory_exists() {
    let directory = tempdir().expect("the runtime path directory must exist");
    let state_dir = directory.path().join(".ansi");
    let before = RuntimePaths::new(&state_dir);
    fs::create_dir(&state_dir).expect("the state directory must be creatable");
    let after = RuntimePaths::new(&state_dir);

    assert_eq!(before.socket_dir(), after.socket_dir());
}

#[test]
fn runtime_lease_creates_an_owner_only_socket_directory() {
    let directory = tempdir().expect("the runtime lease parent must exist");
    let paths = RuntimePaths::new(directory.path());
    let _lease = RuntimeLease::acquire(paths.clone()).expect("the owner must acquire");

    let metadata = fs::symlink_metadata(paths.socket_dir()).expect("the socket directory exists");
    assert!(metadata.is_dir());
    assert_eq!(metadata.permissions().mode() & 0o777, 0o700);
    let _ = fs::remove_dir_all(paths.socket_dir());
}

#[test]
fn runtime_lease_creates_owner_only_state_and_holds_one_persistent_inode() {
    let directory = tempdir().expect("the runtime lease parent must exist");
    let state_dir = directory.path().join(".ansi");
    let paths = RuntimePaths::new(&state_dir);
    let lease = RuntimeLease::acquire(paths.clone()).expect("the first owner must acquire");

    let state_mode = fs::symlink_metadata(&state_dir)
        .expect("the state directory must exist")
        .permissions()
        .mode()
        & 0o777;
    let lock_metadata = fs::symlink_metadata(paths.lock()).expect("the lock must exist");
    assert_eq!(state_mode, 0o700);
    assert_eq!(lock_metadata.permissions().mode() & 0o777, 0o600);
    let inode = (lock_metadata.dev(), lock_metadata.ino());

    let error = RuntimeLease::acquire(paths.clone())
        .expect_err("a second owner must not acquire the held lease");
    assert_eq!(error.reason(), "lease_held");

    drop(lease);
    let lease = RuntimeLease::acquire(paths.clone()).expect("the released lease must be reusable");
    let reused = fs::symlink_metadata(paths.lock()).expect("the lock must remain");
    assert_eq!((reused.dev(), reused.ino()), inode);
    drop(lease);
    assert!(paths.lock().exists());
}

#[test]
fn runtime_metadata_replaces_atomically_with_owner_only_permissions() {
    let directory = tempdir().expect("the runtime metadata directory must exist");
    let state_dir = directory.path().join(".ansi");
    let paths = RuntimePaths::new(&state_dir);
    let lease = RuntimeLease::acquire(paths.clone()).expect("the owner must acquire");
    let running = runtime_metadata(
        &paths,
        directory.path(),
        "instance-running",
        RuntimePhase::Running,
    );
    lease
        .write_metadata(&running)
        .expect("running metadata must commit");
    let stopping = runtime_metadata(
        &paths,
        directory.path(),
        "instance-stopping",
        RuntimePhase::Stopping,
    );
    lease
        .write_metadata(&stopping)
        .expect("stopping metadata must replace running metadata");

    let retained = RuntimeMetadata::read(&paths)
        .expect("metadata must be readable")
        .expect("metadata must exist");
    assert_eq!(retained, stopping);
    assert_eq!(retained.schema_version, 1);
    assert_eq!(retained.ansi_version, env!("CARGO_PKG_VERSION"));
    assert_eq!(retained.instance_id, "instance-stopping");
    assert_eq!(retained.pid, 42);
    assert_eq!(retained.mode, RuntimeOwnerMode::Foreground);
    assert_eq!(retained.phase, RuntimePhase::Stopping);
    assert_eq!(retained.project_root, directory.path());
    assert_eq!(retained.state_dir, state_dir);
    assert_eq!(retained.socket, paths.socket());
    assert_eq!(retained.started_at_ms, 1_786_614_000_000);
    let metadata_mode = fs::symlink_metadata(paths.metadata())
        .expect("the metadata must exist")
        .permissions()
        .mode()
        & 0o777;
    assert_eq!(metadata_mode, 0o600);
    assert!(!state_dir.join("runtime.json.tmp").exists());
}

#[test]
fn runtime_lease_removes_only_matching_or_regular_stale_metadata() {
    let directory = tempdir().expect("the runtime metadata directory must exist");
    let paths = RuntimePaths::new(directory.path());
    let lease = RuntimeLease::acquire(paths.clone()).expect("the owner must acquire");
    let metadata = runtime_metadata(
        &paths,
        directory.path(),
        "current-instance",
        RuntimePhase::Running,
    );
    lease
        .write_metadata(&metadata)
        .expect("owner metadata must commit");

    assert!(
        !lease
            .remove_metadata("replacement-instance")
            .expect("replacement metadata must be preserved")
    );
    assert!(paths.metadata().exists());
    assert!(
        lease
            .remove_metadata("current-instance")
            .expect("matching metadata must be removed")
    );

    fs::write(paths.metadata(), "not json\n").expect("stale metadata must exist");
    assert!(
        lease
            .remove_stale_metadata()
            .expect("regular stale metadata must be removed")
    );
    assert!(!paths.metadata().exists());

    let target = directory.path().join("metadata-target");
    symlink(&target, paths.metadata()).expect("the metadata symlink must exist");
    let error = lease
        .remove_stale_metadata()
        .expect_err("metadata symlinks must be preserved");
    assert_eq!(error.reason(), "metadata");
    assert!(
        fs::symlink_metadata(paths.metadata())
            .expect("the metadata symlink must remain")
            .file_type()
            .is_symlink()
    );
}

#[test]
fn runtime_lease_removes_only_stale_lifecycle_sockets() {
    let directory = tempdir().expect("the stale socket directory must exist");
    let paths = RuntimePaths::new(directory.path());
    let lease = RuntimeLease::acquire(paths.clone()).expect("the owner must acquire");
    let runtime = UnixListener::bind(paths.socket()).expect("the stale fixture must bind");
    drop(runtime);

    // A stale socket in the world belongs to a dead process, whose listener
    // the kernel closed long ago. Here the listener was closed a moment
    // ago, and macOS finishes that asynchronously, so under load a connect
    // may still succeed briefly; the reconciliation is retried until the
    // close has landed.
    let mut reconciled = lease.reconcile_stale_sockets();
    for _ in 0..50 {
        match &reconciled {
            Err(error) if error.reason() == "socket_live" => {
                std::thread::sleep(std::time::Duration::from_millis(10));
                reconciled = lease.reconcile_stale_sockets();
            }
            _settled => break,
        }
    }
    let reconciled = reconciled.expect("stale sockets must reconcile");

    assert_eq!(reconciled.runtime, RuntimeSocketDisposition::RemovedStale);
    assert!(!paths.socket().exists());
}

#[test]
fn runtime_lease_preserves_a_live_socket() {
    let directory = tempdir().expect("the live socket directory must exist");
    let paths = RuntimePaths::new(directory.path());
    let lease = RuntimeLease::acquire(paths.clone()).expect("the owner must acquire");
    let live = UnixListener::bind(paths.socket()).expect("the live fixture must bind");

    let error = lease
        .reconcile_stale_sockets()
        .expect_err("a live endpoint must prevent reconciliation");

    assert_eq!(error.reason(), "socket_live");
    assert!(paths.socket().exists());
    drop(live);
    fs::remove_dir_all(paths.socket_dir()).expect("the socket directory must be removable");
}

#[test]
fn runtime_lease_preserves_regular_files_and_symlinks() {
    let directory = tempdir().expect("the occupied socket directory must exist");
    let paths = RuntimePaths::new(directory.path());
    let lease = RuntimeLease::acquire(paths.clone()).expect("the owner must acquire");
    fs::write(paths.socket(), "occupied").expect("the regular fixture must exist");

    let error = lease
        .reconcile_stale_sockets()
        .expect_err("a regular file must prevent reconciliation");

    assert_eq!(error.reason(), "socket_occupied");
    assert_eq!(
        fs::read_to_string(paths.socket()).expect("the regular fixture must remain"),
        "occupied"
    );

    fs::remove_file(paths.socket()).expect("the regular fixture is replaced");
    let target = directory.path().join("socket-target");
    symlink(&target, paths.socket()).expect("the symlink fixture must exist");

    let error = lease
        .reconcile_stale_sockets()
        .expect_err("a symlink must prevent reconciliation");

    assert_eq!(error.reason(), "socket_occupied");
    assert!(
        fs::symlink_metadata(paths.socket())
            .expect("the symlink fixture must remain")
            .file_type()
            .is_symlink()
    );
    fs::remove_dir_all(paths.socket_dir()).expect("the socket directory must be removable");
}
