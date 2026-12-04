//! Where installed plugins live and how they are read back.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt;
use std::fs;
use std::path::{Path, PathBuf};

use ansi_plugin::{PluginManifest, parse_manifest};

/// The manifest file name inside a plugin directory.
pub const MANIFEST_FILE: &str = "plugin.yaml";

/// The optional help file name inside a plugin directory.
pub const HELP_FILE: &str = "HELP.md";

/// One plugin as installed on disk.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct InstalledPlugin {
    /// The validated manifest.
    pub manifest: PluginManifest,
    /// The directory holding the manifest and optional `HELP.md`.
    pub directory: PathBuf,
}

/// A plugin directory whose `plugin.yaml` could not be read or validated.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct InvalidPlugin {
    /// Directory name used as the fallback plugin identifier.
    pub name: String,
    /// The directory holding the unreadable or invalid `plugin.yaml`.
    pub directory: PathBuf,
    /// The manifest read or parse failure message.
    pub error: String,
}

/// All plugins found across a set of directories, separating valid installs
/// from individual invalid manifests so callers can report bad files inline.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct PluginInventory {
    /// Valid installed plugins, sorted by name with earlier directories winning.
    pub plugins: Vec<InstalledPlugin>,
    /// Invalid plugin directories, sorted by directory name.
    pub invalid: Vec<InvalidPlugin>,
}

impl PluginInventory {
    /// Returns `true` when neither valid nor invalid plugins were found.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.plugins.is_empty() && self.invalid.is_empty()
    }
}

impl InstalledPlugin {
    /// Returns the plugin's `HELP.md` file when present beside `plugin.yaml`.
    pub fn help_path(&self) -> Option<PathBuf> {
        let path = self.directory.join(HELP_FILE);
        path.is_file().then_some(path)
    }
}

/// Why the installed plugins could not be read.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PluginStoreError {
    path: PathBuf,
    message: String,
}

impl PluginStoreError {
    fn new(path: &Path, message: impl Into<String>) -> Self {
        PluginStoreError {
            path: path.to_path_buf(),
            message: message.into(),
        }
    }
}

impl fmt::Display for PluginStoreError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(formatter, "{}: {}", self.path.display(), self.message)
    }
}

impl std::error::Error for PluginStoreError {}

/// Returns the per-user plugin directory, `~/.ansi/plugins`.
pub fn plugins_dir() -> Option<PathBuf> {
    let home = std::env::var_os("HOME")?;
    if home.is_empty() {
        return None;
    }
    Some(PathBuf::from(home).join(".ansi").join("plugins"))
}

/// Returns the per-workspace plugin directory, `<workspace>/plugins`.
#[must_use]
pub fn workspace_plugins_dir(workspace: &Path) -> PathBuf {
    workspace.join("plugins")
}

/// Discovers plugins across multiple directories in precedence order,
/// collecting individual invalid manifests in [`PluginInventory::invalid`]
/// instead of aborting on the first bad `plugin.yaml`.
///
/// Earlier directories win when two directories declare a plugin with the same
/// name. Missing directories are treated as empty; unreadable root directories
/// return [`PluginStoreError`].
///
/// # Errors
///
/// Returns [`PluginStoreError`] when a search directory itself cannot be listed.
pub fn discover_plugin_inventory(
    directories: &[&Path],
) -> Result<PluginInventory, PluginStoreError> {
    let mut visited = BTreeSet::new();
    let mut seen_names = BTreeSet::new();
    let mut plugins: BTreeMap<String, InstalledPlugin> = BTreeMap::new();
    let mut invalid: BTreeMap<String, InvalidPlugin> = BTreeMap::new();

    for &directory in directories {
        let key = fs::canonicalize(directory).unwrap_or_else(|_| directory.to_path_buf());
        if !visited.insert(key) {
            continue;
        }
        let entries = match fs::read_dir(directory) {
            Ok(entries) => entries,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => continue,
            Err(error) => return Err(PluginStoreError::new(directory, error.to_string())),
        };
        let mut paths = Vec::new();
        for entry in entries {
            let entry =
                entry.map_err(|error| PluginStoreError::new(directory, error.to_string()))?;
            paths.push(entry.path());
        }
        paths.sort();
        for path in paths {
            let manifest_path = path.join(MANIFEST_FILE);
            if !manifest_path.is_file() {
                continue;
            }
            let dir_name = path
                .file_name()
                .and_then(|name| name.to_str())
                .unwrap_or("?")
                .to_owned();
            if seen_names.contains(&dir_name) {
                continue;
            }
            match read_plugin(&path) {
                Ok(plugin) => {
                    let name = plugin.manifest.name.as_str().to_owned();
                    if seen_names.insert(name.clone()) {
                        plugins.insert(name, plugin);
                    }
                }
                Err(error) => {
                    seen_names.insert(dir_name.clone());
                    invalid.insert(
                        dir_name.clone(),
                        InvalidPlugin {
                            name: dir_name,
                            directory: path,
                            error: error.message,
                        },
                    );
                }
            }
        }
    }

    Ok(PluginInventory {
        plugins: plugins.into_values().collect(),
        invalid: invalid.into_values().collect(),
    })
}

