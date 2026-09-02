//! Lists, shows, and validates Agent Skills packages.

use std::env;
use std::fs;
use std::path::{Path, PathBuf};

use clap::{Args, Subcommand};
use serde_json::json;

use crate::skill::{
    SkillCatalogSnapshot, SkillDiagnostic, SkillDiagnosticSeverity, SkillDiscoveryPolicy,
    SkillError, SkillManifest, SkillScope, SkillSelector, discover_skills,
};

use super::args::SkillDiscoveryArgs;
use super::{
    CliError, canonical_workspace, encode_cli_json, is_human_stderr, is_human_stdout, scoped_path,
    usage_error,
};

#[derive(Debug, Args)]
#[command(arg_required_else_help = true)]
pub(super) struct SkillsArgs {
    #[arg(
        short = 'C',
        long,
        global = true,
        value_name = "PATH",
        help = "Select the workspace whose project skills are discovered"
    )]
    workspace: Option<PathBuf>,
    #[command(subcommand)]
    command: SkillsCommand,
}

#[derive(Debug, Subcommand)]
enum SkillsCommand {
    /// Lists the effective selected skill catalog and discovery diagnostics.
    List(SkillListArgs),
    /// Shows one selected skill's metadata, location, resources, and digest.
    Show(SkillShowArgs),
    /// Validates one skill directory or SKILL.md file in isolation.
    Validate(SkillValidateArgs),
}

#[derive(Debug, Args)]
struct SkillListArgs {
    #[command(flatten)]
    discovery: SkillDiscoveryArgs,
    #[arg(long, help = "Emit JSON instead of human-readable output")]
    json: bool,
}

#[derive(Debug, Args)]
struct SkillShowArgs {
    #[arg(value_name = "NAME", help = "Exact selected skill name")]
    name: String,
    #[command(flatten)]
    discovery: SkillDiscoveryArgs,
    #[arg(long, help = "Emit JSON instead of human-readable output")]
    json: bool,
}

#[derive(Debug, Args)]
struct SkillValidateArgs {
    #[arg(value_name = "PATH", help = "Skill directory or SKILL.md path")]
    path: PathBuf,
    #[arg(long, help = "Emit JSON instead of human-readable output")]
    json: bool,
}

#[derive(Clone, Copy)]
enum SkillValidation {
    Valid,
    Invalid,
}

pub(super) fn run_skills(args: SkillsArgs, workspace: Option<PathBuf>) -> Result<u8, CliError> {
    let SkillsArgs {
        workspace: command_workspace,
        command,
    } = args;
    let workspace = scoped_path(workspace, command_workspace, "--workspace")?;
    match command {
        SkillsCommand::List(list) => {
            let SkillListArgs { discovery, json } = list;
            let workspace = canonical_workspace(workspace.as_deref())?;
            let roots = skill_discovery_roots(&workspace, &discovery.skill_dirs);
            let selector = discovery.skills.clone();
            let catalog = discovery.catalog(&workspace)?;
            render_skill_catalog(&catalog, &roots, &selector, json)?;
            Ok(0)
        }
        SkillsCommand::Show(show) => {
            let SkillShowArgs {
                name,
                discovery,
                json,
            } = show;
            let workspace = canonical_workspace(workspace.as_deref())?;
            let catalog = discovery.catalog(&workspace)?;
            render_skill(&catalog, &name, json)?;
            Ok(0)
        }
        SkillsCommand::Validate(validate) => {
            let SkillValidateArgs { path, json } = validate;
            validate_skill(path, json)
        }
    }
}

