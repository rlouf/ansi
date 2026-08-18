# harness

`harness` is a small, conversation-first coding agent written in Rust. The
packaged CLI uses provider-native user, assistant, and tool-result messages and
exposes exactly six local coding tools:

```text
Read  Write  Edit  Glob  Grep  Bash
```

That is the core local coding surface associated with Claude Code, combined
with a deliberately small Pi-style system prompt and loop. There is no
model-visible `Finish`, `RunTests`, generic `Search`, browser, notebook, task,
or subagent tool. Tests and builds run through `Bash`; completion is an
ordinary assistant text turn with no tool calls.

The repository also retains its earlier state-refined typed kernel as a public
library compatibility API. It is useful for policy and constraint research,
but it is not the path used by the `harness` binary.

## Run it

Run the agent from the repository it should modify. The current directory is
the workspace:

```bash
cd /path/to/repository
cargo run --manifest-path /path/to/harness/Cargo.toml --locked -- run \
  --task "Fix the failing parser tests." \
  --base-url http://127.0.0.1:8080/v1 \
  --model your-model \
  --max-turns 20
```

For an authenticated OpenAI-compatible endpoint, name the environment
variable containing the token:

```bash
cargo run --manifest-path /path/to/harness/Cargo.toml --locked -- run \
  --task "Fix the failing parser tests." \
  --base-url https://example.com/v1 \
  --model your-model \
  --bearer-token-env OPENAI_API_KEY
```

Progress goes to stderr and the terminal assistant response goes to stdout.
Exit code `0` means the model returned a final response, `1` means an ambient
or provider failure stopped the run, and `2` means the turn budget expired.

## Conversation ontology

The system prompt is request configuration, not a synthetic chat message. The
persisted conversation contains only three message types:

```text
Conversation
  ├─ User(UserMessage { content })
  ├─ Assistant(AssistantMessage {
  │    content,
  │    tool_calls: [ToolCall { id, name, arguments_json }]
  │  })
  └─ ToolResult(ToolResultMessage {
       tool_call_id,
       tool_name,
       content,
       is_error
     })
```

The protocol enforces nonempty call IDs and names, unique IDs, and exactly one
correlated result for every call before the next provider request. An
assistant turn may contain prose plus multiple calls. Calls execute in order
and all receive results. A text-only assistant turn completes the run.

The default prompt is intentionally short:

```text
You are an expert coding assistant. Help the user by reading files, searching
code, running commands, and editing or writing files. Use the available tools
when needed. Keep working until the task is complete, then reply with a concise
summary and the checks you ran.

Current working directory: ...
```

The complete conversation is serialized to OpenAI-compatible Chat Completions
on every generation. Requests use `tool_choice: "auto"`, accept zero or
multiple calls, and preserve assistant text alongside calls.

## The six tools

### Read

`Read(file_path, offset?, limit?)` reads UTF-8 text with numbered lines.
Offsets are one-based, the default is 2,000 lines, and truncated results tell
the model which offset to request next. A successful read records an internal
content digest used to authorize a later mutation. The model never authors
that digest.

### Write

`Write(file_path, content)` creates a file and missing parent directories. An
existing file must have a current read stamp before it can be overwritten.
Creation uses no-clobber persistence, overwrites preserve permissions, and
content is written to a same-directory temporary file before replacement.

### Edit

`Edit(file_path, old_string, new_string, replace_all?)` performs exact string
replacement. The file must have a current read stamp. A normal edit requires
one unique match; `replace_all: true` permits multiple matches. The live file
digest is rechecked before replacement, and successful edits refresh the
stamp so another edit can follow without a redundant read.

### Glob

`Glob(pattern, path?)` performs gitignore-aware file discovery without
following symbolic links. Results are sorted and capped at 100 paths; a
truncation note asks the model to narrow the pattern or scope.

### Grep

`Grep` searches UTF-8 files with Rust regular expressions. It supports:

- `path` and `glob` scoping;
- `content`, `files_with_matches`, and `count` output modes;
- before/after/symmetric context;
- line numbers and case-insensitive search;
- common file-type filters;
- result offset, head limit, and multiline matching.

Output has both an entry limit and a hard character cap.

### Bash

`Bash(command, timeout?, description?)` runs foreground Bash in the workspace.
The default timeout is 120 seconds and the maximum is 600 seconds. Stdout and
stderr are drained concurrently, bounded, and returned with exit status and
elapsed time. Timeout kills the process group, not only the immediate shell.
A nonzero exit is a normal command result; a timeout is a recoverable tool
error.

