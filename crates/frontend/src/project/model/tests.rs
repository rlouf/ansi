use std::env;
use std::path::Path;

use super::{
    ModelApi, ProfileSource, parse_profiles, resolve_profile_selection, select_profile,
    selection_from_profile,
};

#[test]
fn parses_the_python_model_profile_shape() {
    let profiles = parse_profiles(
        "[[models]]\nname = \"local\"\nmodel = \"qwen\"\nurl = \"http://127.0.0.1/v1/chat/completions\"\ndefault = true\n",
    )
    .expect("profiles");
    let selection = selection_from_profile(profiles.first().expect("profile")).expect("selection");
    assert_eq!(selection.name, "qwen");
    assert_eq!(selection.api, ModelApi::ChatCompletions);
    assert_eq!(selection.bearer_token, None);
    assert!(selection.headers.is_empty());
}

#[test]
fn selects_the_project_profile_before_the_local_profile() {
    let project = parse_profiles(
        "[[models]]\nname = \"fast\"\nmodel = \"project-model\"\nurl = \"http://project/v1/chat/completions\"\n",
    )
    .expect("project profiles");
    let local = parse_profiles(
        "[[models]]\nname = \"fast\"\nmodel = \"local-model\"\nurl = \"http://local/v1/chat/completions\"\n",
    )
    .expect("local profiles");
    let resolved = select_profile(
        Some("fast"),
        project,
        local,
        Path::new("/project/ansi.toml"),
        Path::new("/home/.ansi/models.toml"),
    )
    .expect("profile");
    assert_eq!(resolved.source, ProfileSource::Project);
    assert_eq!(resolved.profile.model.as_deref(), Some("project-model"));
}

#[test]
fn selects_the_local_profile_after_a_project_miss() {
    let local = parse_profiles(
        "[[models]]\nname = \"fast-local\"\nmodel = \"qwen\"\nurl = \"http://127.0.0.1/v1/chat/completions\"\n",
    )
    .expect("profiles");
    let resolved = select_profile(
        Some("fast-local"),
        Vec::new(),
        local,
        Path::new("/project/ansi.toml"),
        Path::new("/home/.ansi/models.toml"),
    )
    .expect("profile");
    assert_eq!(resolved.source, ProfileSource::Local);
}

#[test]
fn resolves_chat_completions_api_key_and_api_key_env_as_bearer_token() {
    let profiles = parse_profiles(concat!(
        "[[models]]\n",
        "name = \"openrouter\"\n",
        "model = \"openai/gpt-4.1\"\n",
        "url = \"https://openrouter.ai/api/v1/chat/completions\"\n",
        "api_key_env = \"OPENROUTER_API_KEY\"\n",
        "[models.headers]\n",
        "HTTP-Referer = \"https://ansi.local\"\n",
        "\"X-Title\" = \"ansi\"\n",
    ))
    .expect("profiles");
    let profile = &profiles[0];

    // selection_from_profile (used by REPL header) succeeds without env var.
    let preview = selection_from_profile(profile).expect("preview selection");
    assert_eq!(preview.bearer_token, None);
    assert_eq!(
        preview.headers.get("HTTP-Referer").map(String::as_str),
        Some("https://ansi.local")
    );
    assert_eq!(
        preview.headers.get("X-Title").map(String::as_str),
        Some("ansi")
    );

    // Missing env var produces an error naming the env var.
    let missing_err =
        resolve_profile_selection(profile, "sess-1", |_| Err(env::VarError::NotPresent))
            .unwrap_err();
    assert!(missing_err.contains("OPENROUTER_API_KEY"));

    // Present env var populates bearer_token and never leaks in Debug output.
    let resolved = resolve_profile_selection(profile, "sess-1", |key| {
        if key == "OPENROUTER_API_KEY" {
            Ok("sk-or-secret-value".to_owned())
        } else {
            Err(env::VarError::NotPresent)
        }
    })
    .expect("resolved");
    assert_eq!(resolved.bearer_token.as_deref(), Some("sk-or-secret-value"));
    assert!(!format!("{resolved:?}").contains("sk-or-secret-value"));

    // Literal api_key also resolves to bearer_token.
    let literal_profiles =
        parse_profiles("[[models]]\nname = \"lit\"\nmodel = \"m\"\napi_key = \"sk-literal\"\n")
            .expect("literal profile");
    let literal = resolve_profile_selection(&literal_profiles[0], "sess-1", |_| {
        Err(env::VarError::NotPresent)
    })
    .expect("literal resolved");
    assert_eq!(literal.bearer_token.as_deref(), Some("sk-literal"));
}

