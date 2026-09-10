//! What `ansi` says to the integrated zsh: the integration script, the
//! completion script, and the assignments and records the script evals or
//! reads back.
//!
//! The zsh side lives in `zsh/integration.zsh` and `zsh/completion.zsh`.
//! Every format both sides agree on is defined here, so a change to one
//! is a change to the other in the same place.

use std::io::{self, Write};
use std::path::Path;

const INTEGRATION: &str = include_str!("zsh/integration.zsh");
const JOB_COMPLETION: &str = include_str!("zsh/completion.zsh");

/// The script `ansi init zsh` prints, bound to this executable, database,
/// and workspace, and to `session` when one is named.
pub(crate) fn integration_script(
    executable: &Path,
    database: &Path,
    workspace: &Path,
    session: &str,
) -> String {
    INTEGRATION
        .replace("@EXECUTABLE@", &quote_path(executable))
        .replace("@DATABASE@", &quote_path(database))
        .replace("@WORKSPACE@", &quote_path(workspace))
        .replace("@SESSION@", &shell_words::quote(session))
}

/// Adapts the completion script clap generated for zsh: job ids complete
/// from the runtime, the prompt argument does not complete at all, and the
/// script tolerates a shell without `compdef`.
pub(crate) fn completion_script(generated: &str, executable: &Path) -> String {
    let helper = JOB_COMPLETION.replace("@EXECUTABLE@", &quote_path(executable));
    generated
        .replace(
            ":job_id -- Job ID or unique prefix:_default",
            ":job_id -- Job ID or unique prefix:_ansi_job_ids",
        )
        .replace(
            "'::prompt -- Prompt to run; omit for interactive mode:_default' \\\n",
            "",
        )
        .replacen("$line[2]", "$line[1]", 3)
        .replacen(
            "    case $state in",
            "    local ansi_completion_database=${_ANSI_DATABASE-}\n    if [[ -n ${opt_args[--session-store]-} ]]; then\n        ansi_completion_database=${(Q)opt_args[--session-store]}\n    fi\n    case $state in",
            1,
        )
        .replace(
            "else\n    compdef _ansi ansi\nfi",
            "elif (( $+functions[compdef] )); then\n    compdef _ansi ansi\nfi",
        )
        .replacen("#compdef ansi\n", &format!("#compdef ansi\n\n{helper}"), 1)
}

/// The assignments that bind a shell to `session` in `workspace`.
pub(crate) fn binding_assignments(session: &str, workspace: &Path, binding: &str) -> String {
    format!(
        "typeset -g _ANSI_SESSION={} _ANSI_WORKSPACE={} _ANSI_BINDING={}",
        shell_words::quote(session),
        quote_path(workspace),
        shell_words::quote(binding)
    )
}

/// The assignments that put leased plugin programs on the shell's path.
pub(crate) fn lease_assignments(socket: &str, token: &str, lease_id: &str, bin: &str) -> String {
    format!(
        "typeset -gx ANSI_PLUGIN_SOCKET={} ANSI_PLUGIN_TOKEN={}\ntypeset -g _ANSI_LEASE={} _ANSI_PLUGIN_BIN={}\npath=(\"$_ANSI_PLUGIN_BIN\" $path)",
        shell_words::quote(socket),
        shell_words::quote(token),
        shell_words::quote(lease_id),
        shell_words::quote(bin),
    )
}

/// Tells the `ansi` function whether a prompt follows a session rotation.
pub(crate) fn new_session_reply(prompt: Option<&str>) -> String {
    format!("ansi_new_prompt={}", u8::from(prompt.is_some()))
}

/// Writes job candidates as NUL-separated id and description pairs, the
/// way `_ansi_job_ids` reads them.
///
/// # Errors
///
/// Returns the writer's error.
pub(crate) fn write_job_candidates(
    out: &mut impl Write,
    candidates: &[(String, String)],
) -> io::Result<()> {
    for (id, description) in candidates {
        write!(out, "{id}\0{description}\0")?;
    }
    Ok(())
}

/// Writes the agent's commands as NUL-separated cursor, id, and source
/// triples ending with `done`, the way `_ansi_import_history` reads them.
///
/// # Errors
///
/// Returns the writer's error.
pub(crate) fn write_history_export<'a>(
    out: &mut impl Write,
    records: impl IntoIterator<Item = (u64, &'a str, &'a str)>,
) -> io::Result<()> {
    for (cursor, id, source) in records {
        write!(out, "{cursor}\0{id}\0{source}\0")?;
    }
    write!(out, "done\0\0\0")
}

fn quote_path(path: &Path) -> String {
    shell_words::quote(&path.to_string_lossy()).into_owned()
}

#[cfg(test)]
mod tests {
    use std::path::Path;

    use super::{
        binding_assignments, completion_script, integration_script, new_session_reply,
        write_history_export, write_job_candidates,
    };

    #[test]
    fn the_integration_script_quotes_every_binding() {
        let script = integration_script(
            Path::new("/opt/my tools/ansi"),
            Path::new("/home/me/.ansi/ansi.sqlite"),
            Path::new("/work/it's here"),
            "",
        );
        assert!(script.contains("'/opt/my tools/ansi' __shell-bind"));
        assert!(script.contains("'/work/it'\\''s here'"));
        assert!(script.contains("__shell-bind /home/me/.ansi/ansi.sqlite"));
        assert!(!script.contains("@EXECUTABLE@"));
        assert!(!script.contains("@SESSION@"));
    }

    #[test]
    fn the_completion_script_gains_the_job_helper_after_its_header() {
        let generated = "#compdef ansi\n\n_ansi() {\n':job_id -- Job ID or unique prefix:_default' \\\n}\nelse\n    compdef _ansi ansi\nfi\n";
        let script = completion_script(generated, Path::new("/usr/bin/ansi"));
        assert!(script.starts_with("#compdef ansi\n\n_ansi_job_ids() {"));
        assert!(script.contains("local executable=/usr/bin/ansi"));
        assert!(script.contains(":job_id -- Job ID or unique prefix:_ansi_job_ids"));
        assert!(script.contains("elif (( $+functions[compdef] )); then"));
    }

    #[test]
    fn assignments_and_replies_are_single_evaluable_lines() {
        assert_eq!(
            binding_assignments("session-1", Path::new("/work/a b"), "bind-1"),
            "typeset -g _ANSI_SESSION=session-1 _ANSI_WORKSPACE='/work/a b' _ANSI_BINDING=bind-1"
        );
        assert_eq!(new_session_reply(Some("fix it")), "ansi_new_prompt=1");
        assert_eq!(new_session_reply(None), "ansi_new_prompt=0");
    }

    #[test]
    fn records_are_nul_separated_and_history_ends_with_done() {
        let mut out = Vec::new();
        write_job_candidates(&mut out, &[("j1".to_owned(), "running — fix".to_owned())]).unwrap();
        assert_eq!(out, "j1\0running — fix\0".as_bytes());
        let mut out = Vec::new();
        write_history_export(&mut out, [(7, "b:1", "ls -la")]).unwrap();
        assert_eq!(out, b"7\0b:1\0ls -la\0done\0\0\0");
    }
}
