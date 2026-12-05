//! Generates zsh completions.

/// Omits file completion for prompts and tolerates zsh without `compdef`.
pub fn completion_script(generated: &str) -> String {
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

#[cfg(test)]
mod tests {
    use super::completion_script;

    #[test]
    fn completions_tolerate_uninitialized_zsh() {
        let script = completion_script("#compdef ansi\nelse\n    compdef _ansi ansi\nfi");
        assert!(script.contains("elif (( $+functions[compdef] )); then"));
    }
}