#[test]
fn resolves_anthropic_messages_defaults_headers_and_x_api_key() {
    let profiles = parse_profiles(concat!(
        "[[models]]\n",
        "name = \"claude\"\n",
        "api = \"anthropic-messages\"\n",
        "model = \"claude-sonnet-4-5\"\n",
        "thinking = \"medium\"\n",
    ))
    .expect("profiles");
    let profile = &profiles[0];

    // Preview selection uses default Anthropic URL without needing ANTHROPIC_API_KEY.
    let preview = selection_from_profile(profile).expect("preview");
    assert_eq!(preview.url, "https://api.anthropic.com/v1/messages");
    assert_eq!(preview.api, ModelApi::AnthropicMessages);
    assert_eq!(preview.bearer_token, None);

    // Fallback to ANTHROPIC_API_KEY when neither api_key nor api_key_env is set.
    let missing_err =
        resolve_profile_selection(profile, "sess-1", |_| Err(env::VarError::NotPresent))
            .unwrap_err();
    assert!(missing_err.contains("ANTHROPIC_API_KEY"));

    let resolved = resolve_profile_selection(profile, "sess-1", |key| {
        if key == "ANTHROPIC_API_KEY" {
            Ok("sk-ant-fallback".to_owned())
        } else {
            Err(env::VarError::NotPresent)
        }
    })
    .expect("resolved");
    assert_eq!(resolved.bearer_token, None);
    assert_eq!(
        resolved.headers.get("x-api-key").map(String::as_str),
        Some("sk-ant-fallback")
    );
    assert_eq!(
        resolved
            .headers
            .get("anthropic-version")
            .map(String::as_str),
        Some("2023-06-01")
    );
    assert!(!format!("{resolved:?}").contains("sk-ant-fallback"));

    // Custom anthropic-version override and explicit api_key_env.
    let custom = parse_profiles(concat!(
        "[[models]]\n",
        "name = \"claude-custom\"\n",
        "api = \"anthropic-messages\"\n",
        "model = \"claude-opus-4-1\"\n",
        "api_key_env = \"MY_CLAUDE_KEY\"\n",
        "[models.headers]\n",
        "anthropic-version = \"2024-01-01\"\n",
        "anthropic-beta = \"interleaved-thinking-2025-05-14\"\n",
    ))
    .expect("custom");
    let resolved_custom = resolve_profile_selection(&custom[0], "sess-1", |key| {
        if key == "MY_CLAUDE_KEY" {
            Ok("sk-ant-custom".to_owned())
        } else {
            Err(env::VarError::NotPresent)
        }
    })
    .expect("resolved custom");
    assert_eq!(resolved_custom.bearer_token, None);
    assert_eq!(
        resolved_custom.headers.get("x-api-key").map(String::as_str),
        Some("sk-ant-custom")
    );
    assert_eq!(
        resolved_custom
            .headers
            .get("anthropic-version")
            .map(String::as_str),
        Some("2024-01-01")
    );
    assert_eq!(
        resolved_custom
            .headers
            .get("anthropic-beta")
            .map(String::as_str),
        Some("interleaved-thinking-2025-05-14")
    );
}

#[test]
fn rejects_mutual_exclusion_of_api_key_and_api_key_env() {
    let err = parse_profiles(concat!(
        "[[models]]\n",
        "name = \"conflict\"\n",
        "model = \"gpt-4o\"\n",
        "api_key = \"sk-literal\"\n",
        "api_key_env = \"OPENAI_API_KEY\"\n",
    ))
    .unwrap_err();
    assert!(err.contains("api_key"));
    assert!(err.contains("api_key_env"));
    assert!(!err.contains("sk-literal"));
}

#[test]
fn strictly_rejects_unknown_keys_in_models_section() {
    let err = parse_profiles(concat!(
        "[[models]]\n",
        "name = \"typo\"\n",
        "model = \"qwen\"\n",
        "apikey_env = \"OPENAI_API_KEY\"\n",
    ))
    .unwrap_err();
    assert!(err.contains("line 4"), "got: {err}");
    assert!(err.contains("apikey_env"), "got: {err}");
}

