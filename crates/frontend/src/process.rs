//! Starts an ephemeral runtime. Only startup data and lifetime cross the pipes.
//! All session operations use the same namespace as detached clients.
use crate::{ProjectRevision, interactive::LocalRuntime, lifecycle::RuntimePaths, runtime_command};
use std::io::{self, BufRead, BufReader, Write};
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Stdio};

/// Owns a session-only child until the frontend closes its input pipe.
pub struct RuntimeProcess {
    child: Child,
    socket: PathBuf,
}

impl RuntimeProcess {
    fn launch(workspace: &Path, database: &Path, revision: ProjectRevision) -> io::Result<Self> {
        let paths = RuntimePaths::for_database(database)?;
        let child = runtime_command()?
            .arg("local")
            .arg(workspace)
            .arg(database)
            .process_group(0)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()?;
        let mut owner = Self {
            child,
            socket: paths.socket().to_owned(),
        };
        let input = owner
            .child
            .stdin
            .as_mut()
            .ok_or_else(|| io::Error::other("missing runtime input"))?;
        serde_json::to_writer(&mut *input, &revision)?;
        input.write_all(b"\n")?;
        let output = owner
            .child
            .stdout
            .take()
            .ok_or_else(|| io::Error::other("missing runtime output"))?;
        let mut line = String::new();
        BufReader::new(output).read_line(&mut line)?;
        if line != "ready\n" {
            return Err(io::Error::other("session runtime failed to start"));
        }
        Ok(owner)
    }

    fn stop(&mut self) -> io::Result<()> {
        drop(self.child.stdin.take());
        let status = self.child.wait()?;
        if !status.success() {
            return Err(io::Error::other(format!(
                "session runtime exited with {status}"
            )));
        }
        Ok(())
    }
}

impl LocalRuntime for RuntimeProcess {
    fn start(workspace: &Path, database: &Path, revision: ProjectRevision) -> Result<Self, String> {
        Self::launch(workspace, database, revision)
            .map_err(|error| format!("cannot start sibling ansi-runtime: {error}"))
    }
    fn socket(&self) -> &Path {
        &self.socket
    }
    fn shutdown(mut self) -> Result<(), String> {
        self.stop().map_err(|error| error.to_string())
    }
}

impl Drop for RuntimeProcess {
    fn drop(&mut self) {
        if self.child.stdin.is_some() {
            let _stopped = self.stop();
        }
    }
}
