//! The `ansi plugins` commands: install, connect, inspect, and remove.

use std::fs;
use std::io::{self, Write as _};
use std::path::{Path, PathBuf};

use ansi_plugin::{AuthKind, OAuthProvider, Permission, PluginName};
use clap::{Args, Subcommand};

use super::{CliError, OutputFormat, block_on, session_backend_error, usage_error};
use crate::host::McpPluginClient;
use crate::host::plugins::authorize::{Authorized, GOOGLE_IDENTITY_SCOPES};
use crate::host::plugins::{
    CredentialStore, InstalledPlugin, ProviderKey, StoredCredential, authorize, google_identity,
    google_registration, installed_plugins, open_in_browser, plugins_dir, read_plugin,
    store::MANIFEST_FILE,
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
    #[command(about = "Show a plugin's tools and accounts")]
    Show(PluginNameArgs),
    #[command(
        about = "Install a bundled plugin or one from a directory, then connect it",
        after_long_help = "Examples:\n  ansi plugins install gmail\n  ansi plugins install ./plugins/gmail --no-connect"
    )]
    Install(InstallArgs),
    #[command(about = "Remove an installed plugin and its connected accounts")]
    Remove(PluginNameArgs),
    #[command(
        about = "Connect an account or configure a plugin's webhook secret",
        after_long_help = "Examples:\n  ansi plugins connect gmail\n  ansi plugins connect gmail --account another@example.com\n  ansi plugins connect github --webhook-secret \"$GITHUB_SECRET\""
    )]
    Connect(ConnectArgs),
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
        help = "A bundled plugin name, a directory holding plugin.yaml, or a manifest YAML file"
    )]
    pub(super) source: String,
    #[arg(long, help = "Install without opening the browser to connect")]
    pub(super) no_connect: bool,
}

#[derive(Debug, Args)]
pub(super) struct ConnectArgs {
    #[arg(value_name = "PLUGIN", help = "The plugin name")]
    pub(super) name: String,
    #[arg(
        long,
        value_name = "EMAIL",
        help = "The account, when the plugin holds several"
    )]
    pub(super) account: Option<String>,
    #[arg(
        long,
        value_name = "SECRET",
        help = "Signing or bearer secret for a plugin's declarative webhook"
    )]
    pub(super) webhook_secret: Option<String>,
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
        PluginsCommand::Connect(args) => connect(
            &args.name,
            args.account.as_deref(),
            args.webhook_secret.as_deref(),
        ),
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

fn key_of(manifest: &ansi_plugin::PluginManifest) -> Option<ProviderKey> {
    let (Some(mcp_url), Some(auth)) = (&manifest.mcp, &manifest.auth) else {
        return None;
    };
    Some(ProviderKey::of(auth.provider, mcp_url))
}

