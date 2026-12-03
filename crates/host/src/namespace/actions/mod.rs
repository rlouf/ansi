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
pub(crate) mod tool_adapter;

use std::collections::BTreeMap;
use std::io;
use std::sync::{Arc, RwLock};

use ansi_action::ActionId;
use ansi_action::cli::{GUEST_INVOKE_INTERPRETER, render_stub};
use ansi_ninep::{Action, Entry, Listing, View, action_entry};

/// One mounted governed action and its pre-rendered executable stub.
struct MountedAction {
    id: ActionId,
    action: Arc<dyn Action>,
    stub: Arc<[u8]>,
}

/// Dynamic per-actor registry of mounted governed actions.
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
        let mut guard = self
            .entries
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        guard
            .entry(group)
            .or_default()
            .insert(name, MountedAction { id, action, stub });
    }

    /// Removes one governed action when its grant is revoked.
    pub fn unregister(&self, group: &str, name: &str) {
        let mut guard = self
            .entries
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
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
        let guard = self
            .entries
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        guard
            .values()
            .flat_map(|group| group.values().map(|m| m.id.clone()))
            .collect()
    }

    /// Returns the `/.actions/` protocol directory (`<group>/<name>/{action.json, call}`).
    #[must_use]
    pub fn actions_directory(self: &Arc<Self>) -> Entry {
        Entry::Directory(Arc::new(ActionsRootDir(Arc::clone(self))))
    }

    /// Returns a directory of synthetic `Entry::Executable` stubs (`<group>/<name>`).
    #[must_use]
    pub fn executable_tools_directory(self: &Arc<Self>) -> Entry {
        Entry::Directory(Arc::new(ToolsStubsRootDir(Arc::clone(self))))
    }
}

struct ActionsRootDir(Arc<ActionCatalog>);

impl Listing for ActionsRootDir {
    fn entries(&self) -> io::Result<Vec<(String, Entry)>> {
        let guard = self
            .0
            .entries
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        Ok(guard
            .keys()
            .map(|group| {
                (
                    group.clone(),
                    Entry::Directory(Arc::new(ActionsGroupDir {
                        catalog: Arc::clone(&self.0),
                        group: group.clone(),
                    })),
                )
            })
            .collect())
    }

    fn lookup(&self, name: &str) -> io::Result<Option<Entry>> {
        let guard = self
            .0
            .entries
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if !guard.contains_key(name) {
            return Ok(None);
        }
        Ok(Some(Entry::Directory(Arc::new(ActionsGroupDir {
            catalog: Arc::clone(&self.0),
            group: name.to_owned(),
        }))))
    }
}

struct ActionsGroupDir {
    catalog: Arc<ActionCatalog>,
    group: String,
}

impl Listing for ActionsGroupDir {
    fn entries(&self) -> io::Result<Vec<(String, Entry)>> {
        let guard = self
            .catalog
            .entries
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let Some(group) = guard.get(&self.group) else {
            return Ok(Vec::new());
        };
        Ok(group
            .iter()
            .map(|(name, mounted)| {
                (
                    name.clone(),
                    action_entry(Arc::clone(&mounted.action), mounted.id.protocol_path()),
                )
            })
            .collect())
    }

    fn lookup(&self, name: &str) -> io::Result<Option<Entry>> {
        let guard = self
            .catalog
            .entries
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        Ok(guard
            .get(&self.group)
            .and_then(|g| g.get(name))
            .map(|mounted| action_entry(Arc::clone(&mounted.action), mounted.id.protocol_path())))
    }
}

struct ToolsStubsRootDir(Arc<ActionCatalog>);

impl Listing for ToolsStubsRootDir {
    fn entries(&self) -> io::Result<Vec<(String, Entry)>> {
        let mut out = vec![(
            "help".to_owned(),
            Entry::View(Arc::new(ToolsHelpView(Arc::clone(&self.0)))),
        )];
        let guard = self
            .0
            .entries
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        for group in guard.keys() {
            out.push((
                group.clone(),
                Entry::Directory(Arc::new(ToolsStubsGroupDir {
                    catalog: Arc::clone(&self.0),
                    group: group.clone(),
                })),
            ));
        }
        Ok(out)
    }

    fn lookup(&self, name: &str) -> io::Result<Option<Entry>> {
        if name == "help" {
            return Ok(Some(Entry::View(Arc::new(ToolsHelpView(Arc::clone(
                &self.0,
            ))))));
        }
        let guard = self
            .0
            .entries
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if !guard.contains_key(name) {
            return Ok(None);
        }
        Ok(Some(Entry::Directory(Arc::new(ToolsStubsGroupDir {
            catalog: Arc::clone(&self.0),
            group: name.to_owned(),
        }))))
    }
}

struct ToolsStubsGroupDir {
    catalog: Arc<ActionCatalog>,
    group: String,
}

impl Listing for ToolsStubsGroupDir {
    fn entries(&self) -> io::Result<Vec<(String, Entry)>> {
        let guard = self
            .catalog
            .entries
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let Some(group) = guard.get(&self.group) else {
            return Ok(Vec::new());
        };
        Ok(group
            .iter()
            .map(|(name, mounted)| (name.clone(), Entry::Executable(Arc::clone(&mounted.stub))))
            .collect())
    }

    fn lookup(&self, name: &str) -> io::Result<Option<Entry>> {
        let guard = self
            .catalog
            .entries
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        Ok(guard
            .get(&self.group)
            .and_then(|g| g.get(name))
            .map(|mounted| Entry::Executable(Arc::clone(&mounted.stub))))
    }
}

struct ToolsHelpView(Arc<ActionCatalog>);

impl View for ToolsHelpView {
    fn read(&self) -> io::Result<Vec<u8>> {
        let ids = self.0.list_ids();
        let mut out = String::from(
            "Executable governed actions. Run any command with --help or --ansi-describe:\n",
        );
        for id in ids {
            out.push_str("  ");
            out.push_str(&id.tool_path());
            out.push('\n');
        }
        Ok(out.into_bytes())
    }
}
