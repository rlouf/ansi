//! The `ansi plugins` commands: install, connect, inspect, and remove.

use std::fs;
use std::io::{self, Write as _};
use std::path::{Path, PathBuf};

use ansi_plugin::{AuthKind, OAuthProvider, Permission, PluginName};
use clap::{Args, Subcommand};

use super::{CliError, OutputFormat, block_on, session_backend_error, usage_error};
use crate::host::McpClient;
use crate::host::plugins::authorize::{Authorized, GOOGLE_IDENTITY_SCOPES};
use crate::host::plugins::{
    CredentialStore, InstalledPlugin, ProviderKey, StoredCredential, authorize, google_identity,
    google_registration, installed_plugins, open_in_browser, plugins_dir, read_plugin,
    store::MANIFEST_FILE,
};
use oauth2::TokenResponse;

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
        PluginsCommand::List(args) => list(OutputFormat::from_json_flag(args.json)),
        PluginsCommand::Show(args) => show(&args.name, OutputFormat::from_json_flag(args.json)),
        PluginsCommand::Install(args) => {
            let then = if args.no_connect {
                AfterInstall::Stop
            } else {
                AfterInstall::Connect
            };
            install(&args.source, then)
        }
        PluginsCommand::Remove(args) => remove(&args.name),
        PluginsCommand::Connect(args) => connect(&args.name, args.account.as_deref()),
        PluginsCommand::Disconnect(args) => disconnect(&args.name, args.account.as_deref()),
        PluginsCommand::Accounts(args) => {
            accounts(&args.name, OutputFormat::from_json_flag(args.json))
        }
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
    read_plugin(&path).map_err(session_backend_error)
}

fn key_of(manifest: &ansi_plugin::PluginManifest) -> ProviderKey {
    ProviderKey::of(manifest.auth.provider, &manifest.server.url)
}

