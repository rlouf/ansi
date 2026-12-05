use serde_json::json;

use super::*;
use crate::prompt::values::object;
use crate::{PromptEnvironment, PromptInput, PromptTransform, build_prompt};

fn env() -> PromptEnvironment {
    PromptEnvironment {
        working_directory: "/workspace".to_owned(),
        calendar_date: "2026-11-25".to_owned(),
    }
}

fn tool_exchange_events(call_id: &str, command: &str, output: &str) -> Vec<Map<String, Value>> {
    vec![
        object(json!({
            "type": "model",
            "content": "",
            "tool_calls": [{
                "id": call_id,
                "type": "function",
                "function": {
                    "name": "bash",
                    "arguments": json!({"command": command}).to_string(),
                },
            }],
        })),
        object(json!({
            "type": "tool_result",
            "tool_call_id": call_id,
            "name": "bash",
            "status": "completed",
            "result": {
                "ok": true,
                "content": [{"type": "text", "text": output}],
            },
        })),
    ]
}

fn sample_prompt_input() -> PromptInput {
    let mut timeline = vec![object(json!({
        "type": "user_message",
        "content": "Inspect the repo",
    }))];
    timeline.extend(tool_exchange_events("call-1", "ls -la", &"x".repeat(400)));
    timeline.push(object(json!({
        "type": "model",
        "content": "Listed files.",
    })));
    PromptInput {
        objective: "Now fix the bug".to_owned(),
        timeline,
        system: Some("Be concise.".to_owned()),
        context: "Reference note".to_owned(),
        ..PromptInput::default()
    }
}

#[test]
fn compacts_full_tool_exchange_deterministically_and_emits_derivation() {
    let input = sample_prompt_input();
    let baseline = build_prompt(&input, &env()).unwrap();
    let assistant_id = baseline
        .components
        .iter()
        .find(|c| {
            c.kind == "assistant_message" && c.message.as_ref().unwrap().contains_key("tool_calls")
        })
        .unwrap()
        .object_id
        .clone()
        .unwrap();
    let tool_id = baseline
        .components
        .iter()
        .find(|c| c.kind == "tool_result")
        .unwrap()
        .object_id
        .clone()
        .unwrap();

    let state = ContextState::default();
    let prepared = prepare_compaction(
        &baseline.components,
        &state,
        &[tool_id.clone(), assistant_id.clone()],
        "Ran ls -la and inspected directory layout.",
    )
    .unwrap();
    assert_eq!(
        prepared.compaction.replaced_object_ids,
        vec![assistant_id.clone(), tool_id.clone()]
    );
    assert_eq!(prepared.component.kind, "compacted_context");
    assert_eq!(prepared.component.representation, "summary");
    assert_eq!(
        prepared.component.links,
        vec![assistant_id.clone(), tool_id.clone()]
    );
    assert_eq!(prepared.component.message.as_ref().unwrap()["role"], "user");
    assert!(
        prepared.component.message.as_ref().unwrap()["content"]
            .as_str()
            .unwrap()
            .contains(&format!("/context/objects/{assistant_id}"))
    );
    assert_eq!(prepared.trace.derivations.len(), 1);
    assert_eq!(
        prepared.trace.derivations[0].derivation.producer,
        AGENT_COMPACTION_PRODUCER
    );
    assert_eq!(
        prepared.trace.derivations[0].derivation.output_id,
        prepared.compaction.object_id
    );

    let mut compacted_input = input.clone();
    compacted_input
        .context_state
        .compactions
        .push(prepared.compaction.clone());
    let first_build = build_prompt(&compacted_input, &env()).unwrap();
    let second_build = build_prompt(&compacted_input, &env()).unwrap();
    assert_eq!(first_build.prompt_object_id, second_build.prompt_object_id);
    assert!(
        first_build
            .component_object_ids
            .contains(&prepared.compaction.object_id)
    );
    assert!(!first_build.component_object_ids.contains(&assistant_id));
    assert!(!first_build.component_object_ids.contains(&tool_id));
    assert!(first_build.derivations.iter().any(|d| {
        d.derivation.producer == AGENT_COMPACTION_PRODUCER
            && d.derivation.output_id == prepared.compaction.object_id
            && d.derivation.input_ids == vec![assistant_id.clone(), tool_id.clone()]
    }));
}

