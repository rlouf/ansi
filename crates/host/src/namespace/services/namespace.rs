//! Shares mounted service objects between native shell clients and the VM.

use super::{Context, Operation, poison};
use crate::broker::ActionBroker;
use crate::namespace::actions::ActionCatalog;
use ansi_ninep::ActionId;
use std::collections::{BTreeMap, BTreeSet};
use std::io;
use std::path::Path;
use std::sync::{Arc, Mutex};

pub(crate) const HELP: &str = "ANSI Plan 9 namespace (/)\n\n\
  /workspace   Project files (read/write; check /workspace/AGENTS.md when present)\n\
  /cache       Persistent Linux build caches (CARGO_TARGET_DIR, GOCACHE, PIP_CACHE_DIR, PYTHONPYCACHEPREFIX)\n\
  /tmp         Private scratch space\n\
  /self        This session's actor identity\n\
  /now         Current host UTC clock (RFC 3339, refreshed on each open)\n\
  /context/    Working memory (/context/help, /context/status, /context/pins, /context/{compact,restore,pin,unpin})\n\
  /skills/     Granted skills (/skills/help, /skills/<name>/SKILL.md)\n\
  /tools/      Granted external tools (/tools/help, /tools/<plugin>/help, /tools/<plugin>/<tool> --help)\n\
  /events/     Triggering event and staged downstream events (/events/help, /events/{publish,wait,cancel})\n\
  /mailbox/    Mail kept by standing watches (/mailbox/help, /mailbox/pending, /mailbox/{watch,unwatch,ack})\n\
  /sessions/   Child sessions and delegation (/sessions/help, /sessions/{spawn,send,cancel,answer})\n\
  /agents/     Mounted authored agents when declared via `mounts:` (/agents/<slug>/)\n\n\
Credentials stay on the host. Bash preserves its working directory and variables across turns.\n";

pub(crate) const HELP_WITHOUT_CONTEXT: &str = "ANSI Plan 9 namespace (/)\n\n\
  /workspace   Project files (read/write; check /workspace/AGENTS.md when present)\n\
  /cache       Persistent Linux build caches (CARGO_TARGET_DIR, GOCACHE, PIP_CACHE_DIR, PYTHONPYCACHEPREFIX)\n\
  /tmp         Private scratch space\n\
  /self        This session's actor identity\n\
  /now         Current host UTC clock (RFC 3339, refreshed on each open)\n\
  /skills/     Granted skills (/skills/help, /skills/<name>/SKILL.md)\n\
  /tools/      Granted external tools (/tools/help, /tools/<plugin>/help, /tools/<plugin>/<tool> --help)\n\
  /events/     Triggering event and staged downstream events (/events/help, /events/{publish,wait,cancel})\n\
  /mailbox/    Mail kept by standing watches (/mailbox/help, /mailbox/pending, /mailbox/{watch,unwatch,ack})\n\
  /sessions/   Child sessions and delegation (/sessions/help, /sessions/{spawn,send,cancel,answer})\n\
  /agents/     Mounted authored agents when declared via `mounts:` (/agents/<slug>/)\n\n\
Credentials stay on the host.\n";

/// The version of the namespace's layout, `spec/namespace-v1.md`: what a
/// client finds at the root and in a session, and what each file means. It
/// is served as `version` at both, so a client can refuse a layout it does
/// not know.
pub(crate) use ansi_session::NAMESPACE_VERSION;

/// Reads [`NAMESPACE_VERSION`] as one line.
pub(crate) struct Version;

impl ansi_ninep::View for Version {
    fn read(&self) -> io::Result<Vec<u8>> {
        Ok(format!("{NAMESPACE_VERSION}\n").into_bytes())
    }
}

/// Reads the host clock as a newline-terminated RFC 3339 timestamp in UTC.
pub(crate) struct Now;

impl ansi_ninep::View for Now {
    fn read(&self) -> io::Result<Vec<u8>> {
        let now = format!("{:.9}", jiff::Timestamp::now());
        Ok(format!("{now}\n").into_bytes())
    }
}

