//! Integration tests for grouped `model`, `context`, `limits`, `extends`,
//! directory-backed agents (`agents/<slug>/AGENT.md`), and inheritance merging.

use std::fs;

use ansi_manifest::{
    BashOutputSpec, BashTruncationSpec, ContextSpec, LimitsSpec, ModelSpec, SpecErrorKind,
    load_agent, merge_agent_specs, parse_agent,
};
use tempfile::TempDir;

#[test]
fn parses_grouped_model_context_limits_and_extends() {
    let spec = parse_agent(
        "coder",
        br#"---
extends: qwen-base
description: Implements and verifies changes.
model:
  profile: qwen-local
  temperature: 0.1
  thinking: medium
  max_tokens: 4096
context:
  keep_turns: 40
  trim_large_outputs: 32000
  bash_output: head_tail 8000
limits:
  steps: 35
  command_timeout: 2m
  hook_retries: 2
---
Write minimal tests.
"#,
    )
    .expect("agent parses");

    assert_eq!(spec.extends.as_deref(), Some("qwen-base"));
    assert_eq!(
        spec.model,
        Some(ModelSpec {
            profile: Some("qwen-local".to_owned()),
            temperature: Some(0.1),
            thinking: Some("medium".to_owned()),
            max_tokens: Some(4096),
        })
    );
    assert_eq!(
        spec.context,
        Some(ContextSpec {
            keep_turns: Some(40),
            trim_large_outputs: Some(32_000),
            drop_oldest_tokens: None,
            bash_output: Some(BashOutputSpec {
                truncation: BashTruncationSpec::HeadTail,
                max_chars: 8_000,
            }),
        })
    );
    assert_eq!(
        spec.limits,
        Some(LimitsSpec {
            steps: Some(35),
            command_timeout_seconds: Some(120.0),
            hook_retries: Some(2),
        })
    );
    assert_eq!(spec.effective_max_model_calls(), Some(35));
}

#[test]
fn bash_output_accepts_integer_string_and_object_forms() {
    let as_int = parse_agent("a", b"---\ncontext:\n  bash_output: 6000\n---\n").unwrap();
    assert_eq!(
        as_int.context.unwrap().bash_output,
        Some(BashOutputSpec {
            truncation: BashTruncationSpec::HeadTail,
            max_chars: 6_000,
        })
    );

    let as_str = parse_agent("b", b"---\ncontext:\n  bash_output: tail 4000\n---\n").unwrap();
    assert_eq!(
        as_str.context.unwrap().bash_output,
        Some(BashOutputSpec {
            truncation: BashTruncationSpec::Tail,
            max_chars: 4_000,
        })
    );

    let as_obj = parse_agent(
        "c",
        b"---\ncontext:\n  bash_output:\n    truncation: head\n    max_chars: 2048\n---\n",
    )
    .unwrap();
    assert_eq!(
        as_obj.context.unwrap().bash_output,
        Some(BashOutputSpec {
            truncation: BashTruncationSpec::Head,
            max_chars: 2_048,
        })
    );
}

#[test]
fn rejects_invalid_grouped_config_and_conflicts() {
    let bad_cases = [
        ("extends: coder\n", "extends"),
        ("extends: Bad_Slug!\n", "extends"),
        ("model: {}\n", "model"),
        ("model:\n  temperature: 2.5\n", "model"),
        ("model:\n  max_tokens: 0\n", "model"),
        (
            "context:\n  trim_large_outputs: 1000\n  drop_oldest_tokens: 2000\n",
            "context",
        ),
        ("context:\n  bash_output: middle 1000\n", "context"),
        ("max_model_calls: 10\nlimits:\n  steps: 20\n", "limits"),
        ("limits:\n  command_timeout: 0.5s\n", "limits"),
        ("limits:\n  command_timeout: 86401s\n", "limits"),
        ("limits:\n  hook_retries: 99\n", "limits"),
    ];
    for (frontmatter, expected_field) in bad_cases {
        let source = format!("---\n{frontmatter}---\nWork.\n");
        let error = parse_agent("coder", source.as_bytes())
            .expect_err(&format!("expected failure for {frontmatter:?}"));
        assert_eq!(error.kind(), SpecErrorKind::InvalidField);
        assert_eq!(error.field(), Some(expected_field));
    }
}

#[test]
fn load_agent_supports_agent_directories_and_direct_agent_md() {
    let dir = TempDir::new().unwrap();
    let coder_dir = dir.path().join("coder");
    fs::create_dir(&coder_dir).unwrap();
    fs::write(
        coder_dir.join("AGENT.md"),
        "---\ndescription: Directory agent.\nmodel:\n  profile: qwen\n  temperature: 0.0\n---\nCheck tests.\n",
    )
    .unwrap();

    let from_dir = load_agent(&coder_dir).unwrap();
    let from_file = load_agent(&coder_dir.join("AGENT.md")).unwrap();
    assert_eq!(from_dir, from_file);
    assert_eq!(from_dir.slug, "coder");
    assert_eq!(
        from_dir.model.as_ref().and_then(|m| m.temperature),
        Some(0.0)
    );
}

#[test]
fn merge_agent_specs_combines_grouped_fields_and_instructions() {
    let parent = parse_agent(
        "qwen-base",
        br#"---
description: Base Qwen tuning.
model:
  profile: qwen-local
  temperature: 0.1
  thinking: low
  max_tokens: 4096
context:
  keep_turns: 30
  trim_large_outputs: 20000
limits:
  steps: 25
  command_timeout: 90s
---
Always inspect before editing.
"#,
    )
    .unwrap();
    let child = parse_agent(
        "coder",
        br#"---
extends: qwen-base
model:
  thinking: high
context:
  bash_output: tail 10000
limits:
  steps: 50
---
Run cargo test before finishing.
"#,
    )
    .unwrap();

    let merged = merge_agent_specs(&parent, &child).unwrap();
    assert_eq!(merged.slug, "coder");
    assert_eq!(merged.name, "coder");
    assert_eq!(merged.extends, None);
    assert_eq!(
        merged.model,
        Some(ModelSpec {
            profile: Some("qwen-local".to_owned()),
            temperature: Some(0.1),
            thinking: Some("high".to_owned()),
            max_tokens: Some(4096),
        })
    );
    assert_eq!(
        merged.context,
        Some(ContextSpec {
            keep_turns: Some(30),
            trim_large_outputs: Some(20_000),
            drop_oldest_tokens: None,
            bash_output: Some(BashOutputSpec {
                truncation: BashTruncationSpec::Tail,
                max_chars: 10_000,
            }),
        })
    );
    assert_eq!(
        merged.limits,
        Some(LimitsSpec {
            steps: Some(50),
            command_timeout_seconds: Some(90.0),
            hook_retries: None,
        })
    );
    assert_eq!(
        merged.instructions,
        "Always inspect before editing.\n\nRun cargo test before finishing.\n"
    );
    // Materialized source must round-trip cleanly through parse_agent and JSON.
    assert_eq!(
        parse_agent(&merged.slug, merged.source.as_bytes()).unwrap(),
        merged
    );
    let encoded = serde_json::to_string(&merged).unwrap();
    let decoded: ansi_manifest::AgentSpec = serde_json::from_str(&encoded).unwrap();
    assert_eq!(decoded, merged);
}
