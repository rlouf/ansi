//! Runs one shell command behind a testable boundary, with a process-group
//! deadline and cooperative cancellation.

use std::io::{self, Read};
use std::path::Path;
use std::process::{Child, Command, ExitStatus, Stdio};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

#[cfg(unix)]
use std::os::unix::process::{CommandExt, ExitStatusExt};

use crate::{AbortSignal, ShellContext};

/// Carries one completed subprocess result without exposing process handles.
///
/// # Examples
///
/// ```
/// let output = ansi_executor::CommandOutput {
///     status: 0,
///     stdout: "done".to_owned(),
///     stderr: String::new(),
///     timed_out: false,
///     duration_ms: 1,
/// };
/// assert_eq!(output.status, 0);
/// ```
pub struct CommandOutput {
    /// Carries the process exit status or `-1` when no code was available.
    pub status: i32,
    /// Carries standard output decoded with replacement characters.
    pub stdout: String,
    /// Carries standard error decoded with replacement characters.
    pub stderr: String,
    /// Reports whether the process group exceeded its deadline.
    pub timed_out: bool,
    /// Reports elapsed monotonic time in whole milliseconds.
    pub duration_ms: u64,
}

/// Runs shells behind one testable boundary.
pub trait CommandRunner {
    /// Runs one shell command with a process-group deadline.
    ///
    /// # Examples
    ///
    /// ```no_run
    /// use std::path::Path;
    /// use std::time::Duration;
    /// use ansi_executor::{AbortReason, AbortSignal, CommandRunner, SystemCommandRunner};
    ///
    /// struct Active;
    /// impl AbortSignal for Active {
    ///     fn reason(&self) -> Option<AbortReason> { None }
    /// }
    ///
    /// let mut runner = SystemCommandRunner;
    /// let output = runner.run_shell(
    ///     "printf ok",
    ///     Path::new("."),
    ///     &ansi_executor::ShellContext::default(),
    ///     Duration::from_secs(1),
    ///     &Active,
    /// )?;
    /// assert!(!output.timed_out);
    /// # Ok::<(), std::io::Error>(())
    /// ```
    ///
    /// # Errors
    ///
    /// Returns [`io::Error`] when the shell cannot start, the process cannot be
    /// observed or terminated, or captured output cannot be read.
    fn run_shell(
        &mut self,
        command: &str,
        base_directory: &Path,
        context: &ShellContext,
        timeout: Duration,
        abort: &dyn AbortSignal,
    ) -> io::Result<CommandOutput>;
}

/// Runs shells through [`std::process::Command`].
///
/// # Examples
///
/// ```
/// let runner = ansi_executor::SystemCommandRunner;
/// let _ = runner;
/// ```
pub struct SystemCommandRunner;

impl SystemCommandRunner {
    /// Reports successful spawn so history does not mistake a failed launch for execution.
    ///
    /// # Errors
    ///
    /// Returns [`io::Error`] when execution or recording its start fails.
    pub fn run_shell_observed(
        &mut self,
        source: &str,
        base_directory: &Path,
        context: &ShellContext,
        timeout: Duration,
        abort: &dyn AbortSignal,
        started: &mut dyn FnMut() -> io::Result<()>,
    ) -> io::Result<CommandOutput> {
        run_shell_command(source, base_directory, context, timeout, abort, started)
    }
}

impl CommandRunner for SystemCommandRunner {
    fn run_shell(
        &mut self,
        command: &str,
        base_directory: &Path,
        context: &ShellContext,
        timeout: Duration,
        abort: &dyn AbortSignal,
    ) -> io::Result<CommandOutput> {
        run_shell_command(
            command,
            base_directory,
            context,
            timeout,
            abort,
            &mut || Ok(()),
        )
    }
}

/// Runs one command line under bash, the dialect models write, without the
/// user's dotfiles. Plugin credentials the host process holds for its own
/// shells never reach the child unless the context sets them, since the
/// child may be a model's shell that was granted nothing.
fn run_shell_command(
    source: &str,
    base_directory: &Path,
    context: &ShellContext,
    timeout: Duration,
    abort: &dyn AbortSignal,
    started: &mut dyn FnMut() -> io::Result<()>,
) -> io::Result<CommandOutput> {
    let mut command = Command::new("/bin/bash");
    command
        .arg("--noprofile")
        .arg("--norc")
        .arg("-c")
        .arg(source)
        .current_dir(base_directory);
    for (key, _value) in std::env::vars_os() {
        if key.to_string_lossy().starts_with("ANSI_PLUGIN_") {
            command.env_remove(key);
        }
    }
    for (key, value) in &context.environment {
        command.env(key, value);
    }
    run_command(command, Some(timeout), abort, started)
}

