//! The shell an agent run commands through, and the journal of what it ran.
//!
//! Every command is recorded as pending before it runs, as running once the
//! VM starts it, and with its outcome after, so a runtime that dies midway
//! leaves a record the next one can close instead of re-running.

use super::*;

pub(in crate::host::runtime) struct VmShellRunner {
    pub(in crate::host::runtime) environment: Arc<crate::host::environment::Environment>,
    pub(in crate::host::runtime) session: String,
    pub(in crate::host::runtime) run: String,
    pub(in crate::host::runtime) sink: Option<AgentEventSink>,
    pub(in crate::host::runtime) workspace: PathBuf,
    pub(in crate::host::runtime) path_prelude: Option<String>,
}

impl ansi_agent::CommandRunner for VmShellRunner {
    fn run_shell(
        &mut self,
        command: &str,
        base_directory: &Path,
        context: &ansi_agent::ShellContext,
        timeout: std::time::Duration,
        abort: &dyn ansi_agent::AbortSignal,
    ) -> std::io::Result<ansi_agent::CommandOutput> {
        let mut record = crate::host::ShellCommandRecord {
            cursor: 0,
            object_id: None,
            id: context
                .event_id
                .clone()
                .unwrap_or_else(|| format!("shell-{}", Uuid::new_v4())),
            actor: "agent".to_owned(),
            session: self.session.clone(),
            run_id: Some(self.run.clone()),
            tool_call_id: context.event_id.clone(),
            output_object_id: None,
            command: command.to_owned(),
            cwd: base_directory.to_path_buf(),
            started_ms: Utc::now().timestamp_millis(),
            completed_ms: None,
            exit_code: None,
            outcome: "pending".to_owned(),
            executed: false,
        };
        record_shell_command(self.sink.as_ref(), &self.run, &record, None)?;
        let mut started = || {
            record.executed = true;
            record.started_ms = Utc::now().timestamp_millis();
            record.outcome = "running".to_owned();
            record_shell_command(self.sink.as_ref(), &self.run, &record, None)
        };
        let effective_command;
        let command_to_run = match &self.path_prelude {
            Some(prelude) => {
                effective_command = format!("{prelude}{command}");
                effective_command.as_str()
            }
            None => command,
        };
        let output = self.environment.run(
            &self.session,
            &self.workspace,
            command_to_run,
            timeout,
            abort,
            &mut started,
        );
        record.completed_ms = Some(Utc::now().timestamp_millis());
        match &output {
            Ok(output) => {
                record.exit_code = Some(output.status);
                record.outcome = if output.timed_out {
                    "timed_out"
                } else {
                    "completed"
                }
                .to_owned();
            }
            Err(error) => {
                record.outcome = if !record.executed {
                    "not_executed"
                } else if error.kind() == std::io::ErrorKind::Interrupted {
                    "interrupted"
                } else {
                    "unknown"
                }
                .to_owned();
            }
        }
        record_shell_command(self.sink.as_ref(), &self.run, &record, output.as_ref().ok())?;
        output
    }
}

pub(in crate::host::runtime) fn terminate_shell_session(id: u32) {
    use nix::sys::signal::{Signal, killpg};
    use nix::unistd::{Pid, getpgid, getsid};
    let session = Pid::from_raw(id as i32);
    let Ok(processes) = std::process::Command::new("ps")
        .args(["-A", "-o", "pid="])
        .output()
    else {
        return;
    };
    let mut groups = std::collections::BTreeSet::new();
    for pid in String::from_utf8_lossy(&processes.stdout).split_whitespace() {
        let Ok(pid) = pid.parse::<i32>() else {
            continue;
        };
        let pid = Pid::from_raw(pid);
        if getsid(Some(pid)).ok() == Some(session)
            && let Ok(group) = getpgid(Some(pid))
        {
            groups.insert(group);
        }
    }
    for group in groups {
        let _killed = killpg(group, Signal::SIGKILL);
    }
}

pub(in crate::host::runtime) fn record_shell_command(
    sink: Option<&AgentEventSink>,
    run: &str,
    record: &crate::host::ShellCommandRecord,
    output: Option<&ansi_agent::CommandOutput>,
) -> std::io::Result<()> {
    let Some(sink) = sink else {
        return Ok(());
    };
    let mut event = crate::host::shell_command_event(&record.session, record);
    if let Some(output) = output {
        let mut evidence = Map::new();
        for (name, content) in [("stdout", &output.stdout), ("stderr", &output.stderr)] {
            let mut characters = content.chars();
            let mut text = String::new();
            for character in characters.by_ref().take(12_000) {
                text.push(character);
            }
            evidence.insert(name.to_owned(), Value::String(text));
            evidence.insert(
                format!("{name}_truncated"),
                Value::Bool(characters.next().is_some()),
            );
        }
        evidence.insert("duration_ms".to_owned(), Value::from(output.duration_ms));
        evidence.insert("timed_out".to_owned(), Value::Bool(output.timed_out));
        event
            .payload
            .insert("output".to_owned(), Value::Object(evidence));
    }
    let draft = DraftEvent {
        event_type: event.event_type,
        source: event.source,
        payload: event.payload,
        idempotency_key: event.idempotency_key,
        caused_by: Some(record.id.clone()),
        session_id: event.session_id,
        run_id: Some(run.to_owned()),
        turn_id: None,
    };
    sink.record(&event.id, &draft)
        .map_err(|error| std::io::Error::other(error.to_string()))?;
    Ok(())
}
