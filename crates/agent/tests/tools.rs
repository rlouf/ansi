//! Shared Python and Rust conformance vectors for the one tool, `bash`.

use std::fs;
use std::future::Future;
use std::io;
use std::path::{Path, PathBuf};
use std::pin::pin;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Arc;
use std::task::{Context, Poll, Waker};
use std::time::Duration;

use ansi_agent::{
    bash_capability, bounded_output, AbortReason, AbortSignal, CapabilityExecutor,
    CapabilityInvocation, CommandRunner, ShellContext, ShellExecutor, SystemCommandRunner,
};
use serde::Deserialize;
use serde_json::{json, Map, Value};

static NEXT_TEMP_ID: AtomicU64 = AtomicU64::new(0);

#[derive(Deserialize)]
struct ToolVectors {
    bounds: Bounds,
    capabilities: Vec<Value>,
    cases: Vec<ToolCase>,
}

#[derive(Deserialize)]
struct Bounds {
    bash_output: BashOutputBound,
}

#[derive(Deserialize)]
struct BashOutputBound {
    expected_text: String,
    expected_truncated: bool,
    input: String,
    limit: usize,
}

#[derive(Deserialize)]
struct ToolCase {
    name: String,
    capability: String,
    input: Map<String, Value>,
    expected: Value,
}

struct TempWorkspace {
    path: PathBuf,
}

impl TempWorkspace {
    fn new() -> Self {
        let id = NEXT_TEMP_ID.fetch_add(1, Ordering::Relaxed);
        let path = std::env::temp_dir().join(format!(
            "ansi-agent-tool-vectors-{}-{id}",
            std::process::id()
        ));
        fs::create_dir(&path).unwrap();
        TempWorkspace { path }
    }
}

impl Drop for TempWorkspace {
    fn drop(&mut self) {
        fs::remove_dir_all(&self.path).unwrap();
    }
}

struct ActiveAbort;

impl AbortSignal for ActiveAbort {
    fn reason(&self) -> Option<AbortReason> {
        None
    }
}

#[derive(Clone, Default)]
struct SharedAbort {
    cancelled: Arc<AtomicBool>,
}

impl SharedAbort {
    fn cancel(&self) {
        self.cancelled.store(true, Ordering::SeqCst);
    }
}

impl AbortSignal for SharedAbort {
    fn reason(&self) -> Option<AbortReason> {
        self.cancelled
            .load(Ordering::SeqCst)
            .then_some(AbortReason::Cancelled)
    }
}

fn block_on<F: Future>(future: F) -> F::Output {
    let mut context = Context::from_waker(Waker::noop());
    let mut future = pin!(future);
    loop {
        match future.as_mut().poll(&mut context) {
            Poll::Ready(output) => return output,
            Poll::Pending => std::thread::yield_now(),
        }
    }
}

fn vectors() -> ToolVectors {
    let workspace = Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .unwrap()
        .parent()
        .unwrap();
    let path = workspace.join("spec/vectors/agent/tools.json");
    serde_json::from_slice(&fs::read(path).unwrap()).unwrap()
}

fn execute_system(capability: &str, params: Map<String, Value>, workspace: &Path) -> Value {
    let mut executor = ShellExecutor::default();
    let invocation = CapabilityInvocation {
        capability_id: capability.parse().unwrap(),
        params,
        base_directory: Some(workspace.display().to_string()),
        effect_key: None,
        event_id: None,
    };
    Value::Object(block_on(executor.execute(&invocation, &ActiveAbort)).unwrap())
}

fn normalize_duration(actual: &mut Value) {
    let metadata = actual
        .as_object_mut()
        .unwrap()
        .get_mut("metadata")
        .unwrap()
        .as_object_mut()
        .unwrap();
    assert!(metadata.get("duration_ms").unwrap().as_u64().is_some());
    metadata.insert(
        "duration_ms".to_owned(),
        Value::String("<duration-ms>".to_owned()),
    );
}

#[test]
fn the_bash_declaration_matches_python_ground_truth() {
    let vectors = vectors();
    assert_eq!(
        vectors.capabilities,
        vec![serde_json::to_value(bash_capability()).unwrap()]
    );
}

#[test]
fn bounded_output_matches_python_ground_truth() {
    let bound = vectors().bounds.bash_output;
    assert_eq!(
        bounded_output(&bound.input, bound.limit),
        (bound.expected_text, bound.expected_truncated)
    );
}

#[test]
fn bash_vector_matches_python_ground_truth() {
    let vectors = vectors();
    let case = vectors
        .cases
        .iter()
        .find(|case| case.name == "bash_success")
        .unwrap();
    let workspace = TempWorkspace::new();
    let mut actual = execute_system(&case.capability, case.input.clone(), &workspace.path);
    normalize_duration(&mut actual);
    assert_eq!(actual, case.expected);
}

