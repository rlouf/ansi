//! Integration tests for pure lifecycle hook traits (`CommandHooks` and
//! `PreFinishCheck`) in `ansi-agent`.

use std::io;
use std::path::Path;
use std::time::Duration;

use ansi_agent::{
    AbortReason, AbortSignal, AgentError, AgentInvocation, AgentObserver, AgentRunner, BashLimits,
    BashTruncation, CapabilityExecutor, CapabilityInvocation, Clock, CommandHooks, CommandOutput,
    CommandRunner, DraftRecorder, IdSource, ModelGateway, ModelInput, ModelOutput, ModelRequest,
    PRE_FINISH_REJECTED_EVENT, PreCommandDecision, PreFinishCheck, PreFinishDecision,
    PromptEnvironment, RunStopReason, ShellContext, ShellExecutor, bash_capability,
};
use ansi_journal::DraftEvent;
use serde_json::{Map, Value, json};

struct NeverAbort;
impl AbortSignal for NeverAbort {
    fn reason(&self) -> Option<AbortReason> {
        None
    }
}

struct FixedClock;
impl Clock for FixedClock {
    fn now_millis(&self) -> i64 {
        1_700_000_000_000
    }
}

struct SeqIds(usize);
impl IdSource for SeqIds {
    fn next_id(&mut self) -> Result<String, AgentError> {
        self.0 += 1;
        Ok(format!("evt-{}", self.0))
    }
}

struct NoopObserver;
impl AgentObserver for NoopObserver {
    fn observe(&mut self, _observation: ansi_agent::Observation) {}
}

struct RecordingDrafts(Vec<(String, DraftEvent)>);
impl DraftRecorder for RecordingDrafts {
    fn record(&mut self, event_id: &str, draft: &DraftEvent) -> Result<String, AgentError> {
        self.0.push((event_id.to_owned(), draft.clone()));
        Ok(event_id.to_owned())
    }
}

struct StubRunner {
    calls: Vec<String>,
    stdout: String,
}

impl CommandRunner for StubRunner {
    fn run_shell(
        &mut self,
        command: &str,
        _base_directory: &Path,
        _context: &ShellContext,
        _timeout: Duration,
        _abort: &dyn AbortSignal,
    ) -> io::Result<CommandOutput> {
        self.calls.push(command.to_owned());
        Ok(CommandOutput {
            status: 0,
            stdout: self.stdout.clone(),
            stderr: String::new(),
            duration_ms: 1,
            timed_out: false,
        })
    }
}

struct TestCommandHooks {
    block_substring: String,
    rewrite_to: Option<String>,
}

impl CommandHooks for TestCommandHooks {
    fn pre_command(
        &mut self,
        command: &str,
        _base_directory: &Path,
        _abort: &dyn AbortSignal,
    ) -> Result<PreCommandDecision, AgentError> {
        if command.contains(&self.block_substring) {
            return Ok(PreCommandDecision::Block {
                reason: "blocked by policy".to_owned(),
            });
        }
        Ok(PreCommandDecision::Allow)
    }

    fn post_command(
        &mut self,
        _command: &str,
        _base_directory: &Path,
        output: &mut CommandOutput,
        _abort: &dyn AbortSignal,
    ) -> Result<(), AgentError> {
        if let Some(replacement) = &self.rewrite_to {
            output.stdout = replacement.clone();
        }
        Ok(())
    }
}

struct ScriptedGateway {
    replies: Vec<Map<String, Value>>,
    seen_inputs: Vec<ModelInput>,
}

impl ModelGateway for ScriptedGateway {
    fn generate<'a>(
        &'a mut self,
        input: &'a ModelInput,
        _request: &'a ModelRequest,
        _observer: &'a mut dyn AgentObserver,
        _abort: &'a dyn AbortSignal,
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = Result<ModelOutput, AgentError>> + 'a>>
    {
        self.seen_inputs.push(input.clone());
        let message = self.replies.remove(0);
        Box::pin(async move {
            Ok(ModelOutput {
                message,
                telemetry: Map::new(),
                streamed_content: false,
            })
        })
    }
}

struct CountingPreFinish {
    decisions: Vec<PreFinishDecision>,
    seen_answers: Vec<String>,
}

