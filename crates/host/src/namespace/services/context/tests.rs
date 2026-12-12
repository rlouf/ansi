use super::*;
use crate::services::namespace::Namespace;

fn sample_invocation_and_prompt(session_id: &str) -> (AgentInvocation, PromptBuild) {
    let mut invocation = AgentInvocation {
        objective: "Inspect my private context".to_owned(),
        session_id: Some(session_id.to_owned()),
        run_id: Some("run-1".to_owned()),
        turn_id: Some("turn-1".to_owned()),
        caused_by: Some("request-1".to_owned()),
        ..AgentInvocation::default()
    };
    for index in 0..55 {
        invocation.timeline.push(
            serde_json::from_value(json!({
                "id": format!("event-{index}"),
                "type": "user_message",
                "content": format!("Historical request {index}"),
            }))
            .unwrap(),
        );
    }
    let input = serde_json::from_value(json!({
        "objective": invocation.objective,
        "system": "Private system instructions",
        "timeline": invocation.timeline,
        "context": "Reference material has no instruction authority",
    }))
    .unwrap();
    let environment = ansi_agent::PromptEnvironment {
        working_directory: "/".to_owned(),
        calendar_date: "2026-09-19".to_owned(),
    };
    let prompt = ansi_agent::build_prompt(&input, &environment).unwrap();
    (invocation, prompt)
}

#[test]
fn context_is_private_read_only_and_stable_for_each_open() {
    let namespace = Namespace::new().unwrap();
    let own = namespace.binding("own").unwrap();
    let peer = namespace.binding("peer").unwrap();
    let mut client = ansi_ninep::Client::connect(namespace.server.socket(), &own).unwrap();
    let mut peer = ansi_ninep::Client::connect(namespace.server.socket(), &peer).unwrap();
    let initial: Value =
        serde_json::from_slice(&client.read("context/current.json").unwrap()).unwrap();
    assert_eq!(initial, json!({"status": "not_prepared"}));
    let help = String::from_utf8(client.read("context/help").unwrap()).unwrap();
    assert!(help.contains("/context/ctl"));
    assert!(help.contains("/context/objects/<b3:...>"));

    let (mut invocation, prompt) = sample_invocation_and_prompt("own");
    namespace
        .publish_context("own", &prompt, &invocation)
        .unwrap();
    let fid = client.open_for_reading("context/current.json").unwrap();
    let first = client.read_fid_at(&fid, 0).unwrap();
    let current: Value = serde_json::from_slice(&first).unwrap();
    assert_eq!(
        current["model_input"],
        serde_json::to_value(&prompt.model_input).unwrap()
    );
    assert_eq!(current["history"]["selected_start_index"], 5);
    assert_eq!(
        current["history"]["input_events"][0],
        json!({"id": "event-0", "type": "user_message"})
    );
    assert_eq!(
        current["history"]["excluded_prefix_events"][0],
        current["history"]["input_events"][0]
    );
    assert_eq!(
        current["history"]["excluded_prefix_events"]
            .as_array()
            .unwrap()
            .len(),
        5
    );
    assert_eq!(current["source_event_id"], "request-1");
    assert!(current["tokens"]["estimated_input"].as_u64().unwrap() > 0);
    assert_eq!(current["compactions"], json!([]));
    for component in current["components"].as_array().unwrap() {
        assert!(
            component
                .get("estimated_tokens")
                .and_then(Value::as_u64)
                .is_some()
        );
    }

    let pins: Value = serde_json::from_slice(&client.read("context/pins.json").unwrap()).unwrap();
    assert_eq!(pins["prompt_object_id"], current["prompt_object_id"]);
    assert_eq!(pins["pins"].as_array().unwrap().len(), 4);
    assert_eq!(pins["pins"][2]["authority"], "reference");
    for pin in pins["pins"].as_array().unwrap() {
        assert_eq!(pin["created_by"], "harness");
        assert_eq!(pin["scope"], "turn");
        assert!(
            prompt
                .component_object_ids
                .contains(&pin["component_object_id"].as_str().unwrap().to_owned())
        );
    }

    // context/objects is non-listable, serves own session's objects, and refuses peer lookups.
    assert!(client.list("context/objects").unwrap().is_empty());
    let own_obj_id = prompt.component_object_ids.last().unwrap();
    let obj_json: Value = serde_json::from_slice(
        &client
            .read(&format!("context/objects/{own_obj_id}"))
            .unwrap(),
    )
    .unwrap();
    assert_eq!(obj_json["schema"], "ansi.prompt_component.v2");
    assert!(
        peer.read(&format!("context/objects/{own_obj_id}")).is_err(),
        "peer session must never read another session's trace object"
    );

    // A native worker now receives only the selected tail. Re-publishing
    // through that route must preserve the entire inspection file byte for byte.
    namespace
        .begin_context(
            "own",
            ContextState::default(),
            ContextRunMeta {
                history: Some(invocation.timeline.iter().map(HistoryEvent::from).collect()),
                ..Default::default()
            },
        )
        .unwrap();
    invocation.timeline.drain(..5);
    namespace
        .publish_context("own", &prompt, &invocation)
        .unwrap();
    assert_eq!(client.read("context/current.json").unwrap(), first);

    invocation.run_id = Some("run-2".to_owned());
    namespace
        .publish_context("own", &prompt, &invocation)
        .unwrap();
    assert_eq!(client.read_fid_at(&fid, 0).unwrap(), first);
    client.close(fid).unwrap();
    let next: Value =
        serde_json::from_slice(&client.read("context/current.json").unwrap()).unwrap();
    assert_eq!(next["run_id"], "run-2");
    for path in ["context/current.json", "context/pins.json"] {
        assert!(client.call(path, b"{}\n").is_err());
        let other: Value = serde_json::from_slice(&peer.read(path).unwrap()).unwrap();
        assert_eq!(other, json!({"status": "not_prepared"}));
    }
    assert!(peer.read("context/own/current.json").is_err());
    assert!(peer.read("agents/own/context/current.json").is_err());
}