#[test]
fn isolates_non_model_sections_from_previous_model_profile() {
    let profiles = parse_profiles(concat!(
        "[project]\n",
        "unknown_top_level = \"ignored\"\n",
        "\n",
        "[[models]]\n",
        "name = \"first\"\n",
        "model = \"claude-sonnet-4-5\"\n",
        "api = \"anthropic-messages\"\n",
        "[models.headers]\n",
        "x-custom = \"one\"\n",
        "\n",
        "[plugins]\n",
        "name = \"not-a-model\"\n",
        "arbitrary_key = \"should-not-fail-or-overwrite\"\n",
        "\n",
        "[[agents]]\n",
        "model = \"not-overwriting-first\"\n",
        "\n",
        "[[models]]\n",
        "name = \"second\"\n",
        "model = \"qwen\"\n",
    ))
    .expect("profiles");
    assert_eq!(profiles.len(), 2);
    assert_eq!(profiles[0].name.as_deref(), Some("first"));
    assert_eq!(profiles[0].model.as_deref(), Some("claude-sonnet-4-5"));
    assert_eq!(
        profiles[0].headers.get("x-custom").map(String::as_str),
        Some("one")
    );
    assert_eq!(profiles[1].name.as_deref(), Some("second"));
    assert_eq!(profiles[1].model.as_deref(), Some("qwen"));
    assert!(profiles[1].headers.is_empty());
}

#[test]
fn rejects_orphan_models_headers_section() {
    let err = parse_profiles(concat!(
        "[other]\n",
        "key = \"val\"\n",
        "[models.headers]\n",
        "x-test = \"1\"\n",
    ))
    .unwrap_err();
    assert!(err.contains("line 3"), "got: {err}");
    assert!(err.contains("[models.headers]"), "got: {err}");
}

#[test]
fn parses_escaped_quotes_and_hashes_before_trailing_comments() {
    let profiles = parse_profiles(concat!(
        "[[models]]\n",
        "name = \"quoted\"\n",
        "model = \"m\"\n",
        "[models.headers]\n",
        "x-note = \"say \\\"hi #1\\\"\" # trailing comment\n",
        "x-slash = \"trailing backslash \\\\\" # real comment\n",
    ))
    .expect("profiles");
    assert_eq!(
        profiles[0].headers.get("x-note").map(String::as_str),
        Some("say \"hi #1\"")
    );
    assert_eq!(
        profiles[0].headers.get("x-slash").map(String::as_str),
        Some("trailing backslash \\")
    );
}

#[test]
fn missing_model_message_explains_paths_env_vars_and_toml_snippet() {
    let project = std::path::PathBuf::from("/tmp/repo/ansi.toml");
    let local = std::path::PathBuf::from("/tmp/home/.ansi/models.toml");
    let message = super::missing_model_message(&project, &local);
    assert!(message.contains("ANTHROPIC_API_KEY"), "{message}");
    assert!(message.contains("OPENAI_API_KEY"), "{message}");
    assert!(message.contains("OPENROUTER_API_KEY"), "{message}");
    assert!(message.contains("Codex"), "{message}");
    assert!(message.contains("[[models]]"), "{message}");
    assert!(message.contains("/tmp/repo/ansi.toml"), "{message}");
    assert!(message.contains("/tmp/home/.ansi/models.toml"), "{message}");
}

#[test]
fn list_profiles_returns_project_profiles_in_order() {
    let project = tempfile::tempdir().expect("tempdir");
    std::fs::write(
        project.path().join("ansi.toml"),
        concat!(
            "[[models]]\n",
            "name = \"primary\"\n",
            "model = \"claude-sonnet-4-5\"\n",
            "api = \"anthropic-messages\"\n",
            "default = true\n",
            "\n",
            "[[models]]\n",
            "name = \"fast\"\n",
            "model = \"gpt-4.1-mini\"\n",
            "api = \"chat-completions\"\n",
        ),
    )
    .expect("write ansi.toml");

    let profiles = super::list_profiles(project.path()).expect("list_profiles");
    let project_profiles: Vec<_> = profiles
        .iter()
        .filter(|entry| entry.source == "ansi.toml")
        .collect();
    assert_eq!(project_profiles.len(), 2);
    assert_eq!(project_profiles[0].name, "primary");
    assert_eq!(project_profiles[0].model, "claude-sonnet-4-5");
    assert!(project_profiles[0].default);
    assert_eq!(project_profiles[1].name, "fast");
    assert_eq!(project_profiles[1].model, "gpt-4.1-mini");
    assert!(!project_profiles[1].default);
}