impl PreFinishCheck for CountingPreFinish {
    fn check(
        &mut self,
        proposed_answer: &str,
        _abort: &dyn AbortSignal,
    ) -> Result<PreFinishDecision, AgentError> {
        self.seen_answers.push(proposed_answer.to_owned());
        Ok(self.decisions.remove(0))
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
fn command_hooks_block_forbidden_commands_and_filter_raw_output_before_truncation() {
    let runner = StubRunner {
        calls: Vec::new(),
        stdout: "noisy".repeat(500),
    };
    let hooks = TestCommandHooks {
        block_substring: "rm -rf".to_owned(),
        rewrite_to: Some("clean summary".to_owned()),
    };
    let limits = BashLimits {
        default_timeout_seconds: 30.0,
        max_output_chars: 32,
        truncation: BashTruncation::HeadTail,
    };
    let mut executor = ShellExecutor::new(runner)
        .with_limits(limits)
        .with_hooks(hooks);

    let blocked = block_on(executor.execute(
        &CapabilityInvocation {
            capability_id: bash_capability().id,
            params: object(json!({"command": "rm -rf /workspace"})),
            base_directory: Some("/workspace".to_owned()),
            effect_key: None,
            event_id: None,
        },
        &NeverAbort,
    ))
    .unwrap();
    assert_eq!(blocked["ok"], json!(false));
    assert_eq!(blocked["error"]["code"], json!("pre-command-blocked"));
    assert_eq!(blocked["error"]["message"], json!("blocked by policy"));

    let allowed = block_on(executor.execute(
        &CapabilityInvocation {
            capability_id: bash_capability().id,
            params: object(json!({"command": "cargo test"})),
            base_directory: Some("/workspace".to_owned()),
            effect_key: None,
            event_id: None,
        },
        &NeverAbort,
    ))
    .unwrap();
    assert_eq!(allowed["ok"], json!(true));
    assert_eq!(allowed["metadata"]["stdout_truncated"], json!(false));
    assert!(
        allowed["content"][0]["text"]
            .as_str()
            .unwrap()
            .contains("clean summary")
    );
}

#[test]
fn pre_finish_check_rejects_journals_event_feeds_back_and_enforces_retry_cap() {
    let capabilities = vec![bash_capability()];
    let mut gateway = ScriptedGateway {
        replies: vec![
            object(json!({"role": "assistant", "content": "first draft"})),
            object(json!({"role": "assistant", "content": "second draft"})),
            object(json!({"role": "assistant", "content": "third draft"})),
        ],
        seen_inputs: Vec::new(),
    };
    let mut executor = ShellExecutor::new(StubRunner {
        calls: Vec::new(),
        stdout: String::new(),
    });
    let mut observer = NoopObserver;
    let mut recorder = RecordingDrafts(Vec::new());
    let mut ids = SeqIds(0);
    let mut check = CountingPreFinish {
        decisions: vec![
            PreFinishDecision::Reject {
                feedback: "tests still failing".to_owned(),
            },
            PreFinishDecision::Reject {
                feedback: "lint warning remains".to_owned(),
            },
        ],
        seen_answers: Vec::new(),
    };

    let invocation = AgentInvocation {
        objective: "Fix bug".to_owned(),
        allowed_capabilities: vec![bash_capability().id],
        max_model_calls: 10,
        environment: PromptEnvironment {
            working_directory: "/workspace".to_owned(),
            calendar_date: "2026-11-25".to_owned(),
        },
        ..AgentInvocation::default()
    };

    let result = block_on(
        AgentRunner::new(
            &capabilities,
            &mut gateway,
            &mut executor,
            &mut observer,
            &mut recorder,
            &mut ids,
            &NeverAbort,
            &FixedClock,
        )
        .with_pre_finish_check(&mut check, 2)
        .run(&invocation),
    )
    .expect("run finishes after retry cap");

    assert_eq!(result.stop_reason, Some(RunStopReason::Finished));
    assert_eq!(result.final_answer, "third draft");
    assert_eq!(check.seen_answers, vec!["first draft", "second draft"]);

    // Verify durable rejection events were recorded with user-visible feedback.
    let rejections: Vec<&DraftEvent> = recorder
        .0
        .iter()
        .filter(|(_id, draft)| draft.event_type == PRE_FINISH_REJECTED_EVENT)
        .map(|(_id, draft)| draft)
        .collect();
    assert_eq!(rejections.len(), 2);
    assert_eq!(rejections[0].payload["attempt"], json!(1));
    assert_eq!(
        rejections[0].payload["feedback"],
        json!("tests still failing")
    );
    assert_eq!(rejections[1].payload["attempt"], json!(2));

    // Verify the model actually received the rejection feedback on subsequent turns.
    assert!(gateway.seen_inputs[1].messages.iter().any(|msg| {
        msg.get("content")
            .and_then(Value::as_str)
            .is_some_and(|c| c.contains("tests still failing"))
    }));
    assert!(gateway.seen_inputs[2].messages.iter().any(|msg| {
        msg.get("content")
            .and_then(Value::as_str)
            .is_some_and(|c| c.contains("lint warning remains"))
    }));
}

#[test]
fn runner_forwards_output_schema_to_model_gateway_on_initial_and_retry_turns() {
    let schema = object(json!({
        "type": "object",
        "properties": {
            "action": {"enum": ["noop", "reply"]},
        },
        "required": ["action"],
        "additionalProperties": false,
    }));
    let capabilities = [bash_capability()];
    let mut gateway = ScriptedGateway {
        replies: vec![
            object(json!({"role": "assistant", "content": "not json"})),
            object(json!({"role": "assistant", "content": "{\"action\":\"reply\"}"})),
        ],
        seen_inputs: Vec::new(),
    };
    let mut executor = ShellExecutor::new(StubRunner {
        calls: Vec::new(),
        stdout: String::new(),
    });
    let mut observer = NoopObserver;
    let mut recorder = RecordingDrafts(Vec::new());
    let mut ids = SeqIds(0);

    let invocation = AgentInvocation {
        objective: "Decide action".to_owned(),
        allowed_capabilities: vec![bash_capability().id],
        max_model_calls: 5,
        output_schema: Some(schema.clone()),
        environment: PromptEnvironment {
            working_directory: "/workspace".to_owned(),
            calendar_date: "2026-12-06".to_owned(),
        },
        ..AgentInvocation::default()
    };

    let result = block_on(
        AgentRunner::new(
            &capabilities,
            &mut gateway,
            &mut executor,
            &mut observer,
            &mut recorder,
            &mut ids,
            &NeverAbort,
            &FixedClock,
        )
        .run(&invocation),
    )
    .expect("run finishes after schema retry");

    assert_eq!(result.stop_reason, Some(RunStopReason::Finished));
    assert_eq!(result.final_answer, "{\"action\":\"reply\"}");
    assert_eq!(gateway.seen_inputs.len(), 2);
    assert_eq!(gateway.seen_inputs[0].output_schema.as_ref(), Some(&schema));
    assert!(!gateway.seen_inputs[0].force_output_schema);
    assert_eq!(gateway.seen_inputs[1].output_schema.as_ref(), Some(&schema));
    assert!(gateway.seen_inputs[1].force_output_schema);
}