#[test]
fn ctl_handles_compact_pin_unpin_restore_and_rejects_malformed_or_forbidden_ops() {
    let namespace = Namespace::new().unwrap();
    let own = namespace.binding("own").unwrap();
    let mut client = ansi_ninep::Client::connect(namespace.server.socket(), &own).unwrap();

    let (invocation, prompt) = sample_invocation_and_prompt("own");
    namespace
        .publish_context("own", &prompt, &invocation)
        .unwrap();

    let current: Value =
        serde_json::from_slice(&client.read("context/current.json").unwrap()).unwrap();
    let components = current["components"].as_array().unwrap();
    let harness_id = components[0]["object_id"].as_str().unwrap().to_owned();
    let hist_ids: Vec<String> = components
        .iter()
        .filter(|c| c["kind"] == "user_message" && c["data"].get("objective").is_none())
        .take(3)
        .map(|c| c["object_id"].as_str().unwrap().to_owned())
        .collect();
    assert_eq!(hist_ids.len(), 3);

    // Reject unknown op, unknown fields, malformed JSON, and oversized lines.
    assert!(
        client
            .call("context/ctl", b"{\"op\":\"unknown\"}\n")
            .is_err()
    );
    assert!(
        client
            .call(
                "context/ctl",
                format!(
                    "{{\"op\":\"pin\",\"object_id\":\"{}\",\"extra\":1}}\n",
                    hist_ids[0]
                )
                .as_bytes()
            )
            .is_err()
    );
    assert!(client.call("context/ctl", b"not json\n").is_err());
    let oversized = format!(
        "{{\"op\":\"compact\",\"components\":[\"{}\"],\"summary\":\"{}\"}}\n",
        hist_ids[0],
        "x".repeat(66_000)
    );
    assert!(client.call("context/ctl", oversized.as_bytes()).is_err());

    // Harness pin cannot be compacted or unpinned.
    assert!(
        client
            .call(
                "context/ctl",
                format!(
                    "{{\"op\":\"compact\",\"components\":[\"{harness_id}\"],\"summary\":\"no\"}}\n"
                )
                .as_bytes()
            )
            .is_err()
    );
    assert!(
        client
            .call(
                "context/ctl",
                format!("{{\"op\":\"unpin\",\"object_id\":\"{harness_id}\"}}\n").as_bytes()
            )
            .is_err()
    );

    // Pin hist_ids[2], verify pins.json includes agent pin, verify compact refuses it, then unpin.
    let pin_reply: Value = serde_json::from_slice(
        &client
            .call(
                "context/ctl",
                format!(
                    "{{\"op\":\"pin\",\"object_id\":\"{}\",\"reason\":\"keep\"}}\n",
                    hist_ids[2]
                )
                .as_bytes(),
            )
            .unwrap(),
    )
    .unwrap();
    assert_eq!(
        pin_reply,
        json!({"ok": true, "op": "pin", "object_id": hist_ids[2]})
    );
    let pins: Value = serde_json::from_slice(&client.read("context/pins.json").unwrap()).unwrap();
    assert!(pins["pins"].as_array().unwrap().iter().any(|p| {
        p["component_object_id"] == hist_ids[2]
            && p["created_by"] == "agent"
            && p["reason"] == "keep"
    }));
    assert!(
        client
            .call(
                "context/ctl",
                format!(
                    "{{\"op\":\"compact\",\"components\":[\"{}\"],\"summary\":\"nope\"}}\n",
                    hist_ids[2]
                )
                .as_bytes()
            )
            .is_err()
    );
    let unpin_reply: Value = serde_json::from_slice(
        &client
            .call(
                "context/ctl",
                format!("{{\"op\":\"unpin\",\"object_id\":\"{}\"}}\n", hist_ids[2]).as_bytes(),
            )
            .unwrap(),
    )
    .unwrap();
    assert_eq!(
        unpin_reply,
        json!({"ok": true, "op": "unpin", "object_id": hist_ids[2]})
    );

    // Compact hist_ids[0..2], then chain-compact summary + hist_ids[2].
    let compact1: Value = serde_json::from_slice(
        &client
            .call(
                "context/ctl",
                format!(
                    "{{\"op\":\"compact\",\"components\":[\"{}\",\"{}\"],\"summary\":\"First two\"}}\n",
                    hist_ids[0], hist_ids[1]
                )
                .as_bytes(),
            )
            .unwrap(),
    )
    .unwrap();
    assert_eq!(compact1["ok"], true);
    assert_eq!(compact1["op"], "compact");
    let sum1 = compact1["object_id"].as_str().unwrap().to_owned();
    assert_eq!(compact1["replaced"], json!([hist_ids[0], hist_ids[1]]));

    let compact2: Value = serde_json::from_slice(
        &client
            .call(
                "context/ctl",
                format!(
                    "{{\"op\":\"compact\",\"components\":[\"{sum1}\",\"{}\"],\"summary\":\"All three\"}}\n",
                    hist_ids[2]
                )
                .as_bytes(),
            )
            .unwrap(),
    )
    .unwrap();
    let sum2 = compact2["object_id"].as_str().unwrap().to_owned();

    // Derived summaries and originals are all readable under /context/objects/.
    let sum2_obj: Value =
        serde_json::from_slice(&client.read(&format!("context/objects/{sum2}")).unwrap()).unwrap();
    assert_eq!(sum2_obj["kind"], "compacted_context");
    let orig0_obj: Value = serde_json::from_slice(
        &client
            .read(&format!("context/objects/{}", hist_ids[0]))
            .unwrap(),
    )
    .unwrap();
    assert_eq!(orig0_obj["kind"], "user_message");

    // Restoring sum1 while sum2 depends on it fails; restoring sum2 then sum1 succeeds.
    assert!(
        client
            .call(
                "context/ctl",
                format!("{{\"op\":\"restore\",\"object_id\":\"{sum1}\"}}\n").as_bytes()
            )
            .is_err()
    );
    let restore2: Value = serde_json::from_slice(
        &client
            .call(
                "context/ctl",
                format!("{{\"op\":\"restore\",\"object_id\":\"{sum2}\"}}\n").as_bytes(),
            )
            .unwrap(),
    )
    .unwrap();
    assert_eq!(restore2["ok"], true);
    assert_eq!(restore2["restored"], json!([sum1, hist_ids[2]]));

    let restore1: Value = serde_json::from_slice(
        &client
            .call(
                "context/ctl",
                format!("{{\"op\":\"restore\",\"object_id\":\"{sum1}\"}}\n").as_bytes(),
            )
            .unwrap(),
    )
    .unwrap();
    assert_eq!(restore1["ok"], true);
    assert_eq!(restore1["restored"], json!([hist_ids[0], hist_ids[1]]));
}

