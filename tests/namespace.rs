//! The namespace a runtime serves is a contract, `spec/namespace-v0.md`:
//! frontends, scripts, and the model in the VM all read it by path. This
//! walks a live runtime's tree from both places a client attaches, the root
//! and a session, and holds it to `spec/vectors/namespace/tree.json`.
//!
//! A change that adds, removes, or retypes a path fails here until the
//! vector, and the spec beside it, say so. Adding a path is compatible and
//! keeps the version; removing, renaming, or retyping one is not, and needs
//! a new version. Run with `ANSI_BLESS_NAMESPACE=1` to rewrite the vector
//! from what the runtime serves, then review the diff.

use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::thread;
use std::time::{Duration, Instant};

use ansi::host::runtime_services::RuntimePaths;
use ansi_ninep::Client;
use serde_json::{Value, json};
use tempfile::TempDir;

const VECTOR: &str = concat!(
    env!("CARGO_MANIFEST_DIR"),
    "/spec/vectors/namespace/tree.json"
);

struct Runtime {
    home: TempDir,
    root: TempDir,
    database: PathBuf,
    server: Child,
}

impl Runtime {
    fn start() -> Self {
        let home = TempDir::new().unwrap();
        let root = TempDir::new().unwrap();
        let controller = home.path().join("host-shell-controller");
        fs::copy(
            concat!(
                env!("CARGO_MANIFEST_DIR"),
                "/tests/support/host_shell_controller.py"
            ),
            &controller,
        )
        .unwrap();
        fs::set_permissions(&controller, fs::Permissions::from_mode(0o700)).unwrap();
        // Nothing listens on port 1, so the one turn fails at once.
        fs::write(
            root.path().join("ansi.toml"),
            "[[models]]\nname = \"absent\"\nmodel = \"absent\"\n\
             url = \"http://127.0.0.1:1/v1/chat/completions\"\ndefault = true\n",
        )
        .unwrap();
        let database = home.path().join(".ansi/ansi.sqlite");
        let mut runtime = Self {
            server: Command::new("true").spawn().unwrap(),
            home,
            root,
            database,
        };
        runtime.server = runtime
            .command()
            .arg("serve")
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .unwrap();
        let started = Instant::now();
        while !runtime
            .command()
            .arg("status")
            .output()
            .unwrap()
            .status
            .success()
        {
            assert!(
                started.elapsed() < Duration::from_secs(10),
                "the runtime must start within ten seconds"
            );
            assert!(
                runtime.server.try_wait().unwrap().is_none(),
                "the runtime exited while starting"
            );
            thread::sleep(Duration::from_millis(20));
        }
        runtime
    }

    fn command(&self) -> Command {
        let mut command = Command::new(env!("CARGO_BIN_EXE_ansi"));
        command
            .current_dir(self.root.path())
            .arg("--session-store")
            .arg(&self.database)
            .env("HOME", self.home.path())
            .env("XDG_STATE_HOME", self.home.path().join(".local/state"))
            .env(
                "ANSI_SHELL_CONTROLLER",
                self.home.path().join("host-shell-controller"),
            )
            .env_remove("ANSI_SESSION")
            .env_remove("ANSI_SESSION_STORE")
            .env_remove("ANSI_AGENT_EXECUTION")
            .stdin(Stdio::null());
        command
    }

    fn socket(&self) -> PathBuf {
        RuntimePaths::for_database(&self.database)
            .unwrap()
            .socket()
            .to_path_buf()
    }
}

impl Drop for Runtime {
    fn drop(&mut self) {
        let _stopped = self.command().arg("stop").output();
        let _waited = self.server.wait();
    }
}

/// What a client can do with a path: list it, read it, or also write it.
fn kind(client: &mut Client, path: &str) -> &'static str {
    let mode = client.mode(path).unwrap();
    if mode & 0o170_000 == 0o040_000 {
        "directory"
    } else if mode & 0o222 != 0 {
        "control"
    } else {
        "file"
    }
}

/// Replaces a name the runtime generates with the placeholder the spec uses
/// for it; `parent` is the normalized path of the directory holding it.
fn placeholder(parent: &str, name: &str, session: &str) -> Option<&'static str> {
    if name == session {
        return Some("{session}");
    }
    if parent.is_empty() && name.starts_with("p-") {
        return Some("{actor}");
    }
    if parent.ends_with("turns") && name.parse::<u64>().is_ok() {
        return Some("{turn}");
    }
    match parent {
        "journal/queue" => Some("{queue_item}"),
        "journal/events" => Some("{event}"),
        "journal/objects" => Some("{object}"),
        "project/revisions" => Some("{revision}"),
        _ => None,
    }
}

fn walk(client: &mut Client, path: &str, shown: &str, session: &str, out: &mut Vec<Value>) {
    for name in client.list(path).unwrap() {
        let child = if path.is_empty() {
            name.clone()
        } else {
            format!("{path}/{name}")
        };
        let label = placeholder(shown, &name, session).unwrap_or(&name);
        let shown_child = if shown.is_empty() {
            label.to_owned()
        } else {
            format!("{shown}/{label}")
        };
        let kind = kind(client, &child);
        if out.iter().any(|entry| entry[0] == shown_child.as_str()) {
            continue;
        }
        out.push(json!([shown_child, kind]));
        // An actor at the root is a session's namespace, walked on its own.
        if kind == "directory" && label != "{actor}" {
            walk(client, &child, &shown_child, session, out);
        }
    }
}

fn tree(socket: &Path, attach: &str, session: &str) -> Vec<Value> {
    let mut client = Client::attach(socket, attach).unwrap();
    let mut out = Vec::new();
    walk(&mut client, "", "", session, &mut out);
    out.sort_by(|left, right| left[0].as_str().cmp(&right[0].as_str()));
    out
}

#[test]
fn the_served_namespace_matches_its_specification() {
    let runtime = Runtime::start();
    // One prompt makes a session with a turn, so the per-session and
    // per-turn files are served too.
    let _failed = runtime.command().arg("hello").output().unwrap();
    let socket = runtime.socket();
    let mut root = Client::attach(&socket, "").unwrap();
    let session = root
        .list("sessions")
        .unwrap()
        .into_iter()
        .find(|name| name != "index" && name != "incomplete")
        .expect("the prompt must have made a session");
    let version = String::from_utf8(root.read("version").unwrap()).unwrap();
    let served = json!({
        "version": version.trim(),
        "root": tree(&socket, "", &session),
        "session": tree(&socket, &session, &session),
    });
    if std::env::var_os("ANSI_BLESS_NAMESPACE").is_some() {
        let mut text = serde_json::to_string_pretty(&served).unwrap();
        text.push('\n');
        fs::create_dir_all(Path::new(VECTOR).parent().unwrap()).unwrap();
        fs::write(VECTOR, text).unwrap();
        return;
    }
    let specified: Value = serde_json::from_str(&fs::read_to_string(VECTOR).unwrap()).unwrap();
    assert_eq!(
        served,
        specified,
        "the namespace changed; if that is intended, update spec/namespace-v0.md \
         and rerun with ANSI_BLESS_NAMESPACE=1. Served:\n{}",
        serde_json::to_string_pretty(&served).unwrap()
    );
}
