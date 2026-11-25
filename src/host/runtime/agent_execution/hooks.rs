//! Mounts agent and skill `bin/` executables into the VM namespace and runs
//! Git-style lifecycle hooks (`pre-command`, `post-command`, `pre-finish`)
//! inside the session VM shell.

use std::collections::BTreeMap;
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use ansi_agent::{
    AbortSignal, AgentError, CommandHooks, CommandOutput, PreCommandDecision, PreFinishCheck,
    PreFinishDecision,
};

use crate::host::environment::Environment;
use crate::host::project_revision::assets::{
    AgentAssets, AssetRef, HOOK_POST_COMMAND, HOOK_PRE_COMMAND, HOOK_PRE_FINISH,
};
use crate::host::skills::collect_skill_bins;

const MAX_HOOK_TIMEOUT_SECONDS: f64 = 60.0;

/// Mounted executable helpers prepared for one agent turn.
///
/// Drops any temporary read-only fallback directory used under the host test
/// shell controller when the run finishes.
pub(super) struct PreparedBins {
    path_prelude: Option<String>,
    _fallback_dir: Option<tempfile::TempDir>,
}

impl PreparedBins {
    /// Collects and verifies agent `bin/` + permitted skill `bin/` executables,
    /// mounts `/agent/bin` over 9P when non-empty, and prepares a PATH prelude.
    pub(super) fn prepare(
        environment: &Environment,
        session_id: &str,
        agent: &ansi_manifest::AgentSpec,
        project_root: &Path,
        assets: &AgentAssets,
    ) -> Result<Self, String> {
        let mut merged: BTreeMap<String, AssetRef> =
            collect_skill_bins(agent, project_root, &assets.skill_roots)?;
        for (name, asset) in &assets.bin {
            merged.insert(name.clone(), asset.clone());
        }
        if merged.is_empty() {
            environment
                .configure_bins(session_id, BTreeMap::new())
                .map_err(|error| format!("cannot clear /agent/bin mount: {error}"))?;
            return Ok(Self {
                path_prelude: None,
                _fallback_dir: None,
            });
        }
        let mut verified: BTreeMap<String, Arc<[u8]>> = BTreeMap::new();
        for (name, asset) in &merged {
            let bytes = asset
                .read_verified()
                .map_err(|error| format!("cannot load executable {name:?}: {error}"))?;
            verified.insert(name.clone(), Arc::from(bytes));
        }
        environment
            .configure_bins(session_id, verified.clone())
            .map_err(|error| format!("cannot mount /agent/bin: {error}"))?;

        let (path_prelude, fallback_dir) = if std::env::var_os("ANSI_SHELL_CONTROLLER").is_some() {
            let dir = materialize_readonly_bin_dir(&verified)?;
            let fallback = shell_quote(&dir.path().to_string_lossy());
            let prelude = format!(
                "if [ -d /agent/bin ]; then __ansi_bin=/agent/bin; elif [ -d {fallback} ]; then __ansi_bin={fallback}; else __ansi_bin=; fi; if [ -n \"$__ansi_bin\" ]; then case \":$PATH:\" in *\":$__ansi_bin:\"*) ;; *) export PATH=\"$__ansi_bin:$PATH\" ;; esac; fi\n"
            );
            (Some(prelude), Some(dir))
        } else {
            let prelude = "if [ -d /agent/bin ]; then case \":$PATH:\" in *\":/agent/bin:\"*) ;; *) export PATH=\"/agent/bin:$PATH\" ;; esac; fi\n".to_owned();
            (Some(prelude), None)
        };
        Ok(Self {
            path_prelude,
            _fallback_dir: fallback_dir,
        })
    }

    pub(super) fn path_prelude(&self) -> Option<&str> {
        self.path_prelude.as_deref()
    }
}

