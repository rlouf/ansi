//! Typed tool catalog and executable `/tools` stub projections over 9P.
//!
//! [`ActionCatalog`] holds every external tool granted to one actor and serves
//! two coordinated views over the same registry:
//! - `/.actions/<group>/<name>/{action.json, call, <invocation>/}` (the
//!   internal 9P protocol consumed by `ansi-invoke` and `call`).
//! - `/tools/<group>/<name>` (synthetic `Entry::Executable` stubs using
//!   `#!/run/ansi-invoke` so agents invoke granted tools as ordinary Unix
//!   commands).

#[cfg(test)]
mod tests;

use std::collections::BTreeMap;
use std::io;
use std::sync::{Arc, PoisonError, RwLock};

use ansi_ninep::action::cli::{GUEST_INVOKE_INTERPRETER, render_stub};
use ansi_ninep::{Action, ActionId, Entry, Listing, View, action_entry};

struct MountedAction {
    id: ActionId,
    action: Arc<dyn Action>,
    stub: Arc<[u8]>,
}

/// Dynamic per-actor registry of mounted external tools.
#[derive(Default)]
pub struct ActionCatalog {
    entries: RwLock<BTreeMap<String, BTreeMap<String, MountedAction>>>,
}

impl ActionCatalog {
    /// Creates an empty action catalog.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Registers or replaces one tool in both `/.actions` and `/tools`.
    pub fn register(&self, id: ActionId, action: Arc<dyn Action>) {
        let stub: Arc<[u8]> = Arc::from(render_stub(&id, GUEST_INVOKE_INTERPRETER));
        let group = id.group().to_owned();
        let name = id.name().to_owned();
        self.entries
            .write()
            .unwrap_or_else(PoisonError::into_inner)
            .entry(group)
            .or_default()
            .insert(name, MountedAction { id, action, stub });
    }

    /// Removes one tool when its grant is revoked.
    pub fn unregister(&self, group: &str, name: &str) {
        let mut guard = self.entries.write().unwrap_or_else(PoisonError::into_inner);
        if let Some(tools) = guard.get_mut(group) {
            tools.remove(name);
            if tools.is_empty() {
                guard.remove(group);
            }
        }
    }

    /// Lists every currently mounted canonical [`ActionId`].
    #[must_use]
    pub fn list_ids(&self) -> Vec<ActionId> {
        self.entries
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .values()
            .flat_map(|group| group.values().map(|m| m.id.clone()))
            .collect()
    }

    /// Returns the `/.actions/` protocol directory (`<group>/<name>/{action.json, call}`).
    #[must_use]
    pub fn actions_directory(self: &Arc<Self>) -> Entry {
        Entry::Directory(Arc::new(CatalogDir {
            catalog: Arc::clone(self),
            mode: CatalogMode::Actions,
        }))
    }

    /// Returns a directory of synthetic `Entry::Executable` stubs (`<group>/<name>`).
    #[must_use]
    pub fn executable_tools_directory(self: &Arc<Self>) -> Entry {
        Entry::Directory(Arc::new(CatalogDir {
            catalog: Arc::clone(self),
            mode: CatalogMode::Tools,
        }))
    }
}

#[derive(Clone, Copy)]
enum CatalogMode {
    Actions,
    Tools,
}

impl CatalogMode {
    fn leaf(self, mounted: &MountedAction) -> Entry {
        match self {
            Self::Actions => action_entry(Arc::clone(&mounted.action), mounted.id.protocol_path()),
            Self::Tools => Entry::Executable(Arc::clone(&mounted.stub)),
        }
    }
}

struct CatalogDir {
    catalog: Arc<ActionCatalog>,
    mode: CatalogMode,
}

impl Listing for CatalogDir {
    fn entries(&self) -> io::Result<Vec<(String, Entry)>> {
        let mut out = Vec::new();
        if matches!(self.mode, CatalogMode::Tools) {
            out.push((
                "help".to_owned(),
                Entry::View(Arc::new(ToolsHelpView(Arc::clone(&self.catalog)))),
            ));
        }
        let guard = self
            .catalog
            .entries
            .read()
            .unwrap_or_else(PoisonError::into_inner);
        for group in guard.keys() {
            out.push((
                group.clone(),
                Entry::Directory(Arc::new(CatalogGroupDir {
                    catalog: Arc::clone(&self.catalog),
                    group: group.clone(),
                    mode: self.mode,
                })),
            ));
        }
        Ok(out)
    }

    fn lookup(&self, name: &str) -> io::Result<Option<Entry>> {
        if matches!(self.mode, CatalogMode::Tools) && name == "help" {
            return Ok(Some(Entry::View(Arc::new(ToolsHelpView(Arc::clone(
                &self.catalog,
            ))))));
        }
        let exists = self
            .catalog
            .entries
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .contains_key(name);
        Ok(exists.then(|| {
            Entry::Directory(Arc::new(CatalogGroupDir {
                catalog: Arc::clone(&self.catalog),
                group: name.to_owned(),
                mode: self.mode,
            }))
        }))
    }
}

struct CatalogGroupDir {
    catalog: Arc<ActionCatalog>,
    group: String,
    mode: CatalogMode,
}

impl Listing for CatalogGroupDir {
    fn entries(&self) -> io::Result<Vec<(String, Entry)>> {
        let guard = self
            .catalog
            .entries
            .read()
            .unwrap_or_else(PoisonError::into_inner);
        let Some(group) = guard.get(&self.group) else {
            return Ok(Vec::new());
        };
        Ok(group
            .iter()
            .map(|(name, mounted)| (name.clone(), self.mode.leaf(mounted)))
            .collect())
    }

    fn lookup(&self, name: &str) -> io::Result<Option<Entry>> {
        let guard = self
            .catalog
            .entries
            .read()
            .unwrap_or_else(PoisonError::into_inner);
        Ok(guard
            .get(&self.group)
            .and_then(|g| g.get(name))
            .map(|mounted| self.mode.leaf(mounted)))
    }
}

struct ToolsHelpView(Arc<ActionCatalog>);

impl View for ToolsHelpView {
    fn read(&self) -> io::Result<Vec<u8>> {
        let mut out =
            String::from("Executable tools. Run any command with --help or --ansi-describe:\n");
        for id in self.0.list_ids() {
            out.push_str("  ");
            out.push_str(&id.tool_path());
            out.push('\n');
        }
        Ok(out.into_bytes())
    }
}
