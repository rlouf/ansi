use std::future::Future;
use std::pin::Pin;
use std::time::Duration;

use serde_json::{Map, Value, json};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;

use super::{ANTHROPIC_THINKING_FIELD, anthropic_request, decode_anthropic_stream};
use crate::capability::{
    Capability, CapabilityExecutor, CapabilityFuture, CapabilityInvocation, DraftRecorder, IdSource,
};
use crate::error::AgentError;
use crate::invocation::{AgentInvocation, PromptEnvironment};
use crate::model::{
    AbortReason, AbortSignal, AgentObserver, Clock, HttpModelGateway, HttpModelGatewayConfig,
    ModelApi, ModelGateway, ModelHttpEndpoint, ModelInput, ModelOutput, ModelRequest,
    ModelTransportTimeouts, Observation, chat_completions_request,
};
use crate::runner::AgentRunner;

fn val(raw: &str) -> Value {
    serde_json::from_str(raw).expect("json")
}

fn msg(raw: &str) -> Map<String, Value> {
    val(raw).as_object().expect("object").clone()
}

fn frames(items: &[&str]) -> Vec<String> {
    items.iter().map(|s| (*s).to_owned()).collect()
}

fn base_input() -> ModelInput {
    ModelInput {
        messages: vec![
            msg(r#"{"role":"system","content":"You are terse."}"#),
            msg(r#"{"role":"user","content":"Hello"}"#),
        ],
        tools: Vec::new(),
        tool_choice: json!("auto"),
        max_tokens: 4096,
        selected_model: Some("claude-sonnet-4-5".to_owned()),
        session_id: Some("session-1".to_owned()),
        thinking: None,
        temperature: None,
        output_schema: None,
        force_output_schema: false,
    }
}

fn count_cache_breakpoints(value: &Value) -> usize {
    match value {
        Value::Object(map) => {
            let here = usize::from(map.contains_key("cache_control"));
            here + map.values().map(count_cache_breakpoints).sum::<usize>()
        }
        Value::Array(items) => items.iter().map(count_cache_breakpoints).sum(),
        _ => 0,
    }
}

#[test]
fn translates_messages_tools_tool_choice_merges_tool_results_and_adds_cache_control() {
    let mut input = base_input();
    input.messages.extend([
        msg(r#"{"role":"assistant","content":"Checking files.","tool_calls":[{"id":"toolu_1","type":"function","function":{"name":"bash","arguments":"{\"command\":\"pwd\"}"}},{"id":"toolu_2","type":"function","function":{"name":"bash","arguments":"{\"command\":\"ls\"}"}}]}"#),
        msg(r#"{"role":"tool","tool_call_id":"toolu_1","content":"/workspace"}"#),
        msg(r#"{"role":"tool","tool_call_id":"toolu_2","content":"Cargo.toml"}"#),
    ]);
    input.tools = vec![
        val(
            r#"{"type":"function","function":{"name":"read","description":"Read file","parameters":{"type":"object"}}}"#,
        ),
        val(
            r#"{"type":"function","function":{"name":"bash","description":"Run a shell command","parameters":{"type":"object","properties":{"command":{"type":"string"}},"required":["command"]}}}"#,
        ),
    ];
    input.tool_choice = json!("required");
    let body = anthropic_request(&input).expect("request");
    assert_eq!(body["model"], "claude-sonnet-4-5");
    assert_eq!(body["max_tokens"], 4096);
    assert_eq!(body["stream"], true);
    assert_eq!(
        body["system"],
        val(r#"[{"type":"text","text":"You are terse.","cache_control":{"type":"ephemeral"}}]"#)
    );
    assert!(body.get("thinking").is_none());
    assert_eq!(body["tool_choice"], json!({"type": "any"}));
    assert_eq!(
        body["tools"],
        val(
            r#"[{"name":"read","description":"Read file","input_schema":{"type":"object"}},{"name":"bash","description":"Run a shell command","input_schema":{"type":"object","properties":{"command":{"type":"string"}},"required":["command"]},"cache_control":{"type":"ephemeral"}}]"#
        )
    );
    assert_eq!(
        body["messages"],
        val(
            r#"[{"role":"user","content":[{"type":"text","text":"Hello","cache_control":{"type":"ephemeral"}}]},{"role":"assistant","content":[{"type":"text","text":"Checking files."},{"type":"tool_use","id":"toolu_1","name":"bash","input":{"command":"pwd"}},{"type":"tool_use","id":"toolu_2","name":"bash","input":{"command":"ls"}}]},{"role":"user","content":[{"type":"tool_result","tool_use_id":"toolu_1","content":"/workspace"},{"type":"tool_result","tool_use_id":"toolu_2","content":"Cargo.toml","cache_control":{"type":"ephemeral"}}]}]"#
        )
    );
    assert_eq!(count_cache_breakpoints(&Value::Object(body)), 4);
}

#[test]
fn rolling_message_cache_breakpoints_never_exceed_anthropic_limit_of_four() {
    let mut input = base_input();
    input.tools = vec![val(
        r#"{"type":"function","function":{"name":"bash","description":"Shell","parameters":{"type":"object"}}}"#,
    )];
    input.messages.extend([
        msg(r#"{"role":"assistant","content":"Answer 1"}"#),
        msg(r#"{"role":"user","content":"Turn 2"}"#),
        msg(r#"{"role":"assistant","content":"Answer 2"}"#),
        msg(r#"{"role":"user","content":"Turn 3"}"#),
        msg(r#"{"role":"assistant","content":"Answer 3"}"#),
        msg(r#"{"role":"user","content":"Turn 4"}"#),
    ]);
    let body = anthropic_request(&input).expect("request");
    assert_eq!(count_cache_breakpoints(&Value::Object(body.clone())), 4);
    let messages = body["messages"].as_array().expect("messages");
    // Turn 1 and Turn 2 are not marked; Turn 3 (previous user) and Turn 4 (last) are.
    assert_eq!(messages[0]["content"], "Hello");
    assert_eq!(messages[2]["content"], "Turn 2");
    assert_eq!(
        messages[4]["content"],
        json!([{"type": "text", "text": "Turn 3", "cache_control": {"type": "ephemeral"}}])
    );
    assert_eq!(
        messages[6]["content"],
        json!([{"type": "text", "text": "Turn 4", "cache_control": {"type": "ephemeral"}}])
    );
}

#[test]
fn cache_breakpoints_never_attach_to_thinking_blocks_or_empty_text() {
    let mut input = base_input();
    input.messages.push(msg(
        r#"{"role":"assistant","content":"","_anthropic_thinking":[{"type":"thinking","thinking":"Reasoning only.","signature":"sig_only"}]}"#,
    ));
    let body = anthropic_request(&input).expect("request");
    let messages = body["messages"].as_array().expect("messages");
    // The thinking-only assistant block must not carry cache_control; the user turn does.
    assert!(messages[1]["content"][0].get("cache_control").is_none());
    assert_eq!(
        messages[0]["content"],
        json!([{"type": "text", "text": "Hello", "cache_control": {"type": "ephemeral"}}])
    );
    assert_eq!(count_cache_breakpoints(&Value::Object(body)), 2);
}

#[test]
fn translates_tool_choice_variants_and_thinking_budgets() {
    let mut input = base_input();
    input.tools = vec![val(
        r#"{"type":"function","function":{"name":"bash","description":"Shell","parameters":{"type":"object"}}}"#,
    )];
    input.tool_choice = val(r#"{"type":"function","function":{"name":"bash"}}"#);
    input.thinking = Some("none".to_owned());
    let body = anthropic_request(&input).expect("none");
    assert_eq!(body["tool_choice"], json!({"type": "tool", "name": "bash"}));
    assert!(body.get("thinking").is_none());

    input.tool_choice = json!("none");
    input.thinking = Some("4096".to_owned());
    let body = anthropic_request(&input).expect("numeric");
    assert_eq!(body["tool_choice"], json!({"type": "none"}));
    assert_eq!(
        body["thinking"],
        json!({"type": "enabled", "budget_tokens": 4096})
    );
    assert!(body["max_tokens"].as_u64().unwrap() > 4096);

    for (level, budget) in [("low", 2048), ("medium", 8192), ("high", 16384)] {
        input.thinking = Some(level.to_owned());
        input.max_tokens = 8192;
        let body = anthropic_request(&input).expect(level);
        assert_eq!(body["thinking"]["budget_tokens"], budget);
        assert!(body["max_tokens"].as_u64().unwrap() > budget);
    }
}

#[test]
fn uses_adaptive_thinking_and_output_effort_for_modern_claude_models() {
    let mut input = base_input();
    input.selected_model = Some("claude-opus-5-5".to_owned());
    input.max_tokens = 8192;
    input.thinking = Some("high".to_owned());
    let body = anthropic_request(&input).expect("adaptive high");
    assert_eq!(body["thinking"], json!({"type": "adaptive"}));
    assert_eq!(body["output_config"], json!({"effort": "high"}));
    assert!(body["max_tokens"].as_u64().unwrap() >= 128_000);

    input.thinking = Some("none".to_owned());
    let body = anthropic_request(&input).expect("adaptive disabled");
    assert_eq!(body["thinking"], json!({"type": "disabled"}));
    assert!(body.get("output_config").is_none());
}

#[test]
fn decodes_streaming_thinking_signatures_redacted_thinking_text_and_tool_calls() {
    let decoded = decode_anthropic_stream(&frames(&[
        r#"{"type":"message_start","message":{"id":"msg_123","role":"assistant","model":"claude-sonnet-4-5","usage":{"input_tokens":40,"cache_creation_input_tokens":10,"cache_read_input_tokens":5,"output_tokens":1}}}"#,
        r#"{"type":"ping"}"#,
        r#"{"type":"content_block_start","index":0,"content_block":{"type":"thinking","thinking":""}}"#,
        r#"{"type":"content_block_delta","index":0,"delta":{"type":"thinking_delta","thinking":"Inspecting "}}"#,
        r#"{"type":"content_block_delta","index":0,"delta":{"type":"thinking_delta","thinking":"files."}}"#,
        r#"{"type":"content_block_delta","index":0,"delta":{"type":"signature_delta","signature":"sig_part1_"}}"#,
        r#"{"type":"content_block_delta","index":0,"delta":{"type":"signature_delta","signature":"part2"}}"#,
        r#"{"type":"content_block_stop","index":0}"#,
        r#"{"type":"content_block_start","index":1,"content_block":{"type":"redacted_thinking","data":"enc_blob_1"}}"#,
        r#"{"type":"content_block_stop","index":1}"#,
        r#"{"type":"content_block_start","index":2,"content_block":{"type":"text","text":""}}"#,
        r#"{"type":"content_block_delta","index":2,"delta":{"type":"text_delta","text":"Running "}}"#,
        r#"{"type":"content_block_delta","index":2,"delta":{"type":"text_delta","text":"pwd."}}"#,
        r#"{"type":"content_block_stop","index":2}"#,
        r#"{"type":"content_block_start","index":3,"content_block":{"type":"tool_use","id":"toolu_abc","name":"bash","input":{}}}"#,
        r#"{"type":"content_block_delta","index":3,"delta":{"type":"input_json_delta","partial_json":"{\"command\":"}}"#,
        r#"{"type":"content_block_delta","index":3,"delta":{"type":"input_json_delta","partial_json":"\"pwd\"}"}}"#,
        r#"{"type":"content_block_stop","index":3}"#,
        r#"{"type":"message_delta","delta":{"stop_reason":"tool_use"},"usage":{"output_tokens":18}}"#,
        r#"{"type":"message_stop"}"#,
    ]))
    .expect("decoded stream");
    let choice = &decoded.response["choices"][0];
    assert_eq!(choice["finish_reason"], "tool_calls");
    assert_eq!(
        choice["message"],
        val(
            r#"{"role":"assistant","content":"Running pwd.","reasoning_content":"Inspecting files.","_anthropic_thinking":[{"type":"thinking","thinking":"Inspecting files.","signature":"sig_part1_part2"},{"type":"redacted_thinking","data":"enc_blob_1"}],"tool_calls":[{"id":"toolu_abc","type":"function","function":{"name":"bash","arguments":"{\"command\":\"pwd\"}"}}]}"#
        )
    );
    assert_eq!(decoded.response["id"], "msg_123");
    assert_eq!(decoded.response["model"], "claude-sonnet-4-5");
    assert_eq!(decoded.response["stop_reason"], "tool_use");
    assert_eq!(
        decoded.response["usage"],
        json!({
            "prompt_tokens": 55,
            "completion_tokens": 18,
            "total_tokens": 73,
            "cache_creation_input_tokens": 10,
            "cache_read_input_tokens": 5
        })
    );
    let think = |s: &str| Observation::ReasoningDelta { text: s.into() };
    let text = |s: &str| Observation::TextDelta { text: s.into() };
    assert_eq!(
        decoded.observations,
        vec![
            think("Inspecting "),
            think("files."),
            text("Running "),
            text("pwd.")
        ]
    );

    // Replaying that assistant message emits signed thinking and redacted_thinking first.
    let mut replay = base_input();
    replay
        .messages
        .push(choice["message"].as_object().expect("assistant").clone());
    replay.messages.push(msg(
        r#"{"role":"tool","tool_call_id":"toolu_abc","content":"/workspace"}"#,
    ));
    let req = anthropic_request(&replay).expect("replay request");
    assert_eq!(
        req["messages"][1]["content"],
        val(
            r#"[{"type":"thinking","thinking":"Inspecting files.","signature":"sig_part1_part2"},{"type":"redacted_thinking","data":"enc_blob_1"},{"type":"text","text":"Running pwd."},{"type":"tool_use","id":"toolu_abc","name":"bash","input":{"command":"pwd"}}]"#
        )
    );

    // Switching mid-session to Chat Completions strips private replay fields.
    let chat_req = chat_completions_request(&replay).expect("chat completions request");
    let chat_assistant = chat_req["messages"][2].as_object().expect("assistant");
    assert!(!chat_assistant.contains_key(ANTHROPIC_THINKING_FIELD));
}

#[test]
fn unsigned_thinking_blocks_are_omitted_from_replay_payload() {
    let decoded = decode_anthropic_stream(&frames(&[
        r#"{"type":"message_start","message":{"id":"msg_nosig","role":"assistant","model":"claude-sonnet-4-5"}}"#,
        r#"{"type":"content_block_start","index":0,"content_block":{"type":"thinking","thinking":"No signature."}}"#,
        r#"{"type":"content_block_stop","index":0}"#,
        r#"{"type":"content_block_start","index":1,"content_block":{"type":"text","text":"Done."}}"#,
        r#"{"type":"content_block_stop","index":1}"#,
        r#"{"type":"message_delta","delta":{"stop_reason":"end_turn"}}"#,
        r#"{"type":"message_stop"}"#,
    ]))
    .expect("decoded");
    let message = decoded.response["choices"][0]["message"]
        .as_object()
        .expect("message");
    assert_eq!(message["reasoning_content"], "No signature.");
    assert!(!message.contains_key(ANTHROPIC_THINKING_FIELD));
}

#[test]
fn decodes_max_tokens_as_length_preserving_usage_and_signed_thinking() {
    let decoded = decode_anthropic_stream(&frames(&[
        r#"{"type":"message_start","message":{"id":"msg_trunc","role":"assistant","model":"claude-opus-5-5","usage":{"input_tokens":100,"cache_read_input_tokens":50,"output_tokens":1}}}"#,
        r#"{"type":"content_block_start","index":0,"content_block":{"type":"thinking","thinking":""}}"#,
        r#"{"type":"content_block_delta","index":0,"delta":{"type":"thinking_delta","thinking":"Long reasoning chain."}}"#,
        r#"{"type":"content_block_delta","index":0,"delta":{"type":"signature_delta","signature":"sig_trunc_1"}}"#,
        r#"{"type":"content_block_stop","index":0}"#,
        r#"{"type":"message_delta","delta":{"stop_reason":"max_tokens"},"usage":{"output_tokens":128000}}"#,
        r#"{"type":"message_stop"}"#,
    ]))
    .expect("max_tokens stream decodes");
    let choice = &decoded.response["choices"][0];
    assert_eq!(choice["finish_reason"], "length");
    assert_eq!(decoded.response["stop_reason"], "max_tokens");
    assert_eq!(decoded.response["usage"]["completion_tokens"], 128000);
    assert_eq!(
        choice["message"][ANTHROPIC_THINKING_FIELD][0]["signature"],
        "sig_trunc_1"
    );
}

#[test]
fn fails_on_refusal_missing_stop_and_error_frame() {
    let start = r#"{"type":"message_start","message":{"id":"m1","role":"assistant"}}"#;
    let stop = r#"{"type":"message_stop"}"#;
    let check = |items: &[&str], expected: &str| {
        let err = decode_anthropic_stream(&frames(items)).unwrap_err();
        assert_eq!(err.to_string(), expected);
    };
    let delta = r#"{"type":"message_delta","delta":{"stop_reason":"refusal"}}"#;
    check(
        &[start, delta, stop],
        "model stream failed: completion ended with refusal",
    );
    check(
        &[
            start,
            r#"{"type":"message_delta","delta":{"stop_reason":"end_turn"}}"#,
        ],
        "model stream failed: stream ended before message_stop",
    );
    check(
        &[r#"{"type":"error","error":{"type":"overloaded_error","message":"Overloaded"}}"#],
        "model request failed: Overloaded",
    );
}

#[tokio::test]
async fn runner_preserves_signed_thinking_blocks_across_multi_step_tool_calls() {
    struct CapturingGateway {
        calls: usize,
        captured_requests: Vec<Map<String, Value>>,
    }
    impl ModelGateway for CapturingGateway {
        fn generate<'a>(
            &'a mut self,
            input: &'a ModelInput,
            _request: &'a ModelRequest,
            _observer: &'a mut dyn AgentObserver,
            _abort: &'a dyn AbortSignal,
        ) -> Pin<Box<dyn Future<Output = Result<ModelOutput, AgentError>> + 'a>> {
            self.calls += 1;
            let call = self.calls;
            let request_body = anthropic_request(input);
            Box::pin(async move {
                self.captured_requests.push(request_body?);
                if call == 1 {
                    Ok(ModelOutput {
                        message: msg(
                            r#"{"role":"assistant","content":"","reasoning_content":"Plan step.","_anthropic_thinking":[{"type":"thinking","thinking":"Plan step.","signature":"sig_step_1"}],"tool_calls":[{"id":"toolu_1","type":"function","function":{"name":"bash","arguments":"{\"command\":\"pwd\"}"}}]}"#,
                        ),
                        telemetry: Map::new(),
                        streamed_content: false,
                    })
                } else {
                    Ok(ModelOutput {
                        message: msg(r#"{"role":"assistant","content":"All done."}"#),
                        telemetry: Map::new(),
                        streamed_content: true,
                    })
                }
            })
        }
    }
    struct StubExecutor;
    impl CapabilityExecutor for StubExecutor {
        fn execute<'a>(
            &'a mut self,
            _invocation: &'a CapabilityInvocation,
            _abort: &'a dyn AbortSignal,
        ) -> CapabilityFuture<'a> {
            Box::pin(async { Ok(msg(r#"{"ok":true,"stdout":"/workspace"}"#)) })
        }
    }
    struct NoOpObserver;
    impl AgentObserver for NoOpObserver {
        fn observe(&mut self, _observation: Observation) {}
    }
    struct NoOpRecorder;
    impl DraftRecorder for NoOpRecorder {
        fn record(
            &mut self,
            event_id: &str,
            _draft: &ansi_journal::DraftEvent,
        ) -> Result<String, AgentError> {
            Ok(event_id.to_owned())
        }
    }
    struct SeqIds(u64);
    impl IdSource for SeqIds {
        fn next_id(&mut self) -> Result<String, AgentError> {
            self.0 += 1;
            Ok(format!("evt_{}", self.0))
        }
    }
    struct NoAbort;
    impl AbortSignal for NoAbort {
        fn reason(&self) -> Option<AbortReason> {
            None
        }
    }
    struct FixedClock;
    impl Clock for FixedClock {
        fn now_millis(&self) -> i64 {
            1_000
        }
    }

    let capabilities = vec![Capability {
        id: "ansi.bash".parse().expect("id"),
        description: "Run bash".to_owned(),
        input_schema: msg(
            r#"{"type":"object","properties":{"command":{"type":"string"}},"required":["command"]}"#,
        ),
        delivery_semantics: None,
    }];
    let mut gateway = CapturingGateway {
        calls: 0,
        captured_requests: Vec::new(),
    };
    let mut executor = StubExecutor;
    let mut observer = NoOpObserver;
    let mut recorder = NoOpRecorder;
    let mut ids = SeqIds(0);
    let invocation = AgentInvocation {
        objective: "Check pwd".to_owned(),
        system_prompt: Some("You are terse.".to_owned()),
        allowed_capabilities: vec!["ansi.bash".parse().expect("id")],
        environment: PromptEnvironment {
            working_directory: "/workspace".to_owned(),
            calendar_date: "2026-11-25".to_owned(),
        },
        max_tokens: 4096,
        max_model_calls: 4,
        model_api: Some(ModelApi::AnthropicMessages),
        model_name: Some("claude-sonnet-4-5".to_owned()),
        thinking: Some("low".to_owned()),
        model_session_id: Some("session-1".to_owned()),
        session_id: Some("session-1".to_owned()),
        run_id: Some("run-1".to_owned()),
        turn_id: Some("turn-1".to_owned()),
        event_source: "test".to_owned(),
        ..AgentInvocation::default()
    };
    let runner = AgentRunner::new(
        &capabilities,
        &mut gateway,
        &mut executor,
        &mut observer,
        &mut recorder,
        &mut ids,
        &NoAbort,
        &FixedClock,
    );
    let run_result = runner.run(&invocation).await.expect("run succeeded");
    assert_eq!(run_result.final_answer, "All done.");
    assert_eq!(gateway.captured_requests.len(), 2);

    // Step 2's Anthropic request must include the signed thinking block before tool_use.
    let step2_messages = gateway.captured_requests[1]["messages"]
        .as_array()
        .expect("step 2 messages");
    let assistant_content = step2_messages[1]["content"]
        .as_array()
        .expect("assistant content");
    assert_eq!(
        assistant_content[0],
        json!({"type": "thinking", "thinking": "Plan step.", "signature": "sig_step_1"})
    );
    assert_eq!(assistant_content[1]["type"], "tool_use");
    assert_eq!(assistant_content[1]["id"], "toolu_1");
}

#[tokio::test]
async fn http_gateway_streams_anthropic_messages_and_populates_telemetry() {
    struct Obs(Vec<Observation>);
    impl AgentObserver for Obs {
        fn observe(&mut self, o: Observation) {
            self.0.push(o);
        }
    }
    struct NoAbort;
    impl AbortSignal for NoAbort {
        fn reason(&self) -> Option<AbortReason> {
            None
        }
    }
    let sse = concat!(
        "data: {\"type\":\"message_start\",\"message\":{\"id\":\"msg_live\",\"role\":\"assistant\",\"model\":\"claude-sonnet-4-5\",\"usage\":{\"input_tokens\":12,\"output_tokens\":1}}}\n\n",
        "data: {\"type\":\"content_block_start\",\"index\":0,\"content_block\":{\"type\":\"text\",\"text\":\"\"}}\n\n",
        "data: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"text_delta\",\"text\":\"ready\"}}\n\n",
        "data: {\"type\":\"message_delta\",\"delta\":{\"stop_reason\":\"end_turn\"},\"usage\":{\"output_tokens\":4}}\n\n",
        "data: {\"type\":\"message_stop\"}\n\n",
    );
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
    let addr = listener.local_addr().expect("addr");
    let server = tokio::spawn(async move {
        let (mut sock, _) = listener.accept().await.expect("accept");
        let mut buf = [0_u8; 4096];
        let n = sock.read(&mut buf).await.expect("read");
        let resp = format!(
            "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{sse}",
            sse.len()
        );
        sock.write_all(resp.as_bytes()).await.expect("write");
        String::from_utf8_lossy(&buf[..n]).to_ascii_lowercase()
    });
    let ep = ModelHttpEndpoint::new(format!("http://{addr}/v1/messages"))
        .with_header("x-api-key", "sk-ant-test")
        .with_header("anthropic-version", "2023-06-01");
    let t = Duration::from_secs(2);
    let mut gw = HttpModelGateway::new(
        HttpModelGatewayConfig::new(None, None)
            .with_anthropic(ep)
            .with_timeouts(ModelTransportTimeouts::new(t, t, t)),
    )
    .expect("gateway");
    let mut obs = Obs(Vec::new());
    let req = ModelRequest {
        api: Some(ModelApi::AnthropicMessages),
        model: Some("claude-sonnet-4-5".into()),
        url: None,
        thinking: None,
        session_id: None,
    };
    let out = gw
        .generate(&base_input(), &req, &mut obs, &NoAbort)
        .await
        .expect("output");
    assert_eq!(out.message["content"], "ready");
    assert!(out.streamed_content);
    assert_eq!(
        out.telemetry,
        msg(
            r#"{"id":"msg_live","model":"claude-sonnet-4-5","stop_reason":"end_turn","usage":{"prompt_tokens":12,"completion_tokens":4,"total_tokens":16}}"#
        )
    );
    assert_eq!(
        obs.0,
        vec![Observation::TextDelta {
            text: "ready".into()
        }]
    );
    let raw = server.await.expect("server");
    assert!(
        raw.contains("x-api-key: sk-ant-test")
            && raw.contains("anthropic-version: 2023-06-01")
            && !raw.contains("authorization:")
    );
}

#[test]
fn temperature_is_emitted_without_thinking_and_guarded_with_thinking() {
    let mut input = base_input();
    input.temperature = Some(0.1);
    let body = anthropic_request(&input).expect("request without thinking");
    assert_eq!(body["temperature"], json!(0.1));

    input.thinking = Some("low".to_owned());
    let err = anthropic_request(&input).expect_err("non-1.0 temperature with thinking must fail");
    assert!(err.to_string().contains("temperature"));

    input.temperature = Some(1.0);
    let body = anthropic_request(&input).expect("temperature 1.0 allowed with thinking");
    assert!(body.get("temperature").is_none());
    assert!(body.get("thinking").is_some());
}

#[tokio::test]
async fn runner_continues_automatically_after_length_truncation_without_running_partial_tools() {
    use std::sync::atomic::{AtomicUsize, Ordering};

    struct LengthThenFinishGateway {
        calls: usize,
        captured_requests: Vec<Map<String, Value>>,
        repeat_length_forever: bool,
    }
    impl ModelGateway for LengthThenFinishGateway {
        fn generate<'a>(
            &'a mut self,
            input: &'a ModelInput,
            _request: &'a ModelRequest,
            _observer: &'a mut dyn AgentObserver,
            _abort: &'a dyn AbortSignal,
        ) -> Pin<Box<dyn Future<Output = Result<ModelOutput, AgentError>> + 'a>> {
            self.calls += 1;
            let call = self.calls;
            let body = anthropic_request(input).expect("valid anthropic request");
            self.captured_requests.push(body);
            let repeat = self.repeat_length_forever;
            Box::pin(async move {
                if call == 1 || repeat {
                    return Ok(ModelOutput {
                        message: msg(
                            r#"{"role":"assistant","content":"","_anthropic_thinking":[{"type":"thinking","thinking":"Deep math reasoning","signature":"sig_long_1"}],"tool_calls":[{"id":"toolu_cut","type":"function","function":{"name":"bash","arguments":"{\"command\":\"echo tru"}}]}"#,
                        ),
                        telemetry: msg(
                            r#"{"id":"msg_cut","model":"claude-opus-5-5","stop_reason":"max_tokens","finish_reason":"length","usage":{"prompt_tokens":2000,"completion_tokens":128000,"total_tokens":130000}}"#,
                        ),
                        streamed_content: false,
                    });
                }
                Ok(ModelOutput {
                    message: msg(r#"{"role":"assistant","content":"Solved."}"#),
                    telemetry: msg(
                        r#"{"id":"msg_done","model":"claude-opus-5-5","stop_reason":"end_turn","usage":{"prompt_tokens":130500,"completion_tokens":42,"total_tokens":130542}}"#,
                    ),
                    streamed_content: true,
                })
            })
        }
    }
    struct PanicIfExecuted(AtomicUsize);
    impl crate::CapabilityExecutor for PanicIfExecuted {
        fn execute<'a>(
            &'a mut self,
            _invocation: &'a crate::CapabilityInvocation,
            _abort: &'a dyn AbortSignal,
        ) -> Pin<Box<dyn Future<Output = Result<Map<String, Value>, AgentError>> + 'a>> {
            self.0.fetch_add(1, Ordering::SeqCst);
            Box::pin(async { Err(AgentError::tool("truncated tool_call must not execute")) })
        }
    }
    struct NoopObserver;
    impl AgentObserver for NoopObserver {
        fn observe(&mut self, _observation: Observation) {}
    }
    struct NoopRecorder;
    impl crate::DraftRecorder for NoopRecorder {
        fn record(
            &mut self,
            event_id: &str,
            _draft: &ansi_journal::DraftEvent,
        ) -> Result<String, AgentError> {
            Ok(event_id.to_owned())
        }
    }
    struct SeqIds(usize);
    impl crate::IdSource for SeqIds {
        fn next_id(&mut self) -> Result<String, AgentError> {
            self.0 += 1;
            Ok(format!("evt-{}", self.0))
        }
    }
    struct NoAbort;
    impl AbortSignal for NoAbort {
        fn reason(&self) -> Option<crate::AbortReason> {
            None
        }
    }
    struct ZeroClock;
    impl crate::Clock for ZeroClock {
        fn now_millis(&self) -> i64 {
            0
        }
    }

    let caps = vec![crate::bash_capability()];
    let inv = crate::AgentInvocation {
        objective: "Solve routing.".into(),
        allowed_capabilities: vec![caps[0].id.clone()],
        max_model_calls: 10,
        model_name: Some("claude-opus-5-5".into()),
        model_api: Some(ModelApi::AnthropicMessages),
        thinking: Some("high".into()),
        max_tokens: 8_192,
        environment: crate::PromptEnvironment {
            working_directory: "/workspace".into(),
            calendar_date: "2026-12-06".into(),
        },
        ..crate::AgentInvocation::default()
    };

    // Case 1: recovers after length truncation without executing partial tool call.
    let mut gw = LengthThenFinishGateway {
        calls: 0,
        captured_requests: Vec::new(),
        repeat_length_forever: false,
    };
    let mut exec = PanicIfExecuted(AtomicUsize::new(0));
    let mut obs = NoopObserver;
    let mut rec = NoopRecorder;
    let mut ids = SeqIds(0);
    let run = crate::AgentRunner::new(
        &caps, &mut gw, &mut exec, &mut obs, &mut rec, &mut ids, &NoAbort, &ZeroClock,
    )
    .run(&inv)
    .await
    .expect("run recovers after length continuation");
    assert_eq!(run.final_answer, "Solved.");
    assert_eq!(exec.0.load(Ordering::SeqCst), 0);
    assert_eq!(run.model_telemetry_calls.len(), 2);
    assert_eq!(
        run.model_telemetry_calls[0]["usage"]["completion_tokens"],
        128000
    );
    let second_messages = gw.captured_requests[1]["messages"]
        .as_array()
        .expect("messages");
    assert_eq!(second_messages[1]["role"], "assistant");
    assert_eq!(
        second_messages[1]["content"],
        val(r#"[{"type":"thinking","thinking":"Deep math reasoning","signature":"sig_long_1"}]"#)
    );
    assert_eq!(second_messages[2]["role"], "user");
    assert!(
        second_messages[2]["content"][0]["text"]
            .as_str()
            .unwrap()
            .contains("Output token limit hit")
    );
    assert!(
        run.events
            .iter()
            .any(|e| e.event_type == "ansi.agent.length_continuation"
                && e.payload["model_telemetry"]["usage"]["completion_tokens"] == 128000)
    );

    // Case 2: repeated consecutive length truncations fail cleanly instead of looping.
    let mut gw_loop = LengthThenFinishGateway {
        calls: 0,
        captured_requests: Vec::new(),
        repeat_length_forever: true,
    };
    let mut exec_loop = PanicIfExecuted(AtomicUsize::new(0));
    let mut obs_loop = NoopObserver;
    let mut rec_loop = NoopRecorder;
    let mut ids_loop = SeqIds(0);
    let err = crate::AgentRunner::new(
        &caps,
        &mut gw_loop,
        &mut exec_loop,
        &mut obs_loop,
        &mut rec_loop,
        &mut ids_loop,
        &NoAbort,
        &ZeroClock,
    )
    .run(&inv)
    .await
    .expect_err("repeated length truncations must fail cleanly");
    assert!(err.to_string().contains("output token limit"));
    assert_eq!(gw_loop.calls, 4);
}
