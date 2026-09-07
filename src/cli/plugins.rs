//! The `ansi plugins` commands: install, connect, inspect, and remove.

use std::fs;
use std::io::{self, Write as _};
use std::path::{Path, PathBuf};

use ansi_plugin::{AuthKind, OAuthProvider, Permission, PluginName};
use clap::{Args, Subcommand};

use super::{CliError, usage_error};
use crate::host::McpClient;
use crate::host::plugins::{
    CredentialStore, InstalledPlugin, StoredCredential, authorize_discovered, installed_plugins,
    oauth, plugins_dir, read_plugin, store::MANIFEST_FILE,
};

/// The plugins that ship with ansi.
const BUNDLED: &[(&str, &str, &str)] = &[
    (
        "drive",
        include_str!("../../plugins/drive/plugin.yaml"),
        include_str!("../../plugins/drive/SKILL.md"),
    ),
    (
        "gmail",
        include_str!("../../plugins/gmail/plugin.yaml"),
        include_str!("../../plugins/gmail/SKILL.md"),
    ),
    (
        "granola",
        include_str!("../../plugins/granola/plugin.yaml"),
        include_str!("../../plugins/granola/SKILL.md"),
    ),
    (
        "linear",
        include_str!("../../plugins/linear/plugin.yaml"),
        include_str!("../../plugins/linear/SKILL.md"),
    ),
];

/// `ansi plugins` arguments.
#[derive(Debug, Args)]
pub(super) struct PluginsArgs {
    #[command(subcommand)]
    pub(super) command: PluginsCommand,
}

#[derive(Debug, Subcommand)]
pub(super) enum PluginsCommand {
    #[command(about = "List installed plugins and their connected accounts")]
    List(super::args::JsonArgs),
    #[command(about = "Show a plugin's commands and accounts")]
    Show(PluginNameArgs),
    #[command(
        about = "Install a bundled plugin or one from a directory, then connect it",
        after_long_help = "Examples:\n  ansi plugins install gmail\n  ansi plugins install ./plugins/gmail --no-connect"
    )]
    Install(InstallArgs),
    #[command(about = "Remove an installed plugin and its connected accounts")]
    Remove(PluginNameArgs),
    #[command(
        about = "Connect an account in the browser",
        after_long_help = "Examples:\n  ansi plugins connect gmail\n  ansi plugins connect gmail --account another@example.com"
    )]
    Connect(AccountArgs),
    #[command(about = "Forget a connected account")]
    Disconnect(AccountArgs),
    #[command(about = "List a plugin's connected accounts")]
    Accounts(PluginNameArgs),
}

#[derive(Debug, Args)]
pub(super) struct PluginNameArgs {
    #[arg(value_name = "PLUGIN", help = "The plugin name")]
    pub(super) name: String,
    #[arg(long, help_heading = "Output", help = "Print JSON instead of text")]
    pub(super) json: bool,
}

#[derive(Debug, Args)]
pub(super) struct InstallArgs {
    #[arg(
        value_name = "PLUGIN",
        help = "A bundled plugin's name or a directory holding plugin.yaml"
    )]
    pub(super) source: String,
    #[arg(long, help = "Install without opening the browser to connect")]
    pub(super) no_connect: bool,
}

#[derive(Debug, Args)]
pub(super) struct AccountArgs {
    #[arg(value_name = "PLUGIN", help = "The plugin name")]
    pub(super) name: String,
    #[arg(
        long,
        value_name = "EMAIL",
        help = "The account, when the plugin holds several"
    )]
    pub(super) account: Option<String>,
}

pub(super) fn run_plugins(args: PluginsArgs) -> Result<u8, CliError> {
    match args.command {
        PluginsCommand::List(args) => list(args.json),
        PluginsCommand::Show(args) => show(&args.name, args.json),
        PluginsCommand::Install(args) => install(&args.source, args.no_connect),
        PluginsCommand::Remove(args) => remove(&args.name),
        PluginsCommand::Connect(args) => connect(&args.name, args.account.as_deref()),
        PluginsCommand::Disconnect(args) => disconnect(&args.name, args.account.as_deref()),
        PluginsCommand::Accounts(args) => accounts(&args.name, args.json),
    }
}

fn directory() -> Result<PathBuf, CliError> {
    plugins_dir().ok_or_else(|| usage_error("HOME is not set; plugins live under ~/.ansi/plugins"))
}

