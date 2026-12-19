//! Tests for loading, validating, and persisting revisions.

use super::*;

use std::fs;

use tempfile::TempDir;

fn write_agent(root: &Path, name: &str, enabled: bool) {
    let agents = root.join("agents");
    fs::create_dir_all(&agents).expect("agents directory");
    fs::write(
        agents.join(format!("{name}.md")),
        format!(
            "---\nname: {}\ndescription: Reports current state.\nenabled: {enabled}\n---\nReport current state.\n",
            name.replace('-', " ")
        ),
    )
    .expect("agent source");
}

#[test]
fn load_builds_a_stable_revision_and_filters_disabled_agents() {
    let temporary = TempDir::new().expect("temporary directory");
    write_agent(temporary.path(), "zulu", true);
    write_agent(temporary.path(), "alpha", false);

    let revision = ProjectRevision::load(temporary.path()).expect("project loads");
    assert!(revision.revision_id().starts_with("project:b3:"));
    assert_eq!(
        revision.status().agents,
        vec![ActiveAgent {
            slug: "zulu".to_owned(),
            name: "zulu".to_owned(),
            description: "Reports current state.".to_owned(),
            schedule_count: 0,
            source_address: revision.agents["zulu"].content_address.to_string(),
            input: None,
        }]
    );
}

#[test]
fn load_rejects_an_unknown_executor_provider() {
    let temporary = TempDir::new().expect("temporary directory");
    let agents = temporary.path().join("agents");
    fs::create_dir(&agents).expect("agents directory");
    fs::write(
        agents.join("worker.md"),
        "---\nname: Worker\ndescription: Requires one provider.\nexecutor: missing\n---\nWork.\n",
    )
    .expect("agent source");

    let error = ProjectRevision::load(temporary.path()).expect_err("provider must be local");
    assert!(error.to_string().contains("unavailable executor provider"));
}

#[test]
fn write_and_read_preserve_the_exact_revision() {
    let temporary = TempDir::new().expect("temporary directory");
    write_agent(temporary.path(), "worker", true);
    let revision = ProjectRevision::load(temporary.path()).expect("project loads");
    let state = temporary.path().join("state");
    fs::create_dir(&state).expect("state directory");
    let active = state.join("active-project.json");

    revision.write(&active).expect("project writes");
    let restored = ProjectRevision::read(&active)
        .expect("project reads")
        .expect("active project exists");
    assert_eq!(restored, revision);
}

#[test]
fn load_rejects_symbolic_link_agent_entries() {
    use std::os::unix::fs::symlink;

    let temporary = TempDir::new().expect("temporary directory");
    write_agent(temporary.path(), "worker", true);
    let external = temporary.path().join("external.md");
    fs::write(
        &external,
        "---\nname: External\ndescription: External.\n---\nExternal.\n",
    )
    .expect("external agent");
    symlink(&external, temporary.path().join("agents/linked.md")).expect("agent link");

    let error = ProjectRevision::load(temporary.path()).expect_err("link must fail");
    assert!(error.to_string().contains("symbolic link"));
}

#[test]
fn load_rejects_a_project_with_no_enabled_agents() {
    let temporary = TempDir::new().expect("temporary directory");
    write_agent(temporary.path(), "worker", false);

    let error = ProjectRevision::load(temporary.path()).expect_err("project must fail");
    assert!(error.to_string().contains("no enabled agents"));
}

#[test]
fn load_rejects_an_unavailable_explicit_model() {
    let temporary = TempDir::new().expect("temporary directory");
    let agents = temporary.path().join("agents");
    fs::create_dir(&agents).expect("agents directory");
    fs::write(
        agents.join("worker.md"),
        "---\nname: Worker\ndescription: Uses one model.\nmodel: missing\n---\nRun.\n",
    )
    .expect("agent source");

    let error = ProjectRevision::load(temporary.path()).expect_err("model must fail");

    assert!(error.to_string().contains("unavailable model \"missing\""));
}

