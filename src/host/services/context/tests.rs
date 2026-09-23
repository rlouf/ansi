use super::*;
use crate::host::services::namespace::Namespace;

#[test]
fn context_is_private_read_only_and_stable_for_each_open() {
    let directory = tempfile::tempdir().unwrap();
    let namespace = Namespace::shared(&directory.path().join("ansi.sqlite")).unwrap();
    let own = namespace.binding("own").unwrap();
    let peer = namespace.binding("peer").unwrap();
    let mut client = ansi_ninep::Client::connect(namespace.server.socket(), &own).unwrap();
    let mut peer = ansi_ninep::Client::connect(namespace.server.socket(), &peer).unwrap();
    let initial: Value =
        serde_json::from_slice(&client.read("context/current.json").unwrap()).unwrap();
    assert_eq!(initial, json!({"status": "not_prepared"}));

    let mut invocation = AgentInvocation {
        objective: "Inspect my private context".to_owned(),
        session_id: Some("own".to_owned()),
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
        current["history"]["excluded_prefix_events"]
            .as_array()
            .unwrap()
            .len(),
        5
    );
    assert_eq!(current["source_event_id"], "request-1");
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
