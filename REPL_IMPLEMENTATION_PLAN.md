# Model-Backed REPL Implementation Plan

## Goal

Connect the terminal REPL to ANSI's existing model and capability runtime while preserving multi-turn conversation and workspace state. The mock REPL remains a visual fixture.

## 1. Make `CodingAgent` interactive

Add an explicit multi-turn lifecycle to `CodingAgent`:

```rust
pub enum AgentState {
    Running,
    AwaitingUser,
}

pub fn submit_user(
    &mut self,
    message: impl Into<String>,
) -> Result<(), CodingAgentError>;
```

The implementation must:

- Accept another user message after a terminal assistant response.
- Preserve the conversation, knowledge, trajectory, and workspace state.
- Reject input while capability results are pending.
- Reset only turn-local state.
- Test valid multi-turn conversations and invalid state transitions.

## 2. Introduce a REPL backend

Separate terminal presentation from runtime behavior:

```rust
trait ReplBackend {
    fn submit(
        &mut self,
        input: ReplInput,
        emit: &mut dyn FnMut(ReplOutput),
    ) -> Result<BackendAction, BackendError>;

    fn cancel(&mut self) -> Result<(), BackendError>;
}
```

Implement `AnsiAgentBackend<M>` around `CodingAgent<M>`:

- For text input, append the user message and call `step()` until completion.
- For shell input, execute through the session's Bash capability.
- Initially implement `%help`, `%context`, `%diff`, and `%quit`.
- Leave session commands unsupported until session persistence exists.

## 3. Expose runtime activity

Add an event sink around agent execution for:

- Model retries and status changes.
- Capability invocations.
- Command output.
- File edits.
- Capability failures.
- Final assistant messages.

Map these events to the existing `ReplOutput` variants. Events should remain transient so the conversation and trajectory stay authoritative.

Initially render completed responses with `AssistantText`; do not simulate streaming.

## 4. Add `ansi repl`

Extract the provider configuration shared with `ansi run` and introduce:

```text
ansi repl \
  --base-url ... \
  --model ... \
  --bearer-token-env ...
```

The command must:

- Create one `HarnessSession`.
- Lazily create the agent after the first prompt.
- Preserve the agent across subsequent prompts.
- Display the workspace, profile, and model in the header.
- Enforce a per-submission turn limit.
- Recover from nonfatal model and capability errors.
- Exit cleanly on Ctrl-D and `%quit`.

Keep `examples/repl_demo.rs` as a credential-free visual fixture.

## 5. Add model streaming

Extend the model interface with an event sink while still returning a complete, validated message:

```rust
fn generate_message(
    &self,
    // Existing generation arguments.
    sink: &mut dyn ModelEventSink,
) -> Result<ConversationModelOutput, ModelError>;
```

Implement streaming in the OpenAI-compatible adapter, including:

- Incremental assistant text.
- Fragmented capability calls and JSON arguments.
- Usage and completion metadata.
- Interrupted and malformed response handling.
- Response limits, timeouts, and cancellation.

Only genuine streamed text should produce `ReplOutput::AssistantDelta`.

## 6. Add the remaining REPL features

After the core loop and streaming are stable, implement:

- `%history` and `%show`.
- Persisted sessions.
- `%sessions` and `%switch`.
- `%fork`.
- Cancellation of an active model request.
- Context and usage reporting.

## Delivery sequence

1. Interactive `CodingAgent`.
2. Model-backed REPL and CLI.
3. Capability activity rendering.
4. Model streaming and cancellation.
5. Session persistence and remaining magic commands.
6. Documentation and end-to-end tests.

## Acceptance criteria

- Consecutive prompts share conversation and workspace state.
- Capability activity appears before the final assistant response.
- Model and capability failures do not corrupt the active session.
- Real streaming renders incrementally and reconstructs a valid final message.
- Shell input uses the same capability and workspace boundaries as agent actions.
- The current prompt layout, multiline rails, spacing, and wrapping behavior remain intact.