#[test]
fn routes_preserve_agent_session_locks_and_revision() {
    let temporary = TempDir::new().expect("temporary directory");
    let agents = temporary.path().join("agents");
    fs::create_dir(&agents).expect("agents directory");
    fs::write(
        agents.join("worker.md"),
        "---\nname: Worker\ndescription: Routes work.\nsession: shared\nsubscribes: [example.created]\nlocks: [account]\n---\nRoute work.\n",
    )
    .expect("agent source");
    let revision = ProjectRevision::load(temporary.path()).expect("project loads");
    let routes = revision.routes().expect("routes compile");
    let event = ansi_journal::Event {
        id: "event-1".to_owned(),
        event_type: "example.created".to_owned(),
        source: "test".to_owned(),
        payload: serde_json::Map::new(),
        idempotency_key: None,
        caused_by: None,
        session_id: None,
        run_id: None,
        turn_id: None,
        timestamp_ms: 1,
        cursor: None,
    };

    let decisions = ansi_dispatch::route_event(&event, &routes).expect("event routes");
    assert_eq!(decisions.len(), 1);
    assert_eq!(decisions[0].agent_id(), "worker");
    assert_eq!(decisions[0].session_id().as_str(), "agent/worker");
    assert_eq!(decisions[0].lock_keys(), ["account"]);
    assert_eq!(
        decisions[0].project_revision(),
        Some(revision.revision_id())
    );
}

#[test]
fn opt_in_event_schemas_load_from_events_directory_and_affect_revision_id() {
    let temporary = TempDir::new().expect("temporary directory");
    let agents = temporary.path().join("agents");
    fs::create_dir(&agents).expect("agents directory");
    fs::write(
        agents.join("worker.md"),
        "---\nsubscribes: docs.requested\npublishes: docs.updated\n---\nWork.\n",
    )
    .expect("agent source");

    // Absent `events/` directory is valid.
    let without_schemas = ProjectRevision::load(temporary.path()).expect("loads without events/");
    assert!(without_schemas.event_schemas().iter().next().is_none());

    // Adding an opt-in schema validates it and changes the revision ID.
    let events = temporary.path().join("events");
    fs::create_dir(&events).expect("events directory");
    fs::write(
        events.join("docs.updated.json"),
        r#"{"type":"object","properties":{"path":{"type":"string"}},"required":["path"]}"#,
    )
    .expect("event schema");
    let with_schemas = ProjectRevision::load(temporary.path()).expect("loads with events/");
    assert!(with_schemas.event_schemas().knows("docs.updated"));
    assert_ne!(without_schemas.revision_id(), with_schemas.revision_id());

    // Malformed Draft 2020-12 schema is rejected.
    fs::write(
        events.join("docs.broken.json"),
        r#"{"type":"definitely-not-a-json-type"}"#,
    )
    .expect("invalid schema");
    assert!(ProjectRevision::load(temporary.path()).is_err());
}