fn render_skill_catalog(
    catalog: &SkillCatalogSnapshot,
    roots: &[PathBuf],
    selector: &str,
    json_output: bool,
) -> Result<(), CliError> {
    if json_output {
        println!("{}", encode_cli_json(catalog)?);
        return Ok(());
    }
    if catalog.effective.is_empty() {
        println!("no selected skills");
        if is_human_stdout() {
            println!("\nRoots checked:");
            for root in roots {
                println!("  {}", root.display());
            }
            println!("\nNext steps:");
            if selector == "none" {
                println!("  Select discovered skills: ansi skills list --skills all");
            } else {
                println!("  Create a project skill: mkdir -p .ansi/skills/NAME");
                println!("  Add another root:       ansi skills list --skill-dir PATH");
            }
        }
    }
    for manifest in &catalog.effective {
        println!(
            "${} [{}] {}\n  {}",
            manifest.name,
            skill_scope(manifest.scope),
            manifest.description,
            manifest.discovered_path.display()
        );
    }
    if !catalog.shadowed.is_empty() {
        println!("shadowed skills:");
        for shadowed in &catalog.shadowed {
            println!(
                "  {}: {} shadows {}",
                shadowed.name,
                shadowed.selected.display(),
                shadowed.shadowed.display()
            );
        }
    }
    render_skill_diagnostics(&catalog.diagnostics);
    if !catalog.effective.is_empty() && is_human_stdout() {
        println!("\nNext steps:");
        println!("  Inspect a skill: ansi skills show NAME");
        println!("  Activate a skill: ansi '$NAME Your prompt'");
    }
    Ok(())
}

fn render_skill(
    catalog: &SkillCatalogSnapshot,
    name: &str,
    json_output: bool,
) -> Result<(), CliError> {
    let Some(manifest) = catalog.get(name) else {
        let mut message = format!(
            "skill {name} is not selected; selected skills are {}",
            selected_skill_names(catalog)
        );
        if !json_output && is_human_stderr() {
            message.push_str(
                "\n\nNext steps:\n  List selected skills: ansi skills list\n  Select it explicitly: ansi skills show NAME --skills only:NAME",
            );
        }
        return Err(usage_error(message));
    };
    if json_output {
        println!(
            "{}",
            encode_cli_json(&json!({
                "skill": manifest,
                "diagnostics": catalog.diagnostics,
            }))?
        );
        return Ok(());
    }
    println!("name: {}", manifest.name);
    println!("description: {}", manifest.description);
    println!("scope: {}", skill_scope(manifest.scope));
    println!("path: {}", manifest.discovered_path.display());
    println!("digest: {}", manifest.digest.as_str());
    if let Some(license) = &manifest.license {
        println!("license: {license}");
    }
    if let Some(compatibility) = &manifest.compatibility {
        println!("compatibility: {compatibility}");
    }
    if let Some(allowed_tools) = &manifest.allowed_tools {
        println!("allowed-tools: {}", encode_cli_json(allowed_tools)?);
    }
    if !manifest.metadata.is_empty() {
        println!("metadata: {}", encode_cli_json(&manifest.metadata)?);
    }
    println!("resources:");
    if manifest.resources.is_empty() {
        println!("  (none)");
    }
    for resource in &manifest.resources {
        println!("  {}", resource.display());
    }
    render_skill_diagnostics(&catalog.diagnostics);
    if is_human_stdout() {
        println!(
            "\nNext step:\n  Activate this skill: ansi '${} Your prompt'",
            manifest.name
        );
    }
    Ok(())
}

fn validate_skill(path: PathBuf, json_output: bool) -> Result<u8, CliError> {
    let path = locate_skill_manifest(path)?;
    let Some(root) = path.parent() else {
        return Err(usage_error("skill manifest has no package directory"));
    };
    let policy = SkillDiscoveryPolicy::explicit(vec![root.to_path_buf()]);
    let catalog = discover_skills(root, &policy, &SkillSelector::All).map_err(skill_usage)?;
    let mut manifest = None;
    for candidate in &catalog.effective {
        if candidate.discovered_path == path {
            manifest = Some(candidate);
            break;
        }
    }
    let mut validation = match manifest {
        Some(_manifest) => SkillValidation::Valid,
        None => SkillValidation::Invalid,
    };
    for diagnostic in &catalog.diagnostics {
        match diagnostic.severity {
            SkillDiagnosticSeverity::Warning => {}
            SkillDiagnosticSeverity::Error => validation = SkillValidation::Invalid,
        }
    }
    if json_output {
        let valid = match validation {
            SkillValidation::Valid => true,
            SkillValidation::Invalid => false,
        };
        println!(
            "{}",
            encode_cli_json(&json!({
                "valid": valid,
                "skill": manifest,
                "diagnostics": catalog.diagnostics,
            }))?
        );
    } else {
        render_skill_validation(&path, manifest, validation);
        render_skill_diagnostics(&catalog.diagnostics);
    }
    match validation {
        SkillValidation::Valid => Ok(0),
        SkillValidation::Invalid => Ok(1),
    }
}

