//! Integration tests for Phase 1 agent knobs: `temperature`, `timeline_tail_limit`,
//! `PromptTransform::StructuralTrim` on `bash` results, and `BashLimits`.

use std::io;
use std::path::Path;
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

mod support;
use support::block_on;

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

#[test]
fn bash_capability_with_max_timeout_allows_long_waits_and_clamps_ceiling() {
    let long_bash = ansi_agent::bash_capability_with_max_timeout(86_400.0);
    assert_eq!(
        long_bash.input_schema["properties"]["timeout"]["maximum"],
        json!(86_400.0)
    );
    let clamped = ansi_agent::bash_capability_with_max_timeout(1_000_000.0);
    assert_eq!(
        clamped.input_schema["properties"]["timeout"]["maximum"],
        json!(86_400.0)
    );
}

#[test]
fn usage_meter_appends_one_line_footer_without_altering_primary_stdout_block() {
    use std::pin::Pin;
    use std::sync::atomic::{AtomicI64, Ordering};

    struct SeqGateway {
        turns: Vec<ansi_agent::ModelOutput>,
    }
    impl ansi_agent::ModelGateway for SeqGateway {
        fn generate<'a>(
            &'a mut self,
            _input: &'a ansi_agent::ModelInput,
            _request: &'a ansi_agent::ModelRequest,
            _observer: &'a mut dyn ansi_agent::AgentObserver,
            _abort: &'a dyn ansi_agent::AbortSignal,
        ) -> Pin<
            Box<
                dyn std::future::Future<
                        Output = Result<ansi_agent::ModelOutput, ansi_agent::AgentError>,
                    > + 'a,
            >,
        > {
            let next = self.turns.remove(0);
            Box::pin(async move { Ok(next) })
        }
    }
    struct NoopObserver;
    impl ansi_agent::AgentObserver for NoopObserver {
        fn observe(&mut self, _observation: ansi_agent::Observation) {}
    }
    struct NoopRecorder;
    impl ansi_agent::DraftRecorder for NoopRecorder {
        fn record(
            &mut self,
            event_id: &str,
            _draft: &ansi_journal::DraftEvent,
        ) -> Result<String, ansi_agent::AgentError> {
            Ok(event_id.to_owned())
        }
    }
    struct SeqIds(usize);
    impl ansi_agent::IdSource for SeqIds {
        fn next_id(&mut self) -> Result<String, ansi_agent::AgentError> {
            self.0 += 1;
            Ok(format!("id-{}", self.0))
        }
    }
    struct StepClock(AtomicI64);
    impl ansi_agent::Clock for StepClock {
        fn now_millis(&self) -> i64 {
            self.0.fetch_add(1_500, Ordering::SeqCst)
        }
    }

    let mut gateway = SeqGateway {
        turns: vec![
            ansi_agent::ModelOutput {
                message: object(json!({
                    "role": "assistant",
                    "content": "",
                    "tool_calls": [{
                        "id": "call-1",
                        "type": "function",
                        "function": {"name": "bash", "arguments": "{\"command\":\"echo hi\"}"}
                    }]
                })),
                telemetry: object(json!({
                    "usage": {
                        "input_tokens": 1200,
                        "cache_read_input_tokens": 800,
                        "output_tokens": 50
                    }
                })),
                streamed_content: false,
            },
            ansi_agent::ModelOutput {
                message: object(json!({"role": "assistant", "content": "Done."})),
                telemetry: Map::new(),
                streamed_content: false,
            },
        ],
    };
    let mut executor = ShellExecutor::new(StubRunner {
        stdout: "hi\n".to_owned(),
        seen_timeout: None,
    });
    let capabilities = vec![ansi_agent::bash_capability_with_max_timeout(86_400.0)];
    let mut observer = NoopObserver;
    let mut recorder = NoopRecorder;
    let mut ids = SeqIds(0);
    let clock = StepClock(AtomicI64::new(10_000));
    let invocation = ansi_agent::AgentInvocation {
        objective: "Say hi".to_owned(),
        system_prompt: Some("Test".to_owned()),
        model_name: Some("test-model".to_owned()),
        model_api: Some(ansi_agent::ModelApi::ChatCompletions),
        max_tokens: 512,
        max_model_calls: 4,
        allowed_capabilities: vec![capabilities[0].id.clone()],
        session_id: Some("sess-meter".to_owned()),
        run_id: Some("run-meter".to_owned()),
        environment: PromptEnvironment {
            working_directory: "/workspace".to_owned(),
            calendar_date: "2026-12-03".to_owned(),
        },
        ..ansi_agent::AgentInvocation::default()
    };

    // The host ends the line with a remark of its own, such as unread mail.
    let mail_note = || Some("mail 2".to_owned());
    let run = block_on(
        ansi_agent::AgentRunner::new(
            &capabilities,
            &mut gateway,
            &mut executor,
            &mut observer,
            &mut recorder,
            &mut ids,
            &NeverAbort,
            &clock,
        )
        .with_usage_meter(true)
        .with_meter_note(&mail_note)
        .run(&invocation),
    )
    .expect("run succeeds");
    assert_eq!(run.final_answer, "Done.");

    let tool_result = run
        .events
        .iter()
        .find(|ev| ev.event_type == "ansi.tool_call.completed")
        .expect("tool_call.completed event");
    let content = tool_result.payload["result"]["content"]
        .as_array()
        .expect("content array");
    assert_eq!(content.len(), 2);
    assert!(content[0]["text"].as_str().unwrap().contains("hi"));
    assert!(!content[0]["text"].as_str().unwrap().contains("[meter]"));
    let meter = content[1]["text"].as_str().unwrap();
    assert!(
        meter
            .starts_with("[meter] step 1 | context 1200 tok | total in 1200 (cached 800) out 50 |"),
        "unexpected meter line: {meter}"
    );
    assert!(!meter.contains("/context/compact"));
    assert!(meter.ends_with(" elapsed | mail 2"), "{meter}");
}

