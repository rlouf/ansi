//! Validates that every worked example under `examples/` parses cleanly through
//! ansi's real workspace config, agent/skill manifest, and plugin manifest loaders.

use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use ansi::host::{ProjectConfig, ProjectRevision, discover_skills};
use ansi_plugin::{WebhookVerify, parse_manifest};

fn example_dir(name: &str) -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("examples")
        .join(name)
}

#[test]
fn rust_project_example_loads_config_agent_hooks_and_skill() {
    let dir = example_dir("rust-project");

    let config = ProjectConfig::load(&dir).expect("rust-project ansi.toml must parse");
    let vm = config.vm.expect("rust-project must configure [vm]");
    assert_eq!(vm.image.as_deref(), Some("rust:1-slim"));
    assert_eq!(vm.runners, vec!["claude".to_owned(), "codex".to_owned()]);

    let project = ProjectRevision::load(&dir).expect("rust-project agents must parse");
    let coder = project.agent("coder").expect("coder agent must exist");
    assert_eq!(coder.skills, vec!["safe-refactor".to_owned()]);

    let assets = project
        .agent_assets("coder")
        .expect("coder directory assets must load");
    assert!(
        !assets.pre_command.is_empty(),
        "coder must ship a pre-command hook"
    );
    assert!(
        !assets.pre_finish.is_empty(),
        "coder must ship a pre-finish hook"
    );

    let skills = discover_skills(&dir);
    assert!(
        skills.skills.iter().any(|s| s.name == "safe-refactor"),
        "safe-refactor skill must be discovered"
    );
}

#[test]
fn pr_triage_automation_example_loads_http_webhook_agents_and_graph() {
    let dir = example_dir("pr-triage-automation");

    let config = ProjectConfig::load(&dir).expect("pr-triage-automation ansi.toml must parse");
    let http = config
        .http
        .expect("pr-triage-automation must configure [http]");
    assert_eq!(http.bind, "127.0.0.1:8787");
    assert_eq!(http.token_env.as_deref(), Some("ANSI_HTTP_TOKEN"));

    let plugin_yaml = fs::read(dir.join("plugins/github/plugin.yaml")).expect("read github plugin");
    let manifest = parse_manifest(&plugin_yaml).expect("github plugin.yaml must parse");
    assert_eq!(manifest.name.as_str(), "github");
    let webhook = manifest
        .webhook
        .expect("github plugin must declare webhook");
    assert!(matches!(
        webhook.verify,
        WebhookVerify::HmacSha256 {
            ref header,
            ref prefix
        } if header == "x-hub-signature-256" && prefix.as_deref() == Some("sha256=")
    ));

    let project = ProjectRevision::load(&dir).expect("pr-triage-automation agents must parse");
    let routes = project
        .routes()
        .expect("pr-triage-automation event routes must compile");
    assert_eq!(routes.len(), 2);
    let triage = project.agent("triage").expect("triage agent must exist");
    assert!(triage.output.is_some(), "triage must declare output schema");
    let reviewer = project
        .agent("reviewer")
        .expect("reviewer agent must exist");
    assert_eq!(reviewer.locks, vec!["pr-review".to_owned()]);

    let home = tempfile::tempdir().expect("tempdir");
    let output = Command::new(env!("CARGO_BIN_EXE_ansi"))
        .current_dir(&dir)
        .env("HOME", home.path())
        .env("XDG_STATE_HOME", home.path().join(".local/state"))
        .env("XDG_DATA_HOME", home.path().join(".local/share"))
        .env_remove("ANSI_SESSION")
        .env_remove("ANSI_SESSION_STORE")
        .stdin(Stdio::null())
        .args(["agents", "graph"])
        .output()
        .expect("run ansi agents graph");
    assert!(
        output.status.success(),
        "ansi agents graph failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(stdout.contains("triage"), "{stdout}");
    assert!(stdout.contains("reviewer"), "{stdout}");
    assert!(stdout.contains("pr.triaged"), "{stdout}");
}

#[test]
fn python_client_example_exposes_the_builds_agent() {
    let dir = example_dir("python-client");
    let project = ProjectRevision::load(&dir).expect("python-client agents must parse");
    project.agent("builds").expect("builds agent must exist");
}

#[test]
fn manager_and_reports_example_loads_agents_jobs_and_graph() {
    let dir = example_dir("manager-and-reports");
    ProjectConfig::load(&dir).expect("manager-and-reports ansi.toml must parse");

    let project = ProjectRevision::load(&dir).expect("manager-and-reports agents must parse");
    project
        .routes()
        .expect("manager-and-reports event routes must compile");
    let manager = project.agent("manager").expect("manager agent must exist");
    assert!(
        manager.jobs.is_some(),
        "the manager must bound the children it may spawn"
    );
    project.agent("report").expect("report agent must exist");
    // The prompt names the commands the example is about.
    for command in [
        "/mailbox/watch",
        "/sessions/spawn",
        "/events/wait --all '[{\"children\": \"all\"}]'",
        "/mailbox/pending",
    ] {
        assert!(manager.instructions.contains(command), "{command}");
    }
}

#[test]
fn coach_and_mounts_example_loads_mounts_schedule_bins_and_private_skill() {
    let dir = example_dir("coach-and-mounts");

    let project = ProjectRevision::load(&dir).expect("coach-and-mounts agents must parse");
    assert!(project.agent("implementer").is_some());
    let assets = project
        .agent_assets("implementer")
        .expect("implementer directory assets must load");
    assert!(
        assets.bin.contains_key("test-summary"),
        "implementer must ship bin/test-summary"
    );
    assert!(
        !assets.skill_roots.is_empty(),
        "implementer must expose its private skills directory"
    );

    let coach = project.agent("coach").expect("coach agent must exist");
    assert_eq!(coach.schedules.len(), 1);
    assert_eq!(coach.mounts.len(), 5);
}
