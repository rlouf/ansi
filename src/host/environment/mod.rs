//! Composes actor filesystems and shell execution for one host runtime.

mod tests;

use super::services::{Context, JournaledService, Operation};
use super::shell_backend::ShellBackend;
use ansi_executor::{AbortSignal, CommandOutput};
use std::collections::BTreeMap;
use std::io;
use std::path::Path;
use std::sync::{Arc, Mutex};
use std::time::Duration;

const HELP: &str = "ANSI environment\n\n/workspace is your writable project. Bash starts there and preserves its working directory and variables across calls and model turns while this host is alive. /tmp is private scratch space. jq, rg (ripgrep), fd, ast-grep (also sg), and Python 3 are available. /self identifies this actor. Read /skills/help and /tools/help for available capabilities. Use call SERVICE JSON (or call -o FILE --key KEY SERVICE JSON) for tools listed under /tools; credentials stay on the host. No host CLI, plugin socket, or direct network is available. If a command terminates the shell, its state is lost; the next call opens a fresh shell.\n";

pub(crate) struct Environment {
    terminal: Mutex<Option<super::terminal::Server>>,
    shell: Arc<ShellBackend>,
    server: ansi_ninep::Server,
    _directory: tempfile::TempDir,
    actors: Mutex<BTreeMap<String, Actor>>,
}

struct Actor {
    binding: String,
    services: BTreeMap<(String, String), Arc<JournaledService>>,
}

impl Environment {
    pub(crate) fn from_environment() -> io::Result<Option<Arc<Self>>> {
        if std::env::var_os("ANSI_SHELL_CONTROLLER").is_none() {
            return Ok(None);
        }
        let directory = tempfile::Builder::new()
            .prefix("ansi-9p-")
            .tempdir_in("/tmp")?;
        let server = ansi_ninep::Server::bind(directory.path().join("view.sock"))?;
        let Some(shell) = ShellBackend::from_environment(server.socket().to_owned())? else {
            return Ok(None);
        };
        Ok(Some(Arc::new(Self {
            terminal: Mutex::new(None),
            shell,
            server,
            _directory: directory,
            actors: Mutex::default(),
        })))
    }

    pub(super) fn serve_terminal(self: &Arc<Self>, database: &Path) -> io::Result<()> {
        *self.terminal.lock().map_err(super::services::poison)? = Some(
            super::terminal::Server::start(Arc::downgrade(self), database)?,
        );
        Ok(())
    }
    pub(super) fn terminal_binding(&self, id: &str) -> io::Result<(Arc<ShellBackend>, String)> {
        let actors = self.actors.lock().map_err(super::services::poison)?;
        if let Some(actor) = actors.get(id) {
            return Ok((Arc::clone(&self.shell), actor.binding.clone()));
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
        let binding =
            found.ok_or_else(|| io::Error::other("session has no shell in this runtime"))?;
        Ok((Arc::clone(&self.shell), binding))
    }

    fn actor<'a>(
        &self,
        actors: &'a mut BTreeMap<String, Actor>,
        id: &str,
    ) -> io::Result<&'a mut Actor> {
        if !actors.contains_key(id) {
            let binding = format!("p-{}", uuid::Uuid::new_v4());
            self.server.add_actor(&binding, HELP)?;
            actors.insert(
                id.to_owned(),
                Actor {
                    binding,
                    services: BTreeMap::new(),
                },
            );
        }
        actors
            .get_mut(id)
            .ok_or_else(|| io::Error::other("actor was not created"))
    }

    pub(super) fn configure_tool(
        &self,
        group: &str,
        name: &str,
        context: Context,
        operation: Option<Arc<dyn Operation>>,
    ) -> io::Result<()> {
        let mut actors = self.actors.lock().map_err(super::services::poison)?;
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

    pub(crate) fn run(
        &self,
        id: &str,
        directory: &Path,
        command: &str,
        timeout: Duration,
        abort: &dyn AbortSignal,
        started: &mut dyn FnMut() -> io::Result<()>,
    ) -> io::Result<CommandOutput> {
        let binding = {
            let mut actors = self.actors.lock().map_err(super::services::poison)?;
            self.actor(&mut actors, id)?.binding.clone()
        };
        self.shell
            .run(&binding, directory, command, timeout, abort, started)
    }
}
