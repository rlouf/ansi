use ansi_manifest::{
    AgentMountResource, AgentProjectInput, EventRegistry, ExecutorProviderSpec,
    ImplementationFingerprint, ManifestErrorKind, MountMode, MountSpec, SpecErrorKind,
    compile_project, merge_agent_specs, parse_agent,
};
use ansi_substrate::hash_bytes;

fn provider() -> ExecutorProviderSpec {
    ExecutorProviderSpec {
        id: "local".to_owned(),
        implementation: ImplementationFingerprint::new(hash_bytes(b"local")),
    }
}

fn runtime_fp() -> ImplementationFingerprint {
    ImplementationFingerprint::new(hash_bytes(b"runtime"))
}

#[test]
fn parses_list_and_map_mount_declarations() {
    let from_list = parse_agent(
        "coach",
        br#"---
description: Reviews and improves coder.
mounts:
  - /agents/coder/skills: rw
  - /agents/coder/sessions: ro
  - /agents/coder/AGENT.md: rw
  - /agents/coder/bin: rw
  - /agents/coder/hooks: rw
---
Inspect /agents/coder/sessions and improve /agents/coder/.
"#,
    )
    .unwrap();

    let from_map = parse_agent(
        "coach",
        br#"---
description: Reviews and improves coder.
mounts:
  /agents/coder/AGENT.md: rw
  /agents/coder/bin: rw
  /agents/coder/hooks: rw
  /agents/coder/sessions: ro
  /agents/coder/skills: rw
---
Inspect /agents/coder/sessions and improve /agents/coder/.
"#,
    )
    .unwrap();

    assert_eq!(from_list.mounts, from_map.mounts);
    assert_eq!(
        from_list.mounts,
        vec![
            MountSpec {
                agent: "coder".to_owned(),
                resource: AgentMountResource::Sessions,
                mode: MountMode::Ro,
            },
            MountSpec {
                agent: "coder".to_owned(),
                resource: AgentMountResource::AgentMd,
                mode: MountMode::Rw,
            },
            MountSpec {
                agent: "coder".to_owned(),
                resource: AgentMountResource::Bin,
                mode: MountMode::Rw,
            },
            MountSpec {
                agent: "coder".to_owned(),
                resource: AgentMountResource::Hooks,
                mode: MountMode::Rw,
            },
            MountSpec {
                agent: "coder".to_owned(),
                resource: AgentMountResource::Skills,
                mode: MountMode::Rw,
            },
        ]
    );
}

#[test]
fn rejects_invalid_mounts() {
    let cases = [
        // sessions cannot be rw
        "---\nmounts:\n  - /agents/coder/sessions: rw\n---\nHi.\n",
        // self rw forbidden
        "---\nmounts:\n  - /agents/coach/AGENT.md: rw\n---\nHi.\n",
        // duplicate mount
        "---\nmounts:\n  - /agents/coder/bin: ro\n  - /agents/coder/bin: rw\n---\nHi.\n",
        // bad resource
        "---\nmounts:\n  - /agents/coder/secret: ro\n---\nHi.\n",
        // arbitrary host path
        "---\nmounts:\n  - /etc/passwd: ro\n---\nHi.\n",
        // reserved slug
        "---\nmounts:\n  - /agents/self/AGENT.md: ro\n---\nHi.\n",
        // bad mode
        "---\nmounts:\n  - /agents/coder/bin: write\n---\nHi.\n",
    ];
    for case in cases {
        let error = parse_agent("coach", case.as_bytes()).unwrap_err();
        assert_eq!(error.kind(), SpecErrorKind::InvalidField, "case={case:?}");
        assert_eq!(error.field(), Some("mounts"));
    }
}

#[test]
fn compile_project_rejects_unknown_target_and_rw_cycles() {
    let coder = parse_agent("coder", b"---\n---\nCode.\n").unwrap();
    let coach = parse_agent(
        "coach",
        b"---\nmounts:\n  - /agents/coder/sessions: ro\n  - /agents/coder/AGENT.md: rw\n---\nCoach.\n",
    )
    .unwrap();
    compile_project(AgentProjectInput {
        agents: vec![coder.clone(), coach],
        events: EventRegistry::new(),
        skill_resources: vec![],
        skill_specs: vec![],
        capabilities: vec![],
        executor_providers: vec![provider()],
        model: None,
        runtime_fingerprint: runtime_fp(),
    })
    .unwrap();

    // Unknown target agent rejected.
    let broken = parse_agent(
        "coach",
        b"---\nmounts:\n  - /agents/ghost/sessions: ro\n---\nCoach.\n",
    )
    .unwrap();
    let err = compile_project(AgentProjectInput {
        agents: vec![coder, broken],
        events: EventRegistry::new(),
        skill_resources: vec![],
        skill_specs: vec![],
        capabilities: vec![],
        executor_providers: vec![provider()],
        model: None,
        runtime_fingerprint: runtime_fp(),
    })
    .unwrap_err();
    assert_eq!(err.kind(), ManifestErrorKind::InvalidAgent);
    assert!(err.to_string().contains("unknown agent"));

    // Read-write cycle rejected.
    let alpha = parse_agent(
        "alpha",
        b"---\nmounts:\n  - /agents/beta/AGENT.md: rw\n---\nA.\n",
    )
    .unwrap();
    let beta = parse_agent(
        "beta",
        b"---\nmounts:\n  - /agents/alpha/bin: rw\n---\nB.\n",
    )
    .unwrap();
    let err = compile_project(AgentProjectInput {
        agents: vec![alpha, beta],
        events: EventRegistry::new(),
        skill_resources: vec![],
        skill_specs: vec![],
        capabilities: vec![],
        executor_providers: vec![provider()],
        model: None,
        runtime_fingerprint: runtime_fp(),
    })
    .unwrap_err();
    assert_eq!(err.kind(), ManifestErrorKind::InvalidAgent);
    assert!(err.to_string().contains("cycle"));
}

#[test]
fn extends_inherits_mounts_when_omitted() {
    let parent = parse_agent(
        "base-coach",
        b"---\nmounts:\n  - /agents/coder/sessions: ro\n---\nBase.\n",
    )
    .unwrap();
    let child = parse_agent("coach", b"---\nextends: base-coach\n---\nChild.\n").unwrap();
    let merged = merge_agent_specs(&parent, &child).unwrap();
    assert_eq!(merged.mounts, parent.mounts);
}