fn materialize_readonly_bin_dir(
    bins: &BTreeMap<String, Arc<[u8]>>,
) -> Result<tempfile::TempDir, String> {
    let dir = tempfile::Builder::new()
        .prefix("ansi-agent-bin-")
        .tempdir()
        .map_err(|error| format!("cannot create temporary bin directory: {error}"))?;
    for (name, bytes) in bins {
        let path = dir.path().join(name);
        fs::write(&path, bytes)
            .map_err(|error| format!("cannot materialize executable {name:?}: {error}"))?;
        fs::set_permissions(&path, fs::Permissions::from_mode(0o555))
            .map_err(|error| format!("cannot set permissions on {name:?}: {error}"))?;
    }
    Ok(dir)
}

/// Verified hook script bytes loaded at the start of one turn.
pub(super) struct PreparedHooks {
    pub(super) pre_command: Vec<Vec<u8>>,
    pub(super) post_command: Vec<Vec<u8>>,
    pub(super) pre_finish: Vec<Vec<u8>>,
}

impl PreparedHooks {
    pub(super) fn load(assets: &AgentAssets) -> Result<Self, String> {
        Ok(Self {
            pre_command: read_hook_chain(&assets.pre_command, HOOK_PRE_COMMAND)?,
            post_command: read_hook_chain(&assets.post_command, HOOK_POST_COMMAND)?,
            pre_finish: read_hook_chain(&assets.pre_finish, HOOK_PRE_FINISH)?,
        })
    }
}

fn read_hook_chain(refs: &[AssetRef], name: &str) -> Result<Vec<Vec<u8>>, String> {
    let mut scripts = Vec::with_capacity(refs.len());
    for asset in refs {
        let bytes = asset
            .read_verified()
            .map_err(|error| format!("cannot load {name} hook: {error}"))?;
        scripts.push(bytes);
    }
    Ok(scripts)
}

/// Runs `hooks/pre-command` and `hooks/post-command` inside the VM shell.
pub(super) struct VmCommandHooks {
    pub(super) environment: Arc<Environment>,
    pub(super) session: String,
    pub(super) workspace: PathBuf,
    pub(super) agent_slug: String,
    pub(super) pre_command: Vec<Vec<u8>>,
    pub(super) post_command: Vec<Vec<u8>>,
    pub(super) timeout: Duration,
    pub(super) path_prelude: Option<String>,
}

impl CommandHooks for VmCommandHooks {
    fn pre_command(
        &mut self,
        command: &str,
        _base_directory: &Path,
        abort: &dyn AbortSignal,
    ) -> Result<PreCommandDecision, AgentError> {
        if self.pre_command.is_empty() {
            return Ok(PreCommandDecision::Allow);
        }
        let env = [
            ("ANSI_HOOK", HOOK_PRE_COMMAND),
            ("ANSI_AGENT", self.agent_slug.as_str()),
            ("ANSI_SESSION", self.session.as_str()),
            ("ANSI_COMMAND", command),
        ];
        for script in &self.pre_command {
            let output = run_hook_in_vm(HookInvocation {
                environment: &self.environment,
                session: &self.session,
                workspace: &self.workspace,
                script,
                stdin: command.as_bytes(),
                env: &env,
                path_prelude: self.path_prelude.as_deref(),
                chdir_workspace: false,
                timeout: self.timeout,
                abort,
            })?;
            if output.timed_out {
                return Ok(PreCommandDecision::Block {
                    reason: format!(
                        "pre-command hook timed out after {}s",
                        self.timeout.as_secs()
                    ),
                });
            }
            if output.status != 0 {
                let detail = combined_output(&output);
                let reason = if detail.is_empty() {
                    format!(
                        "command blocked by pre-command hook (exit {})",
                        output.status
                    )
                } else {
                    detail
                };
                return Ok(PreCommandDecision::Block { reason });
            }
        }
        Ok(PreCommandDecision::Allow)
    }