#[test]
fn output_spill_saves_oversized_streams_and_command_preview_avoids_heredoc_echo() {
    struct MemorySpill(Vec<(String, String)>);
    impl ansi_agent::OutputSpill for MemorySpill {
        fn spill(&mut self, stream: &str, content: &str) -> Option<String> {
            let idx = self.0.len() + 1;
            self.0.push((stream.to_owned(), content.to_owned()));
            Some(format!("/context/outputs/{idx:03}-{stream}.txt"))
        }
    }

    let heredoc_cmd = format!(
        "cat > /app/big.py <<'EOF'\n{}\nEOF",
        "print('line')\n".repeat(40)
    );
    let runner = StubRunner {
        stdout: "0123456789ABCDEF".to_owned(),
        seen_timeout: None,
    };
    let limits = BashLimits {
        default_timeout_seconds: 30.0,
        max_output_chars: 6,
        truncation: BashTruncation::HeadTail,
    };
    let mut executor = ShellExecutor::new(runner)
        .with_limits(limits)
        .with_output_spill(MemorySpill(Vec::new()));
    let invocation = CapabilityInvocation {
        capability_id: bash_capability().id,
        params: object(json!({"command": heredoc_cmd})),
        base_directory: Some("/workspace".to_owned()),
        effect_key: None,
        event_id: None,
    };
    let result = block_on(executor.execute(&invocation, &NeverAbort)).expect("bash executes");
    let text = result["content"][0]["text"].as_str().unwrap();
    assert!(
        text.contains("full 16 chars saved at /context/outputs/001-stdout.txt"),
        "missing spill path in truncated text: {text}"
    );
    assert_eq!(
        result["metadata"]["stdout_output_path"],
        json!("/context/outputs/001-stdout.txt")
    );
    // Multiline heredoc is summarized in direct text rather than echoed verbatim.
    assert!(text.starts_with("$ cat > /app/big.py <<'EOF' ... ("));
    assert!(!text.contains("print('line')\nprint('line')"));
    // Journal metadata retains full command, while projected prompt compacts metadata.command.
    assert_eq!(result["metadata"]["command"], json!(heredoc_cmd));

    let env = PromptEnvironment {
        working_directory: "/workspace".to_owned(),
        calendar_date: "2026-12-06".to_owned(),
    };
    let prompt = build_prompt(
        &PromptInput {
            objective: "Check".to_owned(),
            timeline: vec![
                object(json!({
                    "type": "model",
                    "role": "assistant",
                    "content": "",
                    "_anthropic_thinking": [{"type": "thinking", "thinking": "x".repeat(400), "signature": "sig"}],
                    "tool_calls": [{
                        "id": "call-h1",
                        "type": "function",
                        "function": {"name": "bash", "arguments": json!({"command": heredoc_cmd}).to_string()}
                    }]
                })),
                object(json!({
                    "type": "tool_result",
                    "tool_call_id": "call-h1",
                    "result": result,
                })),
            ],
            ..PromptInput::default()
        },
        &env,
    )
    .expect("prompt builds");

    let tool_msg = prompt
        .model_input
        .messages
        .iter()
        .find(|m| m.get("role") == Some(&json!("tool")))
        .expect("tool message");
    let tool_content = tool_msg["content"].as_str().unwrap();
    assert!(
        tool_content.starts_with("$ cat > /app/big.py <<'EOF' ... ("),
        "bash tool_result must project as raw plain text, not JSON wrapper: {tool_content}"
    );
    assert!(
        !tool_content.contains("\"metadata\""),
        "projected bash tool_result must omit JSON metadata wrapper: {tool_content}"
    );
    assert!(
        !tool_content.contains("print('line')\nprint('line')"),
        "projected tool_result must not duplicate multiline heredoc: {tool_content}"
    );

    let assistant_comp = prompt
        .components
        .iter()
        .find(|c| c.kind == "assistant_message")
        .expect("assistant component");
    let est = ansi_agent::estimated_component_tokens(assistant_comp).expect("token estimate");
    assert!(
        est >= 100,
        "estimated_component_tokens must include thinking & tool_calls, got {est}"
    );
}

