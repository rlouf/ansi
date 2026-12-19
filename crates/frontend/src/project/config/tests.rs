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

#[test]
fn sandbox_protects_the_definition_unless_told_otherwise() {
    let defaults = parse_project_config("[[models]]\nname = \"default\"\n").unwrap();
    assert_eq!(
        defaults.sandbox.read_only,
        ["agents/", "skills/", "events/", "plugins/", "ansi.toml"]
    );

    let narrowed =
        parse_project_config("[sandbox]\nread_only = [\"agents\", \"ansi.toml\"]\n").unwrap();
    assert_eq!(narrowed.sandbox.read_only, ["agents/", "ansi.toml"]);

    let open = parse_project_config("[sandbox]\nread_only = []\n").unwrap();
    assert!(open.sandbox.read_only.is_empty());

    let marked =
        parse_project_config("[sandbox]\nread_only = [\"data/\", \"notes.md\"]\n").unwrap();
    assert_eq!(marked.sandbox.read_only, ["data/", "notes.md"]);
    assert!(parse_project_config("[sandbox]\nread_only = [\"data//\"]\n").is_err());
    assert!(parse_project_config("[sandbox]\nread_only = [\"/\"]\n").is_err());
}

#[test]
fn sandbox_rejects_paths_outside_the_workspace_and_unknown_keys() {
    for entry in ["\"../x\"", "\"/etc\"", "\"a//b\"", "\"./a\"", "\"\""] {
        let source = format!("[sandbox]\nread_only = [{entry}]\n");
        assert!(parse_project_config(&source).is_err(), "{entry}");
    }
    assert!(parse_project_config("[sandbox]\nwritable = []\n").is_err());
    assert!(parse_project_config("[sandbox]\nread_only = []\nread_only = []\n").is_err());
}

#[test]
fn the_trial_period_of_a_new_release_is_read_from_the_runtime_section() {
    use std::time::Duration;
    assert_eq!(parse_project_config("").unwrap().trial_period, None);
    assert_eq!(
        parse_project_config("[runtime]\ntrial_seconds = 90\n")
            .unwrap()
            .trial_period,
        Some(Duration::from_secs(90))
    );
    // Zero makes a new release permanent at once.
    assert_eq!(
        parse_project_config("[runtime]\ntrial_seconds = 0\n")
            .unwrap()
            .trial_period,
        Some(Duration::ZERO)
    );
    for invalid in [
        "[runtime]\ntrial_seconds = 86401\n",
        "[runtime]\ntrial_seconds = \"10m\"\n",
        "[runtime]\ntrial_seconds = 1\ntrial_seconds = 2\n",
        "[runtime]\ntrial = 1\n",
    ] {
        assert!(parse_project_config(invalid).is_err(), "{invalid}");
    }
}
