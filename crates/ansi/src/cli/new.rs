//! Fast, validated scaffolding for authored workspace artifacts:
//! `ansi new agent <SLUG>` and `ansi new skill <NAME>`.
//!
//! Every generated file is validated through `ansi_manifest` before writing.
//! In an interactive terminal with `$VISUAL` or `$EDITOR` set (or when `-e` /
//! `--edit` is passed), the newly created file opens directly in the user's
//! editor and is re-validated on close.

use std::collections::BTreeMap;
use std::fmt::Write as _;
use std::fs;
use std::io::{self, IsTerminal as _, Write as _};
use std::path::{Path, PathBuf};
use std::process::Command;

use crate::cli::args::SharedArgs;
use crate::cli::{CliError, io_error, session_backend_error, usage_error};

const RESERVED_SKILL_NAME: &str = "help";

pub(super) use ansi_cli::cli::new::*;
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum EditMode {
    Auto,
    Force,
    Never,
}

impl EditMode {
    fn from_flags(edit: bool, no_edit: bool) -> Self {
        if edit {
            Self::Force
        } else if no_edit {
            Self::Never
        } else {
            Self::Auto
        }
    }
}

pub(super) fn run_new(args: NewArgs, shared: SharedArgs) -> Result<u8, CliError> {
    match args.command {
        NewCommand::Agent(agent_args) => run_new_agent(agent_args, shared),
        NewCommand::Skill(skill_args) => run_new_skill(skill_args, shared),
    }
}

fn run_new_agent(args: NewAgentArgs, shared: SharedArgs) -> Result<u8, CliError> {
    let edit_mode = EditMode::from_flags(args.edit, args.no_edit);
    let editor = resolve_editor(edit_mode)?;

    let plugins = parse_plugin_grants(&args.plugins)?;
    let content = render_agent_markdown(&args, &plugins);
    validate_agent_bytes(&args.slug, content.as_bytes())
        .map_err(|error| usage_error(format!("invalid agent declaration: {error}")))?;

    let agents_root = if args.global {
        home_ansi_dir()?.join("agents")
    } else {
        shared.workspace()?.join("agents")
    };
    let flat_path = agents_root.join(format!("{}.md", args.slug));
    let dir_root = agents_root.join(&args.slug);
    let dir_path = dir_root.join("AGENT.md");

    let target = if args.dir {
        if flat_path.exists() && !args.force {
            return Err(usage_error(format!(
                "flat agent {} already exists; remove it or omit --dir",
                flat_path.display()
            )));
        }
        if dir_path.exists() && !args.force {
            return Err(usage_error(format!(
                "{} already exists; pass --force to overwrite",
                dir_path.display()
            )));
        }
        fs::create_dir_all(dir_root.join("bin")).map_err(io_error)?;
        fs::create_dir_all(dir_root.join("hooks")).map_err(io_error)?;
        fs::create_dir_all(dir_root.join("skills")).map_err(io_error)?;
        dir_path
    } else {
        if dir_path.exists() && !args.force {
            return Err(usage_error(format!(
                "directory agent {} already exists; edit it or pass --dir --force",
                dir_path.display()
            )));
        }
        if flat_path.exists() && !args.force {
            return Err(usage_error(format!(
                "{} already exists; pass --force to overwrite",
                flat_path.display()
            )));
        }
        fs::create_dir_all(&agents_root).map_err(io_error)?;
        flat_path
    };

    fs::write(&target, content).map_err(io_error)?;

    if let Some(editor_cmd) = editor {
        launch_editor(&editor_cmd, &target)?;
        let edited = fs::read(&target).map_err(io_error)?;
        if let Err(error) = validate_agent_bytes(&args.slug, &edited) {
            let _ = writeln!(
                io::stderr().lock(),
                "warning: {} has a validation error: {error}",
                target.display()
            );
            return Ok(1);
        }
    }

    let mut stdout = io::stdout().lock();
    writeln!(stdout, "Created {}", target.display())?;
    if args.global && args.slug == "default" {
        writeln!(
            stdout,
            "Next: run `ansi` to use your custom default agent (pass --raw to bypass)."
        )?;
    } else if !args.schedule.is_empty() {
        writeln!(
            stdout,
            "Next: test with `ansi --agent {} 'Hello'` or run on schedule with `ansi runtime serve`.",
            args.slug
        )?;
    } else if let Some(first_event) = args.subscribes.first() {
        writeln!(
            stdout,
            "Next: trigger with `ansi events emit {first_event}` while `ansi runtime serve` is running."
        )?;
    } else {
        writeln!(stdout, "Next: run `ansi --agent {} 'Hello'`.", args.slug)?;
    }
    Ok(0)
}

