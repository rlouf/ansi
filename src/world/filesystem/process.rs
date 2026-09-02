//! Spawns the advertised shell and supervises it until it exits or is stopped.
//!
//! The child runs in its own process group so a cancellation or deadline can
//! terminate every descendant at once; output is captured through pipes that
//! are drained for a short fixed grace after exit so a backgrounded grandchild
//! that inherited them cannot hold the observation open indefinitely.

use std::io;
#[cfg(unix)]
use std::os::fd::AsFd;
use std::process::{Child, Command, ExitStatus, Stdio};
#[cfg(not(unix))]
use std::thread;
use std::time::{Duration, Instant};

#[cfg(unix)]
use nix::fcntl::{FcntlArg, OFlag, fcntl};
#[cfg(unix)]
use nix::poll::{PollFd, PollFlags, PollTimeout, poll};
#[cfg(unix)]
use nix::sys::signal::{Signal, killpg};
#[cfg(unix)]
use nix::unistd::Pid;
#[cfg(not(unix))]
use wait_timeout::ChildExt;

use crate::capability::CancellationToken;
use crate::semantic::action::Bash;
use crate::semantic::observation::{
    CommandFinished, CommandTermination, Observation, RejectionReason,
};
use crate::world::filesystem::{ActionFailure, FilesystemWorld, OperationResult};

const BASH_CANCELLATION_POLL_INTERVAL: Duration = Duration::from_millis(50);
#[cfg(unix)]
const BASH_PIPE_DRAIN_GRACE: Duration = Duration::from_millis(250);

/// Why the supervisor stopped a child before it exited on its own.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Interruption {
    Cancelled,
    TimedOut,
}

/// Lifecycle of the supervised child as observed by the capture loop.
#[derive(Debug, Clone, Copy)]
enum Supervision {
    Running,
    Exited(ExitStatus),
    Interrupted {
        cause: Interruption,
        status: ExitStatus,
    },
}

struct CommandRun {
    command: String,
    started: Instant,
    deadline: Instant,
    capture_bytes: usize,
}

impl FilesystemWorld {
    pub(super) fn bash(
        &mut self,
        bash: Bash,
        cancellation: &CancellationToken,
    ) -> Result<OperationResult, ActionFailure> {
        let Bash {
            command: command_text,
            timeout_millis,
        } = bash;
        if command_text.trim().is_empty() {
            return Err(ActionFailure::new(
                RejectionReason::InvalidArguments,
                "command cannot be empty",
            ));
        }
        let timeout = timeout_millis.unwrap_or(self.limits.default_bash_timeout_millis);
        if timeout == 0 || timeout > self.limits.max_bash_timeout_millis {
            return Err(ActionFailure::new(
                RejectionReason::InvalidArguments,
                format!(
                    "timeout must be between 1 and {} milliseconds",
                    self.limits.max_bash_timeout_millis
                ),
            ));
        }
        self.verify_root()?;
        let started = Instant::now();
        let mut command = Command::new(&self.shell);
        command
            .arg("-lc")
            .arg(&command_text)
            .current_dir(&self.root)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        #[cfg(unix)]
        {
            use std::os::unix::process::CommandExt as _;
            command.process_group(0);
        }
        let mut child = command.spawn().map_err(|error| {
            ActionFailure::new(
                RejectionReason::SpawnFailed,
                format!("could not start {}: {error}", self.shell.display()),
            )
        })?;
        self.index.invalidate();
        let run = CommandRun {
            command: command_text,
            started,
            deadline: started + Duration::from_millis(timeout),
            capture_bytes: self.limits.max_bash_capture_bytes,
        };
        let outcome = run_spawned_bash(&mut child, &run, cancellation);
        outcome.map_err(ActionFailure::after_effect)
    }
}

#[derive(Debug)]
struct CapturedPipe {
    limit: usize,
    bytes: Vec<u8>,
    truncated: bool,
}

impl CapturedPipe {
    fn new(limit: usize) -> Self {
        Self {
            limit,
            bytes: Vec::new(),
            truncated: false,
        }
    }