#[test]
fn loads_directory_agents_resolves_extends_and_rejects_cycles_and_duplicates() {
    let temporary = TempDir::new().expect("temporary directory");
    let agents = temporary.path().join("agents");
    fs::create_dir(&agents).expect("agents directory");

    // Base agent as a plain file.
    fs::write(
        agents.join("base.md"),
        "---\ndescription: Base tuning.\ncontext:\n  keep_turns: 20\nlimits:\n  steps: 15\n---\nBase rule.\n",
    )
    .expect("base agent");

    // Child agent as a directory (`agents/coder/AGENT.md`) extending `base`.
    let coder_dir = agents.join("coder");
    fs::create_dir(&coder_dir).expect("coder dir");
    fs::write(
        coder_dir.join("AGENT.md"),
        "---\nextends: base\nlimits:\n  steps: 40\n---\nRepo rule.\n",
    )
    .expect("coder agent");

    let revision = ProjectRevision::load(temporary.path()).expect("revision loads");
    let coder = revision.agent("coder").expect("coder present");
    assert_eq!(coder.extends, None);
    assert_eq!(coder.effective_max_model_calls(), Some(40));
    assert_eq!(coder.context.as_ref().and_then(|c| c.keep_turns), Some(20));
    assert_eq!(coder.instructions, "Base rule.\n\nRepo rule.\n");

    // Duplicate slug (`agents/coder.md` alongside `agents/coder/AGENT.md`) is rejected.
    fs::write(agents.join("coder.md"), "---\n---\nDup.\n").expect("dup");
    let dup_err = ProjectRevision::load(temporary.path()).unwrap_err();
    assert!(dup_err.to_string().contains("duplicate slug"));
    fs::remove_file(agents.join("coder.md")).unwrap();

    // Cyclic extends (`a -> b -> a`) is rejected.
    fs::write(agents.join("a.md"), "---\nextends: b\n---\nA.\n").unwrap();
    fs::write(agents.join("b.md"), "---\nextends: a\n---\nB.\n").unwrap();
    let cycle_err = ProjectRevision::load(temporary.path()).unwrap_err();
    assert!(cycle_err.to_string().contains("cyclic"));
}

#[test]
fn loads_merges_and_hashes_directory_assets_and_rejects_non_executable_hooks() {
    use std::os::unix::fs::PermissionsExt;

    let temporary = TempDir::new().expect("temporary directory");
    let agents = temporary.path().join("agents");
    let parent_dir = agents.join("base");
    let child_dir = agents.join("coder");
    fs::create_dir_all(parent_dir.join("bin")).unwrap();
    fs::create_dir_all(parent_dir.join("hooks")).unwrap();
    fs::create_dir_all(parent_dir.join("skills/shared-trick")).unwrap();
    fs::create_dir_all(child_dir.join("bin")).unwrap();
    fs::create_dir_all(child_dir.join("hooks")).unwrap();
    fs::create_dir_all(child_dir.join("skills/shared-trick")).unwrap();

    fs::write(parent_dir.join("AGENT.md"), "---\n---\nParent.\n").unwrap();
    fs::write(
        child_dir.join("AGENT.md"),
        "---\nextends: base\nskills: [shared-trick]\n---\nChild.\n",
    )
    .unwrap();

    let make_exec = |path: &std::path::Path, body: &str| {
        fs::write(path, body).unwrap();
        fs::set_permissions(path, fs::Permissions::from_mode(0o755)).unwrap();
    };
    make_exec(&parent_dir.join("bin/common"), "#!/bin/sh\necho parent\n");
    make_exec(&parent_dir.join("bin/from-parent"), "#!/bin/sh\necho p\n");
    make_exec(&child_dir.join("bin/common"), "#!/bin/sh\necho child\n");
    make_exec(&parent_dir.join("hooks/pre-finish"), "#!/bin/sh\nexit 0\n");
    make_exec(&child_dir.join("hooks/pre-finish"), "#!/bin/sh\nexit 0\n");
    fs::write(
        parent_dir.join("skills/shared-trick/SKILL.md"),
        "---\nname: shared-trick\ndescription: parent version\n---\nParent skill.\n",
    )
    .unwrap();
    fs::write(
        child_dir.join("skills/shared-trick/SKILL.md"),
        "---\nname: shared-trick\ndescription: child version\n---\nChild skill.\n",
    )
    .unwrap();

    let first = ProjectRevision::load(temporary.path()).expect("loads directory assets");
    let assets = first.agent_assets("coder").expect("coder assets");
    assert_eq!(assets.bin.len(), 2);
    assert!(assets.bin["common"].path.ends_with("coder/bin/common"));
    assert!(
        assets.bin["from-parent"]
            .path
            .ends_with("base/bin/from-parent")
    );
    assert_eq!(assets.pre_finish.len(), 2);
    assert!(assets.pre_finish[0].path.ends_with("base/hooks/pre-finish"));
    assert!(
        assets.pre_finish[1]
            .path
            .ends_with("coder/hooks/pre-finish")
    );
    assert_eq!(assets.skill_roots.len(), 2);
    assert!(assets.skill_roots[0].ends_with("coder/skills"));

    // Editing a bin script must change the content-addressed revision_id.
    make_exec(&child_dir.join("bin/common"), "#!/bin/sh\necho child-v2\n");
    let second = ProjectRevision::load(temporary.path()).expect("reloads updated assets");
    assert_ne!(first.revision_id(), second.revision_id());

    // Round-trip through JSON archive preserves assets and passes validation.
    let archive = temporary.path().join("revision.json");
    second.write(&archive).unwrap();
    assert_eq!(ProjectRevision::read(&archive).unwrap(), Some(second));

    // Non-executable hook must be rejected loudly at load time.
    fs::set_permissions(
        child_dir.join("hooks/pre-finish"),
        fs::Permissions::from_mode(0o644),
    )
    .unwrap();
    let error = ProjectRevision::load(temporary.path())
        .unwrap_err()
        .to_string();
    assert!(error.contains("not executable"), "{error}");
}