#[test]
fn bash_tool_results_project_as_raw_unescaped_text_while_structured_tools_stay_json() {
    let html_stdout = "<div class=\"hero\">\n  <p>\"quoted\" &amp; <b>bold</b></p>\n</div>\n";
    let bash_result = json!({
        "ok": true,
        "content": [
            {"type": "text", "text": format!("$ cat page.html\nexit 0\nstdout:\n{html_stdout}")},
            {"type": "text", "text": "[meter] step 1 | context 500 tok | total in 500 (cached 0) out 20 | 1.0s elapsed"}
        ],
        "metadata": {
            "command": "cat page.html",
            "status": 0,
            "duration_ms": 12,
            "timed_out": false,
            "stdout_truncated": false,
            "stderr_truncated": false
        }
    });
    let structured_result = json!({
        "ok": true,
        "content": [{"type": "text", "text": "1.0"}],
        "metadata": {"key": "version"}
    });
    let env = PromptEnvironment {
        working_directory: "/workspace".to_owned(),
        calendar_date: "2026-12-06".to_owned(),
    };
    let prompt = build_prompt(
        &PromptInput {
            objective: "Inspect".to_owned(),
            timeline: vec![
                object(json!({
                    "type": "model",
                    "role": "assistant",
                    "content": "",
                    "tool_calls": [
                        {"id": "call-bash", "type": "function", "function": {"name": "bash", "arguments": "{\"command\":\"cat page.html\"}"}},
                        {"id": "call-lookup", "type": "function", "function": {"name": "lookup", "arguments": "{}"}}
                    ]
                })),
                object(json!({"type": "tool_result", "tool_call_id": "call-bash", "result": bash_result})),
                object(json!({"type": "tool_result", "tool_call_id": "call-lookup", "result": structured_result})),
            ],
            ..PromptInput::default()
        },
        &env,
    )
    .expect("prompt builds");

    let bash_msg = prompt
        .model_input
        .messages
        .iter()
        .find(|m| m.get("tool_call_id") == Some(&json!("call-bash")))
        .expect("bash tool msg");
    let bash_text = bash_msg["content"].as_str().unwrap();
    assert_eq!(
        bash_text,
        format!(
            "$ cat page.html\nexit 0\nstdout:\n{html_stdout}[meter] step 1 | context 500 tok | total in 500 (cached 0) out 20 | 1.0s elapsed"
        )
    );
    assert!(!bash_text.contains("\\\""));
    assert!(!bash_text.contains("\\n"));

    let lookup_msg = prompt
        .model_input
        .messages
        .iter()
        .find(|m| m.get("tool_call_id") == Some(&json!("call-lookup")))
        .expect("lookup tool msg");
    assert_eq!(
        lookup_msg["content"].as_str().unwrap(),
        r#"{"ok":true,"content":[{"text":"1.0","type":"text"}],"metadata":{"key":"version"}}"#
    );
}