fn credentials() -> Result<CredentialStore, CliError> {
    CredentialStore::default_location()
        .ok_or_else(|| usage_error("HOME is not set; credentials live under ~/.ansi/credentials"))
}

fn installed(name: &str) -> Result<InstalledPlugin, CliError> {
    let name = PluginName::new(name).map_err(|error| usage_error(error.to_string()))?;
    let path = directory()?.join(name.as_str());
    if !path.join(MANIFEST_FILE).is_file() {
        return Err(usage_error(format!(
            "{name} is not installed; run: ansi plugins install {name}"
        )));
    }
    read_plugin(&path).map_err(|error| CliError::Session {
        message: error.to_string(),
    })
}

fn list(json: bool) -> Result<u8, CliError> {
    let plugins = installed_plugins(&directory()?).map_err(|error| CliError::Session {
        message: error.to_string(),
    })?;
    let store = credentials()?;
    let mut rows = Vec::with_capacity(plugins.len());
    for plugin in &plugins {
        let accounts =
            store
                .accounts(&plugin.manifest.name)
                .map_err(|error| CliError::Session {
                    message: error.to_string(),
                })?;
        rows.push(serde_json::json!({
            "name": plugin.manifest.name.as_str(),
            "version": plugin.manifest.version,
            "description": plugin.manifest.description,
            "accounts": accounts,
        }));
    }
    if json {
        println!("{}", serde_json::Value::Array(rows));
        return Ok(0);
    }
    let mut stdout = io::stdout().lock();
    if rows.is_empty() {
        writeln!(
            stdout,
            "no plugins installed; try: ansi plugins install gmail"
        )?;
        return Ok(0);
    }
    for row in rows {
        let accounts = match row["accounts"].as_array().map(Vec::len).unwrap_or(0) {
            0 => "  not connected".to_owned(),
            1 => format!("  {}", row["accounts"][0].as_str().unwrap_or("")),
            count => format!("  {count} accounts"),
        };
        writeln!(
            stdout,
            "{}  {}{accounts}",
            row["name"].as_str().unwrap_or(""),
            row["description"].as_str().unwrap_or("")
        )?;
    }
    Ok(0)
}

fn show(name: &str, json: bool) -> Result<u8, CliError> {
    let plugin = installed(name)?;
    let manifest = &plugin.manifest;
    let accounts = credentials()?
        .accounts(&manifest.name)
        .map_err(|error| CliError::Session {
            message: error.to_string(),
        })?;
    let mut commands = Vec::new();
    for (command, spec) in &manifest.commands {
        commands.push(serde_json::json!({
            "command": command.replace('.', " "),
            "permission": spec.permission.name(),
        }));
    }
    if json {
        println!(
            "{}",
            serde_json::json!({
                "name": manifest.name.as_str(),
                "version": manifest.version,
                "description": manifest.description,
                "server": manifest.server.url,
                "scopes": manifest.auth.scopes,
                "skill": plugin.skill_path(),
                "commands": commands,
                "accounts": accounts,
            })
        );
        return Ok(0);
    }
    let mut stdout = io::stdout().lock();
    writeln!(stdout, "{}  {}", manifest.name, manifest.description)?;
    writeln!(stdout, "version   {}", manifest.version)?;
    writeln!(stdout, "server    {}", manifest.server.url)?;
    writeln!(stdout, "directory {}", plugin.directory.display())?;
    match accounts.as_slice() {
        [] => writeln!(
            stdout,
            "accounts  none; run: ansi plugins connect {}",
            manifest.name
        )?,
        several => writeln!(stdout, "accounts  {}", several.join(", "))?,
    }
    writeln!(stdout, "commands")?;
    for command in commands {
        writeln!(
            stdout,
            "  {} {}  {}",
            manifest.name,
            command["command"].as_str().unwrap_or(""),
            command["permission"].as_str().unwrap_or("")
        )?;
    }
    Ok(0)
}