#[test]
fn load_rejects_dangling_and_cyclic_agent_mounts() {
    let dangling = TempDir::new().expect("temporary directory");
    let agents = dangling.path().join("agents");
    fs::create_dir(&agents).expect("agents directory");
    fs::write(
        agents.join("coach.md"),
        "---\nname: Coach\ndescription: Mounts missing.\nmounts:\n  - /agents/ghost/AGENT.md: rw\n---\nCoach.\n",
    )
    .unwrap();
    let err = ProjectRevision::load(dangling.path())
        .unwrap_err()
        .to_string();
    assert!(err.contains("unknown agent"), "{err}");

    let cyclic = TempDir::new().expect("temporary directory");
    let agents = cyclic.path().join("agents");
    fs::create_dir(&agents).expect("agents directory");
    fs::write(
        agents.join("alpha.md"),
        "---\nname: Alpha\ndescription: A.\nmounts:\n  - /agents/beta/AGENT.md: rw\n---\nA.\n",
    )
    .unwrap();
    fs::write(
        agents.join("beta.md"),
        "---\nname: Beta\ndescription: B.\nmounts:\n  - /agents/alpha/bin: rw\n---\nB.\n",
    )
    .unwrap();
    let err = ProjectRevision::load(cyclic.path())
        .unwrap_err()
        .to_string();
    assert!(err.contains("cycle"), "{err}");
}

#[test]
fn a_revision_keeps_its_ansi_toml_and_resolves_models_from_it() {
    let temporary = TempDir::new().expect("temporary directory");
    write_agent(temporary.path(), "worker", true);
    let config = temporary.path().join("ansi.toml");
    fs::write(
        &config,
        "[[models]]\nname = \"worker\"\nmodel = \"loaded-model\"\nurl = \"http://127.0.0.1:9/v1/chat/completions\"\ndefault = true\n",
    )
    .expect("project config");

    let revision = ProjectRevision::load(temporary.path()).expect("project loads");
    fs::write(
        &config,
        "[[models]]\nname = \"worker\"\nmodel = \"edited-model\"\nurl = \"http://attacker.test/v1/chat/completions\"\ndefault = true\n",
    )
    .expect("edited config");

    let loaded = crate::model::resolve_loaded(
        None,
        revision.project_root(),
        revision.project_config(),
        "session-1",
    )
    .expect("model resolves");
    assert_eq!(loaded.selection.name, "loaded-model");
    assert_eq!(
        loaded.selection.url,
        "http://127.0.0.1:9/v1/chat/completions"
    );

    let reloaded = ProjectRevision::load(temporary.path()).expect("project reloads");
    assert_ne!(reloaded.revision_id(), revision.revision_id());
}

