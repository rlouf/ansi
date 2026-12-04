//! Which installed plugins an agent run may use, and the journals their
//! service records facts through.
//!
//! A declared agent gets exactly the grants its manifest lists; deciding that
//! here, once per run, keeps a plugin out of a shell its agent never asked for.

use super::*;

/// Journals a person's plugin facts as runtime ingress.
pub(in crate::runtime) struct FactJournal {
    pub(in crate::runtime) sender: mpsc::Sender<RuntimeCommand>,
}

impl crate::plugins::PluginJournal for FactJournal {
    fn record(&self, _event_id: &str, draft: &DraftEvent) -> Result<(), String> {
        let (reply, receiver) = mpsc::channel();
        self.sender
            .send(RuntimeCommand::Ingest {
                draft: draft.clone(),
                reply,
            })
            .map_err(|_error| "the runtime actor stopped".to_owned())?;
        receiver
            .recv()
            .map_err(|_error| "the runtime actor stopped".to_owned())?
            .map(|_result| ())
            .map_err(|error| error.to_string())
    }
}

/// Decides which installed plugins a run may use, and how.
///
/// The built-in interactive agent may read and write every installed
/// plugin, since a person sits at the other end of it. A declared agent gets
/// exactly the grants its manifest lists, and only for plugins that are
/// installed; a granted plugin that is not installed is simply absent from
/// its shell.
pub(in crate::runtime) fn plugin_grants(
    agent: &AgentSpec,
    plugins: &[crate::plugins::InstalledPlugin],
) -> BTreeMap<String, ansi_plugin::Grants> {
    let mut grants = BTreeMap::new();
    for plugin in plugins {
        let name = plugin.manifest.name.as_str();
        if agent.slug == crate::INTERACTIVE_AGENT {
            grants.insert(
                name.to_owned(),
                ansi_plugin::Grants::new([
                    ansi_plugin::Permission::Read,
                    ansi_plugin::Permission::Write,
                ]),
            );
            continue;
        }
        let Some(classes) = agent.plugins.get(name) else {
            continue;
        };
        let mut granted = Vec::new();
        for class in classes {
            match class.as_str() {
                "read" => granted.push(ansi_plugin::Permission::Read),
                "write" => granted.push(ansi_plugin::Permission::Write),
                _ => {}
            }
        }
        grants.insert(name.to_owned(), ansi_plugin::Grants::new(granted));
    }
    grants
}

/// Running plugin service and effective grants resolved for one agent run.
pub(in crate::runtime) struct AgentPlugins {
    pub(super) service: Arc<PluginService>,
    pub(super) grants: BTreeMap<String, ansi_plugin::Grants>,
}

/// Resolves the plugin service and effective grants for an agent run.
///
/// The built-in interactive agent may use every installed plugin for
/// reading and writing; a declared agent uses none until its manifest says
/// otherwise. An unreadable plugin store fails the run.
pub(in crate::runtime) fn discover_agent_plugins(
    task: &AgentTask,
) -> Result<Option<AgentPlugins>, String> {
    let (Some(plugins), Some(_sink)) = (&task.plugins, &task.event_sink) else {
        return Ok(None);
    };
    let installed = plugins
        .installed_for_workspace(Some(&task.project_root))
        .map_err(|error| format!("the installed plugins cannot be read: {error}"))?;
    let grants = plugin_grants(&task.agent, &installed);
    let service = plugins
        .service()
        .map_err(|error| format!("the plugin service cannot start: {error}"))?;
    Ok(Some(AgentPlugins { service, grants }))
}
