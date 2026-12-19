//! Tests of the runtime, one file per concern, sharing the fixtures below:
//! projects to serve, a runtime with a child already admitted, and drafts
//! and executions a test agent returns.

use std::fs;
use std::io::{Read, Write};
use std::net::TcpListener;
use std::sync::{Arc, Barrier};

use serde_json::Map;
use tempfile::TempDir;

use super::*;

mod actor;
mod agents;
mod cancellation;
mod children;
pub(super) mod clock;
mod dead_end;
mod lanes;
mod mailbox;
mod parent_context;
mod parking;
mod script;
mod selectors;

fn project(root: &Path) -> ProjectRevision {
    project_with_front_matter(root, "")
}

/// A project whose worker retries after `backoff_seconds`, so a test of a
/// retry need not wait the default five seconds.
fn project_with_retry_backoff(root: &Path, backoff_seconds: f64) -> ProjectRevision {
    project_with_front_matter(
        root,
        &format!("retry:\n  backoff_seconds: {backoff_seconds}\n"),
    )
}

fn project_with_front_matter(root: &Path, extra: &str) -> ProjectRevision {
    let agents = root.join("agents");
    fs::create_dir_all(&agents).expect("agents directory");
    fs::write(
        agents.join("worker.md"),
        format!(
            "---\nname: Worker\ndescription: Routes events.\nsubscribes: [example.created]\n{extra}---\nWork.\n"
        ),
    )
    .expect("agent source");
    ProjectRevision::load(root).expect("project revision")
}

fn child_runtime() -> (TempDir, Runtime, Value) {
    child_runtime_with_front_matter("")
}

/// A runtime without agents whose `parent` shell can admit `worker`
/// children, the worker's front matter extended with `extra`.
fn child_runtime_with_front_matter(extra: &str) -> (TempDir, Runtime, Value) {
    let temporary = TempDir::new().expect("temporary directory");
    let repository = temporary.path().join("repository");
    fs::create_dir(&repository).expect("repository");
    let revision = project_with_front_matter(&repository, extra);
    for arguments in [
        vec!["init", "--quiet"],
        vec!["add", "."],
        vec![
            "-c",
            "user.name=Test",
            "-c",
            "user.email=test@example.com",
            "-c",
            "commit.gpgsign=false",
            "commit",
            "--quiet",
            "-m",
            "initial",
        ],
    ] {
        assert!(
            std::process::Command::new("git")
                .args(arguments)
                .current_dir(&repository)
                .status()
                .expect("git")
                .success()
        );
    }
    fs::write(repository.join("input"), "dirty input").expect("input");
    let runtime = Runtime::start_without_agents_for_test(
        temporary.path().join("ansi.sqlite"),
        revision.clone(),
    )
    .expect("runtime");
    runtime
        .mutate(move |dispatch| {
            dispatch.append_trusted_event(crate::shell_binding_event("parent", &repository, 1))
        })
        .expect("actor")
        .expect("binding");
    let request = serde_json::json!({
        "action": "admit", "key": "request-1", "parent": "parent",
        "objective": "fix it", "stdin": "evidence", "agent": "worker",
        "cwd": temporary.path().join("repository"), "revision_id": revision.revision_id(),
    });
    (temporary, runtime, request)
}

fn draft(id: usize) -> DraftEvent {
    DraftEvent {
        event_type: "example.created".to_owned(),
        source: "test".to_owned(),
        payload: Map::new(),
        idempotency_key: Some(format!("example:{id}")),
        caused_by: None,
        session_id: None,
        run_id: None,
        turn_id: None,
    }
}

fn completed_agent_execution() -> AgentExecution {
    AgentExecution::Completed(AttemptCompletion::new(
        "2026-08-13T00:00:00Z",
        ansi_dispatch::AttemptCompletionDisposition::Succeeded,
        Map::new(),
        Vec::new(),
    ))
}