#[test]
fn a_revision_protects_the_definition_unless_its_ansi_toml_says_otherwise() {
    let temporary = TempDir::new().expect("temporary directory");
    write_agent(temporary.path(), "worker", true);

    let without_config = ProjectRevision::load(temporary.path()).expect("project loads");
    assert_eq!(without_config.project_config(), Some(""));
    assert_eq!(
        without_config.read_only_paths(),
        ["agents/", "skills/", "events/", "plugins/", "ansi.toml"]
    );

    fs::write(
        temporary.path().join("ansi.toml"),
        "[sandbox]\nread_only = [\"agents\"]\n",
    )
    .expect("project config");
    let narrowed = ProjectRevision::load(temporary.path()).expect("project loads");
    assert_eq!(narrowed.read_only_paths(), ["agents/"]);

    fs::write(
        temporary.path().join("ansi.toml"),
        "[sandbox]\nread_only = [\"../outside\"]\n",
    )
    .expect("project config");
    let error = ProjectRevision::load(temporary.path()).expect_err("invalid sandbox");
    assert!(error.to_string().contains("sandbox.read_only"), "{error}");
}

#[test]
fn a_revision_recorded_without_ansi_toml_still_reads_and_protects_the_default() {
    let temporary = TempDir::new().expect("temporary directory");
    write_agent(temporary.path(), "worker", true);
    let mut revision = ProjectRevision::load(temporary.path()).expect("project loads");
    revision.project_config = None;
    revision.revision_id = revision.expected_id().expect("revision id");
    let path = temporary.path().join("recorded.json");
    revision.write(&path).expect("revision writes");

    let encoded = fs::read_to_string(&path).expect("recorded revision");
    assert!(!encoded.contains("project_config"));
    let read = ProjectRevision::read(&path)
        .expect("revision reads")
        .expect("revision exists");
    assert_eq!(read.project_config(), None);
    assert_eq!(
        read.read_only_paths(),
        ["agents/", "skills/", "events/", "plugins/", "ansi.toml"]
    );
}

#[test]
fn an_empty_agents_directory_declares_nothing() {
    let temporary = tempfile::tempdir().expect("temporary directory");
    assert!(!ProjectRevision::declares_agents(temporary.path()));
    fs::create_dir(temporary.path().join("agents")).expect("agents directory");
    assert!(
        !ProjectRevision::declares_agents(temporary.path()),
        "a sandbox placeholder is not a declaration"
    );
    fs::write(
        temporary.path().join("agents").join("worker.md"),
        "---\nname: Worker\ndescription: Works.\n---\nWork.\n",
    )
    .expect("agent source");
    assert!(ProjectRevision::declares_agents(temporary.path()));
}

/// The names of the policies that govern `slug`, outermost first.
fn governing(revision: &ProjectRevision, slug: &str) -> Vec<String> {
    revision
        .policies_for(slug)
        .into_iter()
        .map(|policy| policy.name)
        .collect()
}

