use super::*;

#[test]
fn parses_adapters_webhooks_and_workspace_alongside_models() {
    let toml = r#"
[[models]]
name = "default"
model = "gpt-5.6-sol"
default = true

[models.headers]
X-Custom = "ok"

[workspace]
landing = "commit"
branch = "main"
push = true

[webhooks]
bind = "127.0.0.1:8080"
route_prefix = "/hooks"
max_body_bytes = 524_288

[[adapters]]
id = "slack"
command = ["uvx", "ansi-adapter-slack"]
env = ["SLACK_BOT_TOKEN", "SLACK_SIGNING_SECRET"]

[[adapters]]
id = "github"
command = ['npx', '-y', '@ansi-ai/adapter-github']
"#;
    let config = parse_project_config(toml).unwrap();
    assert_eq!(config.workspace.landing, "commit");
    assert_eq!(config.workspace.branch, "main");
    assert!(config.workspace.push);
    let hooks = config.webhooks.unwrap();
    assert_eq!(hooks.bind, "127.0.0.1:8080");
    assert_eq!(hooks.route_prefix, "/hooks");
    assert_eq!(hooks.max_body_bytes, 524_288);
    assert_eq!(config.adapters.len(), 2);
    assert_eq!(config.adapters[0].id, "slack");
    assert_eq!(
        config.adapters[0].command,
        vec!["uvx", "ansi-adapter-slack"]
    );
    assert_eq!(
        config.adapters[0].env,
        vec!["SLACK_BOT_TOKEN", "SLACK_SIGNING_SECRET"]
    );
    assert_eq!(config.adapters[1].id, "github");
    assert_eq!(
        config.adapters[1].command,
        vec!["npx", "-y", "@ansi-ai/adapter-github"]
    );
}

#[test]
fn rejects_invalid_adapter_webhook_and_workspace_fields() {
    assert!(parse_project_config("[[adapters]]\ncommand = [\"x\"]\n").is_err());
    assert!(parse_project_config("[[adapters]]\nid = \"a\"\ncommand = []\n").is_err());
    assert!(parse_project_config("[webhooks]\nroute_prefix = \"hooks\"\n").is_err());
    assert!(parse_project_config("[workspace]\nlanding = \"magic\"\n").is_err());
}
