//! Attaches interpreter process requests to the controlling terminal.
//!
//! Human shells, Git diff, and the pager inherit the terminal, so the host
//! probes interactivity once at construction and refuses those attachments
//! when either standard stream is redirected.

use std::collections::BTreeMap;
use std::env;
use std::io::{self, IsTerminal, Write as _};
use std::path::{Path, PathBuf};
use std::process::{Command, ExitStatus, Stdio};

use crate::interpreter::{
    HostError, HostProcessStatus, InterpreterHost, InterpreterInspection, UserShellInvocation,
};

use super::inspection::render_inspection;

/// Connects interpreter process requests to an interactive terminal.
#[derive(Clone, Copy, Debug)]
pub struct TerminalHost {
    interactive: bool,
}

impl TerminalHost {
    /// Creates a host backed by the current process terminal.
    #[must_use]
    pub fn new() -> Self {
        Self {
            interactive: io::stdin().is_terminal() && io::stdout().is_terminal(),
        }
    }

    fn require_interactive(&self, message: &str) -> Result<(), HostError> {
        if self.interactive {
            return Ok(());
        }
        Err(HostError::new(message))
    }
}

impl Default for TerminalHost {
    fn default() -> Self {
        Self::new()
    }
}

/// The dim attribute the renderer gives tool results and captured output.
const MUTED: &str = "\x1b[2m";
/// Restores the terminal's default attributes.
const RESET: &str = "\x1b[0m";

impl InterpreterHost for TerminalHost {
    fn shell_program(&self) -> PathBuf {
        configured_shell()
    }

    fn run_shell(
        &mut self,
        invocation: &UserShellInvocation,
        workspace_root: &Path,
        environment: &BTreeMap<String, String>,
    ) -> Result<HostProcessStatus, HostError> {
        self.require_interactive(
            "`!` requires an interactive terminal; use `!!command` to capture output",
        )?;
        let mut process = Command::new(configured_shell());
        process.envs(environment);
        let muted = match invocation {
            UserShellInvocation::Interactive => false,
            UserShellInvocation::Command(command) => {
                process.arg("-ic").arg(command);
                true
            }
        };
        if muted {
            println!();
            print!("{MUTED}");
        }
        let status = run_inherited_process(process, workspace_root, "start configured shell");
        if muted {
            print!("{RESET}");
            let _flushed = io::stdout().flush();
        }
        Ok(process_status(status?))
    }

    fn can_show_workspace_diff(&self) -> bool {
        self.interactive
    }

    fn show_workspace_diff(
        &mut self,
        workspace_root: &Path,
    ) -> Result<HostProcessStatus, HostError> {
        self.require_interactive("attached workspace diff requires an interactive terminal")?;
        require_git_repository(workspace_root)?;
        let mut process = Command::new("git");
        process.args(["diff", "--"]);
        let status = run_inherited_process(process, workspace_root, "start git diff")?;
        Ok(process_status(status))
    }

    fn present_inspection(
        &mut self,
        inspection: &InterpreterInspection,
    ) -> Result<bool, HostError> {
        if !pages(inspection) || !self.interactive {
            return Ok(false);
        }
        let Ok(pager) = env::var("PAGER") else {
            return Ok(false);
        };
        let pager = shell_words::split(&pager)
            .map_err(|error| HostError::new(format!("could not parse PAGER: {error}")))?;
        let Some((program, arguments)) = pager.split_first() else {
            return Ok(false);
        };
        let mut child = Command::new(program)
            .args(arguments)
            .stdin(Stdio::piped())
            .stdout(Stdio::inherit())
            .stderr(Stdio::inherit())
            .spawn()
            .map_err(|error| host_error("start configured pager", error))?;
        let Some(mut input) = child.stdin.take() else {
            return Err(HostError::new("configured pager did not expose stdin"));
        };
        let inspection = render_inspection(inspection);
        input
            .write_all(inspection.as_bytes())
            .map_err(|error| host_error("write to configured pager", error))?;
        drop(input);
        child
            .wait()
            .map_err(|error| host_error("wait for configured pager", error))?;
        Ok(true)
    }
}

