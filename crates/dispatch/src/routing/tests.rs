use super::shell_glob_matches;

/// Keep examples readable here. CI checks the bounded domain against
/// Python directly in tests/verification/fnmatch_reference.py.
#[test]
fn globs_match_like_fnmatch() {
    for (pattern, text, expected) in [
        ("", "", true),
        ("*", "", true),
        ("?", "", false),
        ("?", "é", true),
        ("**.pr.*", "host.pr.open", true),
        ("a*b*c", "ab", false),
        ("[a-c]", "b", true),
        ("[c-a]", "b", false),
        ("[!a-c]", "b", false),
        ("[!a-c]", "z", true),
        ("[]-]", "]", true),
        ("[a-]", "-", true),
        ("[", "[", true),
        ("A", "a", false),
    ] {
        assert_eq!(
            shell_glob_matches(pattern, text),
            expected,
            "pattern {pattern:?} against {text:?}"
        );
    }
}

#[test]
fn payload_where_filters_match_dotted_paths_lists_and_operators() {
    use std::collections::BTreeMap;

    use ansi_journal::Event;
    use serde_json::{Value, json};

    use super::EventPattern;

    let make_event = |event_type: &str, payload: serde_json::Value| Event {
        id: "evt_1".to_owned(),
        event_type: event_type.to_owned(),
        source: "github".to_owned(),
        payload: payload.as_object().cloned().unwrap(),
        idempotency_key: None,
        caused_by: None,
        session_id: None,
        run_id: None,
        turn_id: None,
        timestamp_ms: 1,
        cursor: None,
    };

    let filter = BTreeMap::from([
        ("action".to_owned(), json!(["opened", "synchronize"])),
        ("pull_request.draft".to_owned(), json!(false)),
        ("sender.type".to_owned(), json!({"not": "Bot"})),
        ("repository.full_name".to_owned(), json!({"glob": "acme/*"})),
        ("pull_request.title".to_owned(), json!({"prefix": "feat:"})),
        ("pull_request.body".to_owned(), json!({"contains": "@ansi"})),
        (
            "pull_request.merged_at".to_owned(),
            json!({"exists": false}),
        ),
    ]);
    let pattern = EventPattern::new("github.*").with_filter(filter);

    let matching = make_event(
        "github.pull_request",
        json!({
            "action": "opened",
            "pull_request": {
                "draft": false,
                "title": "feat: add where filter",
                "body": "Please review @ansi",
            },
            "sender": {"type": "User"},
            "repository": {"full_name": "acme/ansi"},
        }),
    );
    assert!(pattern.matches(&matching));

    // Wrong event type
    let wrong_type = make_event("slack.message", Value::Object(matching.payload.clone()));
    assert!(!pattern.matches(&wrong_type));

    // Bot sender fails `{not: "Bot"}`
    let mut bot_payload = matching.payload.clone();
    bot_payload["sender"] = json!({"type": "Bot"});
    assert!(!pattern.matches(&make_event(
        "github.pull_request",
        Value::Object(bot_payload)
    )));

    // Draft PR fails `pull_request.draft: false`
    let mut draft_payload = matching.payload.clone();
    draft_payload["pull_request"]["draft"] = json!(true);
    assert!(!pattern.matches(&make_event(
        "github.pull_request",
        Value::Object(draft_payload)
    )));

    // Closed action fails list matcher
    let mut closed_payload = matching.payload.clone();
    closed_payload["action"] = json!("closed");
    assert!(!pattern.matches(&make_event(
        "github.pull_request",
        Value::Object(closed_payload)
    )));

    // Existing `merged_at` fails `{exists: false}`
    let mut merged_payload = matching.payload.clone();
    merged_payload["pull_request"]["merged_at"] = json!("2026-12-01T00:00:00Z");
    assert!(!pattern.matches(&make_event(
        "github.pull_request",
        Value::Object(merged_payload)
    )));
}

#[test]
fn where_clauses_and_pattern_filters_agree_on_every_matcher() {
    use std::collections::BTreeMap;

    use serde_json::json;

    use super::{payload_matches_filter, payload_matches_where};

    let payload = json!({
        "action": "create",
        "data": {"issueId": "REM-78", "body": "ship it @ansi", "state": {"name": "open"}},
        "actor": {"type": "User"},
    });
    let payload = payload.as_object().unwrap();
    let clauses = [
        (json!({"data.issueId": "REM-78"}), true),
        (json!({"data.issueId": "REM-79"}), false),
        (json!({"action": ["create", "update"]}), true),
        (json!({"action": ["remove"]}), false),
        (json!({"actor.type": {"not": "Bot"}}), true),
        (json!({"data.body": {"contains": "@ansi"}}), true),
        (json!({"data.body": {"prefix": "ship"}}), true),
        (json!({"data.issueId": {"glob": "REM-*"}}), true),
        (json!({"data.missing": {"exists": false}}), true),
        (
            json!({"data.state.name": "open", "data.issueId": "REM-1"}),
            false,
        ),
        (json!({}), true),
    ];
    for (clause, expected) in clauses {
        let clause = clause.as_object().unwrap();
        let filter: BTreeMap<_, _> = clause.clone().into_iter().collect();
        assert_eq!(
            payload_matches_where(payload, clause),
            expected,
            "{clause:?}"
        );
        assert_eq!(
            payload_matches_filter(payload, &filter),
            expected,
            "{clause:?}"
        );
    }
}

#[test]
fn where_clause_validation_names_the_first_malformed_predicate() {
    use serde_json::json;

    use super::validate_payload_filter;

    let valid = json!({
        "data.issueId": "REM-78",
        "data.count": 3,
        "data.archived": null,
        "action": ["create", {"prefix": "upd"}],
        "actor.type": {"not": ["Bot", {"glob": "App*"}]},
        "data.botActor": {"exists": false},
    });
    assert_eq!(validate_payload_filter(valid.as_object().unwrap()), Ok(()));

    let invalid = [
        (
            json!({"data.state": {"matches": "open"}}),
            "data.state",
            "uses an unknown operator",
        ),
        (
            json!({"data.state": {"glob": 3}}),
            "data.state",
            "needs a string operand",
        ),
        (
            json!({"data.state": {"exists": "yes"}}),
            "data.state",
            "needs true or false after exists",
        ),
        (
            json!({"data.state": {"prefix": "a", "contains": "b"}}),
            "data.state",
            "must name exactly one operator",
        ),
        (
            json!({"data.state": {}}),
            "data.state",
            "must name exactly one operator",
        ),
        (
            json!({"data.state": []}),
            "data.state",
            "lists no alternative",
        ),
        (
            json!({"data.state": {"not": {"matches": "x"}}}),
            "data.state",
            "uses an unknown operator",
        ),
        (
            json!({"data..state": "open"}),
            "data..state",
            "is not a dotted path of non-empty segments",
        ),
        (
            json!({"": "open"}),
            "",
            "is not a dotted path of non-empty segments",
        ),
    ];
    for (clause, path, reason) in invalid {
        let error = validate_payload_filter(clause.as_object().unwrap()).unwrap_err();
        assert_eq!((error.path(), error.reason()), (path, reason), "{clause:?}");
        assert_eq!(
            error.to_string(),
            format!("where predicate {path:?} {reason}")
        );
    }
}