fn run_new_skill(args: NewSkillArgs, shared: SharedArgs) -> Result<u8, CliError> {
    if args.name == RESERVED_SKILL_NAME {
        return Err(usage_error(format!(
            "skill name {RESERVED_SKILL_NAME:?} is reserved for /skills/{RESERVED_SKILL_NAME}"
        )));
    }
    let edit_mode = EditMode::from_flags(args.edit, args.no_edit);
    let editor = resolve_editor(edit_mode)?;

    let content = render_skill_markdown(&args);
    ansi_manifest::parse_skill(&args.name, content.as_bytes())
        .map_err(|error| usage_error(format!("invalid skill declaration: {error}")))?;

    let skills_root = if args.global {
        home_ansi_dir()?.join("skills")
    } else {
        shared.workspace()?.join("skills")
    };
    let skill_dir = skills_root.join(&args.name);
    let target = skill_dir.join("SKILL.md");
    if target.exists() && !args.force {
        return Err(usage_error(format!(
            "{} already exists; pass --force to overwrite",
            target.display()
        )));
    }
    fs::create_dir_all(&skill_dir).map_err(io_error)?;
    fs::write(&target, content).map_err(io_error)?;

    let mut created_bin = None;
    if args.bin {
        let bin_dir = skill_dir.join("bin");
        fs::create_dir_all(&bin_dir).map_err(io_error)?;
        let script_path = bin_dir.join(&args.name);
        if !script_path.exists() || args.force {
            fs::write(
                &script_path,
                format!(
                    "#!/usr/bin/env bash\nset -euo pipefail\n\n# Helper script for the {} skill.\n",
                    args.name
                ),
            )
            .map_err(io_error)?;
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt as _;
                fs::set_permissions(&script_path, fs::Permissions::from_mode(0o755))
                    .map_err(io_error)?;
            }
            created_bin = Some(script_path);
        }
    }

    if let Some(editor_cmd) = editor {
        launch_editor(&editor_cmd, &target)?;
        let edited = fs::read(&target).map_err(io_error)?;
        if let Err(error) = ansi_manifest::parse_skill(&args.name, &edited) {
            let _ = writeln!(
                io::stderr().lock(),
                "warning: {} has a validation error: {error}",
                target.display()
            );
            return Ok(1);
        }
    }

    let mut stdout = io::stdout().lock();
    writeln!(stdout, "Created {}", target.display())?;
    if let Some(bin_path) = created_bin {
        writeln!(stdout, "Created {}", bin_path.display())?;
    }
    writeln!(
        stdout,
        "Next: run `ansi doctor` to verify discovery; agents read it at /skills/{}/SKILL.md.",
        args.name
    )?;
    Ok(0)
}

fn validate_agent_bytes(slug: &str, bytes: &[u8]) -> Result<(), String> {
    let spec = ansi_manifest::parse_agent(slug, bytes).map_err(|error| error.to_string())?;
    ansi_manifest::validate_agent(&spec).map_err(|error| error.to_string())
}

fn home_ansi_dir() -> Result<PathBuf, CliError> {
    let Some(home) = std::env::var_os("HOME").filter(|value| !value.is_empty()) else {
        return Err(usage_error("HOME is not set; cannot resolve ~/.ansi"));
    };
    Ok(PathBuf::from(home).join(".ansi"))
}

