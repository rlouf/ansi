//! Launches Claude Code, Codex, or Bash interactively inside the sandboxed
//! Plan 9 micro-VM PTY with unified `/tools`, `/skills`, `/sessions`, and
//! host-side LLM credential proxying.

use std::collections::BTreeMap;
use std::io::{self, IsTerminal as _};

use serde_json::json;
use uuid::Uuid;

use super::CliError;
use super::args::{InteractiveRunner, RunArgs, SharedArgs};
use super::terminal::{attach_terminal_session, terminal_size};

const LLM_PROXY_PLACEHOLDER: &str = "{llm_proxy}";

pub(super) fn run(args: RunArgs, shared: SharedArgs) -> Result<u8, CliError> {
    if !io::stdin().is_terminal() || !io::stdout().is_terminal() {
        return Err(io::Error::other("ansi run requires an interactive terminal").into());
    }
    let workspace = shared.workspace()?;
    let database = shared.database()?;
    // Ensure a durable VM-backed runtime serves this database so the terminal
    // socket, 9P namespace, plugin service, and host LLM proxy are live.
    let _runtime_socket = super::ensure_runtime_socket(&shared)?;
    let terminal_socket = crate::host::terminal::socket_path(&database)?;

    let session_id = args
        .session
        .unwrap_or_else(|| format!("run-{}-{}", args.runner.as_str(), Uuid::new_v4()));
    let (command, env) = build_interactive_launch(args.runner, &args.args);
    let (rows, columns) = terminal_size();
    let initial = json!({
        "action": "attach",
        "session": session_id,
        "workspace": workspace.to_string_lossy(),
        "command": command,
        "env": env,
        "rows": rows,
        "columns": columns,
    });
    let banner = match args.runner {
        InteractiveRunner::Bash => {
            "ansi · Plan 9 OS — run `cat /help` for the runtime map (Ctrl-] to detach)".to_owned()
        }
        other => format!(
            "ansi · launching {} in Plan 9 OS (Ctrl-] to detach)",
            other.as_str()
        ),
    };
    attach_terminal_session(&terminal_socket, initial, &banner, true)
}

fn build_interactive_launch(
    runner: InteractiveRunner,
    extra_args: &[String],
) -> (Vec<String>, BTreeMap<String, String>) {
    let mut env = BTreeMap::new();
    let mut command = match runner {
        InteractiveRunner::Claude => {
            env.insert(
                "ANTHROPIC_BASE_URL".to_owned(),
                format!("{LLM_PROXY_PLACEHOLDER}/anthropic"),
            );
            env.insert(
                "ANTHROPIC_API_KEY".to_owned(),
                "ansi-host-managed".to_owned(),
            );
            env.insert(
                "CLAUDE_CODE_DISABLE_NONESSENTIAL_TRAFFIC".to_owned(),
                "1".to_owned(),
            );
            vec![
                "claude".to_owned(),
                "--dangerously-skip-permissions".to_owned(),
                "--append-system-prompt".to_owned(),
                crate::host::PLAN9_RUNNER_GUIDE.to_owned(),
            ]
        }
        InteractiveRunner::Codex => {
            let prefix = crate::host::llm_proxy::preferred_codex_proxy_prefix();
            env.insert(
                "OPENAI_BASE_URL".to_owned(),
                format!("{LLM_PROXY_PLACEHOLDER}{prefix}"),
            );
            env.insert("OPENAI_API_KEY".to_owned(), "ansi-host-managed".to_owned());
            let provider_cfg = format!(
                "model_providers.ansi={{name=\"ANSI\",base_url=\"{LLM_PROXY_PLACEHOLDER}{prefix}\",wire_api=\"responses\",supports_websockets=false,env_key=\"OPENAI_API_KEY\"}}"
            );
            let dev_instructions = format!(
                "developer_instructions={}",
                serde_json::to_string(crate::host::PLAN9_RUNNER_GUIDE)
                    .unwrap_or_else(|_| "\"\"".to_owned())
            );
            vec![
                "codex".to_owned(),
                "-c".to_owned(),
                "model_provider=\"ansi\"".to_owned(),
                "-c".to_owned(),
                provider_cfg,
                "-c".to_owned(),
                dev_instructions,
                "--dangerously-bypass-approvals-and-sandbox".to_owned(),
            ]
        }
        InteractiveRunner::Bash => {
            vec![
                "/bin/bash".to_owned(),
                "--noprofile".to_owned(),
                "--norc".to_owned(),
            ]
        }
    };
    command.extend(extra_args.iter().cloned());
    (command, env)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn builds_claude_interactive_launch_with_proxy_placeholder_and_plan9_guide() {
        let (cmd, env) = build_interactive_launch(
            InteractiveRunner::Claude,
            &["--model".to_owned(), "sonnet".to_owned()],
        );
        assert_eq!(cmd[0], "claude");
        assert!(cmd.contains(&"--dangerously-skip-permissions".to_owned()));
        let prompt_idx = cmd
            .iter()
            .position(|arg| arg == "--append-system-prompt")
            .unwrap();
        assert!(cmd[prompt_idx + 1].contains("Plan 9 OS"));
        assert!(cmd[prompt_idx + 1].contains("`/help`"));
        assert!(cmd[prompt_idx + 1].contains("`/workspace/AGENTS.md`"));
        assert_eq!(
            &cmd[cmd.len() - 2..],
            &["--model".to_owned(), "sonnet".to_owned()]
        );
        assert_eq!(
            env.get("ANTHROPIC_BASE_URL").map(String::as_str),
            Some("{llm_proxy}/anthropic")
        );
        assert_eq!(
            env.get("ANTHROPIC_API_KEY").map(String::as_str),
            Some("ansi-host-managed")
        );
    }

    #[test]
    fn builds_codex_and_bash_interactive_launches() {
        let (codex_cmd, codex_env) = build_interactive_launch(InteractiveRunner::Codex, &[]);
        assert_eq!(codex_cmd[0], "codex");
        assert!(codex_cmd.contains(&"model_provider=\"ansi\"".to_owned()));
        assert!(
            codex_cmd.iter().any(
                |arg| arg.contains("supports_websockets=false") && arg.contains("{llm_proxy}/")
            )
        );
        assert!(codex_cmd.contains(&"--dangerously-bypass-approvals-and-sandbox".to_owned()));
        assert!(
            codex_env
                .get("OPENAI_BASE_URL")
                .is_some_and(|v| v.starts_with("{llm_proxy}/"))
        );

        let (bash_cmd, bash_env) =
            build_interactive_launch(InteractiveRunner::Bash, &["-i".to_owned()]);
        assert_eq!(bash_cmd, vec!["/bin/bash", "--noprofile", "--norc", "-i"]);
        assert!(bash_env.is_empty());
    }
}
