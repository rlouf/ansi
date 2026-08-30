//! Discovers bounded, model-relevant facts about the local execution environment.

use std::env;
use std::ffi::{OsStr, OsString};
use std::fs;
use std::path::{Path, PathBuf};

const CLI_TOOL_CANDIDATES: [(&str, &str); 12] = [
    ("rg", "fast recursive text search"),
    ("fd", "fast file discovery"),
    (
        "fzf",
        "fuzzy filtering; use --filter for non-interactive operation",
    ),
    ("find", "portable filesystem queries"),
    ("jq", "JSON queries and transformations"),
    (
        "yq",
        "YAML queries; inspect --version to identify the variant",
    ),
    ("pandoc", "document conversion and text extraction"),
    ("ast-grep", "syntax-aware structural code search"),
    (
        "semgrep",
        "semantic pattern and security scans; prefer targeted scans",
    ),
    ("ctags", "source symbol indexes"),
    ("git", "repository state, history, and diffs"),
    (
        "gh",
        "GitHub metadata and workflows; networked, authenticated, and potentially mutating",
    ),
];

/// Stable platform facts that affect commands generated for the local shell.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Platform {
    operating_system: String,
    architecture: String,
    family: String,
}

impl Platform {
    fn current() -> Self {
        Self {
            operating_system: env::consts::OS.to_owned(),
            architecture: env::consts::ARCH.to_owned(),
            family: env::consts::FAMILY.to_owned(),
        }
    }

    /// Returns Rust's normalized target operating-system name.
    #[must_use]
    pub fn operating_system(&self) -> &str {
        &self.operating_system
    }

    /// Returns Rust's normalized target architecture name.
    #[must_use]
    pub fn architecture(&self) -> &str {
        &self.architecture
    }

    /// Returns the broad target family, such as `unix` or `windows`.
    #[must_use]
    pub fn family(&self) -> &str {
        &self.family
    }
}

/// One catalogued command found on the session process's `PATH`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AvailableCliTool {
    command: String,
    description: String,
    executable: PathBuf,
}

impl AvailableCliTool {
    /// Returns the command name the model can invoke through Bash.
    #[must_use]
    pub fn command(&self) -> &str {
        &self.command
    }

    /// Returns the concise capability hint supplied to the model.
    #[must_use]
    pub fn description(&self) -> &str {
        &self.description
    }

    /// Returns the resolved executable used to establish availability.
    #[must_use]
    pub fn executable(&self) -> &Path {
        &self.executable
    }
}

/// Platform and catalogued CLI capabilities discovered for one harness session.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExecutionEnvironment {
    platform: Platform,
    bash: Option<PathBuf>,
    cli_tools: Vec<AvailableCliTool>,
}

impl ExecutionEnvironment {
    /// Discovers platform facts and catalogued executables outside the workspace.
    #[must_use]
    pub fn discover(workspace_root: &Path) -> Self {
        let search_path = env::var_os("PATH").unwrap_or_default();
        Self::discover_on_path(workspace_root, &search_path)
    }

    fn discover_on_path(workspace_root: &Path, search_path: &OsStr) -> Self {
        let bash = find_executable("bash", search_path, workspace_root);
        let cli_tools = CLI_TOOL_CANDIDATES
            .iter()
            .filter_map(|(command, description)| {
                find_executable(command, search_path, workspace_root).map(|executable| {
                    AvailableCliTool {
                        command: (*command).to_owned(),
                        description: (*description).to_owned(),
                        executable,
                    }
                })
            })
            .collect();
        Self {
            platform: Platform::current(),
            bash,
            cli_tools,
        }
    }

    /// Returns normalized platform facts.
    #[must_use]
    pub const fn platform(&self) -> &Platform {
        &self.platform
    }

    /// Returns the resolved Bash executable, when it was found on `PATH`.
    #[must_use]
    pub fn bash(&self) -> Option<&Path> {
        self.bash.as_deref()
    }

    /// Returns catalogued commands in stable probe order.
    #[must_use]
    pub fn cli_tools(&self) -> &[AvailableCliTool] {
        &self.cli_tools
    }