pub(crate) struct Namespace {
    pub(crate) server: ansi_ninep::Server,
    _directory: tempfile::TempDir,
    pub(crate) broker: Arc<ActionBroker>,
    pub(crate) actors: Mutex<BTreeMap<String, Actor>>,
    mounts: Mutex<Option<MountFactory>>,
    context_backend: Mutex<Option<super::context::ContextBackend>>,
}

/// Top-level entries and backing actions mounted into every session actor.
pub(crate) struct SessionMounts {
    pub(crate) entries: Vec<(String, ansi_ninep::Entry)>,
    pub(crate) actions: Vec<(ActionId, Arc<dyn ansi_ninep::Action>)>,
}

/// Names the entries and backing actions every session's actor gets beside its
/// help and tools, given the session id.
pub(crate) type MountFactory = Arc<dyn Fn(&str) -> SessionMounts + Send + Sync>;
pub(crate) struct Actor {
    pub(crate) binding: String,
    mcp_services: BTreeSet<(String, String)>,
    pub(crate) catalog: Arc<ActionCatalog>,
    skills: Arc<super::skills::SkillsDirectory>,
    context: Option<Arc<super::context::ContextView>>,
    events: Arc<super::events::EventsView>,
    agent_mounts: Arc<super::agent_mounts::AgentMountsDirectory>,
    bins: Option<Arc<super::bins::BinDirectory>>,
}

impl Namespace {
    /// Replaces the read-only `/skills` directory for one session with the
    /// skills its active agent may use.
    pub(crate) fn configure_skills(
        &self,
        id: &str,
        skills: Vec<super::skills::MountedSkill>,
    ) -> io::Result<()> {
        let dir = {
            let mut actors = self.actors.lock().map_err(poison)?;
            Arc::clone(&self.actor(&mut actors, id)?.skills)
        };
        dir.replace(skills)
    }

    /// Updates the mounted authored-agent directories visible under `/agents/<slug>`.
    pub(crate) fn configure_agent_mounts(
        &self,
        id: &str,
        mounts: BTreeMap<String, ansi_ninep::Entry>,
    ) -> io::Result<()> {
        let mut actors = self.actors.lock().map_err(poison)?;
        if mounts.is_empty() {
            if let Some(actor) = actors.get(id) {
                actor.agent_mounts.replace(BTreeMap::new())?;
            }
            return Ok(());
        }
        let actor = self.actor(&mut actors, id)?;
        actor.agent_mounts.replace(mounts)
    }

    /// Mounts or updates a session's optional read-only `/agent/bin` directory.
    ///
    /// Leaves the actor untouched when `entries` is empty and no `bin` mount
    /// exists yet, keeping default sessions aligned with `spec/namespace-v0.md`.
    pub(crate) fn configure_bins(
        &self,
        id: &str,
        entries: BTreeMap<String, Arc<[u8]>>,
    ) -> io::Result<()> {
        let mut actors = self.actors.lock().map_err(poison)?;
        if entries.is_empty() {
            if let Some(dir) = actors.get(id).and_then(|actor| actor.bins.as_ref()) {
                dir.replace(BTreeMap::new())?;
            }
            return Ok(());
        }
        let actor = self.actor(&mut actors, id)?;
        if let Some(dir) = &actor.bins {
            return dir.replace(entries);
        }
        let dir = Arc::new(super::bins::BinDirectory::new(entries));
        self.server.mount(
            &actor.binding,
            "bin",
            ansi_ninep::Entry::Directory(dir.clone()),
        )?;
        actor.bins = Some(dir);
        Ok(())
    }
    /// Installs the triggering event and publishable schemas for a session's
    /// active run and resets its staged proposals.
    pub(crate) fn begin_events(
        &self,
        id: &str,
        config: super::events::EventRunConfig,
    ) -> io::Result<()> {
        let events = {
            let mut actors = self.actors.lock().map_err(poison)?;
            Arc::clone(&self.actor(&mut actors, id)?.events)
        };
        events.begin_run(config)
    }