fn parse_plugin_grants(raw: &[String]) -> Result<BTreeMap<String, Vec<String>>, CliError> {
    let mut grants: BTreeMap<String, Vec<String>> = BTreeMap::new();
    for spec in raw {
        let (name, perms_raw) = match spec.split_once(':') {
            Some((name, perms)) => (name.trim(), Some(perms.trim())),
            None => (spec.trim(), None),
        };
        if name.is_empty() {
            return Err(usage_error(format!(
                "invalid --plugin specification {spec:?}; expected NAME or NAME:read,write"
            )));
        }
        let mut perms = Vec::new();
        match perms_raw {
            None | Some("") => perms.push("read".to_owned()),
            Some(list) => {
                for item in list.split(',') {
                    let class = item.trim();
                    if class.is_empty() {
                        continue;
                    }
                    if class != "read" && class != "write" {
                        return Err(usage_error(format!(
                            "invalid plugin permission {class:?} in {spec:?}; expected read or write"
                        )));
                    }
                    if !perms.iter().any(|existing| existing == class) {
                        perms.push(class.to_owned());
                    }
                }
                if perms.is_empty() {
                    perms.push("read".to_owned());
                }
            }
        }
        grants.insert(name.to_owned(), perms);
    }
    Ok(grants)
}

fn render_agent_markdown(args: &NewAgentArgs, plugins: &BTreeMap<String, Vec<String>>) -> String {
    let mut out = String::new();
    out.push_str("---\n");
    let display_name = title_case_slug(&args.slug);
    let _ = writeln!(out, "name: {}", yaml_scalar(&display_name));
    let description = args
        .description
        .as_deref()
        .map(str::trim)
        .filter(|text| !text.is_empty())
        .map(str::to_owned)
        .unwrap_or_else(|| format!("Describe what {} does.", args.slug));
    let _ = writeln!(out, "description: {}", yaml_scalar(&description));
    if let Some(parent) = &args.extends {
        let _ = writeln!(out, "extends: {}", yaml_scalar(parent));
    }
    if let Some(model) = &args.model {
        let _ = writeln!(out, "model: {}", yaml_scalar(model));
    }
    if let Some(runner) = args.runner
        && runner != AgentRunnerChoice::Native
    {
        let _ = writeln!(out, "runner: {}", runner.as_str());
    }
    if !args.schedule.is_empty() {
        out.push_str("schedules:\n");
        for cron in &args.schedule {
            let _ = writeln!(out, "  - cron: {}", yaml_scalar(cron));
        }
    }
    if !args.subscribes.is_empty() {
        out.push_str("subscribes:\n");
        for event in &args.subscribes {
            let _ = writeln!(out, "  - {}", yaml_scalar(event));
        }
    }
    if !args.publishes.is_empty() {
        out.push_str("publishes:\n");
        for event in &args.publishes {
            let _ = writeln!(out, "  - {}", yaml_scalar(event));
        }
    }
    if !plugins.is_empty() {
        out.push_str("plugins:\n");
        for (name, perms) in plugins {
            let _ = writeln!(out, "  {name}: [{}]", perms.join(", "));
        }
    }
    out.push_str("---\n");
    let _ = writeln!(
        out,
        "You are {display_name}. Describe this agent's goal, constraints, and expected output."
    );
    out
}

fn render_skill_markdown(args: &NewSkillArgs) -> String {
    let description = args
        .description
        .as_deref()
        .map(str::trim)
        .filter(|text| !text.is_empty())
        .map(str::to_owned)
        .unwrap_or_else(|| format!("Describe when to use the {} skill.", args.name));
    format!(
        "---\nname: {}\ndescription: {}\n---\n# {}\n\nDescribe the workflow, conventions, and checklist for this skill.\n",
        yaml_scalar(&args.name),
        yaml_scalar(&description),
        args.name,
    )
}

fn title_case_slug(slug: &str) -> String {
    let words: Vec<String> = slug
        .split(['-', '_'])
        .filter(|part| !part.is_empty())
        .map(|part| {
            let mut chars = part.chars();
            match chars.next() {
                Some(first) => {
                    let mut word = first.to_uppercase().to_string();
                    word.push_str(chars.as_str());
                    word
                }
                None => String::new(),
            }
        })
        .collect();
    if words.is_empty() {
        slug.to_owned()
    } else {
        words.join(" ")
    }
}

fn yaml_scalar(value: &str) -> String {
    let needs_quotes = value.is_empty()
        || value.starts_with([
            ' ', '-', '?', ':', '#', '@', '`', '*', '&', '!', '%', '{', '}', '[', ']', ',', '"',
            '\'', '|', '>',
        ])
        || value.ends_with(' ')
        || value.contains(": ")
        || value.contains(" #")
        || value.contains(['\n', '\r', '\t'])
        || matches!(
            value.to_ascii_lowercase().as_str(),
            "true" | "false" | "null" | "yes" | "no" | "on" | "off" | "~"
        );
    if needs_quotes {
        serde_json::to_string(value).expect("string JSON serialization cannot fail")
    } else {
        value.to_owned()
    }
}