#[test]
fn inspect_auth_status_reports_readiness_for_all_apis() {
    let mut anthropic = super::ModelProfile {
        name: Some("claude".to_owned()),
        model: Some("claude-sonnet-4-6".to_owned()),
        api: Some("anthropic-messages".to_owned()),
        ..super::ModelProfile::default()
    };
    let missing =
        super::inspect_auth_status(&anthropic, ModelApi::AnthropicMessages, |_| false, || false);
    assert!(!missing.ready);
    assert_eq!(missing.detail, "env ANTHROPIC_API_KEY");

    let ready = super::inspect_auth_status(
        &anthropic,
        ModelApi::AnthropicMessages,
        |var| var == "ANTHROPIC_API_KEY",
        || false,
    );
    assert!(ready.ready);
    assert_eq!(ready.detail, "env ANTHROPIC_API_KEY");

    anthropic.api_key_env = Some("CUSTOM_ANTHROPIC_KEY".to_owned());
    let custom = super::inspect_auth_status(
        &anthropic,
        ModelApi::AnthropicMessages,
        |var| var == "CUSTOM_ANTHROPIC_KEY",
        || false,
    );
    assert!(custom.ready);
    assert_eq!(custom.detail, "env CUSTOM_ANTHROPIC_KEY");

    let codex = super::ModelProfile {
        name: Some("codex".to_owned()),
        model: Some("gpt-5.3-codex".to_owned()),
        api: Some("codex-responses".to_owned()),
        ..super::ModelProfile::default()
    };
    let codex_missing =
        super::inspect_auth_status(&codex, ModelApi::CodexResponses, |_| false, || false);
    assert!(!codex_missing.ready);
    assert!(codex_missing.detail.contains("codex login"));
    let codex_ready =
        super::inspect_auth_status(&codex, ModelApi::CodexResponses, |_| false, || true);
    assert!(codex_ready.ready);
    assert_eq!(codex_ready.detail, super::codex_auth::store_label());

    let local_chat = super::ModelProfile {
        name: Some("local".to_owned()),
        model: Some("qwen".to_owned()),
        api: Some("chat-completions".to_owned()),
        ..super::ModelProfile::default()
    };
    let local_ready =
        super::inspect_auth_status(&local_chat, ModelApi::ChatCompletions, |_| false, || false);
    assert!(local_ready.ready);
    assert_eq!(local_ready.detail, "none");

    let mut authed_chat = local_chat;
    authed_chat.api_key_env = Some("OPENAI_API_KEY".to_owned());
    let chat_missing =
        super::inspect_auth_status(&authed_chat, ModelApi::ChatCompletions, |_| false, || false);
    assert!(!chat_missing.ready);
    assert_eq!(chat_missing.detail, "env OPENAI_API_KEY");
}

#[test]
fn provider_registry_lists_codex_first_includes_gemini_and_resolves_by_id() {
    let ids: Vec<&str> = super::providers::all()
        .into_iter()
        .map(|provider| provider.id())
        .collect();
    assert_eq!(
        ids,
        vec![
            "codex",
            "anthropic",
            "openai",
            "gemini",
            "openai-compatible"
        ]
    );
    for id in ids {
        let resolved = super::providers::by_id(id).expect("provider must resolve by id");
        assert_eq!(resolved.id(), id);
    }
    assert!(super::providers::by_id("GEMINI").is_some());
    assert!(super::providers::by_id("nonexistent").is_none());
}

#[test]
fn model_list_parsing_sorts_newest_first_for_timestamps_and_strips_prefix() {
    let by_epoch = serde_json::json!({
        "data": [
            {"id": "older-model", "created": 1700000000},
            {"id": "newest-model", "created": 1760000000, "name": "Newest Model"},
            {"id": "middle-model", "created": 1730000000}
        ]
    });
    let parsed = super::providers::parse_openai_model_list(&by_epoch, |_| true, false);
    let ids: Vec<&str> = parsed.iter().map(|m| m.id.as_str()).collect();
    assert_eq!(ids, vec!["newest-model", "middle-model", "older-model"]);
    assert_eq!(parsed[0].display_name.as_deref(), Some("Newest Model"));

    let by_iso = serde_json::json!({
        "data": [
            {"id": "claude-old", "created_at": "2024-10-22T00:00:00Z"},
            {"id": "claude-new", "created_at": "2026-09-21T00:00:00Z", "display_name": "Claude New"}
        ]
    });
    let iso_parsed = super::providers::parse_openai_model_list(&by_iso, |_| true, false);
    assert_eq!(iso_parsed[0].id, "claude-new");
    assert_eq!(iso_parsed[1].id, "claude-old");

    let prefixed = serde_json::json!({
        "data": [
            {"id": "models/gemini-2.5-pro"},
            {"id": "models/text-embedding-004"}
        ]
    });
    let stripped =
        super::providers::parse_openai_model_list(&prefixed, |id| id.starts_with("gemini-"), true);
    assert_eq!(stripped.len(), 1);
    assert_eq!(stripped[0].id, "gemini-2.5-pro");
}