    fn push(&mut self, bytes: &[u8]) {
        let remaining = self.limit.saturating_sub(self.bytes.len());
        if bytes.len() > remaining {
            self.truncated = true;
        }
        self.bytes
            .extend_from_slice(&bytes[..bytes.len().min(remaining)]);
    }
}

fn run_spawned_bash(
    child: &mut Child,
    run: &CommandRun,
    cancellation: &CancellationToken,
) -> Result<OperationResult, ActionFailure> {
    let child_id = child.id();
    let result = capture_spawned_bash(child, run, cancellation);
    if result.is_err() {
        ensure_terminated(child_id, child);
    }
    result
}

/// Kills the process group only when the child has not been reaped already.
///
/// Cancellation and deadlines terminate and reap the group inside the
/// supervisor before returning a failure, so the error path must not kill a
/// second time: the process id could have been reused by then.
fn ensure_terminated(child_id: u32, child: &mut Child) {
    match child.try_wait() {
        Ok(Some(_status)) => {}
        Ok(None) | Err(_) => {
            terminate_process_group(child_id, child);
            let _ = child.wait();
        }
    }
}

fn interrupt(
    child: &mut Child,
    child_id: u32,
    cause: Interruption,
) -> Result<Supervision, ActionFailure> {
    terminate_process_group(child_id, child);
    let status = child.wait().map_err(|error| {
        ActionFailure::new(
            RejectionReason::Io,
            format!("reaping interrupted bash failed: {error}"),
        )
    })?;
    Ok(Supervision::Interrupted { cause, status })
}

fn command_finished(
    run: &CommandRun,
    termination: CommandTermination,
    stdout: CapturedPipe,
    stderr: CapturedPipe,
) -> OperationResult {
    OperationResult::new(Observation::CommandFinished(CommandFinished {
        command: run.command.clone(),
        termination,
        duration_millis: elapsed_millis(run),
        stdout: String::from_utf8_lossy(&stdout.bytes).into_owned(),
        stdout_truncated: stdout.truncated,
        stderr: String::from_utf8_lossy(&stderr.bytes).into_owned(),
        stderr_truncated: stderr.truncated,
    }))
    .after_effect()
}

fn interrupted(
    run: &CommandRun,
    cause: Interruption,
    stdout: CapturedPipe,
    stderr: CapturedPipe,
) -> Result<OperationResult, ActionFailure> {
    match cause {
        Interruption::Cancelled => Err(ActionFailure::new(
            RejectionReason::Cancelled,
            format!("command cancelled after {} ms", elapsed_millis(run)),
        )),
        Interruption::TimedOut => Ok(command_finished(
            run,
            CommandTermination::TimedOut,
            stdout,
            stderr,
        )),
    }
}

fn elapsed_millis(run: &CommandRun) -> u64 {
    run.started.elapsed().as_millis().min(u128::from(u64::MAX)) as u64
}

#[cfg(unix)]
fn capture_spawned_bash(
    child: &mut Child,
    run: &CommandRun,
    cancellation: &CancellationToken,
) -> Result<OperationResult, ActionFailure> {
    let child_id = child.id();
    let mut stdout = child.stdout.take();
    let mut stderr = child.stderr.take();
    if let Some(pipe) = stdout.as_ref() {
        set_nonblocking(pipe).map_err(bash_read_failure)?;
    }
    if let Some(pipe) = stderr.as_ref() {
        set_nonblocking(pipe).map_err(bash_read_failure)?;
    }

    let mut captured_stdout = CapturedPipe::new(run.capture_bytes);
    let mut captured_stderr = CapturedPipe::new(run.capture_bytes);
    let mut supervision = Supervision::Running;
    let mut drain_deadline = None;

    loop {
        drain_nonblocking(&mut stdout, &mut captured_stdout).map_err(bash_read_failure)?;
        drain_nonblocking(&mut stderr, &mut captured_stderr).map_err(bash_read_failure)?;

        if let Supervision::Running = supervision {
            supervision = advance(child, child_id, run.deadline, cancellation)?;
            if let Supervision::Exited(_) | Supervision::Interrupted { .. } = supervision {
                drain_deadline = Some(Instant::now() + BASH_PIPE_DRAIN_GRACE);
            }
        }

        let pipes_closed = stdout.is_none() && stderr.is_none();
        let grace_elapsed = drain_deadline.is_some_and(|deadline| Instant::now() >= deadline);
        match supervision {
            Supervision::Running => {}
            Supervision::Exited(status) => {
                if pipes_closed || grace_elapsed {
                    let termination = exit_termination(&status);
                    return Ok(command_finished(
                        run,
                        termination,
                        captured_stdout,
                        captured_stderr,
                    ));
                }
            }
            Supervision::Interrupted {
                cause,
                status: _status,
            } => {
                if pipes_closed || grace_elapsed {
                    return interrupted(run, cause, captured_stdout, captured_stderr);
                }
            }
        }

        let now = Instant::now();
        let wait = match drain_deadline {
            Some(drain_deadline) => drain_deadline.saturating_duration_since(now),
            None => run.deadline.saturating_duration_since(now),
        }
        .min(BASH_CANCELLATION_POLL_INTERVAL);
        poll_pipes(stdout.as_ref(), stderr.as_ref(), wait).map_err(bash_read_failure)?;
    }
}