fn resolve_editor(mode: EditMode) -> Result<Option<Vec<String>>, CliError> {
    if mode == EditMode::Never {
        return Ok(None);
    }
    if mode == EditMode::Auto && (!io::stdin().is_terminal() || !io::stdout().is_terminal()) {
        return Ok(None);
    }
    let raw = std::env::var("VISUAL")
        .ok()
        .filter(|value| !value.trim().is_empty())
        .or_else(|| {
            std::env::var("EDITOR")
                .ok()
                .filter(|value| !value.trim().is_empty())
        });
    let Some(raw) = raw else {
        if mode == EditMode::Force {
            return Err(usage_error(
                "no editor configured; set VISUAL or EDITOR (or omit --edit)",
            ));
        }
        return Ok(None);
    };
    let parts = shell_words::split(&raw)
        .map_err(|error| usage_error(format!("invalid editor command {raw:?}: {error}")))?;
    if parts.is_empty() {
        if mode == EditMode::Force {
            return Err(usage_error(
                "no editor configured; set VISUAL or EDITOR (or omit --edit)",
            ));
        }
        return Ok(None);
    }
    Ok(Some(parts))
}

fn launch_editor(editor_cmd: &[String], target: &Path) -> Result<(), CliError> {
    let (program, args) = editor_cmd
        .split_first()
        .ok_or_else(|| usage_error("empty editor command"))?;
    let status = Command::new(program)
        .args(args)
        .arg(target)
        .status()
        .map_err(|error| {
            session_backend_error(format!("could not launch editor {program:?}: {error}"))
        })?;
    if !status.success() {
        return Err(session_backend_error(format!(
            "editor {program:?} exited with status {status}"
        )));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::{
        AgentRunnerChoice, NewAgentArgs, NewSkillArgs, parse_plugin_grants, render_agent_markdown,
        render_skill_markdown, title_case_slug,
    };

    #[test]
    fn rendered_agent_markdown_parses_with_all_options() {
        let args = NewAgentArgs {
            slug: "nightly-map".to_owned(),
            description: Some("Refreshes MAP.md: weekly".to_owned()),
            model: Some("claude".to_owned()),
            runner: Some(AgentRunnerChoice::Claude),
            schedule: vec!["30 21 * * 0".to_owned()],
            subscribes: vec!["github.push".to_owned()],
            publishes: vec!["docs.updated".to_owned()],
            plugins: vec!["gmail:read,write".to_owned(), "linear".to_owned()],
            extends: Some("base".to_owned()),
            dir: false,
            global: false,
            force: false,
            edit: false,
            no_edit: true,
        };
        let grants = parse_plugin_grants(&args.plugins).expect("valid plugin grants");
        let rendered = render_agent_markdown(&args, &grants);
        let parsed = ansi_manifest::parse_agent(&args.slug, rendered.as_bytes())
            .expect("rendered agent must parse");
        assert_eq!(parsed.name, "Nightly Map");
        assert_eq!(parsed.description, "Refreshes MAP.md: weekly");
        assert_eq!(parsed.extends.as_deref(), Some("base"));
        assert_eq!(parsed.schedules.len(), 1);
        assert_eq!(parsed.plugins.get("gmail").unwrap(), &["read", "write"]);
        assert_eq!(parsed.plugins.get("linear").unwrap(), &["read"]);
    }

    #[test]
    fn rendered_skill_markdown_parses_cleanly() {
        let args = NewSkillArgs {
            name: "code-review".to_owned(),
            description: None,
            bin: false,
            global: false,
            force: false,
            edit: false,
            no_edit: true,
        };
        let rendered = render_skill_markdown(&args);
        let parsed = ansi_manifest::parse_skill(&args.name, rendered.as_bytes())
            .expect("rendered skill must parse");
        assert_eq!(parsed.name, "code-review");
        assert!(!parsed.description.is_empty());
    }

    #[test]
    fn title_case_slug_formats_hyphens_and_underscores() {
        assert_eq!(title_case_slug("code-reviewer"), "Code Reviewer");
        assert_eq!(title_case_slug("triage_bot"), "Triage Bot");
    }
}