fn locate_skill_manifest(path: PathBuf) -> Result<PathBuf, CliError> {
    let path = fs::canonicalize(&path).map_err(|error| {
        usage_error(format!(
            "could not resolve skill package {}: {error}",
            path.display()
        ))
    })?;
    let metadata = fs::metadata(&path)?;
    let path = if metadata.is_dir() {
        path.join("SKILL.md")
    } else {
        if path.file_name().and_then(|name| name.to_str()) != Some("SKILL.md") {
            return Err(usage_error("skill manifest file must be named SKILL.md"));
        }
        path
    };
    if !path.is_file() {
        return Err(usage_error(format!(
            "skill package does not contain {}",
            path.display()
        )));
    }
    Ok(path)
}

fn render_skill_validation(
    path: &Path,
    manifest: Option<&SkillManifest>,
    validation: SkillValidation,
) {
    let (Some(manifest), SkillValidation::Valid) = (manifest, validation) else {
        println!("invalid skill {}", path.display());
        return;
    };
    println!(
        "valid skill {} ({})",
        manifest.name,
        manifest.digest.as_str()
    );
    if !is_human_stdout() {
        return;
    }
    let root = path.parent().unwrap_or_else(|| Path::new("."));
    let root = shell_words::join([root.display().to_string()]);
    println!(
        "\nNext steps:\n  Inspect it: ansi skills show {} --skill-dir {root}\n  Activate it: ansi --skill-dir {root} '${} Your prompt'",
        manifest.name, manifest.name,
    );
}

fn skill_discovery_roots(workspace: &Path, explicit: &[PathBuf]) -> Vec<PathBuf> {
    let mut roots = Vec::new();
    for root in explicit {
        if root.is_absolute() {
            roots.push(root.clone());
        } else {
            roots.push(workspace.join(root));
        }
    }
    let mut git_root = workspace;
    let mut current = Some(workspace);
    while let Some(directory) = current {
        if directory.join(".git").exists() {
            git_root = directory;
            break;
        }
        current = directory.parent();
    }
    let mut current = Some(workspace);
    while let Some(directory) = current {
        roots.push(directory.join(".ansi/skills"));
        roots.push(directory.join(".agents/skills"));
        if directory == git_root {
            break;
        }
        current = directory.parent();
    }
    if let Some(home) = env::var_os("HOME") {
        let home = PathBuf::from(home);
        roots.push(home.join(".ansi/skills"));
        roots.push(home.join(".agents/skills"));
    }
    roots
}

fn render_skill_diagnostics(diagnostics: &[SkillDiagnostic]) {
    if diagnostics.is_empty() {
        return;
    }
    println!("diagnostics:");
    for diagnostic in diagnostics {
        let severity = match diagnostic.severity {
            SkillDiagnosticSeverity::Warning => "warning",
            SkillDiagnosticSeverity::Error => "error",
        };
        match &diagnostic.path {
            Some(path) => println!(
                "  {severity} [{}] {} ({})",
                diagnostic.code,
                diagnostic.message,
                path.display()
            ),
            None => println!("  {severity} [{}] {}", diagnostic.code, diagnostic.message),
        }
    }
}

fn skill_scope(scope: SkillScope) -> &'static str {
    match scope {
        SkillScope::Explicit => "explicit",
        SkillScope::Project => "project",
        SkillScope::Global => "global",
    }
}

fn selected_skill_names(catalog: &SkillCatalogSnapshot) -> String {
    let mut names = String::new();
    for SkillManifest { name, .. } in &catalog.effective {
        if !names.is_empty() {
            names.push_str(", ");
        }
        names.push_str(name);
    }
    if names.is_empty() {
        "(none)".to_owned()
    } else {
        names
    }
}

pub(super) fn skill_usage(error: SkillError) -> CliError {
    usage_error(error.to_string())
}
