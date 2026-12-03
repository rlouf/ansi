//! Tests authored `runner:` parsing, serialization, inheritance, and
//! native-only frontmatter compatibility checks.

use ansi_manifest::{RunnerKind, RunnerSpec, merge_agent_specs, parse_agent};
use serde_json::json;

#[test]
fn parses_string_and_object_runner_declarations() {
    let omitted = parse_agent("default-agent", b"---\n---\nWork.\n").unwrap();
    assert_eq!(omitted.runner, None);
    assert_eq!(omitted.runner_kind(), RunnerKind::Native);
    // Omitted runner must not appear in serialized JSON so existing manifest hashes stay unchanged.
    let serialized = serde_json::to_value(&omitted).unwrap();
    assert!(serialized.get("runner").is_none());

    let claude = parse_agent("claude-agent", b"---\nrunner: claude\n---\nReview.\n").unwrap();
    assert_eq!(claude.runner, Some(RunnerSpec::new(RunnerKind::Claude)));
    assert_eq!(claude.runner_kind(), RunnerKind::Claude);
    assert_eq!(
        serde_json::to_value(&claude).unwrap()["runner"],
        json!("claude")
    );

    let codex = parse_agent(
        "codex-agent",
        b"---\nrunner:\n  kind: codex\n  command: [codex, exec]\n---\nAudit.\n",
    )
    .unwrap();
    assert_eq!(
        codex.runner,
        Some(RunnerSpec {
            kind: RunnerKind::Codex,
            command: vec!["codex".to_owned(), "exec".to_owned()],
        })
    );
    assert_eq!(
        serde_json::to_value(&codex).unwrap()["runner"],
        json!({"kind": "codex", "command": ["codex", "exec"]})
    );

    let acp = parse_agent(
        "acp-agent",
        b"---\nrunner:\n  kind: acp\n  command: [claude-code-acp]\n---\nRun.\n",
    )
    .unwrap();
    assert_eq!(acp.runner_kind(), RunnerKind::Acp);
}

#[test]
fn rejects_invalid_runner_shapes_and_native_only_fields() {
    assert!(parse_agent("bad", b"---\nrunner: unknown\n---\n").is_err());
    assert!(parse_agent("bad", b"---\nrunner: acp\n---\n").is_err());
    assert!(
        parse_agent(
            "bad",
            b"---\nrunner:\n  kind: native\n  command: [echo]\n---\n"
        )
        .is_err()
    );
    assert!(
        parse_agent(
            "bad",
            b"---\nrunner: claude\ncontext:\n  keep_turns: 4\n---\n"
        )
        .is_err()
    );
    assert!(parse_agent("bad", b"---\nrunner: codex\nmax_model_calls: 5\n---\n").is_err());
    assert!(parse_agent("bad", b"---\nrunner: codex\nlimits:\n  steps: 5\n---\n").is_err());
    assert!(
        parse_agent(
            "bad",
            b"---\nrunner: claude\nlimits:\n  hook_retries: 1\n---\n"
        )
        .is_err()
    );
    assert!(
        parse_agent(
            "bad",
            b"---\nrunner: claude\noutput:\n  schema:\n    type: object\n---\n"
        )
        .is_err()
    );
}

#[test]
fn extends_inherits_and_overrides_runner() {
    let parent = parse_agent(
        "base",
        b"---\nrunner: codex\nplugins:\n  linear: [read]\n---\nBase.\n",
    )
    .unwrap();
    let child_inherit = parse_agent("child", b"---\nextends: base\n---\nChild.\n").unwrap();
    let merged = merge_agent_specs(&parent, &child_inherit).unwrap();
    assert_eq!(merged.runner_kind(), RunnerKind::Codex);

    let child_override = parse_agent(
        "child",
        b"---\nextends: base\nrunner: claude\n---\nChild.\n",
    )
    .unwrap();
    let merged = merge_agent_specs(&parent, &child_override).unwrap();
    assert_eq!(merged.runner_kind(), RunnerKind::Claude);
}