#[test]
fn failed_bash_result_does_not_duplicate_flattened_error_and_extra_item_keys_stay_json() {
    let failed_bash = json!({
        "ok": false,
        "content": [
            {"type": "text", "text": "$ pytest\nexit 1\nstdout:\nFAILED test_a\nFAILED test_b"},
            {"type": "text", "text": "[meter] step 2 | context 800 tok | total in 800 (cached 0) out 40 | 2.0s elapsed"}
        ],
        "metadata": {
            "command": "pytest",
            "status": 1,
            "duration_ms": 50,
            "timed_out": false,
            "stdout_truncated": false,
            "stderr_truncated": false
        },
        "error": {
            "code": "bash-failed",
            "message": "$ pytest exit 1 stdout: FAILED test_a FAILED test_b"
        }
    });
    let rich_item = json!({
        "ok": true,
        "content": [{"type": "text", "text": "a,b\n1,2", "mime": "text/csv"}]
    });
    let env = PromptEnvironment {
        working_directory: "/workspace".to_owned(),
        calendar_date: "2026-12-06".to_owned(),
    };
    let prompt = build_prompt(
        &PromptInput {
            objective: "Check errors".to_owned(),
            timeline: vec![
                object(json!({
                    "type": "model",
                    "role": "assistant",
                    "content": "",
                    "tool_calls": [
                        {"id": "call-fail", "type": "function", "function": {"name": "bash", "arguments": "{\"command\":\"pytest\"}"}},
                        {"id": "call-rich", "type": "function", "function": {"name": "export", "arguments": "{}"}}
                    ]
                })),
                object(json!({"type": "tool_result", "tool_call_id": "call-fail", "result": failed_bash})),
                object(json!({"type": "tool_result", "tool_call_id": "call-rich", "result": rich_item})),
            ],
            ..PromptInput::default()
        },
        &env,
    )
    .expect("prompt builds");

    let fail_msg = prompt
        .model_input
        .messages
        .iter()
        .find(|m| m.get("tool_call_id") == Some(&json!("call-fail")))
        .expect("failed bash msg");
    assert_eq!(
        fail_msg["content"].as_str().unwrap(),
        "$ pytest\nexit 1\nstdout:\nFAILED test_a\nFAILED test_b\n[meter] step 2 | context 800 tok | total in 800 (cached 0) out 40 | 2.0s elapsed"
    );

    let rich_msg = prompt
        .model_input
        .messages
        .iter()
        .find(|m| m.get("tool_call_id") == Some(&json!("call-rich")))
        .expect("rich item msg");
    assert!(rich_msg["content"].as_str().unwrap().starts_with('{'));
    assert!(
        rich_msg["content"]
            .as_str()
            .unwrap()
            .contains("\"mime\":\"text/csv\"")
    );
}

#[test]
fn prompt_propagates_output_schema_into_model_input_and_response_format() {
    let schema = object(json!({
        "type": "object",
        "properties": {
            "verdict": { "enum": ["pass", "fail"] }
        },
        "required": ["verdict"],
        "additionalProperties": false
    }));
    let env = PromptEnvironment {
        working_directory: "/workspace".to_owned(),
        calendar_date: "2026-12-06".to_owned(),
    };
    let without = build_prompt(
        &PromptInput {
            objective: "Evaluate.".to_owned(),
            ..PromptInput::default()
        },
        &env,
    )
    .expect("prompt without schema");
    assert!(without.model_input.output_schema.is_none());
    assert!(!without.request_payload.contains_key("response_format"));

    let with = build_prompt(
        &PromptInput {
            objective: "Evaluate.".to_owned(),
            output_schema: Some(schema.clone()),
            ..PromptInput::default()
        },
        &env,
    )
    .expect("prompt with schema");
    assert_eq!(with.model_input.output_schema.as_ref(), Some(&schema));
    let expected_format = json!({
        "type": "json_schema",
        "json_schema": {
            "name": "agent_output",
            "schema": Value::Object(schema.clone()),
        },
    });
    assert_eq!(with.request_payload["response_format"], expected_format);
    assert_ne!(without.prompt_object_id, with.prompt_object_id);

    // When tools are present, `response_format` stays deferred until forced.
    let bash_tool = json!({
        "type": "function",
        "function": {
            "name": "bash",
            "parameters": {"type": "object"},
        },
    });
    let with_tools = build_prompt(
        &PromptInput {
            objective: "Evaluate.".to_owned(),
            tools: vec![bash_tool.clone()],
            output_schema: Some(schema.clone()),
            ..PromptInput::default()
        },
        &env,
    )
    .expect("prompt with tools and schema");
    assert!(with_tools.request_payload.contains_key("tools"));
    assert!(!with_tools.request_payload.contains_key("response_format"));

    let forced = build_prompt(
        &PromptInput {
            objective: "Evaluate.".to_owned(),
            tools: vec![bash_tool],
            output_schema: Some(schema),
            force_output_schema: true,
            ..PromptInput::default()
        },
        &env,
    )
    .expect("forced schema prompt");
    assert!(!forced.request_payload.contains_key("tools"));
    assert_eq!(forced.request_payload["response_format"], expected_format);
    // System prompt prefix stays identical across tool and forced-schema turns for KV-cache reuse.
    assert_eq!(
        with_tools.model_input.messages[0],
        forced.model_input.messages[0]
    );
}

#[test]
fn default_invocation_has_no_step_cap() {
    assert_eq!(
        ansi_agent::AgentInvocation::default().max_model_calls,
        usize::MAX
    );
    let deserialized: ansi_agent::AgentInvocation =
        serde_json::from_value(json!({})).expect("default invocation deserializes");
    assert_eq!(deserialized.max_model_calls, usize::MAX);
}
