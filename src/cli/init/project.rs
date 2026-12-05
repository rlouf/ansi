//! Workspace initialization (`ansi init --project`) writing a commit-safe
//! `./ansi.toml` with optional `[vm]` preset detection.

use std::fmt::Write as _;
use std::fs;
use std::io::{self, Write as _};
use std::path::Path;

use crate::cli::{CliError, io_error, session_backend_error, usage_error};
use crate::ui::terminal::{
    PromptOutcome, SelectItem, is_interactive_tty, prompt_text, select_option,
};
use ansi_frontend::ProjectConfig;

const PROJECT_CONFIG_FILE: &str = "ansi.toml";

/// Detected workspace toolchain used to suggest a `[vm]` OCI preset.
#[derive(Clone, Debug, Eq, PartialEq)]
pub(super) struct DetectedStack {
    pub(super) label: &'static str,
    pub(super) marker: &'static str,
    pub(super) image: &'static str,
}

#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub(super) struct ProjectDraft {
    pub(super) vm_image: Option<String>,
    pub(super) vm_runners: Vec<String>,
}

pub(super) fn detect_workspace_stacks(workspace: &Path) -> Vec<DetectedStack> {
    const CANDIDATES: &[(&str, &str, &str)] = &[
        ("Rust", "Cargo.toml", "rust:1-slim"),
        ("Python", "pyproject.toml", "python:3.12-slim"),
        ("Python", "requirements.txt", "python:3.12-slim"),
        ("Node.js", "package.json", "node:22-slim"),
        ("Go", "go.mod", "golang:1-bookworm"),
    ];
    let mut found = Vec::new();
    let mut seen_labels = std::collections::BTreeSet::new();
    for &(label, marker, image) in CANDIDATES {
        if workspace.join(marker).exists() && seen_labels.insert(label) {
            found.push(DetectedStack {
                label,
                marker,
                image,
            });
        }
    }
    found
}

pub(super) fn run_project_init(workspace: &Path, force: bool, yes: bool) -> Result<u8, CliError> {
    let target = workspace.join(PROJECT_CONFIG_FILE);
    if target.exists() && !force {
        return Err(usage_error(format!(
            "{} already exists; pass --force to overwrite",
            target.display()
        )));
    }

    let stacks = detect_workspace_stacks(workspace);
    let draft = if yes || !is_interactive_tty() {
        ProjectDraft::default()
    } else {
        match prompt_project_draft(&stacks)? {
            PromptOutcome::Value(draft) => draft,
            PromptOutcome::Cancelled => return Ok(130),
        }
    };

    let content = render_project_toml(&draft, &stacks);
    validate_generated_project_toml(&content)?;
    fs::write(&target, content).map_err(io_error)?;

    let mut stdout = io::stdout().lock();
    writeln!(stdout, "Created {}", target.display())?;
    if draft.vm_image.is_some() || !draft.vm_runners.is_empty() {
        writeln!(stdout, "Next: run `ansi doctor` to verify the workspace.")?;
    } else {
        writeln!(
            stdout,
            "Next: uncomment sections in ansi.toml as needed, or run `ansi doctor`."
        )?;
    }
    Ok(0)
}

fn prompt_project_draft(stacks: &[DetectedStack]) -> io::Result<PromptOutcome<ProjectDraft>> {
    let mut stderr = io::stderr().lock();
    writeln!(
        stderr,
        "ansi · initialize workspace ({PROJECT_CONFIG_FILE})"
    )?;
    if !stacks.is_empty() {
        let summary: Vec<String> = stacks
            .iter()
            .map(|stack| format!("{} ({})", stack.label, stack.marker))
            .collect();
        writeln!(stderr, "Detected: {}", summary.join(", "))?;
    }
    writeln!(stderr)?;
    drop(stderr);

    let mut image_choices = vec![SelectItem::new(
        "Default Debian dev image",
        Some("debian:trixie-slim with git, python3, ripgrep, build-essential".to_owned()),
    )];
    for stack in stacks {
        image_choices.push(SelectItem::new(
            stack.image,
            Some(format!("{} ({})", stack.label, stack.marker)),
        ));
    }
    image_choices.push(SelectItem::new(
        "Custom OCI image...",
        Some("e.g. ghcr.io/org/dev:latest".to_owned()),
    ));

    let vm_image = match select_option("VM environment", &image_choices, 0)? {
        PromptOutcome::Cancelled => return Ok(PromptOutcome::Cancelled),
        PromptOutcome::Value(0) => None,
        PromptOutcome::Value(idx) if idx <= stacks.len() => Some(stacks[idx - 1].image.to_owned()),
        PromptOutcome::Value(_) => match prompt_text("OCI image reference", None)? {
            PromptOutcome::Cancelled => return Ok(PromptOutcome::Cancelled),
            PromptOutcome::Value(custom) if custom.trim().is_empty() => None,
            PromptOutcome::Value(custom) => Some(custom),
        },
    };

    let runner_choices = vec![
        SelectItem::new("None (native ANSI agent only)", None),
        SelectItem::new("claude", Some("Bake Claude Code into the VM".to_owned())),
        SelectItem::new("codex", Some("Bake Codex CLI into the VM".to_owned())),
        SelectItem::new(
            "claude + codex",
            Some("Bake both external runners into the VM".to_owned()),
        ),
    ];
    let vm_runners = match select_option("External runners in VM", &runner_choices, 0)? {
        PromptOutcome::Cancelled => return Ok(PromptOutcome::Cancelled),
        PromptOutcome::Value(0) => Vec::new(),
        PromptOutcome::Value(1) => vec!["claude".to_owned()],
        PromptOutcome::Value(2) => vec!["codex".to_owned()],
        PromptOutcome::Value(_) => vec!["claude".to_owned(), "codex".to_owned()],
    };

    Ok(PromptOutcome::Value(ProjectDraft {
        vm_image,
        vm_runners,
    }))
}