    fn post_command(
        &mut self,
        command: &str,
        _base_directory: &Path,
        output: &mut CommandOutput,
        abort: &dyn AbortSignal,
    ) -> Result<(), AgentError> {
        if self.post_command.is_empty() {
            return Ok(());
        }
        let mut current = if output.stderr.is_empty() {
            output.stdout.clone()
        } else if output.stdout.is_empty() {
            output.stderr.clone()
        } else {
            format!("{}\n{}", output.stdout, output.stderr)
        };
        let exit_code = output.status.to_string();
        let env = [
            ("ANSI_HOOK", HOOK_POST_COMMAND),
            ("ANSI_AGENT", self.agent_slug.as_str()),
            ("ANSI_SESSION", self.session.as_str()),
            ("ANSI_COMMAND", command),
            ("ANSI_EXIT_CODE", exit_code.as_str()),
        ];
        for script in &self.post_command {
            let hook_out = run_hook_in_vm(HookInvocation {
                environment: &self.environment,
                session: &self.session,
                workspace: &self.workspace,
                script,
                stdin: current.as_bytes(),
                env: &env,
                path_prelude: self.path_prelude.as_deref(),
                chdir_workspace: false,
                timeout: self.timeout,
                abort,
            })?;
            if hook_out.timed_out {
                current.push_str(&format!(
                    "\n[post-command hook timed out after {}s]",
                    self.timeout.as_secs()
                ));
                break;
            }
            if hook_out.status != 0 {
                let note = combined_output(&hook_out);
                if note.is_empty() {
                    current.push_str(&format!(
                        "\n[post-command hook exited with status {}]",
                        hook_out.status
                    ));
                } else {
                    current.push_str(&format!(
                        "\n[post-command hook exited with status {}: {note}]",
                        hook_out.status
                    ));
                }
                break;
            }
            current = hook_out.stdout;
            output.stderr.clear();
        }
        output.stdout = current;
        Ok(())
    }
}

/// Runs `hooks/pre-finish` inside the VM shell before a turn completes.
pub(super) struct VmPreFinishCheck {
    pub(super) environment: Arc<Environment>,
    pub(super) session: String,
    pub(super) workspace: PathBuf,
    pub(super) agent_slug: String,
    pub(super) scripts: Vec<Vec<u8>>,
    pub(super) timeout: Duration,
    pub(super) path_prelude: Option<String>,
}

impl PreFinishCheck for VmPreFinishCheck {
    fn check(
        &mut self,
        proposed_answer: &str,
        abort: &dyn AbortSignal,
    ) -> Result<PreFinishDecision, AgentError> {
        if self.scripts.is_empty() {
            return Ok(PreFinishDecision::Accept);
        }
        let env = [
            ("ANSI_HOOK", HOOK_PRE_FINISH),
            ("ANSI_AGENT", self.agent_slug.as_str()),
            ("ANSI_SESSION", self.session.as_str()),
        ];
        for script in &self.scripts {
            let output = run_hook_in_vm(HookInvocation {
                environment: &self.environment,
                session: &self.session,
                workspace: &self.workspace,
                script,
                stdin: proposed_answer.as_bytes(),
                env: &env,
                path_prelude: self.path_prelude.as_deref(),
                chdir_workspace: true,
                timeout: self.timeout,
                abort,
            })?;
            if output.timed_out {
                return Ok(PreFinishDecision::Reject {
                    feedback: format!(
                        "pre-finish hook timed out after {}s",
                        self.timeout.as_secs()
                    ),
                });
            }
            if output.status != 0 {
                return Ok(PreFinishDecision::Reject {
                    feedback: combined_output(&output),
                });
            }
        }
        Ok(PreFinishDecision::Accept)
    }
}

pub(super) fn hook_timeout(default_bash_timeout_seconds: f64) -> Duration {
    Duration::from_secs_f64(default_bash_timeout_seconds.clamp(1.0, MAX_HOOK_TIMEOUT_SECONDS))
}

struct HookInvocation<'a> {
    environment: &'a Environment,
    session: &'a str,
    workspace: &'a Path,
    script: &'a [u8],
    stdin: &'a [u8],
    env: &'a [(&'a str, &'a str)],
    path_prelude: Option<&'a str>,
    chdir_workspace: bool,
    timeout: Duration,
    abort: &'a dyn AbortSignal,
}