fn run_command(
    mut command: Command,
    timeout: Option<Duration>,
    abort: &dyn AbortSignal,
    on_started: &mut dyn FnMut() -> io::Result<()>,
) -> io::Result<CommandOutput> {
    if let Some(reason) = abort.reason() {
        return Err(interrupted(reason));
    }
    command
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    #[cfg(unix)]
    command.process_group(0);
    let started = Instant::now();
    let mut child = command.spawn()?;
    if let Err(error) = on_started() {
        let _killed = kill_process_group(&mut child);
        let _waited = child.wait();
        return Err(error);
    }
    let stdout = child
        .stdout
        .take()
        .ok_or_else(|| io::Error::other("shell stdout was not captured"))?;
    let stderr = child
        .stderr
        .take()
        .ok_or_else(|| io::Error::other("shell stderr was not captured"))?;
    let stdout = read_output(stdout);
    let stderr = read_output(stderr);
    let stop = wait_for_process(&mut child, &stdout, &stderr, started, timeout, abort)?;
    let stdout = join_output(stdout)?;
    let stderr = join_output(stderr)?;
    let (status, timed_out) = match stop {
        ProcessStop::Completed(status) => (status, false),
        ProcessStop::TimedOut(status) => (status, true),
        ProcessStop::Aborted(reason) => return Err(interrupted(reason)),
    };
    Ok(CommandOutput {
        status: exit_status(status),
        stdout: String::from_utf8_lossy(&stdout).into_owned(),
        stderr: String::from_utf8_lossy(&stderr).into_owned(),
        timed_out,
        duration_ms: elapsed_millis(started),
    })
}

enum ProcessStop {
    Completed(ExitStatus),
    TimedOut(ExitStatus),
    Aborted(crate::AbortReason),
}

fn read_output<R: Read + Send + 'static>(mut reader: R) -> JoinHandle<io::Result<Vec<u8>>> {
    thread::spawn(move || {
        let mut output = Vec::new();
        reader.read_to_end(&mut output)?;
        Ok(output)
    })
}

fn wait_for_process(
    child: &mut Child,
    stdout: &JoinHandle<io::Result<Vec<u8>>>,
    stderr: &JoinHandle<io::Result<Vec<u8>>>,
    started: Instant,
    timeout: Option<Duration>,
    abort: &dyn AbortSignal,
) -> io::Result<ProcessStop> {
    let mut status = None;
    loop {
        if status.is_none() {
            status = child.try_wait()?;
        }
        if stdout.is_finished() && stderr.is_finished() {
            let Some(status) = status else {
                continue;
            };
            return Ok(ProcessStop::Completed(status));
        }
        if let Some(reason) = abort.reason() {
            kill_process_group(child)?;
            if status.is_none() {
                let _status = child.wait()?;
            }
            return Ok(ProcessStop::Aborted(reason));
        }
        let elapsed = started.elapsed();
        if timeout.is_some_and(|timeout| elapsed >= timeout) {
            kill_process_group(child)?;
            let status = match status {
                Some(status) => status,
                None => child.wait()?,
            };
            return Ok(ProcessStop::TimedOut(status));
        }
        let sleep = timeout
            .map(|timeout| timeout.saturating_sub(elapsed))
            .unwrap_or(Duration::from_millis(10));
        thread::sleep(sleep.min(Duration::from_millis(10)));
    }
}

fn interrupted(reason: crate::AbortReason) -> io::Error {
    io::Error::new(
        io::ErrorKind::Interrupted,
        format!("tool execution aborted: {reason}"),
    )
}

fn join_output(output: JoinHandle<io::Result<Vec<u8>>>) -> io::Result<Vec<u8>> {
    output
        .join()
        .map_err(|_panic| io::Error::other("shell output reader panicked"))?
}

#[cfg(unix)]
fn kill_process_group(child: &mut Child) -> io::Result<()> {
    const SIGKILL: i32 = 9;

    unsafe extern "C" {
        fn kill(process: i32, signal: i32) -> i32;
    }

    let process_group = i32::try_from(child.id())
        .map_err(|_error| io::Error::other("child process id exceeds i32"))?;
    // SAFETY: `kill` accepts any i32 process selector; a negative child id
    // addresses the process group created for this child before it executed.
    let result = unsafe { kill(-process_group, SIGKILL) };
    if result == 0 {
        return Ok(());
    }
    let group_error = io::Error::last_os_error();
    match child.kill() {
        Ok(()) => Ok(()),
        Err(_child_error) => Err(group_error),
    }
}

#[cfg(not(unix))]
fn kill_process_group(child: &mut Child) -> io::Result<()> {
    child.kill()
}

#[cfg(unix)]
fn exit_status(status: ExitStatus) -> i32 {
    if let Some(code) = status.code() {
        return code;
    }
    let Some(signal) = status.signal() else {
        return -1;
    };
    -signal
}

#[cfg(not(unix))]
fn exit_status(status: ExitStatus) -> i32 {
    status.code().unwrap_or(-1)
}

fn elapsed_millis(started: Instant) -> u64 {
    u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX)
}