    /// Drains staged `/events/` controls for atomic commit on turn completion.
    pub(crate) fn take_staged_events(
        &self,
        id: &str,
    ) -> io::Result<Vec<ansi_dispatch::AttemptControl>> {
        let events = {
            let actors = self.actors.lock().map_err(poison)?;
            actors.get(id).map(|actor| Arc::clone(&actor.events))
        };
        match events {
            Some(events) => events.take_staged(),
            None => Ok(Vec::new()),
        }
    }

    /// Counts the mail the session's running turn has not consumed; `None`
    /// when no turn is running or it cannot read its mail.
    pub(crate) fn pending_mail(&self, id: &str) -> io::Result<Option<usize>> {
        let events = {
            let actors = self.actors.lock().map_err(poison)?;
            actors.get(id).map(|actor| Arc::clone(&actor.events))
        };
        match events {
            Some(events) => events.mailbox().pending(),
            None => Ok(None),
        }
    }

    /// Drops staged `/events/` controls when a turn fails, cancels, or conflicts.
    pub(crate) fn clear_events(&self, id: &str) -> io::Result<()> {
        let events = {
            let actors = self.actors.lock().map_err(poison)?;
            actors.get(id).map(|actor| Arc::clone(&actor.events))
        };
        match events {
            Some(events) => events.clear_staged(),
            None => Ok(()),
        }
    }

    /// Mounts or unmounts a session's `/context/` directory based on whether
    /// its active runner implements context virtual memory, keeping `/help`
    /// aligned with the mounted surfaces.
    pub(crate) fn configure_context(&self, id: &str, enabled: bool) -> io::Result<()> {
        let mut actors = self.actors.lock().map_err(poison)?;
        if !enabled {
            let actor = self.actor(&mut actors, id)?;
            self.server.unmount(&actor.binding, "context")?;
            actor.catalog.unregister_group("context");
            self.server.mount_replace(
                &actor.binding,
                "help",
                ansi_ninep::Entry::File(Arc::from(HELP_WITHOUT_CONTEXT.as_bytes())),
            )?;
            actor.context = None;
            return Ok(());
        }
        let _context = self.ensure_context(&mut actors, id)?;
        if let Some(actor) = actors.get(id) {
            self.server.mount_replace(
                &actor.binding,
                "help",
                ansi_ninep::Entry::File(Arc::from(HELP.as_bytes())),
            )?;
        }
        Ok(())
    }

    /// Updates a session's context without exposing it through other sessions.
    pub(crate) fn publish_context(
        &self,
        id: &str,
        prompt: &ansi_agent::PromptBuild,
        invocation: &ansi_agent::AgentInvocation,
    ) -> io::Result<()> {
        let context = {
            let mut actors = self.actors.lock().map_err(poison)?;
            self.ensure_context(&mut actors, id)?
        };
        context.publish(prompt, invocation)
    }

    /// Attaches the runtime actor mailbox and read-only journal pool to every
    /// present and future session's `/context/` service.
    pub(crate) fn set_context_backend(
        &self,
        backend: super::context::ContextBackend,
    ) -> io::Result<()> {
        *self.context_backend.lock().map_err(poison)? = Some(backend.clone());
        let actors = self.actors.lock().map_err(poison)?;
        for actor in actors.values() {
            if let Some(context) = &actor.context {
                context.set_backend(backend.clone())?;
            }
        }
        Ok(())
    }

    /// Loads durable context overlay state and active run metadata for a
    /// session before its agent loop starts.
    pub(crate) fn begin_context(
        &self,
        id: &str,
        state: ansi_agent::ContextState,
        meta: super::context::ContextRunMeta,
    ) -> io::Result<()> {
        let context = {
            let mut actors = self.actors.lock().map_err(poison)?;
            self.ensure_context(&mut actors, id)?
        };
        context.begin_run(state, meta)
    }

