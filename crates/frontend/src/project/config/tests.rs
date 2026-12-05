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

#[test]
fn parses_vm_config_alongside_models_and_validates_bounds() {
    let toml = r#"
[[models]]
name = "default"
model = "claude-sonnet-4-5"
default = true

[vm]
image = "rust:1.86-slim"
packages = ["git", "ripgrep", "pkg-config"]
setup = "cargo install --locked cargo-nextest"
cpus = 6
memory_mib = 8192
"#;
    let config = parse_project_config(toml).unwrap();
    let vm = config.vm.unwrap();
    assert_eq!(vm.image.as_deref(), Some("rust:1.86-slim"));
    assert_eq!(vm.packages, ["git", "ripgrep", "pkg-config"]);
    assert_eq!(
        vm.setup.as_deref(),
        Some("cargo install --locked cargo-nextest")
    );
    assert!(vm.uses_oci());
    assert_eq!(vm.cpus, Some(6));
    assert_eq!(vm.memory_mib, Some(8192));

    assert!(parse_project_config("[vm]\nimage = \"\"\n").is_err());
    assert!(parse_project_config("[vm]\npackages = [\"bad pkg\"]\n").is_err());
    assert!(parse_project_config("[vm]\npackages = [\"--flag\"]\n").is_err());
    assert!(parse_project_config("[vm]\nsetup = \"\"\n").is_err());
    assert!(parse_project_config("[vm]\ncpus = 0\n").is_err());
    assert!(parse_project_config("[vm]\ncpus = 65\n").is_err());
    assert!(parse_project_config("[vm]\nmemory_mib = 128\n").is_err());
    assert!(parse_project_config("[vm]\nunknown = \"x\"\n").is_err());
}

#[test]
fn parses_and_validates_vm_runners_preset() {
    let config =
        parse_project_config("[vm]\nrunners = [\"claude\", \"codex\", \"claude\"]\n").unwrap();
    let vm = config.vm.unwrap();
    assert_eq!(vm.runners, ["claude", "codex"]);
    assert!(vm.uses_oci());

    assert!(parse_project_config("[vm]\nrunners = [\"unknown\"]\n").is_err());
    assert!(parse_project_config("[vm]\nrunners = \"claude\"\n").is_err());
}

#[test]
fn parses_ninep_and_http_independently() {
    let config =
        parse_project_config("[ninep]\nbind = \"[::1]:5640\"\n[http]\nbind = \"127.0.0.1:8787\"\n")
            .unwrap();
    assert_eq!(config.ninep_bind, Some("[::1]:5640".parse().unwrap()));
    assert_eq!(config.http.unwrap().bind, "127.0.0.1:8787");
    assert_eq!(parse_project_config("").unwrap().ninep_bind, None);
    assert!(parse_project_config("[ninep]\n").is_err());
    assert!(parse_project_config("[ninep]\nbind = \"invalid\"\n").is_err());
    assert!(parse_project_config("[ninep]\nunknown = true\n").is_err());
}