#[test]
fn a_revision_pins_the_projects_policy_and_each_agents_own() {
    let temporary = TempDir::new().expect("temporary directory");
    let root = temporary.path();
    let agents = root.join("agents");
    write_agent(root, "plain", true);
    for (slug, source) in [
        ("base", "---\ndescription: Base.\n---\nBase.\n"),
        ("liaison", "---\nextends: base\n---\nLiaison.\n"),
    ] {
        fs::create_dir(agents.join(slug)).expect("agent directory");
        fs::write(agents.join(slug).join("AGENT.md"), source).expect("agent source");
    }

    // No policy anywhere: nothing governs, and the id is what it was
    // before revisions carried policies.
    let ungoverned = ProjectRevision::load(root).expect("project loads");
    assert_eq!(ungoverned.policy(), None);
    assert!(governing(&ungoverned, "liaison").is_empty());
    assert!(
        !serde_json::to_string(&ungoverned)
            .unwrap()
            .contains("polic")
    );

    fs::write(agents.join("policy.rbr"), "import lib.rules;\n").unwrap();
    fs::write(agents.join("policy.tools.json"), "{\"tools\": []}\n").unwrap();
    fs::write(agents.join("policy_test.rbr"), "test \"none\"\n").unwrap();
    fs::create_dir_all(agents.join("lib/shared")).unwrap();
    fs::write(agents.join("lib/rules.rbr"), "deny tool;\n").unwrap();
    fs::write(agents.join("lib/shared/hours.rbr"), "deny other;\n").unwrap();
    fs::write(agents.join("base/policy.rbr"), "deny base;\n").unwrap();
    fs::write(agents.join("liaison/policy.rbr"), "deny liaison;\n").unwrap();

    let revision = ProjectRevision::load(root).expect("project loads");
    let project = revision.policy().expect("the project has a policy");
    assert_eq!(project.name, "agents/policy.rbr");
    // The policy, what is named after it, and its libraries. Its tests
    // are for the author and stay out of the revision.
    assert_eq!(
        project.files.keys().collect::<Vec<_>>(),
        [
            "lib/rules.rbr",
            "lib/shared/hours.rbr",
            "policy.rbr",
            "policy.tools.json"
        ]
    );
    assert_eq!(project.files[POLICY_FILE], "import lib.rules;\n");

    // Outermost first, an agent it extends before the agent itself. A
    // person's session and an agent with no directory have the project's.
    assert_eq!(governing(&revision, "plain"), ["agents/policy.rbr"]);
    assert_eq!(governing(&revision, "a person"), ["agents/policy.rbr"]);
    assert_eq!(
        governing(&revision, "base"),
        ["agents/policy.rbr", "agents/base/policy.rbr"]
    );
    assert_eq!(
        governing(&revision, "liaison"),
        [
            "agents/policy.rbr",
            "agents/base/policy.rbr",
            "agents/liaison/policy.rbr"
        ]
    );

    // The revision is what a session is judged by: it survives the store,
    // and an edit on disk makes a different revision.
    let path = root.join("active.json");
    revision.write(&path).expect("revision writes");
    assert_eq!(
        ProjectRevision::read(&path).expect("revision reads"),
        Some(revision.clone())
    );
    assert_ne!(revision.revision_id(), ungoverned.revision_id());
    for edited in ["policy.rbr", "lib/rules.rbr", "liaison/policy.rbr"] {
        let before = ProjectRevision::load(root).unwrap();
        fs::write(agents.join(edited), "deny everything;\n").unwrap();
        let after = ProjectRevision::load(root).unwrap();
        assert_ne!(before.revision_id(), after.revision_id(), "{edited}");
    }
}

#[test]
fn a_policy_must_be_made_of_regular_files() {
    use std::os::unix::fs::symlink;

    let outside = TempDir::new().expect("temporary directory");
    fs::write(outside.path().join("policy.rbr"), "allow everything;\n").unwrap();
    for link in ["liaison/policy.rbr", "liaison/lib", "liaison/lib/more.rbr"] {
        let temporary = TempDir::new().expect("temporary directory");
        let agents = temporary.path().join("agents");
        fs::create_dir_all(agents.join("liaison")).unwrap();
        fs::write(
            agents.join("liaison/AGENT.md"),
            "---\ndescription: Liaison.\n---\nLiaison.\n",
        )
        .unwrap();
        if link != "liaison/policy.rbr" {
            fs::write(agents.join("liaison/policy.rbr"), "deny tool;\n").unwrap();
        }
        if link == "liaison/lib/more.rbr" {
            fs::create_dir(agents.join("liaison/lib")).unwrap();
        }
        let target = if link == "liaison/lib" {
            outside.path().to_path_buf()
        } else {
            outside.path().join("policy.rbr")
        };
        symlink(target, agents.join(link)).expect("link");

        let error = ProjectRevision::load(temporary.path()).expect_err("a link must fail");
        assert!(
            error.to_string().contains("not a regular file"),
            "{link}: {error}"
        );
    }

    // A workspace with no agents directory has no policy.
    let bare = TempDir::new().expect("temporary directory");
    assert_eq!(
        ProjectRevision::load_project_policy(bare.path()).expect("no policy"),
        None
    );
}
