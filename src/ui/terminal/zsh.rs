//! Generates zsh completions and formats internal shell protocol records.

use std::io::{self, Write};
use std::path::Path;

/// Omits file completion for prompts and tolerates zsh without `compdef`.
pub(crate) fn completion_script(generated: &str) -> String {
    generated
        .replace(
            "'::prompt -- Prompt to run; omit for interactive mode:_default' \\\n",
            "",
        )
        .replace(
            "else\n    compdef _ansi ansi\nfi",
            "elif (( $+functions[compdef] )); then\n    compdef _ansi ansi\nfi",
        )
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

    use super::{binding_assignments, completion_script, new_session_reply};

    #[test]
    fn completions_tolerate_uninitialized_zsh() {
        let script = completion_script("#compdef ansi\nelse\n    compdef _ansi ansi\nfi");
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
}