#[test]
fn compacts_standalone_tool_result_preserving_tool_role_and_call_id() {
    let input = sample_prompt_input();
    let baseline = build_prompt(&input, &env()).unwrap();
    let tool_id = baseline
        .components
        .iter()
        .find(|c| c.kind == "tool_result")
        .unwrap()
        .object_id
        .clone()
        .unwrap();

    let prepared = prepare_compaction(
        &baseline.components,
        &ContextState::default(),
        std::slice::from_ref(&tool_id),
        "Output had 400 x characters.",
    )
    .unwrap();
    assert_eq!(prepared.compaction.tool_call_id.as_deref(), Some("call-1"));
    let message = prepared.component.message.as_ref().unwrap();
    assert_eq!(message["role"], "tool");
    assert_eq!(message["tool_call_id"], "call-1");
    assert!(
        message["content"]
            .as_str()
            .unwrap()
            .contains("Output had 400 x characters.")
    );
}

#[test]
fn rejects_splitting_tool_call_and_result_pairs_or_in_flight_calls() {
    let input = sample_prompt_input();
    let baseline = build_prompt(&input, &env()).unwrap();
    let user_id = baseline
        .components
        .iter()
        .find(|c| c.kind == "user_message" && !c.data.contains_key("objective"))
        .unwrap()
        .object_id
        .clone()
        .unwrap();
    let assistant_id = baseline
        .components
        .iter()
        .find(|c| {
            c.kind == "assistant_message" && c.message.as_ref().unwrap().contains_key("tool_calls")
        })
        .unwrap()
        .object_id
        .clone()
        .unwrap();
    let tool_id = baseline
        .components
        .iter()
        .find(|c| c.kind == "tool_result")
        .unwrap()
        .object_id
        .clone()
        .unwrap();

    let err = prepare_compaction(
        &baseline.components,
        &ContextState::default(),
        std::slice::from_ref(&assistant_id),
        "Summary",
    )
    .unwrap_err();
    assert!(
        err.message.contains(&tool_id),
        "expected missing tool_result id in error: {}",
        err.message
    );

    let err = prepare_compaction(
        &baseline.components,
        &ContextState::default(),
        &[user_id, tool_id.clone()],
        "Summary",
    )
    .unwrap_err();
    assert!(
        err.message.contains(&assistant_id),
        "expected missing assistant id in error: {}",
        err.message
    );

    // Simulate an in-flight assistant tool-call component with no tool_result yet.
    let mut components = baseline.components.clone();
    components.retain(|c| c.object_id.as_deref() != Some(tool_id.as_str()));
    let err = prepare_compaction(
        &components,
        &ContextState::default(),
        &[assistant_id],
        "Summary",
    )
    .unwrap_err();
    assert!(
        err.message.contains("in-flight"),
        "expected in-flight refusal: {}",
        err.message
    );
}

#[test]
fn harness_pins_are_inviolable_and_agent_pins_block_compaction_until_unpinned() {
    let input = sample_prompt_input();
    let baseline = build_prompt(&input, &env()).unwrap();
    let harness_ids: Vec<String> = baseline
        .components
        .iter()
        .filter(|c| is_harness_pinned(c))
        .map(|c| c.object_id.clone().unwrap())
        .collect();
    assert_eq!(harness_ids.len(), 4);

    for id in &harness_ids {
        let compact_err = prepare_compaction(
            &baseline.components,
            &ContextState::default(),
            std::slice::from_ref(id),
            "Attempt to hide harness component",
        )
        .unwrap_err();
        assert_eq!(compact_err.kind, ContextErrorKind::PermissionDenied);
        assert!(compact_err.message.contains("harness-pinned"));

        let pin_err = validate_pin(&baseline.components, id, Some("keep")).unwrap_err();
        assert_eq!(pin_err.kind, ContextErrorKind::PermissionDenied);
        assert!(pin_err.message.contains("already pinned by the harness"));

        let unpin_err =
            validate_unpin(&baseline.components, &ContextState::default(), id).unwrap_err();
        assert_eq!(unpin_err.kind, ContextErrorKind::PermissionDenied);
        assert!(unpin_err.message.contains("harness-pinned"));
    }

    let hist_user_id = baseline
        .components
        .iter()
        .find(|c| c.kind == "user_message" && !c.data.contains_key("objective"))
        .unwrap()
        .object_id
        .clone()
        .unwrap();
    let pin = validate_pin(&baseline.components, &hist_user_id, Some("important")).unwrap();
    let mut state = ContextState::default();
    state.pins.push(pin);

    let err = prepare_compaction(
        &baseline.components,
        &state,
        std::slice::from_ref(&hist_user_id),
        "Trying to compact pinned",
    )
    .unwrap_err();
    assert!(err.message.contains("pinned by the agent"));

    let removed = validate_unpin(&baseline.components, &state, &hist_user_id).unwrap();
    assert_eq!(removed.object_id, hist_user_id);
}

