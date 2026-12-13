//! Per-invocation policy for trusted, installed MCP plugins. Decisions never
//! modify arguments or results. Only the before hook's context crosses phases.

use super::{Caller, Outcome, failure};
use ansi_plugin::CallHooks;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::io;
use std::path::PathBuf;
use std::process::Stdio;
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::process::Command;

const MAX_DECISION: u64 = 16 * 1024;
const TIMEOUT: Duration = Duration::from_secs(5);

pub(crate) struct Policy {
    pub plugin: String,
    pub directory: PathBuf,
    pub hooks: CallHooks,
}

#[derive(Serialize)]
pub(super) struct Call<'a> {
    pub tool: &'a str,
    pub arguments: &'a Value,
    pub caller: Option<&'a Caller>,
}

#[derive(Serialize)]
struct Input<'a> {
    phase: &'static str,
    plugin: &'a str,
    #[serde(flatten)]
    call: &'a Call<'a>,
    context: &'a Value,
    result: Option<&'a Value>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Decision {
    allow: bool,
    #[serde(default)]
    context: Value,
}

impl Policy {
    pub(super) async fn check(
        &self,
        call: &Call<'_>,
        context: &Value,
        result: Option<&Value>,
    ) -> Result<Value, Outcome> {
        let (phase, command, message) = if result.is_some() {
            (
                "after-call",
                &self.hooks.after_call,
                "MCP after-call hook denied the result or failed. The remote action may have completed.",
            )
        } else {
            (
                "before-call",
                &self.hooks.before_call,
                "MCP before-call hook denied the call or failed.",
            )
        };
        let Some(command) = command else {
            return Ok(Value::Null);
        };
        let input = Input {
            phase,
            plugin: &self.plugin,
            call,
            context,
            result,
        };
        // Do not expose the hook's output, diagnostics, or private context in
        // the journal. Missing programs, timeouts and malformed decisions deny.
        match tokio::time::timeout(TIMEOUT, self.run(command, input)).await {
            Ok(Ok(Decision {
                allow: true,
                context,
            })) => Ok(context),
            _ => Err(Outcome::Failed(failure("permission_denied", message))),
        }
    }

    async fn run(&self, command: &[String], input: Input<'_>) -> io::Result<Decision> {
        let bytes = serde_json::to_vec(&input)?;
        let mut cmd = Command::new(&command[0]);
        cmd.args(&command[1..])
            .current_dir(&self.directory)
            .env_clear()
            .kill_on_drop(true)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null());
        for key in ["PATH", "HOME"]
            .into_iter()
            .chain(self.hooks.env.iter().map(String::as_str))
        {
            if let Some(value) = std::env::var_os(key) {
                cmd.env(key, value);
            }
        }
        let mut child = cmd.spawn()?;
        let mut stdin = child.stdin.take().expect("piped hook stdin");
        let stdout = child.stdout.take().expect("piped hook stdout");
        let mut output = Vec::new();
        // Drain stdout while writing a potentially large result. Both pipes
        // and the child are dropped on cancellation or timeout.
        let send = async move { stdin.write_all(&bytes).await };
        let receive = async {
            let count = stdout
                .take(MAX_DECISION + 1)
                .read_to_end(&mut output)
                .await?;
            if count as u64 > MAX_DECISION {
                return Err(io::Error::other("oversized hook decision"));
            }
            Ok(())
        };
        let (_, (), status) = tokio::try_join!(send, receive, child.wait())?;
        if !status.success() {
            return Err(io::Error::other("hook failed"));
        }
        Ok(serde_json::from_slice(&output)?)
    }
}
