//! Which installed plugins an agent run may use, and the journals their
//! service records facts through.
//!
//! A declared agent gets exactly the grants its manifest lists; deciding that
//! here, once per run, keeps a plugin out of a shell its agent never asked for.

use super::*;

/// Journals a person's plugin facts as runtime ingress.
pub(in crate::host::runtime) struct FactJournal {
    pub(in crate::host::runtime) sender: mpsc::Sender<RuntimeCommand>,
}

impl crate::host::plugins::PluginJournal for FactJournal {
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

/// Journals the service's facts through the run's own event sink.
pub(in crate::host::runtime) struct SinkJournal {
    pub(in crate::host::runtime) sink: AgentEventSink,
}

impl crate::host::plugins::PluginJournal for SinkJournal {
    fn record(&self, event_id: &str, draft: &DraftEvent) -> Result<(), String> {
        self.sink
            .record(event_id, draft)
            .map(|_retained| ())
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
pub(in crate::host::runtime) fn plugin_grants(
    agent: &AgentSpec,
    plugins: &[crate::host::plugins::InstalledPlugin],
) -> BTreeMap<String, ansi_plugin::Grants> {
    let mut grants = BTreeMap::new();
    for plugin in plugins {
        let name = plugin.manifest.name.as_str();
        if agent.slug == crate::host::INTERACTIVE_AGENT {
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

/// Equips a run's shell with the plugins its agent may use.
///
/// The built-in interactive agent may use every installed plugin for
/// reading and writing; a declared agent uses none until its manifest says
/// otherwise. Hosted runs receive the call helper even with no granted tools.
/// An unreadable plugin store fails the run.
pub(in crate::host::runtime) fn plugin_lease_request(
    task: &AgentTask,
    web_search: Option<ansi_agent::WebSearchConfig>,
    database: &Path,
) -> Result<Option<(Arc<PluginService>, LeaseRequest)>, String> {
    let (Some(plugins), Some(sink)) = (task.plugins.clone(), task.event_sink.clone()) else {
        return Ok(None);
    };
    let installed = plugins
        .installed()
        .map_err(|error| format!("the installed plugins cannot be read: {error}"))?;
    let grants = plugin_grants(&task.agent, &installed);
    let service = plugins
        .service()
        .map_err(|error| format!("the plugin service cannot start: {error}"))?;
    let request = LeaseRequest {
        session_id: task.session_id.clone(),
        tool_context: crate::host::services::Context {
            session: task.session_id.clone(),
            run: task.run_id.clone(),
            database: database.to_path_buf(),
            sink: task.event_sink.clone(),
        },
        source: ansi_plugin::Source::Model,
        source_label: format!("agent:{}", task.agent.slug),
        grants,
        web_search,
        event_id: None,
        journal: Arc::new(SinkJournal { sink }),
    };
    Ok(Some((service, request)))
}