#[test]
fn supports_chained_compactions_and_ordered_restore() {
    let input = sample_prompt_input();
    let baseline = build_prompt(&input, &env()).unwrap();
    let hist_user_id = baseline
        .components
        .iter()
        .find(|c| c.kind == "user_message" && !c.data.contains_key("objective"))
        .unwrap()
        .object_id
        .clone()
        .unwrap();
    let assistant_id = baseline
        .components
        .iter()
        .find(|c| {
            c.kind == "assistant_message" && c.message.as_ref().unwrap().contains_key("tool_calls")
        })
        .unwrap()
        .object_id
        .clone()
        .unwrap();
    let tool_id = baseline
        .components
        .iter()
        .find(|c| c.kind == "tool_result")
        .unwrap()
        .object_id
        .clone()
        .unwrap();

    // First compaction: assistant + tool_result -> S1
    let mut state = ContextState::default();
    let first = prepare_compaction(
        &baseline.components,
        &state,
        &[assistant_id.clone(), tool_id.clone()],
        "Step 1 summary",
    )
    .unwrap();
    let s1_id = first.compaction.object_id.clone();
    state.compactions.push(first.compaction);

    let after_first = build_prompt(
        &PromptInput {
            context_state: state.clone(),
            ..input.clone()
        },
        &env(),
    )
    .unwrap();
    assert!(after_first.component_object_ids.contains(&s1_id));

    // Second (chained) compaction: historical user + S1 -> S2
    let second = prepare_compaction(
        &after_first.components,
        &state,
        &[hist_user_id.clone(), s1_id.clone()],
        "Combined summary of user request and step 1",
    )
    .unwrap();
    let s2_id = second.compaction.object_id.clone();
    state.compactions.push(second.compaction);

    let after_second = build_prompt(
        &PromptInput {
            context_state: state.clone(),
            ..input.clone()
        },
        &env(),
    )
    .unwrap();
    assert!(after_second.component_object_ids.contains(&s2_id));
    assert!(!after_second.component_object_ids.contains(&s1_id));
    assert!(!after_second.component_object_ids.contains(&hist_user_id));
    assert!(after_second.derivations.iter().any(|d| {
        d.derivation.producer == AGENT_COMPACTION_PRODUCER
            && d.derivation.output_id == s2_id
            && d.derivation.input_ids == vec![hist_user_id.clone(), s1_id.clone()]
    }));

    // Cannot restore S1 while S2 depends on it.
    let err = validate_restore(&state, &s1_id).unwrap_err();
    assert!(err.message.contains(&s2_id));

    // Restore S2 -> S1 and hist_user_id return immediately.
    let restored_s2 = validate_restore(&state, &s2_id).unwrap();
    assert_eq!(restored_s2.object_id, s2_id);
    state.compactions.retain(|c| c.object_id != s2_id);

    let after_restore_s2 = build_prompt(
        &PromptInput {
            context_state: state.clone(),
            ..input.clone()
        },
        &env(),
    )
    .unwrap();
    assert!(after_restore_s2.component_object_ids.contains(&s1_id));
    assert!(
        after_restore_s2
            .component_object_ids
            .contains(&hist_user_id)
    );

    // Restore S1 -> original assistant and tool_result return.
    validate_restore(&state, &s1_id).unwrap();
    state.compactions.retain(|c| c.object_id != s1_id);
    let after_restore_all = build_prompt(
        &PromptInput {
            context_state: state,
            ..input
        },
        &env(),
    )
    .unwrap();
    assert_eq!(
        after_restore_all.prompt_object_id,
        baseline.prompt_object_id
    );
}

