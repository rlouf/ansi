//! A local launcher exchanges only startup settings and a pinned binding.
//! Prompts, history, cancellation and progress always travel over 9P.
use super::{Endpoint, Runtime, Session, invalid};
use serde::{Deserialize, Serialize};
use std::io::{self, BufRead, BufReader, Write};
use std::num::NonZeroUsize;
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};

/// Resolves a local store from the explicit path, environment or home directory.
pub fn database_path(explicit: Option<PathBuf>) -> Result<PathBuf, &'static str> {
    if let Some(path) =
        explicit.or_else(|| std::env::var_os("ANSI_SESSION_STORE").map(PathBuf::from))
    {
        return Ok(path);
    }
    let home = std::env::var_os("HOME")
        .ok_or("HOME is not set; pass --session-store to choose the runtime database")?;
    Ok(PathBuf::from(home).join(".ansi/ansi.sqlite"))
}

/// Local options understood by the runtime launcher.
#[derive(Serialize, Deserialize)]
pub struct Prepare {
    pub workspace: PathBuf,
    /// The runtime owns temporary storage when this is absent.
    pub database: Option<PathBuf>,
    pub agent: Option<String>,
    pub model: Option<String>,
    pub max_steps: Option<NonZeroUsize>,
    pub resume: Option<String>,
}

/// The launcher resolves these values against the local project.
#[derive(Serialize, Deserialize)]
pub struct Prepared {
    pub socket: PathBuf,
    pub id: String,
    pub agent: String,
    pub revision: String,
}
pub(super) struct Binding {
    pub revision: String,
    pub cwd: PathBuf,
    pub frontend: String,
}

/// Holds the private runtime open until the last client closes its launch pipe.
pub struct Owner(Child);
impl Drop for Owner {
    fn drop(&mut self) {
        drop(self.0.stdin.take());
        let _status = self.0.wait();
    }
}

fn launcher() -> io::Result<Command> {
    let mut command = Command::new(std::env::current_exe()?.with_file_name("ansi-runtime"));
    for key in [
        "ANSI_SESSION",
        "ANSI_AGENT_EXECUTION",
        "ANSI_PLUGIN_SOCKET",
        "ANSI_PLUGIN_TOKEN",
    ] {
        command.env_remove(key);
    }
    Ok(command)
}

/// Probes the existing lease without starting a runtime or opening SQLite.
pub fn discover(database: &Path) -> io::Result<Option<PathBuf>> {
    let output = launcher()?.arg("discover").arg(database).output()?;
    if !output.status.success() {
        return Err(io::Error::other(
            String::from_utf8_lossy(&output.stderr).into_owned(),
        ));
    }
    super::decode(&output.stdout)
}

impl Prepare {
    /// Prepares one local binding and connects to the runtime's public socket.
    pub fn open(self, owner: &mut Option<Owner>) -> io::Result<(Runtime, Session)> {
        if owner.is_none() {
            *owner = Some(Owner(
                launcher()?
                    .arg("prepare-session")
                    .process_group(0)
                    .stdin(Stdio::piped())
                    .stdout(Stdio::piped())
                    .spawn()?,
            ));
        }
        let child = owner.as_mut().expect("launcher started");
        let input = child
            .0
            .stdin
            .as_mut()
            .ok_or_else(|| invalid("missing launch pipe"))?;
        serde_json::to_writer(&mut *input, &self)?;
        input.write_all(b"\n")?;
        let output = child
            .0
            .stdout
            .as_mut()
            .ok_or_else(|| invalid("missing launch reply"))?;
        let mut line = String::new();
        BufReader::new(output).read_line(&mut line)?;
        if self.database.is_some() {
            *owner = None;
        }
        let reply: Result<Prepared, String> = serde_json::from_str(&line).map_err(invalid)?;
        let prepared = reply.map_err(io::Error::other)?;
        let runtime = Runtime::connect(Endpoint::Unix(prepared.socket))?;
        let session = Session {
            id: prepared.id,
            disconnected: Default::default(),
            agent: if self.resume.is_none() {
                Some(prepared.agent)
            } else {
                None
            },
            local: Some(Binding {
                revision: prepared.revision,
                cwd: self.workspace,
                frontend: format!("frontend-{}", uuid::Uuid::new_v4()),
            }),
        };
        Ok((runtime, session))
    }
}
