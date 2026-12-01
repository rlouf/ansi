//! Integration tests for Phase 1 agent knobs: `temperature`, `timeline_tail_limit`,
//! `PromptTransform::StructuralTrim` on `bash` results, and `BashLimits`.

use std::io;
use std::path::Path;
use std::pin::pin;
use std::task::{Context, Poll, Waker};
use std::time::Duration;

use ansi_agent::{
    AbortReason, AbortSignal, BashLimits, BashTruncation, CapabilityExecutor, CapabilityInvocation,
    CommandOutput, CommandRunner, PromptEnvironment, PromptInput, PromptTransform, ShellContext,
    ShellExecutor, bash_capability, build_prompt,
};
use serde_json::{Map, Value, json};

struct NeverAbort;

impl AbortSignal for NeverAbort {
    fn reason(&self) -> Option<AbortReason> {
        None
    }
}

struct StubRunner {
    stdout: String,
    seen_timeout: Option<Duration>,
}

impl CommandRunner for StubRunner {
    fn run_shell(
        &mut self,
        _command: &str,
        _base_directory: &Path,
        _context: &ShellContext,
        timeout: Duration,
        _abort: &dyn AbortSignal,
    ) -> io::Result<CommandOutput> {
        self.seen_timeout = Some(timeout);
        Ok(CommandOutput {
            status: 0,
            stdout: self.stdout.clone(),
            stderr: String::new(),
            duration_ms: 1,
            timed_out: false,
        })
    }
}

fn object(value: Value) -> Map<String, Value> {
    let Value::Object(map) = value else {
        panic!("expected object");
    };
    map
}

fn block_on<F: std::future::Future>(future: F) -> F::Output {
    let mut context = Context::from_waker(Waker::noop());
    let mut future = pin!(future);
    loop {
        match future.as_mut().poll(&mut context) {
            Poll::Ready(output) => return output,
            Poll::Pending => std::thread::yield_now(),
        }
    }
}

#[test]
fn structural_trim_compacts_large_historical_bash_results() {
    let big_output = "x".repeat(400);
    let timeline = vec![
        object(json!({
            "type": "model",
            "role": "assistant",
            "content": "",
            "tool_calls": [{
                "id": "call_1",
                "type": "function",
                "function": {"name": "bash", "arguments": "{\"command\":\"cat big\"}"}
            }]
        })),
        object(json!({
            "type": "tool_result",
            "tool_call_id": "call_1",
            "result": {
                "ok": true,
                "content": [{"type": "text", "text": big_output}]
            }
        })),
    ];
    let env = PromptEnvironment {
        working_directory: "/workspace".to_owned(),
        calendar_date: "2026-11-25".to_owned(),
    };
    let prompt = build_prompt(
        &PromptInput {
            objective: "Continue".to_owned(),
            timeline,
            transform: PromptTransform::StructuralTrim {
                max_content_chars: 64,
            },
            ..PromptInput::default()
        },
        &env,
    )
    .expect("prompt builds");

    assert!(
        prompt
            .components
            .iter()
            .any(|component| component.kind == "compacted_context"),
        "expected large historical bash result to be structurally trimmed"
    );
}

#[test]
fn prompt_honors_custom_temperature_and_timeline_tail_limit() {
    let timeline: Vec<Map<String, Value>> = (0..6)
        .map(|index| {
            object(json!({
                "type": "user_message",
                "content": format!("msg-{index}")
            }))
        })
        .collect();
    let env = PromptEnvironment {
        working_directory: "/workspace".to_owned(),
        calendar_date: "2026-11-25".to_owned(),
    };
    let prompt = build_prompt(
        &PromptInput {
            objective: "Latest".to_owned(),
            timeline,
            temperature: Some(0.0),
            timeline_tail_limit: Some(2),
            ..PromptInput::default()
        },
        &env,
    )
    .expect("prompt builds");

    assert_eq!(prompt.model_input.temperature, Some(0.0));
    assert_eq!(prompt.request_payload["temperature"], json!(0.0));
    let contents: Vec<&str> = prompt
        .model_input
        .messages
        .iter()
        .filter_map(|msg| msg.get("content").and_then(Value::as_str))
        .collect();
    assert!(!contents.iter().any(|c| c.contains("msg-3")));
    assert!(contents.iter().any(|c| c.contains("msg-4")));
    assert!(contents.iter().any(|c| c.contains("msg-5")));
}

#[test]
fn shell_executor_applies_custom_bash_limits_and_truncation_modes() {
    let runner = StubRunner {
        stdout: "0123456789".to_owned(),
        seen_timeout: None,
    };
    let limits = BashLimits {
        default_timeout_seconds: 42.0,
        max_output_chars: 4,
        truncation: BashTruncation::Tail,
    };
    let mut executor = ShellExecutor::new(runner).with_limits(limits);
    let invocation = CapabilityInvocation {
        capability_id: bash_capability().id,
        params: object(json!({"command": "echo test"})),
        base_directory: Some("/workspace".to_owned()),
        effect_key: None,
        event_id: None,
    };
    let result = block_on(executor.execute(&invocation, &NeverAbort)).expect("bash executes");
    let text = result["content"][0]["text"].as_str().unwrap();
    assert!(text.contains("... 6 characters truncated ...\n6789"));
    assert_eq!(result["metadata"]["stdout_truncated"], json!(true));
}