#[test]
fn mid_turn_compaction_persists_when_events_move_to_historical_timeline_next_turn() {
    // Turn 1, step 2: completed step 1 exchange lives in `current_events` (historical: absent).
    let step1_events = tool_exchange_events("call-mid-1", "cat big.log", &"A".repeat(500));
    let turn1_input = PromptInput {
        objective: "Analyze big.log".to_owned(),
        current_events: step1_events.clone(),
        ..PromptInput::default()
    };
    let turn1_step2 = build_prompt(&turn1_input, &env()).unwrap();
    let assistant_id = turn1_step2
        .components
        .iter()
        .find(|c| c.kind == "assistant_message")
        .unwrap()
        .object_id
        .clone()
        .unwrap();
    let tool_id = turn1_step2
        .components
        .iter()
        .find(|c| c.kind == "tool_result")
        .unwrap()
        .object_id
        .clone()
        .unwrap();

    let prepared = prepare_compaction(
        &turn1_step2.components,
        &ContextState::default(),
        &[assistant_id, tool_id],
        "big.log contained 500 A's.",
    )
    .unwrap();
    let summary_id = prepared.compaction.object_id.clone();
    let state = ContextState {
        compactions: vec![prepared.compaction],
        pins: Vec::new(),
    };

    // Turn 1, step 3: same turn sees compacted summary.
    let turn1_step3 = build_prompt(
        &PromptInput {
            context_state: state.clone(),
            ..turn1_input
        },
        &env(),
    )
    .unwrap();
    assert!(turn1_step3.component_object_ids.contains(&summary_id));
    assert!(!turn1_step3.model_input.messages.iter().any(|m| {
        m.get("content")
            .and_then(Value::as_str)
            .unwrap_or("")
            .contains(&"A".repeat(100))
    }));

    // Turn 2: Turn 1's events now live in `timeline` with `historical: true` and shifted indices.
    let mut turn2_timeline = vec![object(json!({
        "type": "user_message",
        "content": "Analyze big.log",
    }))];
    turn2_timeline.extend(step1_events);
    turn2_timeline.push(object(json!({
        "type": "model",
        "content": "Done analyzing.",
    })));
    let turn2_build = build_prompt(
        &PromptInput {
            objective: "Follow-up question".to_owned(),
            timeline: turn2_timeline,
            context_state: state,
            ..PromptInput::default()
        },
        &env(),
    )
    .unwrap();
    assert!(
        turn2_build.component_object_ids.contains(&summary_id),
        "turn 2 must keep the exact same derived compaction object_id"
    );
    assert!(
        !turn2_build.model_input.messages.iter().any(|m| m
            .get("content")
            .and_then(Value::as_str)
            .unwrap_or("")
            .contains(&"A".repeat(100))),
        "elided turn-1 tool output must not re-expand on turn 2"
    );
}

#[test]
fn structural_trim_and_drop_oldest_honor_agent_pins_and_pair_integrity() {
    let mut timeline = vec![object(json!({
        "type": "user_message",
        "content": "First historical turn",
    }))];
    timeline.extend(tool_exchange_events(
        "call-pinned",
        "bash",
        &"P".repeat(600),
    ));
    timeline.extend(tool_exchange_events(
        "call-unpinned",
        "bash",
        &"U".repeat(600),
    ));
    let base_input = PromptInput {
        objective: "Current turn".to_owned(),
        timeline,
        ..PromptInput::default()
    };
    let baseline = build_prompt(&base_input, &env()).unwrap();
    let pinned_tool_id = baseline
        .components
        .iter()
        .find(|c| {
            c.kind == "tool_result"
                && c.data.get("source_tool_call_id").and_then(Value::as_str) == Some("call-pinned")
        })
        .unwrap()
        .object_id
        .clone()
        .unwrap();
    let pin = validate_pin(
        &baseline.components,
        &pinned_tool_id,
        Some("keep full output"),
    )
    .unwrap();
    let state = ContextState {
        compactions: Vec::new(),
        pins: vec![pin],
    };

    // StructuralTrim must preserve pinned tool_result while trimming unpinned tool_result.
    let trimmed = build_prompt(
        &PromptInput {
            transform: PromptTransform::StructuralTrim {
                max_content_chars: 100,
            },
            context_state: state.clone(),
            ..base_input.clone()
        },
        &env(),
    )
    .unwrap();
    assert!(
        trimmed.components.iter().any(|c| {
            c.object_id.as_deref() == Some(pinned_tool_id.as_str()) && c.representation == "full"
        }),
        "pinned tool_result must not be trimmed"
    );
    assert!(
        trimmed
            .components
            .iter()
            .any(|c| c.kind == "compacted_context" && c.representation == "stub"),
        "unpinned large tool_result should still be trimmed"
    );

    // DropOldest with a tight token budget must keep the pinned tool_result AND its
    // parent assistant tool-call message while dropping unpinned historical entries.
    let dropped = build_prompt(
        &PromptInput {
            transform: PromptTransform::DropOldest { max_tokens: 10 },
            context_state: state,
            ..base_input
        },
        &env(),
    )
    .unwrap();
    assert!(
        dropped
            .components
            .iter()
            .any(|c| c.object_id.as_deref() == Some(pinned_tool_id.as_str())),
        "pinned tool_result must survive DropOldest"
    );
    assert!(
        dropped.components.iter().any(|c| {
            c.kind == "assistant_message"
                && c.message
                    .as_ref()
                    .and_then(|m| m.get("tool_calls"))
                    .and_then(Value::as_array)
                    .is_some_and(|calls| calls.iter().any(|call| call["id"] == "call-pinned"))
        }),
        "parent assistant message of pinned tool_result must survive DropOldest to preserve pair integrity"
    );
    assert!(
        !dropped.components.iter().any(|c| c
            .data
            .get("source_tool_call_id")
            .and_then(Value::as_str)
            == Some("call-unpinned")),
        "unpinned historical tool exchange should be dropped"
    );
}