    /// Reads the latest active context overlay for a session.
    pub(crate) fn context_state(&self, id: &str) -> io::Result<ansi_agent::ContextState> {
        let context = {
            let actors = self.actors.lock().map_err(poison)?;
            actors
                .get(id)
                .and_then(|actor| actor.context.as_ref())
                .cloned()
        };
        match context {
            Some(context) => context.context_state(),
            None => Ok(ansi_agent::ContextState::default()),
        }
    }

    /// Saves an oversized command output stream under the session's `/context/outputs/`.
    pub(crate) fn record_context_output(
        &self,
        id: &str,
        stream: &str,
        content: &str,
    ) -> io::Result<String> {
        let context = {
            let mut actors = self.actors.lock().map_err(poison)?;
            self.ensure_context(&mut actors, id)?
        };
        context.record_output(stream, content)
    }

    fn ensure_context(
        &self,
        actors: &mut BTreeMap<String, Actor>,
        id: &str,
    ) -> io::Result<Arc<super::context::ContextView>> {
        let actor = self.actor(actors, id)?;
        if let Some(context) = &actor.context {
            return Ok(Arc::clone(context));
        }
        let context_backend = self.context_backend.lock().map_err(poison)?.clone();
        let context = Arc::new(super::context::ContextView::new(
            id.to_owned(),
            context_backend,
        ));
        self.server.mount_replace(
            &actor.binding,
            "context",
            ansi_ninep::Entry::Directory(context.clone()),
        )?;
        for (action_id, action) in context.actions() {
            actor.catalog.register_action(action_id, action);
        }
        actor.context = Some(Arc::clone(&context));
        Ok(context)
    }

    pub(crate) fn has_services(&self, id: &str) -> io::Result<bool> {
        Ok(self
            .actors
            .lock()
            .map_err(poison)?
            .get(id)
            .is_some_and(|actor| !actor.catalog.list_ids().is_empty()))
    }

    pub(crate) fn mounted_tool_groups(
        &self,
        id: &str,
    ) -> io::Result<Vec<(String, Option<String>)>> {
        Ok(self
            .actors
            .lock()
            .map_err(poison)?
            .get(id)
            .map(|actor| actor.catalog.list_tool_groups())
            .unwrap_or_default())
    }
    /// Creates a fresh 9P service namespace owned by a single runtime or plugin
    /// service instance.
    pub(crate) fn new() -> io::Result<Arc<Self>> {
        let directory = tempfile::Builder::new()
            .prefix("ansi-9p-")
            .tempdir_in("/tmp")?;
        let broker = Arc::new(ActionBroker::new());
        Ok(Arc::new(Self {
            server: ansi_ninep::Server::bind(directory.path().join("view.sock"))?,
            _directory: directory,
            broker,
            actors: Mutex::default(),
            mounts: Mutex::new(None),
            context_backend: Mutex::new(None),
        }))
    }

    pub(crate) fn socket(&self) -> &Path {
        self.server.socket()
    }

    pub(crate) fn mount_root(&self, entries: Vec<(String, ansi_ninep::Entry)>) -> io::Result<()> {
        for (name, entry) in entries {
            self.server.mount_root(&name, entry)?;
        }
        Ok(())
    }