fn list(format: OutputFormat) -> Result<u8, CliError> {
    let plugins = installed_plugins(&directory()?).map_err(session_backend_error)?;
    let store = credentials()?;
    let mut rows = Vec::with_capacity(plugins.len());
    for plugin in &plugins {
        let key = key_of(&plugin.manifest);
        let accounts = match &key {
            Some(key) => store.accounts(key).map_err(session_backend_error)?,
            None => Vec::new(),
        };
        let webhook_configured = plugin.manifest.webhook.is_some()
            && store
                .read_webhook_secret(plugin.manifest.name.as_str())
                .map_err(session_backend_error)?
                .is_some();
        rows.push(serde_json::json!({
            "name": plugin.manifest.name.as_str(),
            "version": plugin.manifest.version,
            "description": plugin.manifest.description,
            "provider": key.as_ref().map(ProviderKey::as_str),
            "accounts": accounts,
            "webhook": plugin.manifest.webhook.as_ref().map(|w| serde_json::json!({
                "path": format!("/hooks/{}", plugin.manifest.name),
                "event": w.event,
                "secret_configured": webhook_configured,
            })),
            "listener": plugin.manifest.listener.as_ref().map(|l| serde_json::json!({
                "command": l.command,
                "http": l.http,
            })),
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
        let status = if row["provider"].is_string() {
            match row["accounts"].as_array().map(Vec::len).unwrap_or(0) {
                0 => "  not connected".to_owned(),
                1 => format!("  {}", row["accounts"][0].as_str().unwrap_or("")),
                count => format!("  {count} accounts"),
            }
        } else if let Some(path) = row["webhook"]["path"].as_str() {
            format!("  webhook {path}")
        } else if row["listener"].is_object() {
            "  listener".to_owned()
        } else {
            String::new()
        };
        writeln!(
            stdout,
            "{}  {}{status}",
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
    let store = credentials()?;
    let accounts = match &key {
        Some(key) => store.accounts(key).map_err(session_backend_error)?,
        None => Vec::new(),
    };
    let webhook_configured = manifest.webhook.is_some()
        && store
            .read_webhook_secret(manifest.name.as_str())
            .map_err(session_backend_error)?
            .is_some();
    let mut tools = Vec::new();
    for (tool, permission) in &manifest.tools {
        tools.push(serde_json::json!({"tool": tool, "permission": permission}));
    }
    if format == OutputFormat::Json {
        println!(
            "{}",
            serde_json::json!({
                "name": manifest.name.as_str(),
                "version": manifest.version,
                "description": manifest.description,
                "mcp": manifest.mcp.as_deref(),
                "provider": key.as_ref().map(ProviderKey::as_str),
                "scopes": manifest.auth.as_ref().map(|a| a.scopes.as_slice()).unwrap_or(&[]),
                "skill": plugin.skill_path(),
                "tools": tools,
                "accounts": accounts,
                "webhook": manifest.webhook.as_ref().map(|w| serde_json::json!({
                    "path": format!("/hooks/{}", manifest.name),
                    "event": w.event,
                    "idempotency": w.idempotency,
                    "secret_configured": webhook_configured,
                })),
                "listener": manifest.listener.as_ref().map(|l| serde_json::json!({
                    "command": l.command,
                    "http": l.http,
                    "env": l.env,
                })),
            })
        );
        return Ok(0);
    }
    let mut stdout = io::stdout().lock();
    writeln!(stdout, "{}  {}", manifest.name, manifest.description)?;
    writeln!(stdout, "version   {}", manifest.version)?;
    if let Some(mcp_url) = &manifest.mcp {
        writeln!(stdout, "mcp       {mcp_url}")?;
    }
    if let Some(key) = &key {
        writeln!(stdout, "provider  {key}")?;
    }
    writeln!(stdout, "directory {}", plugin.directory.display())?;
    if key.is_some() {
        match accounts.as_slice() {
            [] => writeln!(
                stdout,
                "accounts  none; run: ansi plugins connect {}",
                manifest.name
            )?,
            several => writeln!(stdout, "accounts  {}", several.join(", "))?,
        }
    }
    if let Some(webhook) = &manifest.webhook {
        writeln!(
            stdout,
            "webhook   POST /hooks/{} -> {} (secret: {})",
            manifest.name,
            webhook.event,
            if webhook_configured {
                "configured"
            } else {
                "not set"
            }
        )?;
    }
    if let Some(listener) = &manifest.listener {
        writeln!(
            stdout,
            "listener  {} (http proxy: {})",
            listener.command.join(" "),
            if listener.http {
                format!("/hooks/{}/*", manifest.name)
            } else {
                "off".to_owned()
            }
        )?;
    }
    if !tools.is_empty() {
        writeln!(stdout, "tools")?;
        for tool in tools {
            writeln!(
                stdout,
                "  /tools/{}/{}",
                manifest.name,
                tool["tool"].as_str().unwrap_or_default()
            )?;
        }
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
    if plugin.manifest.auth.is_none() {
        if plugin.manifest.webhook.is_some() {
            return connect(&name, None, None);
        }
        return Ok(0);
    }
    match existing_coverage(&plugin.manifest)? {
        Coverage::Covered(account) => {
            println!("already connected as {account}");
            Ok(0)
        }
        Coverage::Partial(account) => {
            println!("{account} is connected but has not granted what {name} needs");
            connect(&name, None, None)
        }
        Coverage::NoAccount => connect(&name, None, None),
    }
}

/// Where `ansi plugins install` takes a plugin's files from.
struct PluginSource {
    name: String,
    manifest: String,
    skill: Option<(String, String)>,
}

impl PluginSource {
    /// A directory holding a manifest, a single YAML manifest file, or the name of a bundled plugin.
    fn resolve(source: &str) -> Result<Self, CliError> {
        let path = Path::new(source);
        if path.join(MANIFEST_FILE).is_file() {
            return Self::from_directory(path);
        }
        if path.is_file() {
            return Self::from_file(path);
        }
        Self::bundled(source)
    }

    fn from_file(path: &Path) -> Result<Self, CliError> {
        let bytes = fs::read(path)?;
        let manifest = ansi_plugin::parse_manifest(&bytes).map_err(session_backend_error)?;
        let text = String::from_utf8(bytes)
            .map_err(|error| session_backend_error(format!("{}: {error}", path.display())))?;
        let skill = match &manifest.skill {
            Some(skill_name) => {
                let skill_path = path.parent().unwrap_or(Path::new(".")).join(skill_name);
                Some((skill_name.clone(), fs::read_to_string(&skill_path)?))
            }
            None => None,
        };
        Ok(Self {
            name: manifest.name.as_str().to_owned(),
            manifest: text,
            skill,
        })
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
    let (Some(key), Some(auth)) = (key_of(manifest), &manifest.auth) else {
        return Ok(Coverage::NoAccount);
    };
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
    for scope in &auth.scopes {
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
    let store = credentials()?;
    let _ = store.remove_webhook_secret(plugin.manifest.name.as_str());
    if let Some(key) = key_of(&plugin.manifest) {
        println!(
            "removed {}; its {key} account stays connected for other plugins, or run: ansi plugins disconnect {}",
            plugin.manifest.name, plugin.manifest.name
        );
    } else {
        println!("removed {}", plugin.manifest.name);
    }
    Ok(0)
}

/// Connects an account, stores a webhook signing secret, or both.
fn connect(
    name: &str,
    account: Option<&str>,
    webhook_secret: Option<&str>,
) -> Result<u8, CliError> {
    let plugin = installed(name)?;
    let manifest = &plugin.manifest;
    let store = credentials()?;

    if let Some(secret) = webhook_secret {
        if manifest.webhook.is_none() {
            return Err(usage_error(format!(
                "{} does not declare a webhook",
                manifest.name
            )));
        }
        if secret.trim().is_empty() {
            return Err(usage_error("--webhook-secret must not be empty"));
        }
        store
            .write_webhook_secret(manifest.name.as_str(), secret)
            .map_err(session_backend_error)?;
        println!(
            "✓ Saved webhook secret for {} (POST /hooks/{})",
            manifest.name, manifest.name
        );
        if manifest.auth.is_none() {
            return Ok(0);
        }
    }

    let (Some(mcp_url), Some(auth), Some(key)) = (&manifest.mcp, &manifest.auth, key_of(manifest))
    else {
        if let Some(webhook) = &manifest.webhook {
            let needs_secret = !matches!(webhook.verify, ansi_plugin::WebhookVerify::None);
            if needs_secret {
                let existing = store
                    .read_webhook_secret(manifest.name.as_str())
                    .map_err(session_backend_error)?;
                let secret = match existing {
                    Some(secret) => secret,
                    None => {
                        let generated = format!(
                            "{}{}",
                            uuid::Uuid::new_v4().simple(),
                            uuid::Uuid::new_v4().simple()
                        );
                        store
                            .write_webhook_secret(manifest.name.as_str(), &generated)
                            .map_err(session_backend_error)?;
                        generated
                    }
                };
                println!(
                    "✓ Webhook {} ready at POST /hooks/{}",
                    manifest.name, manifest.name
                );
                println!("  Secret: {secret}");
            } else {
                println!(
                    "✓ Webhook {} ready at POST /hooks/{}",
                    manifest.name, manifest.name
                );
            }
        } else {
            println!("{} has no OAuth account to connect", manifest.name);
        }
        return Ok(0);
    };

    let AuthKind::Oauth2 = auth.kind;
    let provider = auth.provider;
    let target = target_account(&key, &store, account)?;
    let existing = match &target {
        Some(account) => store.read(&key, account).map_err(session_backend_error)?,
        None => None,
    };
    let scopes = scopes_to_request(auth, existing.as_ref());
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
            mcp_url,
            registration.as_ref(),
            &scopes,
            &open_in_browser,
            &mut stderr,
        )
        .await
        .map_err(session_backend_error)?;
        let identity = learn_identity(manifest, mcp_url, auth, &authorized).await?;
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
        server: mcp_url.clone(),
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
    auth: &ansi_plugin::AuthSpec,
    existing: Option<&StoredCredential>,
) -> Vec<String> {
    let mut scopes = auth.scopes.clone();
    if let Some(record) = existing {
        for scope in record.granted_scopes() {
            if !scopes.contains(&scope) {
                scopes.push(scope);
            }
        }
    }
    match auth.provider {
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
    mcp_url: &str,
    auth: &ansi_plugin::AuthSpec,
    authorized: &Authorized,
) -> Result<String, CliError> {
    let Some(bearer) = authorized.access_token() else {
        return Err(session_backend_error("the flow produced no token"));
    };
    match (auth.provider, &auth.identity) {
        (OAuthProvider::Google, _) => google_identity(bearer).await.map_err(session_backend_error),
        (OAuthProvider::Mcp, Some(identity)) => {
            let client = McpPluginClient::connect(mcp_url, bearer, &[])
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
        if other.manifest.name != manifest.name && key_of(&other.manifest).as_ref() == Some(key) {
            siblings.push(other.manifest.name.as_str().to_owned());
        }
    }
    if !siblings.is_empty() {
        writeln!(stdout, "  Shared with: {}", siblings.join(", "))?;
    }
    if let Some((tool, _policies)) = manifest.tools.iter().next() {
        writeln!(
            stdout,
            "  Try in ansi: call /tools/{}/{} --schema",
            manifest.name, tool
        )?;
    }
    if manifest.webhook.is_some() {
        writeln!(stdout, "  Webhook: POST /hooks/{}", manifest.name)?;
    }
    Ok(0)
}

fn disconnect(name: &str, account: Option<&str>) -> Result<u8, CliError> {
    let plugin = installed(name)?;
    let store = credentials()?;
    let Some(key) = key_of(&plugin.manifest) else {
        if store
            .remove_webhook_secret(plugin.manifest.name.as_str())
            .map_err(session_backend_error)?
        {
            println!("removed webhook secret for {}", plugin.manifest.name);
        } else {
            println!("{} has no connected account", plugin.manifest.name);
        }
        return Ok(0);
    };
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
    let Some(key) = key_of(&plugin.manifest) else {
        if format == OutputFormat::Json {
            println!("[]");
        } else {
            println!("{} has no OAuth accounts", plugin.manifest.name);
        }
        return Ok(0);
    };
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
    for &class in manifest.tools.values() {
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