#[test]
fn validates_bounds_and_malformed_inputs() {
    let input = sample_prompt_input();
    let baseline = build_prompt(&input, &env()).unwrap();
    let hist_user_id = baseline
        .components
        .iter()
        .find(|c| c.kind == "user_message" && !c.data.contains_key("objective"))
        .unwrap()
        .object_id
        .clone()
        .unwrap();

    assert!(prepare_compaction(&baseline.components, &ContextState::default(), &[], "ok").is_err());
    assert!(
        prepare_compaction(
            &baseline.components,
            &ContextState::default(),
            std::slice::from_ref(&hist_user_id),
            "   "
        )
        .is_err()
    );
    assert!(
        prepare_compaction(
            &baseline.components,
            &ContextState::default(),
            std::slice::from_ref(&hist_user_id),
            &"s".repeat(MAX_COMPACTION_SUMMARY_BYTES + 1)
        )
        .is_err()
    );
    assert!(
        prepare_compaction(
            &baseline.components,
            &ContextState::default(),
            &[hist_user_id.clone(), hist_user_id.clone()],
            "dup"
        )
        .is_err()
    );
    assert!(validate_b3_object_id("not-a-hash").is_err());
    assert!(validate_b3_object_id("b3:UPPERCASE").is_err());
    assert!(
        validate_pin(
            &baseline.components,
            &hist_user_id,
            Some(&"r".repeat(MAX_PIN_REASON_CHARS + 1))
        )
        .is_err()
    );
}

#[test]
fn duplicate_messages_get_distinct_cross_turn_object_ids_and_compact_independently() {
    let timeline = vec![
        object(json!({"type": "user_message", "content": "continue"})),
        object(json!({"type": "model", "content": "first reply"})),
        object(json!({"type": "user_message", "content": "continue"})),
        object(json!({"type": "model", "content": "second reply"})),
    ];
    let turn3 = build_prompt(
        &PromptInput {
            objective: "final turn".to_owned(),
            timeline: timeline.clone(),
            ..PromptInput::default()
        },
        &env(),
    )
    .unwrap();
    let user_ids: Vec<String> = turn3
        .components
        .iter()
        .filter(|c| {
            c.kind == "user_message"
                && c.message
                    .as_ref()
                    .and_then(|m| m.get("content"))
                    .and_then(Value::as_str)
                    == Some("continue")
        })
        .map(|c| c.object_id.clone().unwrap())
        .collect();
    assert_eq!(user_ids.len(), 2);
    assert_ne!(
        user_ids[0], user_ids[1],
        "identical user messages must have distinct object_ids"
    );

    // Compact only the second "continue" and its reply; verify the first stays intact.
    let second_reply_id = turn3
        .components
        .iter()
        .find(|c| {
            c.message
                .as_ref()
                .and_then(|m| m.get("content"))
                .and_then(Value::as_str)
                == Some("second reply")
        })
        .unwrap()
        .object_id
        .clone()
        .unwrap();
    let compaction = prepare_compaction(
        &turn3.components,
        &ContextState::default(),
        &[user_ids[1].clone(), second_reply_id],
        "summarized turn 2",
    )
    .unwrap();
    let compacted = build_prompt(
        &PromptInput {
            objective: "final turn".to_owned(),
            timeline,
            context_state: ContextState {
                compactions: vec![compaction.compaction],
                pins: Vec::new(),
            },
            ..PromptInput::default()
        },
        &env(),
    )
    .unwrap();
    let contents: Vec<&str> = compacted
        .model_input
        .messages
        .iter()
        .filter_map(|m| m.get("content").and_then(Value::as_str))
        .collect();
    assert!(contents.contains(&"continue"));
    assert!(contents.contains(&"first reply"));
    assert!(!contents.contains(&"second reply"));
    assert!(
        contents
            .iter()
            .any(|text| text.contains("summarized turn 2")),
        "expected turn-2 summary in {contents:?}"
    );
    // Compacted historical components remain historical so DropOldest can evict them.
    let summary_comp = compacted
        .components
        .iter()
        .find(|c| c.kind == "compacted_context")
        .unwrap();
    assert!(summary_comp.historical);
}
