use super::*;

fn config() -> WebSearchConfig {
    WebSearchConfig::from_responses_endpoint(
        "https://chatgpt.com/backend-api/codex/responses",
        "gpt-test",
        "session-test",
    )
    .unwrap()
}

#[test]
fn search_request_uses_a_standalone_search_command() {
    let cfg = config();
    assert_eq!(
        cfg.endpoint,
        "https://chatgpt.com/backend-api/codex/alpha/search"
    );
    let command = WebCommand::parse(
        json!({"query": "OpenAI news", "domains": ["openai.com"], "recency": 7})
            .as_object()
            .unwrap(),
    )
    .unwrap();
    assert_eq!(
        request_body(&cfg, &command),
        json!({
            "id": "session-test",
            "model": "gpt-test",
            "input": "OpenAI news",
            "commands": {"search_query": [{
                "q": "OpenAI news",
                "domains": ["openai.com"],
                "recency": 7,
            }]},
            "settings": {"allowed_callers": ["direct"]},
            "max_output_tokens": 4096,
        })
    );
}

#[test]
fn page_commands_select_open_or_find() {
    let open = WebCommand::parse(
        json!({"url": "https://example.com", "line": 8})
            .as_object()
            .unwrap(),
    )
    .unwrap();
    assert_eq!(open.action(), "open_page");
    assert_eq!(
        open.commands(),
        json!({"open": [{"ref_id": "https://example.com", "lineno": 8}]})
    );

    let find = WebCommand::parse(
        json!({"url": "turn0search0", "pattern": "install"})
            .as_object()
            .unwrap(),
    )
    .unwrap();
    assert_eq!(find.action(), "find_in_page");
    assert_eq!(
        find.commands(),
        json!({"find": [{"ref_id": "turn0search0", "pattern": "install"}]})
    );
}

#[test]
fn source_records_keep_their_shape_until_the_bound() {
    let (sources, truncated, count) = bounded_sources(
        Some(vec![
            json!({"ref_id": "turn0search0", "url": "https://example.com"}),
        ]),
        10,
    );
    assert_eq!(count, 1);
    assert!(!truncated);
    assert_eq!(
        sources,
        vec![json!({"ref_id": "turn0search0", "url": "https://example.com"})]
    );
}