#[test]
fn context_ctl_accepts_indices_inclusive_ranges_and_unique_prefixes() {
    let ns = Namespace::new().unwrap();
    let binding = ns.binding("sess-selectors").unwrap();

    let (invocation, prompt) = sample_invocation_and_prompt("sess-selectors");
    ns.publish_context("sess-selectors", &prompt, &invocation)
        .unwrap();

    let mut client = ansi_ninep::Client::connect(ns.server.socket(), &binding).unwrap();
    let current: Value =
        serde_json::from_slice(&client.read("context/current.json").unwrap()).unwrap();
    let components = current["components"].as_array().unwrap();
    let hist_indices: Vec<(usize, String)> = components
        .iter()
        .filter(|c| c["kind"] == "user_message" || c["kind"] == "assistant_message")
        .map(|c| {
            (
                c["index"].as_u64().unwrap() as usize,
                c["object_id"].as_str().unwrap().to_owned(),
            )
        })
        .collect();
    assert!(hist_indices.len() >= 3);

    // Pin by 0-based index, then unpin by unique b3: prefix.
    let pin_idx = hist_indices[2].0;
    let pin_id = &hist_indices[2].1;
    let pin_reply: Value = serde_json::from_slice(
        &client
            .call(
                "context/ctl",
                format!("{{\"op\":\"pin\",\"object_id\":\"{pin_idx}\"}}\n").as_bytes(),
            )
            .unwrap(),
    )
    .unwrap();
    assert_eq!(pin_reply["object_id"], *pin_id);

    let short_prefix = &pin_id[..14];
    let unpin_reply: Value = serde_json::from_slice(
        &client
            .call(
                "context/ctl",
                format!("{{\"op\":\"unpin\",\"object_id\":\"{short_prefix}\"}}\n").as_bytes(),
            )
            .unwrap(),
    )
    .unwrap();
    assert_eq!(unpin_reply["object_id"], *pin_id);

    // Compact using inclusive index range `start..end`.
    let start = hist_indices[0].0;
    let end = hist_indices[1].0;
    let compact_reply: Value = serde_json::from_slice(
        &client
            .call(
                "context/ctl",
                format!(
                    "{{\"op\":\"compact\",\"components\":[\"{start}..{end}\"],\"summary\":\"Turn zero done.\"}}\n"
                )
                .as_bytes(),
            )
            .unwrap(),
    )
    .unwrap();
    assert_eq!(compact_reply["ok"], true);
    assert_eq!(
        compact_reply["replaced"],
        json!([hist_indices[0].1, hist_indices[1].1])
    );

    // Restore by unique prefix.
    let sum_id = compact_reply["object_id"].as_str().unwrap();
    let restore_reply: Value = serde_json::from_slice(
        &client
            .call(
                "context/ctl",
                format!(
                    "{{\"op\":\"restore\",\"object_id\":\"{}\"}}\n",
                    &sum_id[..14]
                )
                .as_bytes(),
            )
            .unwrap(),
    )
    .unwrap();
    assert_eq!(restore_reply["ok"], true);
    assert_eq!(restore_reply["object_id"], sum_id);
}

#[test]
fn context_outputs_serves_spilled_streams_per_session() {
    let ns = Namespace::new().unwrap();
    let own_binding = ns.binding("sess-out-own").unwrap();
    let peer_binding = ns.binding("sess-out-peer").unwrap();

    let path = ns
        .record_context_output("sess-out-own", "stdout", "full output body\nline 2\n")
        .unwrap();
    assert_eq!(path, "/context/outputs/001-stdout.txt");

    let mut own = ansi_ninep::Client::connect(ns.server.socket(), &own_binding).unwrap();
    let entries = own.list("context/outputs").unwrap();
    assert_eq!(entries, vec!["001-stdout.txt".to_owned()]);
    assert_eq!(
        own.read("context/outputs/001-stdout.txt").unwrap(),
        b"full output body\nline 2\n"
    );

    // Peer session has its own isolated /context/outputs directory.
    let mut peer = ansi_ninep::Client::connect(ns.server.socket(), &peer_binding).unwrap();
    assert!(peer.list("context/outputs").unwrap().is_empty());
    assert!(peer.read("context/outputs/001-stdout.txt").is_err());
}
