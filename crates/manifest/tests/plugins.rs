use std::collections::BTreeMap;

use ansi_manifest::{parse_agent, SpecErrorKind};

fn agent(frontmatter: &str) -> Result<ansi_manifest::AgentSpec, ansi_manifest::AgentSpecError> {
    let source = format!("---\nname: Worker\ndescription: Works.\n{frontmatter}\n---\nWork.\n");
    parse_agent("worker", source.as_bytes())
}

#[test]
fn an_absent_plugins_key_grants_nothing() {
    let spec = agent("").unwrap();
    assert!(spec.plugins.is_empty());
    let serialized = serde_json::to_value(&spec).unwrap();
    assert!(serialized.get("plugins").is_none());
}

#[test]
fn a_list_grants_reading() {
    let spec = agent("plugins: [gmail, linear]").unwrap();
    let mut expected = BTreeMap::new();
    expected.insert("gmail".to_owned(), vec!["read".to_owned()]);
    expected.insert("linear".to_owned(), vec!["read".to_owned()]);
    assert_eq!(spec.plugins, expected);
}

#[test]
fn a_map_grants_named_classes_sorted_and_deduplicated() {
    let spec = agent("plugins:\n  gmail: [write, read, write]\n  linear: []").unwrap();
    let mut expected = BTreeMap::new();
    expected.insert(
        "gmail".to_owned(),
        vec!["read".to_owned(), "write".to_owned()],
    );
    expected.insert("linear".to_owned(), vec!["read".to_owned()]);
    assert_eq!(spec.plugins, expected);
    let serialized = serde_json::to_value(&spec).unwrap();
    assert_eq!(
        serialized["plugins"]["gmail"],
        serde_json::json!(["read", "write"])
    );
}

#[test]
fn only_read_and_write_can_be_granted() {
    for frontmatter in [
        "plugins:\n  gmail: [sensitive]",
        "plugins:\n  gmail: [destructive]",
        "plugins:\n  gmail: [admin]",
        "plugins:\n  gmail: read",
        "plugins: gmail",
        "plugins: [Gmail]",
        "plugins: ['']",
        "plugins:\n  'not a name': [read]",
    ] {
        let error = agent(frontmatter).expect_err(frontmatter);
        assert_eq!(error.kind(), SpecErrorKind::InvalidField, "{frontmatter}");
        assert_eq!(error.field(), Some("plugins"), "{frontmatter}");
    }
}