#[test]
fn bash_runs_bash_not_sh() {
    let workspace = TempWorkspace::new();
    let result = execute_system(
        "ansi.bash",
        object(json!({"command": "[[ -n $BASH_VERSION ]] && echo \"${BASH_VERSION%%.*}\""})),
        &workspace.path,
    );
    assert_eq!(result["ok"], true, "{result}");
    let text = result["content"][0]["text"].as_str().unwrap();
    assert!(text.contains("stdout:\n"), "{text}");
}

#[test]
fn a_missing_command_is_a_tool_error_not_a_crash() {
    let workspace = TempWorkspace::new();
    let result = execute_system(
        "ansi.bash",
        object(json!({"command": "  "})),
        &workspace.path,
    );
    assert_eq!(result["ok"], false);
    assert_eq!(result["error"]["code"], "missing-command");
}

#[test]
fn only_bash_is_executed() {
    let workspace = TempWorkspace::new();
    let result = execute_system(
        "ansi.read",
        object(json!({"path": "input.txt"})),
        &workspace.path,
    );
    assert_eq!(result["ok"], false);
    assert_eq!(result["error"]["code"], "unknown-native-tool");
}

#[test]
fn bash_reports_nonzero_exit_and_bounds_both_output_streams() {
    let workspace = TempWorkspace::new();
    let command = "printf '%012010d' 0; printf '%012011d' 0 >&2; exit 7";
    let result = execute_system(
        "ansi.bash",
        object(json!({"command": command, "timeout": 5})),
        &workspace.path,
    );
    assert_eq!(result["ok"], false);
    assert_eq!(result["error"]["code"], "bash-failed");
    assert_eq!(result["metadata"]["status"], 7);
    assert_eq!(result["metadata"]["timed_out"], false);
    assert_eq!(result["metadata"]["stdout_truncated"], true);
    assert_eq!(result["metadata"]["stderr_truncated"], true);
    let text = result["content"][0]["text"].as_str().unwrap();
    assert!(text.contains("... 10 characters truncated ..."));
    assert!(text.contains("... 11 characters truncated ..."));
}

#[cfg(unix)]
#[test]
fn bash_timeout_kills_the_descendant_process_group() {
    let workspace = TempWorkspace::new();
    let command = "(sleep 2; printf survived > descendant.txt) & wait";
    let result = execute_system(
        "ansi.bash",
        object(json!({"command": command, "timeout": 1})),
        &workspace.path,
    );
    assert_eq!(result["ok"], false);
    assert_eq!(result["error"]["code"], "bash-timeout");
    assert_eq!(
        result["error"]["message"],
        "command timed out after 1s and was killed"
    );
    assert_eq!(result["metadata"]["status"], -9);
    assert_eq!(result["metadata"]["timed_out"], true);
    std::thread::sleep(Duration::from_millis(1_250));
    assert!(!workspace.path.join("descendant.txt").exists());
}

#[cfg(unix)]
#[test]
fn bash_cancellation_kills_the_descendant_process_group() {
    let workspace = TempWorkspace::new();
    let mut executor = ShellExecutor::default();
    let invocation = CapabilityInvocation {
        capability_id: "ansi.bash".parse().unwrap(),
        params: object(json!({
            "command": "(sleep 1; printf survived > descendant.txt) & wait",
            "timeout": 5,
        })),
        base_directory: Some(workspace.path.display().to_string()),
        effect_key: None,
        event_id: None,
    };
    let abort = SharedAbort::default();
    let trigger = abort.clone();
    let canceller = std::thread::spawn(move || {
        std::thread::sleep(Duration::from_millis(50));
        trigger.cancel();
    });

    let error = block_on(executor.execute(&invocation, &abort)).unwrap_err();

    canceller.join().unwrap();
    assert_eq!(error.message, "tool execution aborted: cancelled");
    std::thread::sleep(Duration::from_millis(1_100));
    assert!(!workspace.path.join("descendant.txt").exists());
}

#[cfg(unix)]
#[test]
fn shell_cancellation_kills_the_descendant_process_group() {
    let workspace = TempWorkspace::new();
    let mut runner = SystemCommandRunner;
    let abort = SharedAbort::default();
    let trigger = abort.clone();
    let canceller = std::thread::spawn(move || {
        std::thread::sleep(Duration::from_millis(50));
        trigger.cancel();
    });

    let error = match runner.run_shell(
        "(sleep 1; printf survived > descendant.txt) & wait",
        &workspace.path,
        &ShellContext::default(),
        Duration::from_secs(5),
        &abort,
    ) {
        Ok(_output) => panic!("the cancelled command must stop"),
        Err(error) => error,
    };

    canceller.join().unwrap();
    assert_eq!(error.kind(), io::ErrorKind::Interrupted);
    std::thread::sleep(Duration::from_millis(1_100));
    assert!(!workspace.path.join("descendant.txt").exists());
}

fn object(value: Value) -> Map<String, Value> {
    let Value::Object(value) = value else {
        panic!("fixture params must be a JSON object")
    };
    value
}
