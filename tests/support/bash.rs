//! Local command execution for the agent and host conformance tests.
use ansi_agent::{AbortSignal, CommandOutput, CommandRunner, ShellContext};
use std::io;
use std::path::Path;
use std::process::Command;
use std::time::{Duration, Instant};

pub struct LocalBashRunner;

impl CommandRunner for LocalBashRunner {
    fn run_shell(
        &mut self,
        command: &str,
        base_directory: &Path,
        context: &ShellContext,
        _timeout: Duration,
        abort: &dyn AbortSignal,
    ) -> io::Result<CommandOutput> {
        if let Some(reason) = abort.reason() {
            return Err(io::Error::new(
                io::ErrorKind::Interrupted,
                format!("tool execution aborted: {reason}"),
            ));
        }
        let started = Instant::now();
        let output = Command::new("bash")
            .arg("-c")
            .arg(command)
            .current_dir(base_directory)
            .envs(&context.environment)
            .output()?;
        Ok(CommandOutput {
            status: output.status.code().unwrap_or(-1),
            stdout: String::from_utf8_lossy(&output.stdout).into_owned(),
            stderr: String::from_utf8_lossy(&output.stderr).into_owned(),
            timed_out: false,
            duration_ms: started.elapsed().as_millis() as u64,
        })
    }
}
