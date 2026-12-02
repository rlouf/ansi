use super::*;

#[test]
fn parses_http_config_alongside_models() {
    let toml = r#"
[[models]]
name = "default"
model = "gpt-5.6-sol"
default = true

[models.headers]
X-Custom = "ok"

[http]
bind = "127.0.0.1:8787"
token_env = "ANSI_HTTP_TOKEN"
max_body_bytes = 524_288
request_timeout_ms = 5_000
"#;
    let config = parse_project_config(toml).unwrap();
    let http = config.http.unwrap();
    assert_eq!(http.bind, "127.0.0.1:8787");
    assert_eq!(http.token_env.as_deref(), Some("ANSI_HTTP_TOKEN"));
    assert_eq!(http.max_body_bytes, 524_288);
    assert_eq!(http.request_timeout_ms, 5_000);
}

#[test]
fn rejects_invalid_http_fields() {
    assert!(parse_project_config("[http]\ntoken_env = \"T\"\n").is_err());
    assert!(parse_project_config("[http]\nbind = \"\"\n").is_err());
    assert!(
        parse_project_config("[http]\nbind = \"127.0.0.1:8787\"\nmax_body_bytes = 0\n").is_err()
    );
    assert!(parse_project_config("[http]\nbind = \"127.0.0.1:8787\"\nunknown = true\n").is_err());
}