#[test]
fn wizard_checks_destinations_without_echoing_bad_urls() {
    use super::providers::setup_endpoint;
    for (base, full) in [
        (
            "https://api.example.com",
            "https://api.example.com/v1/chat/completions",
        ),
        (
            "https://example.com/custom/v1/",
            "https://example.com/custom/v1/chat/completions",
        ),
        ("http://[::1]:8000", "http://[::1]:8000/v1/chat/completions"),
        (
            "http://localhost:8000/v1",
            "http://localhost:8000/v1/chat/completions",
        ),
    ] {
        assert_eq!(setup_endpoint(base).unwrap(), full);
        assert_eq!(setup_endpoint(full).unwrap(), full);
    }
    for bad in [
        "http://remote.example/v1",
        "https://user:secret@example.com",
        "https://example.com?token=secret",
        "https://example.com/#secret",
        "https://example.com:0",
        "http://localhost.example.com",
        "not a URL",
    ] {
        assert!(!setup_endpoint(bad).unwrap_err().contains("secret"));
    }
}

#[test]
fn openai_compatible_url_normalization_and_models_url_derivation() {
    let provider = super::providers::by_id("openai-compatible").expect("openai-compatible");
    assert_eq!(
        provider
            .normalize_url("https://openrouter.ai/api/v1")
            .unwrap(),
        "https://openrouter.ai/api/v1/chat/completions"
    );
    assert_eq!(
        provider.normalize_url("http://127.0.0.1:11434").unwrap(),
        "http://127.0.0.1:11434/v1/chat/completions"
    );
    assert_eq!(
        provider
            .normalize_url("https://api.example.com/v1/chat/completions/")
            .unwrap(),
        "https://api.example.com/v1/chat/completions"
    );
    assert!(provider.normalize_url("ftp://example.com").is_err());
    assert_eq!(
        provider.default_profile_name(Some("https://openrouter.ai/api/v1/chat/completions")),
        "openrouter"
    );
    assert_eq!(
        provider.default_profile_name(Some("http://127.0.0.1:11434/v1/chat/completions")),
        "ollama"
    );
    assert_eq!(
        provider.default_env_for_url(Some("https://openrouter.ai/api/v1/chat/completions")),
        Some("OPENROUTER_API_KEY")
    );
    assert_eq!(
        provider.default_env_for_url(Some("http://127.0.0.1:11434/v1/chat/completions")),
        None
    );
}

#[test]
fn config_store_upserts_profiles_atomically_and_preserves_single_default() {
    let dir = tempfile::tempdir().expect("tempdir");
    let path = dir.path().join("models.toml");

    let first = super::providers::ProfileDraft {
        name: "claude".to_owned(),
        model: "claude-sonnet-4-6".to_owned(),
        api: ModelApi::AnthropicMessages,
        url: None,
        api_key: None,
        api_key_env: Some("ANTHROPIC_API_KEY".to_owned()),
        default: true,
    };
    super::save_profile(&path, &first).expect("save first");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        let mode = std::fs::metadata(&path).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600);
    }

    let second = super::providers::ProfileDraft {
        name: "gemini".to_owned(),
        model: "gemini-2.5-pro".to_owned(),
        api: ModelApi::ChatCompletions,
        url: Some(super::DEFAULT_GEMINI_URL.to_owned()),
        api_key: Some("secret-test-key".to_owned()),
        api_key_env: None,
        default: true,
    };
    super::save_profile(&path, &second).expect("save second");

    let parsed = super::configured_profiles(&path).expect("re-parse");
    assert_eq!(parsed.len(), 2);
    assert_eq!(parsed[0].name.as_deref(), Some("claude"));
    assert!(!parsed[0].default);
    assert_eq!(parsed[1].name.as_deref(), Some("gemini"));
    assert!(parsed[1].default);

    // Updating an existing profile replaces it in place.
    let updated_first = super::providers::ProfileDraft {
        model: "claude-opus-4-6".to_owned(),
        default: false,
        ..first
    };
    super::save_profile(&path, &updated_first).expect("update first");
    let parsed_again = super::configured_profiles(&path).expect("re-parse updated");
    assert_eq!(parsed_again.len(), 2);
    assert_eq!(parsed_again[0].model.as_deref(), Some("claude-opus-4-6"));
    assert!(!parsed_again[0].default);
    assert!(parsed_again[1].default);
}