#[cfg(unix)]
fn advance(
    child: &mut Child,
    child_id: u32,
    deadline: Instant,
    cancellation: &CancellationToken,
) -> Result<Supervision, ActionFailure> {
    if cancellation.is_cancelled() {
        return interrupt(child, child_id, Interruption::Cancelled);
    }
    if Instant::now() >= deadline {
        return interrupt(child, child_id, Interruption::TimedOut);
    }
    match child.try_wait() {
        Ok(Some(status)) => Ok(Supervision::Exited(status)),
        Ok(None) => Ok(Supervision::Running),
        Err(error) => Err(ActionFailure::new(
            RejectionReason::Io,
            format!("waiting for bash failed: {error}"),
        )),
    }
}

#[cfg(not(unix))]
fn capture_spawned_bash(
    child: &mut Child,
    run: &CommandRun,
    cancellation: &CancellationToken,
) -> Result<OperationResult, ActionFailure> {
    let child_id = child.id();
    let stdout = child
        .stdout
        .take()
        .map(|pipe| capture_pipe(pipe, run.capture_bytes));
    let stderr = child
        .stderr
        .take()
        .map(|pipe| capture_pipe(pipe, run.capture_bytes));
    let mut supervision = Supervision::Running;
    loop {
        match supervision {
            Supervision::Running => {
                supervision = advance(child, child_id, run.deadline, cancellation)?;
            }
            Supervision::Exited(status) => {
                let stdout = join_capture(stdout, run.capture_bytes)?;
                let stderr = join_capture(stderr, run.capture_bytes)?;
                return Ok(command_finished(
                    run,
                    exit_termination(&status),
                    stdout,
                    stderr,
                ));
            }
            Supervision::Interrupted {
                cause,
                status: _status,
            } => {
                let stdout = join_capture(stdout, run.capture_bytes)?;
                let stderr = join_capture(stderr, run.capture_bytes)?;
                return interrupted(run, cause, stdout, stderr);
            }
        }
    }
}

#[cfg(not(unix))]
fn advance(
    child: &mut Child,
    child_id: u32,
    deadline: Instant,
    cancellation: &CancellationToken,
) -> Result<Supervision, ActionFailure> {
    let remaining = deadline.saturating_duration_since(Instant::now());
    let status = child
        .wait_timeout(remaining.min(BASH_CANCELLATION_POLL_INTERVAL))
        .map_err(|error| {
            ActionFailure::new(
                RejectionReason::Io,
                format!("waiting for bash failed: {error}"),
            )
        })?;
    if let Some(status) = status {
        return Ok(Supervision::Exited(status));
    }
    if cancellation.is_cancelled() {
        return interrupt(child, child_id, Interruption::Cancelled);
    }
    if remaining.is_zero() {
        return interrupt(child, child_id, Interruption::TimedOut);
    }
    Ok(Supervision::Running)
}