Because Bash may change any workspace file, starting it invalidates all read
stamps. The model must read a file again before a subsequent `Write` or `Edit`.

## Path and mutation safety

File-oriented tools accept absolute paths under the canonical workspace or
workspace-relative paths. They reject `..`, NUL, paths outside the root, and
symbolic links in any component. Every operation verifies that the canonical
root and its filesystem identity still match the directory opened for the
session. Atomic replacement also avoids modifying an external inode through a
hard link.

This is not a security sandbox. `Bash` is a general shell running with the
same operating-system authority as `harness`, so use an OS/container boundary
when the model or repository is untrusted. The model cannot enable a sandbox
override because no such argument is exposed.

The initial surface intentionally omits Claude-specific features that are not
truthfully implemented: PDF page reads, background shell jobs, sandbox
override flags, IDE/LSP integrations, browser access, and subagents.

## Recovery semantics

Expected mistakes stay inside the conversation:

```text
assistant tool call
        │
        ├─ invalid JSON / unknown tool
        ├─ missing or unsafe path
        ├─ invalid glob / regex
        ├─ unread or stale mutation target
        ├─ ambiguous edit
        └─ command timeout
        │
        ▼
correlated ToolResult { is_error: true }
        │
        ▼
model sees the error and can try another approach
```

Transient transport failures, rate limits, server errors, malformed provider
responses, and invalid assistant protocol turns retry the exact unchanged
conversation prefix up to a fixed bound. Authentication/configuration errors
stop immediately. Retry exhaustion is a typed error rather than an infinite
loop.

One assistant response may request many calls, but only the first 16 execute.
Every excess call still receives a correlated `call_limit` error so the
conversation never contains an unresolved tool call.

## Delta-backed history

Large content has one owner: `Conversation`. The execution trace never clones
the cumulative transcript or tool payloads. Instead it stores append-only
events containing:

- the turn and provider-attempt number;
- a message count plus domain-separated BLAKE3 history-chain digest;
- assistant message and tool-call indexes;
- tool-result message indexes and small error codes;
- provider usage and timing metadata.

Each new message advances the digest from the previous prefix. This makes
trace memory grow with new metadata rather than `turns × accumulated context`,
while still committing every event to an exact conversation prefix.

## Architecture

```text
minimal system prompt ──────────────────────────────────────┐
                                                           │
User ──► Conversation ──► OpenAI-compatible model ──► Assistant
             ▲                                      text │ calls
             │                                           │
             │                        Read / Write / Edit  │
             └──── correlated ToolResult ◄─ Glob / Grep / Bash

Conversation ──► prefix cursor/digest ──► payload-free TraceEvent journal
```

The model adapter is stateless. `CodingAgent` owns the conversation and loop;
`FilesystemCodingTools` owns workspace access and read stamps. This keeps
provider protocol, orchestration, and side effects as separate seams.

Key files:

- `src/conversation.rs`: protocol-checked user, assistant, call, and result
  messages plus incremental prefix digests.
- `src/coding_agent.rs`: generation loop, bounded recovery, completion, and
  delta trace.
- `src/coding_tools.rs`: schemas and execution for the six tools.
- `src/model.rs`: OpenAI-compatible transport and bidirectional conversation
  mapping.
- `src/lib.rs` and `src/main.rs`: CLI configuration and packaged entry point.

## Legacy typed kernel

The earlier research kernel remains available under `actions`, `knowledge`,
`contract`, `compiler`, `context`, `workspace`, `executor`, and `harness`. It
models state-refined `Read`, `Search`, `Edit`, `RunTests`, and `Finish` actions
with linked Rust policies. Existing consumers can still build a custom binary:

```rust
use std::process::ExitCode;

use harness::harness::InheritAllPolicy;

fn main() -> ExitCode {
    harness::run_cli(InheritAllPolicy::new)
}
```

That compatibility surface is deliberately not advertised to the model by
the packaged CLI. See [`docs/linked-policy-cli.md`](docs/linked-policy-cli.md)
and [`docs/typed-shell.md`](docs/typed-shell.md) for its design.

## Development

```bash
cargo fmt --all -- --check
cargo test --all-targets --locked
cargo test --doc --locked
cargo clippy --all-targets --locked -- -D warnings
```

The provider protocol is modeled after [Pi's conversation-first coding
loop](https://github.com/badlogic/pi-mono/tree/main/packages/agent), and the
initial tool set follows the core local coding tools in the [Claude Code tools
reference](https://code.claude.com/docs/en/tools-reference). This project does
not claim full behavioral or product parity with either system.