/// Discovers plugins across multiple directories in precedence order.
///
/// Earlier directories win when two directories declare a plugin with the same
/// name. Missing directories are treated as empty; unreadable directories or
/// invalid manifests return [`PluginStoreError`].
///
/// # Errors
///
/// Returns [`PluginStoreError`] when a directory cannot be listed or a manifest
/// cannot be read or parsed.
pub fn discover_plugins(directories: &[&Path]) -> Result<Vec<InstalledPlugin>, PluginStoreError> {
    let mut visited = BTreeSet::new();
    let mut merged: BTreeMap<String, InstalledPlugin> = BTreeMap::new();
    for &directory in directories {
        let key = fs::canonicalize(directory).unwrap_or_else(|_| directory.to_path_buf());
        if !visited.insert(key) {
            continue;
        }
        for plugin in installed_plugins(directory)? {
            merged
                .entry(plugin.manifest.name.as_str().to_owned())
                .or_insert(plugin);
        }
    }
    Ok(merged.into_values().collect())
}

/// Reads every plugin installed under a directory.
///
/// Each subdirectory holding a manifest is one plugin, and the manifest's
/// name must match the directory name so the program name, the install
/// path, and the declaration never disagree. A missing directory is an
/// empty set, not an error.
///
/// # Errors
///
/// Returns [`PluginStoreError`] when the directory cannot be listed, a
/// manifest cannot be read or parsed, or a name disagrees with its directory.
pub fn installed_plugins(directory: &Path) -> Result<Vec<InstalledPlugin>, PluginStoreError> {
    let entries = match fs::read_dir(directory) {
        Ok(entries) => entries,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(error) => return Err(PluginStoreError::new(directory, error.to_string())),
    };
    let mut paths = Vec::new();
    for entry in entries {
        let entry = entry.map_err(|error| PluginStoreError::new(directory, error.to_string()))?;
        paths.push(entry.path());
    }
    paths.sort();
    let mut plugins = Vec::new();
    for path in paths {
        let manifest_path = path.join(MANIFEST_FILE);
        if !manifest_path.is_file() {
            continue;
        }
        let plugin = read_plugin(&path)?;
        plugins.push(plugin);
    }
    Ok(plugins)
}

/// Reads one plugin from its directory.
///
/// # Errors
///
/// Returns [`PluginStoreError`] when the manifest cannot be read or parsed,
/// or its name disagrees with the directory name.
pub fn read_plugin(directory: &Path) -> Result<InstalledPlugin, PluginStoreError> {
    let manifest_path = directory.join(MANIFEST_FILE);
    let bytes = fs::read(&manifest_path)
        .map_err(|error| PluginStoreError::new(&manifest_path, error.to_string()))?;
    let manifest = parse_manifest(&bytes)
        .map_err(|error| PluginStoreError::new(&manifest_path, error.to_string()))?;
    let directory_name = directory.file_name().and_then(|name| name.to_str());
    if directory_name != Some(manifest.name.as_str()) {
        return Err(PluginStoreError::new(
            &manifest_path,
            format!(
                "the manifest names {} but the directory is {}",
                manifest.name,
                directory_name.unwrap_or("?")
            ),
        ));
    }
    Ok(InstalledPlugin {
        manifest,
        directory: directory.to_path_buf(),
    })
}
