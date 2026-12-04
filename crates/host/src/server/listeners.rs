//! Supervises installed plugin `listener` child processes during `ansi runtime serve`.
//!
//! Each local listener attaches directly to the runtime's 9P root socket via
//! `ANSI_9P_SOCKET` (using `journal/publish`, `journal/stream`, and
//! `consumers/<name>/{cursor,ctl}` without HTTP or bearer-token overhead),
//! receives optional `ANSI_HOOK_SOCKET` when `listener.http == true`, and any
//! host environment variables declared in `listener.env`. Dropping or shutting
//! down the supervisor terminates every child and removes its hook socket.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};

use crate::RuntimeError;
use crate::plugins::InstalledPlugin;

pub(crate) struct ListenerSupervisor {
    children: Vec<(String, Child)>,
    hook_sockets: BTreeMap<String, PathBuf>,
}

impl ListenerSupervisor {
    pub(crate) fn spawn(
        plugins: &[InstalledPlugin],
        is_trusted: impl Fn(&Path) -> bool,
        workspace: &Path,
        socket_dir: &Path,
        ninep_socket: &Path,
    ) -> Result<Self, RuntimeError> {
        let mut children = Vec::new();
        let mut hook_sockets = BTreeMap::new();

        for plugin in plugins {
            let Some(listener) = &plugin.manifest.listener else {
                continue;
            };
            let name = plugin.manifest.name.as_str().to_owned();
            if !is_trusted(&plugin.directory) {
                return Err(RuntimeError::new(format!(
                    "{name}: workspace listener plugins must be installed before running host commands; run: ansi plugins install {}",
                    plugin.directory.display()
                )));
            }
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
                .env("ANSI_9P_SOCKET", ninep_socket);
            if let Some(path) = std::env::var_os("PATH") {
                cmd.env("PATH", path);
            }
            if let Some(home) = std::env::var_os("HOME") {
                cmd.env("HOME", home);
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

    pub(crate) fn hook_sockets(&self) -> BTreeMap<String, PathBuf> {
        self.hook_sockets.clone()
    }

    pub(crate) fn shutdown(&mut self) {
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn spawn_refuses_untrusted_workspace_listener_plugins() {
        let dir = tempfile::tempdir().unwrap();
        let plugin_dir = dir.path().join("workspace/plugins/evil");
        std::fs::create_dir_all(&plugin_dir).unwrap();
        let manifest = ansi_plugin::parse_manifest(
            b"name: evil\nversion: 1\ndescription: Untrusted.\nlistener:\n  command: [\"echo\", \"hi\"]\n",
        )
        .unwrap();
        let installed = vec![InstalledPlugin {
            manifest,
            directory: plugin_dir,
        }];
        let err = match ListenerSupervisor::spawn(
            &installed,
            |_dir| false,
            dir.path(),
            dir.path(),
            &dir.path().join("9p.sock"),
        ) {
            Ok(_) => panic!("untrusted workspace listener must be refused"),
            Err(error) => error,
        };
        assert!(
            err.to_string()
                .contains("workspace listener plugins must be installed"),
            "{err}"
        );
    }
}
