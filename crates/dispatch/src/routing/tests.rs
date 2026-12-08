//! Exhaustive check that event patterns match exactly as Python's `fnmatch` does.
//!
//! Authored agents were first routed by a Python host, whose patterns went
//! through `fnmatch.fnmatchcase`; a pattern that matched differently here
//! would silently route an event to a different set of agents. The reference
//! below transcribes CPython 3.12's `fnmatch._translate`, including its
//! chunking of `-` inside brackets and its removal of reversed ranges, into
//! a token list with a naive backtracking matcher, and the test checks the
//! memoized matcher against it on every pattern and candidate within the
//! bounds. The domain is finite, so enumerating it is a complete proof for
//! those bounds; `tests/verification/fnmatch_reference.py` checks the reference
//! itself against CPython on the same domain.

use super::shell_glob_matches;

const PATTERN_ALPHABET: [char; 8] = ['a', 'c', '-', '!', '[', ']', '*', '?'];
const CANDIDATE_ALPHABET: [char; 5] = ['a', 'b', 'c', '-', ']'];
const PATTERN_LENGTH: usize = 5;
const CANDIDATE_LENGTH: usize = 3;

enum Token {
    Star,
    AnyCharacter,
    Literal(char),
    /// Members as inclusive ranges; a literal is a range of one character.
    Class {
        negated: bool,
        members: Vec<(char, char)>,
    },
    Never,
}

/// CPython's `fnmatch._translate`, producing tokens instead of regex text.
fn translate(pattern: &[char]) -> Vec<Token> {
    let mut tokens = Vec::new();
    let length = pattern.len();
    let mut i = 0;
    while i < length {
        let c = pattern[i];
        i += 1;
        if c == '*' {
            if !matches!(tokens.last(), Some(Token::Star)) {
                tokens.push(Token::Star);
            }
        } else if c == '?' {
            tokens.push(Token::AnyCharacter);
        } else if c == '[' {
            let mut j = i;
            if j < length && pattern[j] == '!' {
                j += 1;
            }
            if j < length && pattern[j] == ']' {
                j += 1;
            }
            while j < length && pattern[j] != ']' {
                j += 1;
            }
            if j >= length {
                tokens.push(Token::Literal('['));
                continue;
            }
            let stuff = &pattern[i..j];
            let chunks: Vec<Vec<char>> = if !stuff.contains(&'-') {
                vec![stuff.to_vec()]
            } else {
                let mut chunks: Vec<Vec<char>> = Vec::new();
                let mut start = i;
                let mut k = if pattern[start] == '!' {
                    start + 2
                } else {
                    start + 1
                };
                loop {
                    let found = (k..j).find(|index| pattern[*index] == '-');
                    let Some(dash) = found else { break };
                    chunks.push(pattern[start..dash].to_vec());
                    start = dash + 1;
                    k = dash + 3;
                }
                let chunk = pattern[start..j].to_vec();
                if chunk.is_empty() {
                    chunks.last_mut().unwrap().push('-');
                } else {
                    chunks.push(chunk);
                }
                let mut k = chunks.len() - 1;
                while k > 0 {
                    if *chunks[k - 1].last().unwrap() > chunks[k][0] {
                        let tail = chunks[k][1..].to_vec();
                        chunks[k - 1].pop();
                        chunks[k - 1].extend(tail);
                        chunks.remove(k);
                    }
                    k -= 1;
                }
                chunks
            };
            i = j + 1;
            // Rebuild the regex set: chunks joined by range dashes.
            let mut text: Vec<char> = Vec::new();
            let mut range_after: Vec<bool> = Vec::new();
            for (index, chunk) in chunks.iter().enumerate() {
                for character in chunk {
                    text.push(*character);
                    range_after.push(false);
                }
                if index + 1 < chunks.len() {
                    *range_after.last_mut().unwrap() = true;
                }
            }
            if text.is_empty() {
                tokens.push(Token::Never);
                continue;
            }
            if text == ['!'] {
                tokens.push(Token::AnyCharacter);
                continue;
            }
            let negated = text[0] == '!';
            let first = usize::from(negated);
            let mut members = Vec::new();
            let mut index = first;
            while index < text.len() {
                if range_after[index] {
                    members.push((text[index], text[index + 1]));
                    index += 2;
                } else {
                    members.push((text[index], text[index]));
                    index += 1;
                }
            }
            tokens.push(Token::Class { negated, members });
        } else {
            tokens.push(Token::Literal(c));
        }
    }
    tokens
}

fn reference_matches(tokens: &[Token], candidate: &[char]) -> bool {
    let Some((token, rest)) = tokens.split_first() else {
        return candidate.is_empty();
    };
    match token {
        Token::Star => {
            (0..=candidate.len()).any(|skip| reference_matches(rest, &candidate[skip..]))
        }
        _other if candidate.is_empty() => false,
        Token::AnyCharacter => reference_matches(rest, &candidate[1..]),
        Token::Literal(expected) => {
            *expected == candidate[0] && reference_matches(rest, &candidate[1..])
        }
        Token::Class { negated, members } => {
            let inside = members
                .iter()
                .any(|(low, high)| *low <= candidate[0] && candidate[0] <= *high);
            inside != *negated && reference_matches(rest, &candidate[1..])
        }
        Token::Never => false,
    }
}

/// Every string of at most `length` characters drawn from `alphabet`.
fn every_text(alphabet: &[char], length: usize) -> Vec<String> {
    let mut all = vec![String::new()];
    let mut layer = vec![String::new()];
    for _position in 0..length {
        let mut next = Vec::new();
        for text in &layer {
            for character in alphabet {
                let mut longer = text.clone();
                longer.push(*character);
                next.push(longer);
            }
        }
        all.extend(next.iter().cloned());
        layer = next;
    }
    all
}

/// Every pattern of up to five characters, drawn from the glob syntax and
/// two letters, accepts exactly the candidates `fnmatchcase` accepts.
#[test]
fn globs_match_like_fnmatch() {
    let candidates = every_text(&CANDIDATE_ALPHABET, CANDIDATE_LENGTH);
    for pattern in every_text(&PATTERN_ALPHABET, PATTERN_LENGTH) {
        let tokens = translate(&pattern.chars().collect::<Vec<_>>());
        for candidate in &candidates {
            let expected = reference_matches(&tokens, &candidate.chars().collect::<Vec<_>>());
            assert_eq!(
                shell_glob_matches(&pattern, candidate),
                expected,
                "pattern {pattern:?} against {candidate:?}"
            );
        }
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