    pub(crate) fn bash_description_context(&self, workspace_root: &Path) -> String {
        let shell = self
            .bash()
            .map_or_else(|| "bash".to_owned(), |path| path.display().to_string());
        let mut context = format!(
            "Environment: {}/{} ({}); shell: {}; working directory: {}.",
            self.platform.operating_system(),
            self.platform.architecture(),
            self.platform.family(),
            shell,
            workspace_root.display()
        );
        if self.cli_tools.is_empty() {
            context.push_str(" No additional catalogued CLI utilities were detected on PATH.");
            return context;
        }
        context.push_str(" CLI utilities detected on PATH: ");
        for (index, tool) in self.cli_tools.iter().enumerate() {
            if index > 0 {
                context.push_str("; ");
            }
            context.push('`');
            context.push_str(tool.command());
            context.push_str("` — ");
            context.push_str(tool.description());
        }
        context.push('.');
        context
    }
}

fn find_executable(command: &str, search_path: &OsStr, workspace_root: &Path) -> Option<PathBuf> {
    for directory in env::split_paths(search_path) {
        if !directory.is_absolute() {
            continue;
        }
        let Some(canonical_directory) = fs::canonicalize(&directory).ok() else {
            continue;
        };
        if canonical_directory.starts_with(workspace_root) {
            continue;
        }
        for name in executable_names(command) {
            let candidate = canonical_directory.join(name);
            if !is_executable(&candidate) {
                continue;
            }
            let Some(executable) = fs::canonicalize(candidate).ok() else {
                continue;
            };
            if !executable.starts_with(workspace_root) {
                return Some(executable);
            }
        }
    }
    None
}

#[cfg(windows)]
fn executable_names(command: &str) -> Vec<OsString> {
    let extensions = env::var_os("PATHEXT").unwrap_or_else(|| ".COM;.EXE;.BAT;.CMD".into());
    let mut names = vec![OsString::from(command)];
    names.extend(
        extensions
            .to_string_lossy()
            .split(';')
            .filter(|extension| !extension.is_empty())
            .map(|extension| OsString::from(format!("{command}{extension}"))),
    );
    names
}

#[cfg(not(windows))]
fn executable_names(command: &str) -> Vec<OsString> {
    vec![OsString::from(command)]
}

#[cfg(unix)]
fn is_executable(path: &Path) -> bool {
    use std::os::unix::fs::PermissionsExt;

    fs::metadata(path)
        .is_ok_and(|metadata| metadata.is_file() && metadata.permissions().mode() & 0o111 != 0)
}

#[cfg(not(unix))]
fn is_executable(path: &Path) -> bool {
    fs::metadata(path).is_ok_and(|metadata| metadata.is_file())
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;

    #[cfg(unix)]
    fn make_executable(path: &Path) {
        use std::os::unix::fs::PermissionsExt;

        fs::write(path, "#!/bin/sh\n").expect("write executable");
        let mut permissions = fs::metadata(path).expect("metadata").permissions();
        permissions.set_mode(0o755);
        fs::set_permissions(path, permissions).expect("executable permissions");
    }

    #[cfg(not(unix))]
    fn make_executable(path: &Path) {
        fs::write(path, "executable").expect("write executable");
    }

    #[test]
    fn discovery_is_stable_and_ignores_workspace_commands() {
        let workspace = TempDir::new().expect("workspace");
        let installed = TempDir::new().expect("installed tools");
        make_executable(&workspace.path().join("rg"));
        make_executable(&installed.path().join("jq"));
        make_executable(&installed.path().join("rg"));
        let search_path = env::join_paths([workspace.path(), installed.path()]).expect("PATH");
        let workspace = workspace
            .path()
            .canonicalize()
            .expect("canonical workspace");

        let environment = ExecutionEnvironment::discover_on_path(&workspace, &search_path);
        let commands = environment
            .cli_tools()
            .iter()
            .map(AvailableCliTool::command)
            .collect::<Vec<_>>();

        assert_eq!(commands, ["rg", "jq"]);
        assert_eq!(
            environment.cli_tools()[0].executable(),
            installed
                .path()
                .join("rg")
                .canonicalize()
                .expect("canonical installed rg")
        );
    }

    #[test]
    fn bash_context_contains_platform_workspace_and_capability_hints() {
        let environment = ExecutionEnvironment {
            platform: Platform {
                operating_system: "linux".to_owned(),
                architecture: "x86_64".to_owned(),
                family: "unix".to_owned(),
            },
            bash: Some(PathBuf::from("/bin/bash")),
            cli_tools: vec![AvailableCliTool {
                command: "jq".to_owned(),
                description: "JSON queries and transformations".to_owned(),
                executable: PathBuf::from("/usr/bin/jq"),
            }],
        };

        assert_eq!(
            environment.bash_description_context(Path::new("/workspace")),
            "Environment: linux/x86_64 (unix); shell: /bin/bash; working directory: /workspace. CLI utilities detected on PATH: `jq` — JSON queries and transformations."
        );
    }
}