    /// Serves this namespace on a second socket where a client attaches by
    /// session id and lands in that session's actor, created on the way if
    /// the session has none yet: a frontend's first turn names a session
    /// that does not exist until the turn is queued.
    pub(crate) fn serve(self: &Arc<Self>, path: &Path) -> io::Result<ansi_ninep::Listener> {
        let namespace = Arc::downgrade(self);
        self.server.serve_named(
            path,
            Arc::new(move |session: &str| {
                if session.is_empty()
                    || session.len() > 128
                    || !session
                        .bytes()
                        .all(|byte| byte.is_ascii_alphanumeric() || byte == b'-' || byte == b'_')
                {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidInput,
                        "a session id names an actor",
                    ));
                }
                namespace
                    .upgrade()
                    .ok_or_else(|| io::Error::other("the namespace is gone"))?
                    .binding(session)
            }),
        )
    }

    /// Gives every actor, present and future, the entries and actions `mounts` names.
    pub(crate) fn set_mounts(&self, mounts: MountFactory) -> io::Result<()> {
        let actors = self.actors.lock().map_err(poison)?;
        for (id, actor) in actors.iter() {
            let mounted = mounts(id);
            for (name, entry) in mounted.entries {
                self.server.mount(&actor.binding, &name, entry)?;
            }
            for (action_id, action) in mounted.actions {
                actor.catalog.register_action(action_id, action);
            }
        }
        *self.mounts.lock().map_err(poison)? = Some(mounts);
        Ok(())
    }

    pub(crate) fn binding(&self, id: &str) -> io::Result<String> {
        let mut actors = self.actors.lock().map_err(poison)?;
        Ok(self.actor(&mut actors, id)?.binding.clone())
    }
    pub(crate) fn resolve(&self, id: &str) -> io::Result<String> {
        let actors = self.actors.lock().map_err(poison)?;
        if let Some(actor) = actors.get(id) {
            return Ok(actor.binding.clone());
        }
        let mut found = None;
        for (name, actor) in actors.iter() {
            if name.starts_with(id) && !id.is_empty() {
                if found.is_some() {
                    return Err(io::Error::other("ambiguous session prefix"));
                }
                found = Some(actor.binding.clone());
            }
        }
        found.ok_or_else(|| io::Error::other("session has no shell in this runtime"))
    }
    fn actor<'a>(
        &self,
        actors: &'a mut BTreeMap<String, Actor>,
        id: &str,
    ) -> io::Result<&'a mut Actor> {
        if !actors.contains_key(id) {
            let binding = format!("p-{}", uuid::Uuid::new_v4());
            self.server.add_actor(&binding, HELP)?;
            let skills = Arc::new(super::skills::SkillsDirectory::default());
            self.server.mount_replace(
                &binding,
                "skills",
                ansi_ninep::Entry::Directory(skills.clone()),
            )?;
            let context_backend = self.context_backend.lock().map_err(poison)?.clone();
            let context = Arc::new(super::context::ContextView::new(
                id.to_owned(),
                context_backend,
            ));
            self.server.mount(
                &binding,
                "context",
                ansi_ninep::Entry::Directory(context.clone()),
            )?;
            let events = Arc::new(super::events::EventsView::default());
            self.server.mount(
                &binding,
                "events",
                ansi_ninep::Entry::Directory(events.clone()),
            )?;
            let mailbox = Arc::new(events.mailbox());
            self.server.mount(
                &binding,
                "mailbox",
                ansi_ninep::Entry::Directory(mailbox.clone()),
            )?;
            let agent_mounts = Arc::new(super::agent_mounts::AgentMountsDirectory::default());
            self.server.mount(
                &binding,
                "agents",
                ansi_ninep::Entry::Directory(agent_mounts.clone()),
            )?;
            let catalog = Arc::new(ActionCatalog::new());
            for (action_id, action) in context.actions() {
                catalog.register_action(action_id, action);
            }
            for (action_id, action) in events.actions() {
                catalog.register_action(action_id, action);
            }
            for (action_id, action) in mailbox.actions() {
                catalog.register_action(action_id, action);
            }
            self.server
                .mount(&binding, ".actions", catalog.actions_directory())?;
            self.server
                .mount_replace(&binding, "tools", catalog.executable_tools_directory())?;
            self.server
                .mount(&binding, "now", ansi_ninep::Entry::View(Arc::new(Now)))?;
            self.server.mount(
                &binding,
                "version",
                ansi_ninep::Entry::View(Arc::new(Version)),
            )?;
            let mounts = self.mounts.lock().map_err(poison)?.clone();
            if let Some(mounts) = mounts {
                let mounted = mounts(id);
                for (name, entry) in mounted.entries {
                    self.server.mount(&binding, &name, entry)?;
                }
                for (action_id, action) in mounted.actions {
                    catalog.register_action(action_id, action);
                }
            }
            actors.insert(
                id.to_owned(),
                Actor {
                    binding,
                    mcp_services: BTreeSet::new(),
                    catalog,
                    skills,
                    context: Some(context),
                    events,
                    agent_mounts,
                    bins: None,
                },
            );
        }
        actors
            .get_mut(id)
            .ok_or_else(|| io::Error::other("actor was not created"))
    }

    pub(crate) fn configure_tool(
        &self,
        group: &str,
        name: &str,
        context: Context,
        operation: Option<Arc<dyn Operation>>,
    ) -> io::Result<()> {
        let mounted = operation.is_some();
        let session = context.session.clone();
        self.configure_tool_with_permission(group, name, context, operation, Some("read"))?;
        if mounted && group == "web" {
            let mut actors = self.actors.lock().map_err(super::poison)?;
            let actor = self.actor(&mut actors, &session)?;
            actor.catalog.set_group_help(
                "web",
                Some("Search the web using ANSI's authenticated web client.".to_owned()),
                None,
            );
        }
        Ok(())
    }

    fn configure_tool_with_permission(
        &self,
        group: &str,
        name: &str,
        context: Context,
        operation: Option<Arc<dyn Operation>>,
        permission: Option<&str>,
    ) -> io::Result<()> {
        if operation.is_some() && name == "help" {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "tool name `help` is reserved for /tools/<group>/help",
            ));
        }
        let mut actors = self.actors.lock().map_err(super::poison)?;
        let actor = self.actor(&mut actors, &context.session)?;
        if let Some(op) = operation {
            let action_id = ActionId::new(group, name)
                .map_err(|error| io::Error::new(io::ErrorKind::InvalidInput, error.to_string()))?;
            actor.catalog.register(
                action_id.clone(),
                self.broker.wrap_operation(
                    action_id,
                    permission.map(str::to_owned),
                    Some(actor.binding.clone()),
                    context,
                    op,
                ),
            );
        } else {
            actor.catalog.unregister(group, name);
        }
        Ok(())
    }

    pub(crate) fn configure_mcp(
        &self,
        context: Context,
        tools: Vec<crate::plugins::service::MountedTool>,
    ) -> io::Result<()> {
        self.configure_mcp_with_unavailable(context, tools, Vec::new())
    }

    pub(crate) fn configure_mcp_with_unavailable(
        &self,
        context: Context,
        tools: Vec<crate::plugins::service::MountedTool>,
        unavailable: Vec<crate::plugins::service::UnavailablePlugin>,
    ) -> io::Result<()> {
        {
            let mut actors = self.actors.lock().map_err(super::poison)?;
            let actor = self.actor(&mut actors, &context.session)?;
            for (server, tool) in std::mem::take(&mut actor.mcp_services) {
                actor.catalog.unregister(&server, &tool);
            }
            actor.catalog.set_unavailable_groups(
                unavailable
                    .into_iter()
                    .map(|item| (item.server, item.description, item.error.message))
                    .collect(),
            );
        }
        for tool in tools {
            if tool.server == "web" && tool.tool == "search" {
                return Err(io::Error::new(
                    io::ErrorKind::AlreadyExists,
                    "MCP tool collides with native web/search",
                ));
            }
            self.configure_tool_with_permission(
                &tool.server,
                &tool.tool,
                context.clone(),
                Some(tool.operation),
                Some(tool.permission.name()),
            )?;
            let mut actors = self.actors.lock().map_err(super::poison)?;
            let actor = self.actor(&mut actors, &context.session)?;
            if tool.server_description.is_some() || tool.server_help.is_some() {
                actor.catalog.set_group_help(
                    &tool.server,
                    tool.server_description,
                    tool.server_help,
                );
            }
            actor.mcp_services.insert((tool.server, tool.tool));
        }
        Ok(())
    }
}
