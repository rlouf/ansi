//! Tab completion for REPL slash commands, `$skill` mentions, and `@file` workspace paths.

use std::fs;
use std::path::{Path, PathBuf};

use reedline::{Completer, Span, Suggestion};

const MAX_WORKSPACE_FILES: usize = 2_000;
const MAX_SCAN_DEPTH: usize = 8;
const MAX_FILE_SUGGESTIONS: usize = 40;
const IGNORED_DIRS: &[&str] = &[
    ".git",
    ".worktrees",
    "target",
    "node_modules",
    "__pycache__",
    ".venv",
    "venv",
    ".mypy_cache",
    ".pytest_cache",
];

/// Completes `/commands`, `$skills`, and `@workspace/files` in the REPL line editor.
pub(super) struct ReplCompleter {
    commands: Vec<String>,
    skills: Vec<String>,
    workspace: Option<PathBuf>,
}

impl ReplCompleter {
    pub(super) fn new(
        commands: Vec<String>,
        skill_names: &[String],
        workspace: Option<PathBuf>,
    ) -> Self {
        let mut skills: Vec<String> = skill_names.iter().map(|name| format!("${name}")).collect();
        skills.sort();
        Self {
            commands,
            skills,
            workspace,
        }
    }

    fn complete_workspace_files(&self, query: &str, span: Span) -> Vec<Suggestion> {
        let Some(root) = &self.workspace else {
            return Vec::new();
        };
        let files = collect_workspace_files(root);
        let needle = query.to_ascii_lowercase();
        let mut prefix_matches = Vec::new();
        let mut contains_matches = Vec::new();
        for rel in files {
            let lower = rel.to_ascii_lowercase();
            if needle.is_empty() || lower.starts_with(&needle) {
                prefix_matches.push(rel);
            } else if lower.contains(&needle) {
                contains_matches.push(rel);
            }
        }
        prefix_matches
            .into_iter()
            .chain(contains_matches)
            .take(MAX_FILE_SUGGESTIONS)
            .map(|rel| suggestion(format!("@{rel}"), span))
            .collect()
    }
}

impl Completer for ReplCompleter {
    fn complete(&mut self, line: &str, pos: usize) -> Vec<Suggestion> {
        let pos = pos.min(line.len());
        let before = &line[..pos];
        let token_start = before
            .rfind(char::is_whitespace)
            .map_or(0, |index| index + 1);
        let token = &before[token_start..];
        let span = Span::new(token_start, pos);

        if let Some(rest) = before.strip_prefix("/show ")
            && !rest.contains(char::is_whitespace)
        {
            let lower = token.to_ascii_lowercase();
            return ["output", "request"]
                .into_iter()
                .filter(|item| item.starts_with(&lower))
                .map(|item| suggestion(item.to_owned(), span))
                .collect();
        }

        if let Some(query) = token.strip_prefix('@') {
            return self.complete_workspace_files(query, span);
        }

        if token.starts_with('/') {
            let lower = token.to_ascii_lowercase();
            return self
                .commands
                .iter()
                .filter(|cmd| cmd.to_ascii_lowercase().starts_with(&lower))
                .map(|cmd| suggestion(cmd.clone(), span))
                .collect();
        }

        if token.starts_with('$') {
            let lower = token.to_ascii_lowercase();
            return self
                .skills
                .iter()
                .filter(|skill| skill.to_ascii_lowercase().starts_with(&lower))
                .map(|skill| suggestion(skill.clone(), span))
                .collect();
        }

        Vec::new()
    }
}

fn suggestion(value: String, span: Span) -> Suggestion {
    Suggestion {
        value,
        display_override: None,
        description: None,
        style: None,
        extra: None,
        span,
        append_whitespace: true,
        match_indices: None,
    }
}

pub(super) fn collect_workspace_files(root: &Path) -> Vec<String> {
    let mut results = Vec::new();
    let mut stack: Vec<(PathBuf, String, usize)> = vec![(root.to_path_buf(), String::new(), 0)];
    while let Some((dir, prefix, depth)) = stack.pop() {
        if results.len() >= MAX_WORKSPACE_FILES || depth > MAX_SCAN_DEPTH {
            continue;
        }
        let Ok(entries) = fs::read_dir(&dir) else {
            continue;
        };
        let mut children: Vec<(String, PathBuf, bool)> = Vec::new();
        for entry in entries.flatten() {
            let name = entry.file_name().to_string_lossy().into_owned();
            let Ok(file_type) = entry.file_type() else {
                continue;
            };
            if file_type.is_symlink() {
                continue;
            }
            let is_dir = file_type.is_dir();
            if is_dir && IGNORED_DIRS.contains(&name.as_str()) {
                continue;
            }
            children.push((name, entry.path(), is_dir));
        }
        children.sort_by(|a, b| a.0.cmp(&b.0));
        // Push subdirectories in reverse so alphabetical order is preserved on pop.
        for (name, path, is_dir) in children.into_iter().rev() {
            let rel = if prefix.is_empty() {
                name
            } else {
                format!("{prefix}/{name}")
            };
            if is_dir {
                stack.push((path, rel, depth + 1));
            } else if results.len() < MAX_WORKSPACE_FILES {
                results.push(rel);
            }
        }
    }
    results.sort();
    results
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn completes_commands_skills_show_subcommands_and_workspace_files() {
        let temp = tempfile::tempdir().unwrap();
        fs::create_dir_all(temp.path().join("src/cli")).unwrap();
        fs::create_dir_all(temp.path().join(".git/objects")).unwrap();
        fs::create_dir_all(temp.path().join("target/debug")).unwrap();
        fs::write(temp.path().join("src/main.rs"), "fn main() {}\n").unwrap();
        fs::write(temp.path().join("src/cli/args.rs"), "").unwrap();
        fs::write(temp.path().join(".git/objects/ignored"), "").unwrap();
        fs::write(temp.path().join("target/debug/ignored"), "").unwrap();

        let mut completer = ReplCompleter::new(
            vec!["/help".into(), "/show".into(), "/diff".into()],
            &["code-review".into()],
            Some(temp.path().to_path_buf()),
        );

        let slash = completer.complete("/sh", 3);
        assert_eq!(slash.len(), 1);
        assert_eq!(slash[0].value, "/show");

        let show_sub = completer.complete("/show o", 7);
        assert_eq!(show_sub.len(), 1);
        assert_eq!(show_sub[0].value, "output");

        let skill = completer.complete("use $code", 9);
        assert_eq!(skill.len(), 1);
        assert_eq!(skill[0].value, "$code-review");
        assert_eq!(skill[0].span, Span::new(4, 9));

        let files = completer.complete("inspect @src/", 13);
        let values: Vec<&str> = files.iter().map(|s| s.value.as_str()).collect();
        assert_eq!(values, vec!["@src/cli/args.rs", "@src/main.rs"]);
        assert_eq!(files[0].span, Span::new(8, 13));

        let substring = completer.complete("@args", 5);
        assert_eq!(substring.len(), 1);
        assert_eq!(substring[0].value, "@src/cli/args.rs");
    }
}