pub(super) fn render_project_toml(draft: &ProjectDraft, stacks: &[DetectedStack]) -> String {
    let mut out = String::new();
    out.push_str("# ANSI workspace configuration (safe to commit — keep API keys in ~/.ansi/models.toml or env vars).\n\n");

    if draft.vm_image.is_some() || !draft.vm_runners.is_empty() {
        out.push_str("[vm]\n");
        if let Some(image) = &draft.vm_image {
            let _ = writeln!(
                out,
                "image = {}",
                serde_json::to_string(image).expect("string JSON serialization cannot fail")
            );
        }
        if !draft.vm_runners.is_empty() {
            let runners: Vec<String> = draft
                .vm_runners
                .iter()
                .map(|r| serde_json::to_string(r).expect("string JSON serialization cannot fail"))
                .collect();
            let _ = writeln!(out, "runners = [{}]", runners.join(", "));
        }
        out.push_str("# packages = [\"ripgrep\", \"jq\"]\n");
        out.push_str("# cpus = 4\n");
        out.push_str("# memory_mib = 4096\n\n");
    } else {
        out.push_str("# [vm]\n");
        if let Some(first) = stacks.first() {
            let _ = writeln!(
                out,
                "# image = {:?}  # detected {}",
                first.image, first.marker
            );
        } else {
            out.push_str("# image = \"debian:trixie-slim\"\n");
        }
        out.push_str("# packages = [\"ripgrep\", \"jq\"]\n");
        out.push_str("# runners = [\"claude\", \"codex\"]\n");
        out.push_str("# cpus = 4\n");
        out.push_str("# memory_mib = 4096\n\n");
    }

    out.push_str("# [http]\n");
    out.push_str("# bind = \"127.0.0.1:8787\"\n");
    out.push_str("# token_env = \"ANSI_HTTP_TOKEN\"\n\n");

    out.push_str(
        "# Optional project-scoped model profiles (user defaults live in ~/.ansi/models.toml):\n",
    );
    out.push_str("# [[models]]\n");
    out.push_str("# name = \"project-default\"\n");
    out.push_str("# api = \"anthropic-messages\"\n");
    out.push_str("# model = \"claude-sonnet-4-6\"\n");
    out.push_str("# api_key_env = \"ANTHROPIC_API_KEY\"\n");
    out.push_str("# default = true\n");
    out
}

fn validate_generated_project_toml(content: &str) -> Result<(), CliError> {
    let dir = tempfile::tempdir().map_err(io_error)?;
    fs::write(dir.path().join(PROJECT_CONFIG_FILE), content).map_err(io_error)?;
    ProjectConfig::load(dir.path()).map_err(session_backend_error)?;
    ansi_frontend::model::list_profiles(dir.path()).map_err(session_backend_error)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::{
        ProjectDraft, detect_workspace_stacks, render_project_toml, validate_generated_project_toml,
    };

    #[test]
    fn generated_project_toml_validates_for_default_and_custom_vm_presets() {
        let temp = tempfile::tempdir().unwrap();
        std::fs::write(
            temp.path().join("Cargo.toml"),
            "[package]\nname = \"demo\"\n",
        )
        .unwrap();
        let stacks = detect_workspace_stacks(temp.path());
        assert_eq!(stacks.len(), 1);
        assert_eq!(stacks[0].image, "rust:1-slim");

        let default_toml = render_project_toml(&ProjectDraft::default(), &stacks);
        validate_generated_project_toml(&default_toml).expect("default ansi.toml must validate");
        assert!(default_toml.contains("rust:1-slim"), "{default_toml}");
        assert!(!default_toml.contains("api_key ="), "{default_toml}");

        let custom_toml = render_project_toml(
            &ProjectDraft {
                vm_image: Some("rust:1-slim".to_owned()),
                vm_runners: vec!["claude".to_owned(), "codex".to_owned()],
            },
            &stacks,
        );
        validate_generated_project_toml(&custom_toml).expect("custom ansi.toml must validate");
        assert!(
            custom_toml.contains("[vm]\nimage = \"rust:1-slim\""),
            "{custom_toml}"
        );
        assert!(
            custom_toml.contains("runners = [\"claude\", \"codex\"]"),
            "{custom_toml}"
        );
    }
}