fn list(format: OutputFormat) -> Result<u8, CliError> {
    let plugins = installed_plugins(&directory()?).map_err(session_backend_error)?;
    let store = credentials()?;
    let mut rows = Vec::with_capacity(plugins.len());
    for plugin in &plugins {
        let key = key_of(&plugin.manifest);
        let accounts = store.accounts(&key).map_err(session_backend_error)?;
        rows.push(serde_json::json!({
            "name": plugin.manifest.name.as_str(),
            "version": plugin.manifest.version,
            "description": plugin.manifest.description,
            "provider": key.as_str(),
            "accounts": accounts,
        }));
    }
    if format == OutputFormat::Json {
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

fn show(name: &str, format: OutputFormat) -> Result<u8, CliError> {
    let plugin = installed(name)?;
    let manifest = &plugin.manifest;
    let key = key_of(manifest);
    let accounts = credentials()?
        .accounts(&key)
        .map_err(session_backend_error)?;
    let mut commands = Vec::new();
    for (command, spec) in &manifest.commands {
        commands.push(serde_json::json!({
            "command": command.replace('.', " "),
            "permission": spec.permission.name(),
        }));
    }
    if format == OutputFormat::Json {
        println!(
            "{}",
            serde_json::json!({
                "name": manifest.name.as_str(),
                "version": manifest.version,
                "description": manifest.description,
                "server": manifest.server.url,
                "provider": key.as_str(),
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
    writeln!(stdout, "provider  {key}")?;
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

/// What `ansi plugins install` does once the files are in place.
enum AfterInstall {
    /// Open the browser to connect an account.
    Connect,
    /// Leave connecting for later.
    Stop,
}

fn install(source: &str, then: AfterInstall) -> Result<u8, CliError> {
    let target = PluginSource::resolve(source)?.write_into(&directory()?)?;
    let plugin = read_plugin(&target).map_err(session_backend_error)?;
    let name = plugin.manifest.name.as_str().to_owned();
    println!("installed {name} in {}", target.display());
    match then {
        AfterInstall::Stop => return Ok(0),
        AfterInstall::Connect => {}
    }
    match existing_coverage(&plugin.manifest)? {
        Coverage::Covered(account) => {
            println!("already connected as {account}");
            Ok(0)
        }
        Coverage::Partial(account) => {
            println!("{account} is connected but has not granted what {name} needs");
            connect(&name, None)
        }
        Coverage::NoAccount => connect(&name, None),
    }
}

/// Where `ansi plugins install` takes a plugin's files from.
struct PluginSource {
    name: String,
    manifest: String,
    skill: Option<(String, String)>,
}

impl PluginSource {
    /// A directory holding a manifest, or the name of a bundled plugin.
    fn resolve(source: &str) -> Result<Self, CliError> {
        let path = Path::new(source);
        if path.join(MANIFEST_FILE).is_file() {
            return Self::from_directory(path);
        }
        Self::bundled(source)
    }

    fn from_directory(path: &Path) -> Result<Self, CliError> {
        let plugin = read_plugin(path).map_err(session_backend_error)?;
        let manifest = fs::read_to_string(path.join(MANIFEST_FILE))?;
        let skill = match plugin.skill_path() {
            Some(skill) => {
                let file_name = skill
                    .file_name()
                    .and_then(|name| name.to_str())
                    .unwrap_or("SKILL.md")
                    .to_owned();
                Some((file_name, fs::read_to_string(&skill)?))
            }
            None => None,
        };
        Ok(Self {
            name: plugin.manifest.name.as_str().to_owned(),
            manifest,
            skill,
        })
    }

    fn bundled(name: &str) -> Result<Self, CliError> {
        let mut names = Vec::new();
        for (bundled_name, manifest, skill) in BUNDLED {
            if *bundled_name == name {
                return Ok(Self {
                    name: (*bundled_name).to_owned(),
                    manifest: (*manifest).to_owned(),
                    skill: Some(("SKILL.md".to_owned(), (*skill).to_owned())),
                });
            }
            names.push(*bundled_name);
        }
        Err(usage_error(format!(
            "{name} is neither a directory with {MANIFEST_FILE} nor a bundled plugin ({})",
            names.join(", ")
        )))
    }

    /// Writes the files under `root` and returns the plugin's directory.
    fn write_into(self, root: &Path) -> Result<PathBuf, CliError> {
        let target = root.join(&self.name);
        fs::create_dir_all(&target)?;
        fs::write(target.join(MANIFEST_FILE), self.manifest)?;
        if let Some((file_name, text)) = self.skill {
            fs::write(target.join(file_name), text)?;
        }
        Ok(target)
    }
}

/// What an account already connected for a plugin's provider grants it.
enum Coverage {
    /// No account is connected.
    NoAccount,
    /// This account grants every scope the plugin needs.
    Covered(String),
    /// This account is connected but must consent to more scopes.
    Partial(String),
}

fn existing_coverage(manifest: &ansi_plugin::PluginManifest) -> Result<Coverage, CliError> {
    let key = key_of(manifest);
    let store = credentials()?;
    let accounts = store.accounts(&key).map_err(session_backend_error)?;
    let Some(account) = accounts.first() else {
        return Ok(Coverage::NoAccount);
    };
    let Some(record) = store.read(&key, account).map_err(session_backend_error)? else {
        return Ok(Coverage::Partial(account.clone()));
    };
    let granted = record.granted_scopes();
    let mut covered = true;
    for scope in &manifest.auth.scopes {
        if !granted.contains(scope) {
            covered = false;
            break;
        }
    }
    if covered {
        return Ok(Coverage::Covered(account.clone()));
    }
    Ok(Coverage::Partial(account.clone()))
}

fn remove(name: &str) -> Result<u8, CliError> {
    let plugin = installed(name)?;
    fs::remove_dir_all(&plugin.directory)?;
    let key = key_of(&plugin.manifest);
    println!(
        "removed {}; its {key} account stays connected for other plugins, or run: ansi plugins disconnect {}",
        plugin.manifest.name, plugin.manifest.name
    );
    Ok(0)
}

/// Connects an account, or reauthorizes the connected one so it also
/// grants what this plugin needs. Google's installed-app flow has no
/// incremental consent, so the request carries the union of the scopes
/// already granted and the plugin's, and the account is checked before the
/// record is replaced.
fn connect(name: &str, account: Option<&str>) -> Result<u8, CliError> {
    let plugin = installed(name)?;
    let manifest = &plugin.manifest;
    let AuthKind::Oauth2 = manifest.auth.kind;
    let provider = manifest.auth.provider;
    let key = key_of(manifest);
    let store = credentials()?;
    let target = target_account(&key, &store, account)?;
    let existing = match &target {
        Some(account) => store.read(&key, account).map_err(session_backend_error)?,
        None => None,
    };
    let scopes = scopes_to_request(manifest, existing.as_ref());
    let registration = match provider {
        OAuthProvider::Google => Some(google_registration().map_err(session_backend_error)?),
        OAuthProvider::Mcp => existing.as_ref().map(|record| record.registration.clone()),
    };
    let mut stderr = io::stderr().lock();
    let _written = writeln!(
        stderr,
        "{} needs access to your {} account.",
        manifest.name,
        provider_name(provider)
    );
    let (authorized, identity) = block_on(async {
        let authorized = authorize(
            provider,
            &manifest.server.url,
            registration.as_ref(),
            &scopes,
            &open_in_browser,
            &mut stderr,
        )
        .await
        .map_err(session_backend_error)?;
        let identity = learn_identity(manifest, &authorized).await?;
        Ok((authorized, identity))
    })?;
    if let Some(expected) = &target
        && expected != &identity
    {
        return Err(session_backend_error(format!(
            "you authorized {identity}, not {expected}; nothing was saved"
        )));
    }
    let record = StoredCredential {
        account: identity.clone(),
        provider,
        server: manifest.server.url.clone(),
        registration: authorized.registration,
        credentials: serde_json::to_value(&authorized.credentials)
            .map_err(session_backend_error)?,
    };
    store.write(&key, &record).map_err(session_backend_error)?;
    report_connection(manifest, &key, &identity)
}

/// Which account the flow must end up with: the named one, the only one,
/// or none yet.
fn target_account(
    key: &ProviderKey,
    store: &CredentialStore,
    account: Option<&str>,
) -> Result<Option<String>, CliError> {
    let connected = store.accounts(key).map_err(session_backend_error)?;
    match (account, connected.as_slice()) {
        (Some(named), _) => Ok(Some(named.to_owned())),
        (None, []) => Ok(None),
        (None, [only]) => Ok(Some(only.clone())),
        (None, several) => Err(usage_error(format!(
            "{key} has several accounts; pass --account with one of: {}",
            several.join(", ")
        ))),
    }
}

/// The plugin's scopes plus everything the account already granted, since
/// Google's installed-app flow has no incremental consent, plus the
/// identity scopes Google needs to name the account.
fn scopes_to_request(
    manifest: &ansi_plugin::PluginManifest,
    existing: Option<&StoredCredential>,
) -> Vec<String> {
    let mut scopes = manifest.auth.scopes.clone();
    if let Some(record) = existing {
        for scope in record.granted_scopes() {
            if !scopes.contains(&scope) {
                scopes.push(scope);
            }
        }
    }
    match manifest.auth.provider {
        OAuthProvider::Google => {
            for scope in GOOGLE_IDENTITY_SCOPES {
                if !scopes.iter().any(|granted| granted == scope) {
                    scopes.push((*scope).to_owned());
                }
            }
        }
        OAuthProvider::Mcp => {}
    }
    scopes
}

/// Asks the provider which account the fresh token belongs to.
async fn learn_identity(
    manifest: &ansi_plugin::PluginManifest,
    authorized: &Authorized,
) -> Result<String, CliError> {
    let Some(token) = authorized.credentials.token_response.as_ref() else {
        return Err(session_backend_error("the flow produced no token"));
    };
    let bearer = token.access_token().secret().clone();
    match (manifest.auth.provider, &manifest.auth.identity) {
        (OAuthProvider::Google, _) => google_identity(&bearer)
            .await
            .map_err(session_backend_error),
        (OAuthProvider::Mcp, Some(identity)) => {
            let client = McpClient::connect(&manifest.server.url, &bearer, &[])
                .await
                .map_err(session_backend_error)?;
            let result = client
                .call_tool(&identity.tool, &serde_json::json!({}))
                .await;
            client.close().await;
            let result = result.map_err(session_backend_error)?;
            match result.get(&identity.field) {
                Some(serde_json::Value::String(account)) => Ok(account.clone()),
                Some(_) | None => Err(session_backend_error(format!(
                    "{} did not name the account: {} has no {} field",
                    manifest.name, identity.tool, identity.field
                ))),
            }
        }
        (OAuthProvider::Mcp, None) => Ok("default".to_owned()),
    }
}

fn report_connection(
    manifest: &ansi_plugin::PluginManifest,
    key: &ProviderKey,
    identity: &str,
) -> Result<u8, CliError> {
    let mut stdout = io::stdout().lock();
    writeln!(stdout, "✓ Connected {identity}")?;
    writeln!(stdout, "  Access: {}", access_summary(manifest))?;
    let mut siblings = Vec::new();
    for other in installed_plugins(&directory()?).map_err(session_backend_error)? {
        if other.manifest.name != manifest.name && key_of(&other.manifest) == *key {
            siblings.push(other.manifest.name.as_str().to_owned());
        }
    }
    if !siblings.is_empty() {
        writeln!(stdout, "  Shared with: {}", siblings.join(", "))?;
    }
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
    let key = key_of(&plugin.manifest);
    let store = credentials()?;
    let accounts = store.accounts(&key).map_err(session_backend_error)?;
    let account = match (account, accounts.as_slice()) {
        (Some(named), _) => named.to_owned(),
        (None, []) => {
            println!("{key} has no connected account");
            return Ok(0);
        }
        (None, [only]) => only.clone(),
        (None, several) => {
            return Err(usage_error(format!(
                "{key} has several accounts; pass --account with one of: {}",
                several.join(", ")
            )));
        }
    };
    let removed = store
        .remove(&key, &account)
        .map_err(session_backend_error)?;
    if removed {
        println!("disconnected {account} from {key}");
    } else {
        println!("{account} was not connected");
    }
    Ok(0)
}

fn accounts(name: &str, format: OutputFormat) -> Result<u8, CliError> {
    let plugin = installed(name)?;
    let key = key_of(&plugin.manifest);
    let accounts = credentials()?
        .accounts(&key)
        .map_err(session_backend_error)?;
    if format == OutputFormat::Json {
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
