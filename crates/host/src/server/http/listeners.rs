//! Supervises installed plugin `listener` child processes during `ansi serve`.
//!
//! Each listener receives `ANSI_URL`, optional `ANSI_TOKEN`, optional
//! `ANSI_HOOK_SOCKET` (when `listener.http == true`), and any host environment
//! variables declared in `listener.env`. Dropping or shutting down the
//! supervisor terminates every child and removes its hook socket.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};

use crate::RuntimeError;
use crate::plugins::InstalledPlugin;

pub(super) struct ListenerSupervisor {
    children: Vec<(String, Child)>,
    hook_sockets: BTreeMap<String, PathBuf>,
}

impl ListenerSupervisor {
    pub(super) fn spawn(
        plugins: &[InstalledPlugin],
        workspace: &Path,
        socket_dir: &Path,
        ansi_url: &str,
        ansi_token: Option<&str>,
    ) -> Result<Self, RuntimeError> {
        let mut children = Vec::new();
        let mut hook_sockets = BTreeMap::new();

        for plugin in plugins {
            let Some(listener) = &plugin.manifest.listener else {
                continue;
            };
            let name = plugin.manifest.name.as_str().to_owned();
            let hook_socket = if listener.http {
                let path = socket_dir.join(format!("hook-{name}.sock"));
                let _ = std::fs::remove_file(&path);
                hook_sockets.insert(name.clone(), path.clone());
                Some(path)
            } else {
                None
            };

            let mut cmd = Command::new(&listener.command[0]);
            cmd.args(&listener.command[1..])
                .current_dir(workspace)
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::inherit())
                .env_clear()
                .env("ANSI_URL", ansi_url);
            if let Some(path) = std::env::var_os("PATH") {
                cmd.env("PATH", path);
            }
            if let Some(home) = std::env::var_os("HOME") {
                cmd.env("HOME", home);
            }
            if let Some(token) = ansi_token {
                cmd.env("ANSI_TOKEN", token);
            }
            if let Some(socket) = &hook_socket {
                cmd.env("ANSI_HOOK_SOCKET", socket);
            }
            for env_name in &listener.env {
                if let Some(value) = std::env::var_os(env_name) {
                    cmd.env(env_name, value);
                }
            }
            let child = cmd.spawn().map_err(|error| {
                RuntimeError::new(format!("cannot spawn listener for plugin {name}: {error}"))
            })?;
            children.push((name, child));
        }

        Ok(Self {
            children,
            hook_sockets,
        })
    }

    pub(super) fn hook_sockets(&self) -> BTreeMap<String, PathBuf> {
        self.hook_sockets.clone()
    }

    pub(super) fn shutdown(&mut self) {
        for (_name, mut child) in self.children.drain(..) {
            let _ = child.kill();
            let _ = child.wait();
        }
        for path in self.hook_sockets.values() {
            let _ = std::fs::remove_file(path);
        }
        self.hook_sockets.clear();
    }
}

impl Drop for ListenerSupervisor {
    fn drop(&mut self) {
        self.shutdown();
    }
}
