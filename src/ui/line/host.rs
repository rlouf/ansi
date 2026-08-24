use std::env;
use std::io::{self, IsTerminal, Write as _};
use std::path::{Path, PathBuf};
use std::process::{Command, ExitStatus, Stdio};

use crate::interpreter::{HostError, HostProcessStatus, InterpreterHost, InterpreterInspection};
use crate::runtime::agent::UserShellInvocation;

/// Connects interpreter process requests to an interactive terminal.
#[derive(Clone, Copy, Debug, Default)]
pub struct TerminalHost;

impl TerminalHost {
    /// Creates a host backed by the current process terminal.
    #[must_use]
    pub const fn new() -> Self {
        Self
    }
}

impl InterpreterHost for TerminalHost {
    fn shell_program(&self) -> PathBuf {
        configured_shell()
    }

    fn run_shell(
        &mut self,
        invocation: &UserShellInvocation,
        workspace_root: &Path,
    ) -> Result<HostProcessStatus, HostError> {
        require_interactive_terminal(
            "`!` requires an interactive terminal; use `!!command` to capture output",
        )?;
        let mut process = Command::new(configured_shell());
        match invocation {
            UserShellInvocation::Interactive => {}
            UserShellInvocation::Command(command) => {
                process.arg("-ic").arg(command);
            }
        }
        let status = run_inherited_process(process, workspace_root, "start configured shell")?;
        Ok(process_status(status))
    }

    fn can_show_workspace_diff(&self) -> bool {
        io::stdin().is_terminal() && io::stdout().is_terminal()
    }

    fn show_workspace_diff(
        &mut self,
        workspace_root: &Path,
    ) -> Result<HostProcessStatus, HostError> {
        require_interactive_terminal("attached workspace diff requires an interactive terminal")?;
        let mut process = Command::new("git");
        process.args(["diff", "--"]);
        let status = run_inherited_process(process, workspace_root, "start git diff")?;
        Ok(process_status(status))
    }

    fn present_inspection(
        &mut self,
        inspection: &InterpreterInspection,
    ) -> Result<bool, HostError> {
        if matches!(
            inspection,
            InterpreterInspection::Turn(_)
                | InterpreterInspection::Skills(_)
                | InterpreterInspection::Sessions(_)
        ) {
            return Ok(false);
        }
        if !io::stdin().is_terminal() || !io::stdout().is_terminal() {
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
        let inspection = super::inspection::render_inspection(inspection);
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

fn configured_shell() -> PathBuf {
    let Some(shell) = env::var_os("SHELL") else {
        return PathBuf::from("/bin/sh");
    };
    if shell.is_empty() {
        return PathBuf::from("/bin/sh");
    }
    PathBuf::from(shell)
}

fn require_interactive_terminal(message: &str) -> Result<(), HostError> {
    if io::stdin().is_terminal() && io::stdout().is_terminal() {
        return Ok(());
    }
    Err(HostError::new(message))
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
    command
        .current_dir(workspace_root)
        .stdin(Stdio::inherit())
        .stdout(Stdio::inherit())
        .stderr(Stdio::inherit())
        .status()
        .map_err(|error| host_error(operation, error))
}

fn process_status(status: ExitStatus) -> HostProcessStatus {
    HostProcessStatus::new(status.success(), status.code())
}

fn host_error(operation: &str, error: io::Error) -> HostError {
    HostError::new(format!("could not {operation}: {error}"))
}
