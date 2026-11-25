//! Shares mounted service objects between native shell clients and the VM.

use super::{Context, JournaledService, Operation, poison};
use std::collections::{BTreeMap, BTreeSet};
use std::io;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock, Weak};

pub(in crate::host) const HELP: &str = "ANSI environment\n\n/workspace is your project in the VM and /tmp is private scratch space. Read /context/help (or run `context --help`) to inspect /context/current.json, /context/pins.json, and /context/objects/<id>, or manage working memory through /context/ctl (`compact`, `restore`, `pin`, `unpin`). Read /now for the current host time in UTC (RFC 3339), refreshed on each open. Read /tools/help and tool help/schema files. Use call SERVICE JSON for tools. Read /events/help to inspect the triggering event and stage downstream events, waits, or cancellations. Read /agents/help to create and steer child sessions through files. Credentials remain on the host. Bash preserves its working directory and variables across turns in the VM.\n";

/// The version of the namespace's layout, `spec/namespace-v0.md`: what a
/// client finds at the root and in a session, and what each file means. It
/// is served as `version` at both, so a client can refuse a layout it does
/// not know.
pub(crate) const NAMESPACE_VERSION: &str = "ansi-namespace-v0";

/// Reads [`NAMESPACE_VERSION`] as one line.
pub(in crate::host) struct Version;

impl ansi_ninep::View for Version {
    fn read(&self) -> io::Result<Vec<u8>> {
        Ok(format!("{NAMESPACE_VERSION}\n").into_bytes())
    }
}

/// Reads the host clock as a newline-terminated RFC 3339 timestamp in UTC.
pub(in crate::host) struct Now;

impl ansi_ninep::View for Now {
    fn read(&self) -> io::Result<Vec<u8>> {
        let now = chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Nanos, true);
        Ok(format!("{now}\n").into_bytes())
    }
}

pub(in crate::host) struct Namespace {
    pub(in crate::host) server: ansi_ninep::Server,
    _directory: tempfile::TempDir,
    pub(in crate::host) actors: Mutex<BTreeMap<String, Actor>>,
    mounts: Mutex<Option<MountFactory>>,
    context_backend: Mutex<Option<super::context::ContextBackend>>,
}

/// Names the entries every session's actor gets beside its help and tools,
/// given the session id.
pub(in crate::host) type MountFactory =
    Arc<dyn Fn(&str) -> Vec<(String, ansi_ninep::Entry)> + Send + Sync>;
pub(in crate::host) struct Actor {
    pub(in crate::host) binding: String,
    pub(in crate::host) services: BTreeMap<(String, String), Arc<JournaledService>>,
    mcp_services: BTreeSet<(String, String)>,
    context: Arc<super::context::ContextView>,
    events: Arc<super::events::EventsView>,
    bins: Option<Arc<super::bins::BinDirectory>>,
    evidence: Option<Arc<super::evidence::EvidenceDirectory>>,
}