/// Says which inspections are long enough to deserve the pager.
fn pages(inspection: &InterpreterInspection) -> bool {
    match inspection {
        InterpreterInspection::History(_)
        | InterpreterInspection::CommandOutput(_)
        | InterpreterInspection::Context(_)
        | InterpreterInspection::Request(_)
        | InterpreterInspection::RequestDiff {
            before: _,
            after: _,
        } => true,
        InterpreterInspection::Turn(_)
        | InterpreterInspection::Skills(_)
        | InterpreterInspection::Sessions(_) => false,
    }
}

/// Refuses the attached diff outside a repository, where `git diff` would
/// otherwise print its `--no-index` usage instead of a diff.
fn require_git_repository(workspace_root: &Path) -> Result<(), HostError> {
    let output = Command::new("git")
        .args(["rev-parse", "--is-inside-work-tree"])
        .current_dir(workspace_root)
        .stdin(Stdio::null())
        .output()
        .map_err(|error| host_error("start git", error))?;
    if output.status.success() {
        return Ok(());
    }
    Err(HostError::new("workspace is not a git repository"))
}

fn configured_shell() -> PathBuf {
    let Some(shell) = env::var_os("SHELL") else {
        return PathBuf::from("/bin/sh");
    };
    if shell.is_empty() {
        return PathBuf::from("/bin/sh");
    }
    PathBuf::from(shell)
}

fn run_inherited_process(
    mut command: Command,
    workspace_root: &Path,
    operation: &str,
) -> Result<ExitStatus, HostError> {
    io::stdout()
        .flush()
        .map_err(|error| host_error("flush stdout", error))?;
    io::stderr()
        .flush()
        .map_err(|error| host_error("flush stderr", error))?;
    let status = command
        .current_dir(workspace_root)
        .stdin(Stdio::inherit())
        .stdout(Stdio::inherit())
        .stderr(Stdio::inherit())
        .status()
        .map_err(|error| host_error(operation, error))?;
    reclaim_terminal();
    Ok(status)
}

/// Takes the terminal's foreground back after an interactive shell.
///
/// A job-controlling shell moves the terminal's foreground process group to
/// the jobs it runs and leaves it there when it exits. Left in the
/// background, ansi would be stopped with SIGTTOU the moment it touched the
/// terminal to redraw its prompt. With SIGTTOU blocked, the call succeeds
/// from the background and sends no signal.
fn reclaim_terminal() {
    use nix::sys::signal::{SigSet, SigmaskHow, Signal, sigprocmask};
    use nix::unistd::{getpgrp, tcsetpgrp};

    let stdin = io::stdin();
    if !stdin.is_terminal() {
        return;
    }
    let mut blocked = SigSet::empty();
    blocked.add(Signal::SIGTTOU);
    let mut previous = SigSet::empty();
    if sigprocmask(SigmaskHow::SIG_BLOCK, Some(&blocked), Some(&mut previous)).is_err() {
        return;
    }
    let _taken = tcsetpgrp(&stdin, getpgrp());
    let _restored = sigprocmask(SigmaskHow::SIG_SETMASK, Some(&previous), None);
}

fn process_status(status: ExitStatus) -> HostProcessStatus {
    HostProcessStatus::new(status.success(), status.code())
}

fn host_error(operation: &str, error: io::Error) -> HostError {
    HostError::new(format!("could not {operation}: {error}"))
}

#[cfg(test)]
mod tests {
    use std::process::Command;

    use tempfile::TempDir;

    use super::require_git_repository;

    #[test]
    fn attached_diff_is_refused_outside_a_git_repository() {
        let workspace = TempDir::new().unwrap();

        let error = require_git_repository(workspace.path()).unwrap_err();

        assert_eq!(error.to_string(), "workspace is not a git repository");
    }

    #[test]
    fn attached_diff_is_allowed_inside_a_git_repository() {
        let workspace = TempDir::new().unwrap();
        let status = Command::new("git")
            .args(["init", "-q"])
            .current_dir(workspace.path())
            .status()
            .unwrap();
        assert!(status.success());

        assert!(require_git_repository(workspace.path()).is_ok());
    }
}