fn install(source: &str, no_connect: bool) -> Result<u8, CliError> {
    let root = directory()?;
    let source_path = Path::new(source);
    let (name, manifest_text, skill) = if source_path.join(MANIFEST_FILE).is_file() {
        let plugin = read_plugin(source_path).map_err(|error| CliError::Session {
            message: error.to_string(),
        })?;
        let manifest_text = fs::read_to_string(source_path.join(MANIFEST_FILE))?;
        let skill = match plugin.skill_path() {
            Some(path) => Some((
                path.file_name()
                    .and_then(|name| name.to_str())
                    .unwrap_or("SKILL.md")
                    .to_owned(),
                fs::read_to_string(&path)?,
            )),
            None => None,
        };
        (
            plugin.manifest.name.as_str().to_owned(),
            manifest_text,
            skill,
        )
    } else {
        let mut bundled = None;
        for (bundled_name, manifest_text, skill) in BUNDLED {
            if *bundled_name == source {
                bundled = Some((
                    (*bundled_name).to_owned(),
                    (*manifest_text).to_owned(),
                    Some(("SKILL.md".to_owned(), (*skill).to_owned())),
                ));
                break;
            }
        }
        let Some(bundled) = bundled else {
            let mut names = Vec::new();
            for (bundled_name, _manifest, _skill) in BUNDLED {
                names.push(*bundled_name);
            }
            return Err(usage_error(format!(
                "{source} is neither a directory with {MANIFEST_FILE} nor a bundled plugin ({})",
                names.join(", ")
            )));
        };
        bundled
    };
    let target = root.join(&name);
    fs::create_dir_all(&target)?;
    fs::write(target.join(MANIFEST_FILE), manifest_text)?;
    if let Some((file_name, text)) = skill {
        fs::write(target.join(file_name), text)?;
    }
    let plugin = read_plugin(&target).map_err(|error| CliError::Session {
        message: error.to_string(),
    })?;
    println!("installed {} in {}", plugin.manifest.name, target.display());
    if no_connect {
        return Ok(0);
    }
    let accounts = credentials()?
        .accounts(&plugin.manifest.name)
        .map_err(|error| CliError::Session {
            message: error.to_string(),
        })?;
    if !accounts.is_empty() {
        println!("already connected: {}", accounts.join(", "));
        return Ok(0);
    }
    connect(&name, None)
}

fn remove(name: &str) -> Result<u8, CliError> {
    let plugin = installed(name)?;
    let store = credentials()?;
    let accounts = store
        .accounts(&plugin.manifest.name)
        .map_err(|error| CliError::Session {
            message: error.to_string(),
        })?;
    for account in &accounts {
        store
            .remove(&plugin.manifest.name, account)
            .map_err(|error| CliError::Session {
                message: error.to_string(),
            })?;
    }
    fs::remove_dir_all(&plugin.directory)?;
    println!("removed {}", plugin.manifest.name);
    Ok(0)
}

