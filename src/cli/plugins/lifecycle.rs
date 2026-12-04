//! `ansi plugins install` and `ansi plugins remove`.

use std::fs;
use std::path::{Path, PathBuf};

use ansi_plugin::{AuthKind, PluginName};

use super::super::{CliError, session_backend_error, usage_error};
use super::auth::connect;
use super::inventory::{
    available_plugin_inventory, credentials, directory, key_of, static_token_env_set, workspace_dir,
};
use super::{BUNDLED, cache, picker};
use crate::host::plugins::{
    read_plugin,
    store::{HELP_FILE, MANIFEST_FILE},
};

/// What `ansi plugins install` does once the files are in place.
pub(super) enum AfterInstall {
    /// Open the browser to connect an account.
    Connect,
    /// Leave connecting for later.
    Stop,
}

pub(super) fn install(source: &str, then: AfterInstall) -> Result<u8, CliError> {
    let target = PluginSource::resolve(source)?.write_into(&directory()?)?;
    let plugin = read_plugin(&target).map_err(session_backend_error)?;
    let name = plugin.manifest.name.as_str().to_owned();
    println!("installed {name} in {}", target.display());
    match then {
        AfterInstall::Stop => return Ok(0),
        AfterInstall::Connect => {}
    }
    match plugin.manifest.auth.as_ref().map(|a| a.kind) {
        None | Some(AuthKind::None) => {
            if let Some(stdio) = plugin.manifest.stdio_mcp() {
                let missing: Vec<&str> = stdio
                    .env
                    .iter()
                    .filter(|var| std::env::var_os(var).is_none_or(|v| v.is_empty()))
                    .map(String::as_str)
                    .collect();
                if !missing.is_empty() {
                    println!(
                        "note: {name} forwards host env var(s) not currently set: {}",
                        missing.join(", ")
                    );
                }
            }
            if plugin.manifest.webhook.is_some() {
                return connect(&name, None, None, false, None, false);
            }
            return Ok(0);
        }
        Some(AuthKind::Bearer | AuthKind::Header) => {
            let store = credentials()?;
            let auth = plugin.manifest.auth.as_ref().expect("checked");
            if let Some(env_name) = static_token_env_set(auth) {
                println!("already configured via ${env_name}");
            } else if store
                .read_token(&name)
                .map_err(session_backend_error)?
                .is_some()
            {
                println!("already has a stored token");
            } else if picker::is_interactive_tty() {
                return connect(&name, None, None, false, None, false);
            } else if let Some(env_name) = &auth.env {
                println!("set {env_name} or run: ansi plugins connect {name} --token <TOKEN>");
            } else {
                println!("run: ansi plugins connect {name} --token <TOKEN>");
            }
            return Ok(0);
        }
        Some(AuthKind::Oauth2) => {}
    }
    match existing_coverage(&plugin.manifest)? {
        Coverage::Covered(account) => {
            println!("already connected as {account}");
            Ok(0)
        }
        Coverage::Partial(account) => {
            println!("{account} is connected but has not granted what {name} needs");
            connect(&name, None, None, false, None, false)
        }
        Coverage::NoAccount => connect(&name, None, None, false, None, false),
    }
}

/// Where `ansi plugins install` takes a plugin's files from.
struct PluginSource {
    name: String,
    manifest: String,
    help: Option<String>,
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
        let help_path = path.parent().unwrap_or(Path::new(".")).join(HELP_FILE);
        let help = if help_path.is_file() {
            Some(fs::read_to_string(&help_path)?)
        } else {
            None
        };
        Ok(Self {
            name: manifest.name.as_str().to_owned(),
            manifest: text,
            help,
        })
    }

    fn from_directory(path: &Path) -> Result<Self, CliError> {
        let plugin = read_plugin(path).map_err(session_backend_error)?;
        let manifest = fs::read_to_string(path.join(MANIFEST_FILE))?;
        let help = match plugin.help_path() {
            Some(help_path) => Some(fs::read_to_string(&help_path)?),
            None => None,
        };
        Ok(Self {
            name: plugin.manifest.name.as_str().to_owned(),
            manifest,
            help,
        })
    }

    fn bundled(name: &str) -> Result<Self, CliError> {
        let mut names = Vec::new();
        for (bundled_name, manifest) in BUNDLED {
            if *bundled_name == name {
                return Ok(Self {
                    name: (*bundled_name).to_owned(),
                    manifest: (*manifest).to_owned(),
                    help: None,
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
        if let Some(text) = self.help {
            fs::write(target.join(HELP_FILE), text)?;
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
    let default = store.default_account(&key).map_err(session_backend_error)?;
    let preferred = default
        .filter(|account| accounts.iter().any(|known| known == account))
        .or_else(|| accounts.first().cloned());
    let Some(account) = preferred else {
        return Ok(Coverage::NoAccount);
    };
    let Some(record) = store.read(&key, &account).map_err(session_backend_error)? else {
        return Ok(Coverage::Partial(account));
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
        return Ok(Coverage::Covered(account));
    }
    Ok(Coverage::Partial(account))
}

pub(super) fn remove(name: &str) -> Result<u8, CliError> {
    let validated = PluginName::new(name).map_err(|error| usage_error(error.to_string()))?;
    let global_path = directory()?.join(validated.as_str());
    if !global_path.join(MANIFEST_FILE).is_file() {
        if let Some(project_dir) = workspace_dir() {
            let project_path = project_dir.join(validated.as_str());
            if project_path.join(MANIFEST_FILE).is_file() {
                return Err(usage_error(format!(
                    "{validated} is a workspace plugin at {}; remove that directory directly",
                    project_path.display()
                )));
            }
        }
        return Err(usage_error(format!(
            "{validated} is not installed; run: ansi plugins install {validated}"
        )));
    }
    let parsed = read_plugin(&global_path).ok();
    fs::remove_dir_all(&global_path)?;
    cache::remove_tool_cache(validated.as_str());
    let store = credentials()?;
    let _ = store.remove_webhook_secret(validated.as_str());
    let _ = store.remove_token(validated.as_str());
    let Some(plugin) = parsed else {
        println!("removed {validated} (had invalid manifest)");
        return Ok(0);
    };
    if let Some(key) = key_of(&plugin.manifest) {
        let connected = store.accounts(&key).map_err(session_backend_error)?;
        if !connected.is_empty() {
            let siblings: Vec<String> = available_plugin_inventory()?
                .plugins
                .into_iter()
                .filter(|other| {
                    other.manifest.name != plugin.manifest.name
                        && key_of(&other.manifest).as_ref() == Some(&key)
                })
                .map(|other| other.manifest.name.to_string())
                .collect();
            if siblings.is_empty() {
                println!(
                    "removed {}; its {key} account stays connected — run: ansi plugins disconnect {key} to forget it",
                    plugin.manifest.name
                );
            } else {
                println!(
                    "removed {}; its {key} account stays connected for {} — run: ansi plugins disconnect {key} to forget it",
                    plugin.manifest.name,
                    siblings.join(", ")
                );
            }
            return Ok(0);
        }
    }
    println!("removed {}", plugin.manifest.name);
    Ok(0)
}