#[cfg(not(unix))]
fn capture_pipe<R>(mut pipe: R, limit: usize) -> thread::JoinHandle<io::Result<CapturedPipe>>
where
    R: io::Read + Send + 'static,
{
    thread::spawn(move || {
        let mut capture = CapturedPipe::new(limit);
        let mut buffer = [0_u8; 8_192];
        loop {
            let count = pipe.read(&mut buffer)?;
            if count == 0 {
                break;
            }
            capture.push(&buffer[..count]);
        }
        Ok(capture)
    })
}

#[cfg(not(unix))]
fn join_capture(
    handle: Option<thread::JoinHandle<io::Result<CapturedPipe>>>,
    limit: usize,
) -> Result<CapturedPipe, ActionFailure> {
    let Some(handle) = handle else {
        return Ok(CapturedPipe::new(limit));
    };
    handle
        .join()
        .map_err(|_panic| ActionFailure::new(RejectionReason::Io, "bash output reader panicked"))?
        .map_err(bash_read_failure)
}

#[cfg(unix)]
fn set_nonblocking(pipe: &impl AsFd) -> io::Result<()> {
    let flags = fcntl(pipe, FcntlArg::F_GETFL).map_err(io::Error::from)?;
    fcntl(
        pipe,
        FcntlArg::F_SETFL(OFlag::from_bits_truncate(flags) | OFlag::O_NONBLOCK),
    )
    .map_err(io::Error::from)?;
    Ok(())
}

#[cfg(unix)]
fn drain_nonblocking<R: io::Read>(
    pipe: &mut Option<R>,
    capture: &mut CapturedPipe,
) -> io::Result<()> {
    let Some(reader) = pipe.as_mut() else {
        return Ok(());
    };
    let mut reached_eof = false;
    let mut buffer = [0_u8; 8_192];
    loop {
        match reader.read(&mut buffer) {
            Ok(0) => {
                reached_eof = true;
                break;
            }
            Ok(count) => capture.push(&buffer[..count]),
            Err(error) if error.kind() == io::ErrorKind::WouldBlock => break,
            Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
            Err(error) => return Err(error),
        }
    }
    if reached_eof {
        *pipe = None;
    }
    Ok(())
}

#[cfg(unix)]
fn poll_pipes(
    stdout: Option<&std::process::ChildStdout>,
    stderr: Option<&std::process::ChildStderr>,
    timeout: Duration,
) -> io::Result<()> {
    let mut descriptors = Vec::with_capacity(2);
    if let Some(stdout) = stdout {
        descriptors.push(PollFd::new(
            stdout.as_fd(),
            PollFlags::POLLIN | PollFlags::POLLHUP | PollFlags::POLLERR,
        ));
    }
    if let Some(stderr) = stderr {
        descriptors.push(PollFd::new(
            stderr.as_fd(),
            PollFlags::POLLIN | PollFlags::POLLHUP | PollFlags::POLLERR,
        ));
    }
    let timeout = PollTimeout::try_from(timeout).unwrap_or(PollTimeout::MAX);
    match poll(&mut descriptors, timeout) {
        Ok(_ready) => Ok(()),
        Err(error) if io::Error::from(error).kind() == io::ErrorKind::Interrupted => Ok(()),
        Err(error) => Err(io::Error::from(error)),
    }
}

fn bash_read_failure(error: io::Error) -> ActionFailure {
    ActionFailure::new(
        RejectionReason::Io,
        format!("reading bash output failed: {error}"),
    )
}

#[cfg(unix)]
fn exit_termination(status: &ExitStatus) -> CommandTermination {
    use std::os::unix::process::ExitStatusExt as _;

    match status.code() {
        Some(code) => CommandTermination::Exited { code },
        None => CommandTermination::Signaled {
            signal: status.signal(),
        },
    }
}

#[cfg(not(unix))]
fn exit_termination(status: &ExitStatus) -> CommandTermination {
    match status.code() {
        Some(code) => CommandTermination::Exited { code },
        None => CommandTermination::Signaled { signal: None },
    }
}

#[cfg(unix)]
fn terminate_process_group(child_id: u32, child: &mut Child) {
    let _ = killpg(Pid::from_raw(child_id.cast_signed()), Signal::SIGKILL);
    let _ = child.kill();
}

#[cfg(not(unix))]
fn terminate_process_group(_child_id: u32, child: &mut Child) {
    let _ = child.kill();
}