fn run_hook_in_vm(call: HookInvocation<'_>) -> Result<CommandOutput, AgentError> {
    let wrapped = build_hook_wrapper(
        call.script,
        call.stdin,
        call.env,
        call.path_prelude,
        call.workspace,
        call.chdir_workspace,
    );
    let mut noop_started = || Ok(());
    call.environment
        .run(
            call.session,
            call.workspace,
            &wrapped,
            call.timeout,
            call.abort,
            &mut noop_started,
        )
        .map_err(|error| AgentError::tool(format!("hook execution failed: {error}")))
}

fn build_hook_wrapper(
    script: &[u8],
    stdin: &[u8],
    env: &[(&str, &str)],
    path_prelude: Option<&str>,
    workspace: &Path,
    chdir_workspace: bool,
) -> String {
    let script_b64 = encode_base64(script);
    let stdin_b64 = encode_base64(stdin);
    let mut wrapper = String::from(
        "(\nset -e\n__ansi_tmp=$(mktemp -d \"${TMPDIR:-/tmp}/ansi-hook.XXXXXX\")\ntrap 'rm -rf \"$__ansi_tmp\"' EXIT\n__ansi_b64() { base64 -d 2>/dev/null || base64 -D; }\n",
    );
    wrapper.push_str(&format!(
        "printf '%s' '{script_b64}' | __ansi_b64 > \"$__ansi_tmp/hook\"\nchmod 0700 \"$__ansi_tmp/hook\"\n"
    ));
    wrapper.push_str(&format!(
        "printf '%s' '{stdin_b64}' | __ansi_b64 > \"$__ansi_tmp/stdin\"\n"
    ));
    if let Some(prelude) = path_prelude {
        wrapper.push_str(prelude);
    }
    if chdir_workspace {
        let host_ws = shell_quote(&workspace.to_string_lossy());
        wrapper.push_str(&format!(
            "if [ -d /workspace ]; then cd /workspace; elif [ -d {host_ws} ]; then cd {host_ws}; fi\n"
        ));
    }
    for (key, value) in env {
        wrapper.push_str(&format!("export {key}={}\n", shell_quote(value)));
    }
    wrapper.push_str("set +e\n\"$__ansi_tmp/hook\" < \"$__ansi_tmp/stdin\"\nexit $?\n)");
    wrapper
}

fn combined_output(output: &CommandOutput) -> String {
    let stdout = output.stdout.trim();
    let stderr = output.stderr.trim();
    match (stdout.is_empty(), stderr.is_empty()) {
        (true, true) => String::new(),
        (false, true) => stdout.to_owned(),
        (true, false) => stderr.to_owned(),
        (false, false) => format!("{stdout}\n{stderr}"),
    }
}

fn shell_quote(value: &str) -> String {
    let mut quoted = String::with_capacity(value.len() + 2);
    quoted.push('\'');
    for ch in value.chars() {
        if ch == '\'' {
            quoted.push_str("'\\''");
        } else {
            quoted.push(ch);
        }
    }
    quoted.push('\'');
    quoted
}

fn encode_base64(input: &[u8]) -> String {
    const TABLE: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(input.len().div_ceil(3) * 4);
    for chunk in input.chunks(3) {
        let b0 = chunk[0] as u32;
        let b1 = *chunk.get(1).unwrap_or(&0) as u32;
        let b2 = *chunk.get(2).unwrap_or(&0) as u32;
        let triple = (b0 << 16) | (b1 << 8) | b2;
        out.push(TABLE[((triple >> 18) & 0x3f) as usize] as char);
        out.push(TABLE[((triple >> 12) & 0x3f) as usize] as char);
        if chunk.len() > 1 {
            out.push(TABLE[((triple >> 6) & 0x3f) as usize] as char);
        } else {
            out.push('=');
        }
        if chunk.len() > 2 {
            out.push(TABLE[(triple & 0x3f) as usize] as char);
        } else {
            out.push('=');
        }
    }
    out
}