fn connect(name: &str, account: Option<&str>) -> Result<u8, CliError> {
    let plugin = installed(name)?;
    let manifest = &plugin.manifest;
    let AuthKind::Oauth2 = manifest.auth.kind;
    let provider = manifest.auth.provider;
    let mut stderr = io::stderr().lock();
    let _written = writeln!(
        stderr,
        "{} needs access to your {} account.",
        manifest.name,
        provider_name(provider)
    );
    let (authorized, registration, token_url, identity) = match provider {
        OAuthProvider::Google => {
            let registration =
                oauth::registration(provider).map_err(|error| CliError::Session {
                    message: error.to_string(),
                })?;
            let Some(endpoints) = oauth::Endpoints::of(provider) else {
                return Err(CliError::Session {
                    message: format!("{} has no fixed endpoints", manifest.name),
                });
            };
            let authorized = oauth::authorize(
                &endpoints,
                &registration,
                &manifest.auth.scopes,
                &oauth::open_in_browser,
                &mut stderr,
            )
            .map_err(|error| CliError::Session {
                message: error.to_string(),
            })?;
            let identity =
                oauth::identity(&endpoints, &authorized.access_token).map_err(|error| {
                    CliError::Session {
                        message: error.to_string(),
                    }
                })?;
            (authorized, registration, endpoints.token_url, identity)
        }
        OAuthProvider::Mcp => {
            let (authorized, discovered) = authorize_discovered(
                &manifest.server.url,
                &manifest.auth.scopes,
                None,
                &oauth::open_in_browser,
                &mut stderr,
            )
            .map_err(|error| CliError::Session {
                message: error.to_string(),
            })?;
            let identity = match &manifest.auth.identity {
                Some(identity) => {
                    let runtime = tokio::runtime::Builder::new_current_thread()
                        .enable_all()
                        .build()
                        .map_err(|error| CliError::Session {
                            message: error.to_string(),
                        })?;
                    let result = runtime
                        .block_on(async {
                            let client = McpClient::connect(
                                &manifest.server.url,
                                &authorized.access_token,
                                &[],
                            )
                            .await?;
                            let result = client
                                .call_tool(&identity.tool, &serde_json::json!({}))
                                .await;
                            client.close().await;
                            result
                        })
                        .map_err(|error| CliError::Session {
                            message: error.to_string(),
                        })?;
                    match result.get(&identity.field) {
                        Some(serde_json::Value::String(account)) => account.clone(),
                        Some(_) | None => {
                            return Err(CliError::Session {
                                message: format!(
                                    "{} did not name the account: {} has no {} field",
                                    manifest.name, identity.tool, identity.field
                                ),
                            });
                        }
                    }
                }
                None => "default".to_owned(),
            };
            (
                authorized,
                discovered.registration,
                discovered.token_url,
                identity,
            )
        }
    };
    if let Some(expected) = account
        && expected != identity
    {
        return Err(CliError::Session {
            message: format!("you authorized {identity}, not {expected}; nothing was saved"),
        });
    }
    let credential = StoredCredential {
        account: identity.clone(),
        provider,
        registration,
        token_url,
        access_token: authorized.access_token,
        refresh_token: authorized.refresh_token,
        expires_at: authorized.expires_at,
        scopes: authorized.scopes,
    };
    credentials()?
        .write(&manifest.name, &credential)
        .map_err(|error| CliError::Session {
            message: error.to_string(),
        })?;
    let mut stdout = io::stdout().lock();
    writeln!(stdout, "✓ Connected {identity}")?;
    writeln!(stdout, "  Access: {}", access_summary(manifest))?;
    if let Some((command, _spec)) = manifest.commands.iter().next() {
        writeln!(
            stdout,
            "  Try in ansi: !!{} {} --help",
            manifest.name,
            command.replace('.', " ")
        )?;
    }
    Ok(0)
}

fn disconnect(name: &str, account: Option<&str>) -> Result<u8, CliError> {
    let plugin = installed(name)?;
    let store = credentials()?;
    let accounts = store
        .accounts(&plugin.manifest.name)
        .map_err(|error| CliError::Session {
            message: error.to_string(),
        })?;
    let account = match (account, accounts.as_slice()) {
        (Some(named), _) => named.to_owned(),
        (None, []) => {
            println!("{} has no connected account", plugin.manifest.name);
            return Ok(0);
        }
        (None, [only]) => only.clone(),
        (None, several) => {
            return Err(usage_error(format!(
                "{} has several accounts; pass --account with one of: {}",
                plugin.manifest.name,
                several.join(", ")
            )));
        }
    };
    let removed = store
        .remove(&plugin.manifest.name, &account)
        .map_err(|error| CliError::Session {
            message: error.to_string(),
        })?;
    if removed {
        println!("disconnected {account}");
    } else {
        println!("{account} was not connected");
    }
    Ok(0)
}

fn accounts(name: &str, json: bool) -> Result<u8, CliError> {
    let plugin = installed(name)?;
    let accounts = credentials()?
        .accounts(&plugin.manifest.name)
        .map_err(|error| CliError::Session {
            message: error.to_string(),
        })?;
    if json {
        println!("{}", serde_json::json!(accounts));
        return Ok(0);
    }
    if accounts.is_empty() {
        println!(
            "{} has no connected account; run: ansi plugins connect {}",
            plugin.manifest.name, plugin.manifest.name
        );
        return Ok(0);
    }
    for account in accounts {
        println!("{account}");
    }
    Ok(0)
}

fn provider_name(provider: OAuthProvider) -> &'static str {
    match provider {
        OAuthProvider::Google => "Google",
        OAuthProvider::Mcp => "the service",
    }
}

fn access_summary(manifest: &ansi_plugin::PluginManifest) -> String {
    let mut classes = Vec::new();
    for spec in manifest.commands.values() {
        let class = spec.permission;
        if !classes.contains(&class) {
            classes.push(class);
        }
    }
    classes.sort();
    let mut names = Vec::with_capacity(classes.len());
    for class in classes {
        names.push(match class {
            Permission::Read => "read",
            Permission::Write => "write",
            Permission::Sensitive => "send",
            Permission::Destructive => "delete",
        });
    }
    names.join(", ")
}