impl Namespace {
    /// Mounts or updates a session's optional read-only `/agent/evidence`
    /// directory used by `ansi learn`. Leaves default sessions untouched.
    pub(in crate::host) fn configure_evidence(
        &self,
        id: &str,
        files: BTreeMap<String, Arc<[u8]>>,
    ) -> io::Result<()> {
        let mut actors = self.actors.lock().map_err(poison)?;
        if files.is_empty() {
            if let Some(dir) = actors.get(id).and_then(|actor| actor.evidence.as_ref()) {
                dir.replace(BTreeMap::new())?;
            }
            return Ok(());
        }
        let actor = self.actor(&mut actors, id)?;
        if let Some(dir) = &actor.evidence {
            return dir.replace(files);
        }
        let dir = Arc::new(super::evidence::EvidenceDirectory::new(files));
        self.server.mount(
            &actor.binding,
            "evidence",
            ansi_ninep::Entry::Directory(dir.clone()),
        )?;
        actor.evidence = Some(dir);
        Ok(())
    }
    /// Mounts or updates a session's optional read-only `/agent/bin` directory.
    ///
    /// Leaves the actor untouched when `entries` is empty and no `bin` mount
    /// exists yet, keeping default sessions aligned with `spec/namespace-v0.md`.
    pub(in crate::host) fn configure_bins(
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
    pub(in crate::host) fn begin_events(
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
    pub(in crate::host) fn take_staged_events(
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

    /// Drops staged `/events/` controls when a turn fails, cancels, or conflicts.
    pub(in crate::host) fn clear_events(&self, id: &str) -> io::Result<()> {
        let events = {
            let actors = self.actors.lock().map_err(poison)?;
            actors.get(id).map(|actor| Arc::clone(&actor.events))
        };
        match events {
            Some(events) => events.clear_staged(),
            None => Ok(()),
        }
    }

    /// Updates a session's context without exposing it through other sessions.
    pub(in crate::host) fn publish_context(
        &self,
        id: &str,
        prompt: &ansi_agent::PromptBuild,
        invocation: &ansi_agent::AgentInvocation,
    ) -> io::Result<()> {
        let context = {
            let mut actors = self.actors.lock().map_err(poison)?;
            Arc::clone(&self.actor(&mut actors, id)?.context)
        };
        context.publish(prompt, invocation)
    }

    /// Attaches the runtime actor mailbox and read-only journal pool to every
    /// present and future session's `/context/` service.
    pub(in crate::host) fn set_context_backend(
        &self,
        backend: super::context::ContextBackend,
    ) -> io::Result<()> {
        *self.context_backend.lock().map_err(poison)? = Some(backend.clone());
        let actors = self.actors.lock().map_err(poison)?;
        for actor in actors.values() {
            actor.context.set_backend(backend.clone())?;
        }
        Ok(())
    }

    /// Loads durable context overlay state and active run metadata for a
    /// session before its agent loop starts.
    pub(in crate::host) fn begin_context(
        &self,
        id: &str,
        state: ansi_agent::ContextState,
        meta: super::context::ContextRunMeta,
    ) -> io::Result<()> {
        let context = {
            let mut actors = self.actors.lock().map_err(poison)?;
            Arc::clone(&self.actor(&mut actors, id)?.context)
        };
        context.begin_run(state, meta)
    }

    /// Reads the latest active context overlay for a session.
    pub(in crate::host) fn context_state(&self, id: &str) -> io::Result<ansi_agent::ContextState> {
        let context = {
            let mut actors = self.actors.lock().map_err(poison)?;
            Arc::clone(&self.actor(&mut actors, id)?.context)
        };
        context.context_state()
    }

    pub(in crate::host) fn has_services(&self, id: &str) -> io::Result<bool> {
        Ok(self
            .actors
            .lock()
            .map_err(poison)?
            .get(id)
            .is_some_and(|actor| !actor.services.is_empty()))
    }
    pub(in crate::host) fn shared(database: &Path) -> io::Result<Arc<Self>> {
        static NAMESPACES: OnceLock<Mutex<BTreeMap<PathBuf, Weak<Namespace>>>> = OnceLock::new();
        let database = std::path::absolute(database)?;
        let database = if database.exists() {
            std::fs::canonicalize(database)?
        } else {
            let parent = database
                .parent()
                .ok_or_else(|| io::Error::other("database has no parent"))?;
            let name = database
                .file_name()
                .ok_or_else(|| io::Error::other("database has no name"))?;
            std::fs::canonicalize(parent)?.join(name)
        };
        let mut namespaces = NAMESPACES
            .get_or_init(Mutex::default)
            .lock()
            .map_err(poison)?;
        if let Some(namespace) = namespaces.get(&database).and_then(Weak::upgrade) {
            return Ok(namespace);
        }
        let directory = tempfile::Builder::new()
            .prefix("ansi-9p-")
            .tempdir_in("/tmp")?;
        let namespace = Arc::new(Self {
            server: ansi_ninep::Server::bind(directory.path().join("view.sock"))?,
            _directory: directory,
            actors: Mutex::default(),
            mounts: Mutex::new(None),
            context_backend: Mutex::new(None),
        });
        namespaces.insert(database, Arc::downgrade(&namespace));
        Ok(namespace)
    }

    /// Serves this namespace on a second socket where a client attaches by
    /// session id and lands in that session's actor, created on the way if
    /// the session has none yet: a frontend's first turn names a session
    /// that does not exist until the turn is queued.
    pub(in crate::host) fn serve(
        self: &Arc<Self>,
        path: &Path,
    ) -> io::Result<ansi_ninep::Listener> {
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

    /// Gives every actor, present and future, the entries `mounts` names.
    pub(in crate::host) fn set_mounts(&self, mounts: MountFactory) -> io::Result<()> {
        let actors = self.actors.lock().map_err(poison)?;
        for (id, actor) in actors.iter() {
            for (name, entry) in mounts(id) {
                self.server.mount(&actor.binding, &name, entry)?;
            }
        }
        *self.mounts.lock().map_err(poison)? = Some(mounts);
        Ok(())
    }

    pub(in crate::host) fn binding(&self, id: &str) -> io::Result<String> {
        let mut actors = self.actors.lock().map_err(poison)?;
        Ok(self.actor(&mut actors, id)?.binding.clone())
    }
    pub(in crate::host) fn resolve(&self, id: &str) -> io::Result<String> {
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
            self.server
                .mount(&binding, "now", ansi_ninep::Entry::View(Arc::new(Now)))?;
            self.server.mount(
                &binding,
                "version",
                ansi_ninep::Entry::View(Arc::new(Version)),
            )?;
            let mounts = self.mounts.lock().map_err(poison)?.clone();
            if let Some(mounts) = mounts {
                for (name, entry) in mounts(id) {
                    self.server.mount(&binding, &name, entry)?;
                }
            }
            actors.insert(
                id.to_owned(),
                Actor {
                    binding,
                    services: BTreeMap::new(),
                    mcp_services: BTreeSet::new(),
                    context,
                    events,
                    bins: None,
                    evidence: None,
                },
            );
        }
        actors
            .get_mut(id)
            .ok_or_else(|| io::Error::other("actor was not created"))
    }

    pub(in crate::host) fn configure_tool(
        &self,
        group: &str,
        name: &str,
        context: Context,
        operation: Option<Arc<dyn Operation>>,
    ) -> io::Result<()> {
        let mut actors = self.actors.lock().map_err(super::poison)?;
        let actor = self.actor(&mut actors, &context.session)?;
        let key = (group.to_owned(), name.to_owned());
        if let Some(service) = actor.services.get(&key) {
            service.configure(operation.map(|operation| (context, operation)));
            return Ok(());
        }
        let Some(operation) = operation else {
            return Ok(());
        };
        let service = Arc::new(JournaledService::new(
            format!("{group}/{name}"),
            context,
            operation,
        ));
        self.server
            .add_service(&actor.binding, group, name, service.clone())?;
        actor.services.insert(key, service);
        Ok(())
    }

    pub(in crate::host) fn configure_mcp(
        &self,
        context: Context,
        tools: Vec<crate::host::plugins::service::MountedTool>,
    ) -> io::Result<()> {
        {
            let mut actors = self.actors.lock().map_err(super::poison)?;
            let actor = self.actor(&mut actors, &context.session)?;
            for key in &actor.mcp_services {
                if let Some(service) = actor.services.get(key) {
                    service.configure(None);
                }
            }
        }
        for tool in tools {
            if tool.server == "web" && tool.tool == "search" {
                return Err(io::Error::new(
                    io::ErrorKind::AlreadyExists,
                    "MCP tool collides with native web/search",
                ));
            }
            self.configure_tool(
                &tool.server,
                &tool.tool,
                context.clone(),
                Some(tool.operation),
            )?;
            let mut actors = self.actors.lock().map_err(super::poison)?;
            self.actor(&mut actors, &context.session)?
                .mcp_services
                .insert((tool.server, tool.tool));
        }
        Ok(())
    }
}
