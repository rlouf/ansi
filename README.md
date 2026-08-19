# harness

`harness` is a small, conversation-first coding agent written in Rust. The
packaged CLI uses provider-native user, assistant, and tool-result messages and
defaults to the `pi` model profile, which exposes Pi's four core coding tools:

```text
read  bash  edit  write
```

The packaged `claude-code` compatibility profile instead exposes `Read`,
`Write`, `Edit`, `Glob`, `Grep`, and `Bash`. No packaged profile adds dedicated
completion or test-runner tools: checks run through the shell, and completion
is an ordinary assistant text turn with no tool calls.

## Run it

Run the agent from the repository it should modify. The current directory is
the workspace:

```bash
cd /path/to/repository
cargo run --manifest-path /path/to/harness/Cargo.toml --locked -- run \
  --task "Fix the failing parser tests." \
  --base-url http://127.0.0.1:8080/v1 \
  --model your-model \
  --reasoning-effort high \
  --profile pi \
  --max-turns 20
```

`--profile` defaults to `pi`; use `--profile claude-code` for the six-tool
Claude Code compatibility surface or `--profile shell-command` for constrained
`cat`/`rg` text. The former `hybrid-typed-shell` name remains a CLI alias.

`--reasoning-effort` accepts `none`, `minimal`, `low`, `medium`, `high`, or
`xhigh` and forwards the selected value as the optional Chat Completions
`reasoning_effort` field. The field is omitted when the flag is absent, leaving
the provider and model to choose their default. Supported levels vary by model;
an incompatible selection is reported by the provider.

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

## Typed environment knowledge

Before each model turn, the filesystem executor scans the workspace into a
typed `WorkspaceObserved` value with stable file references and content
revisions. Built-in tool results likewise carry typed observations separately
from the text rendered into the conversation:

```text
tool execution
  ├─ Observation values -> KnowledgeState
  └─ ToolOutcome         -> profile rendering -> ToolResultMessage
```

Reads retain complete revision-bound snapshots, writes and edits record their
resulting revisions, searches and globs record structured matches, and Bash is
followed by a fresh workspace observation. External changes detected before a
later turn preserve old snapshots as history but immediately make them stale.
The current knowledge is available programmatically through
`CodingAgent::knowledge()`, and its current semantic domain through
`CodingAgent::action_contract()`.

Custom functions registered through `.function(...)` remain deliberately
knowledge-neutral: their `ToolOutcome` affects the model transcript but is not
treated as authoritative state. The packaged model surfaces are still static;
compiling `ActionContract` domains into per-turn model surfaces is the next
integration seam.

## Model profiles

The CLI packages three profiles:

| Profile | Provider-visible tools |
| --- | --- |
| `pi` (default) | `read`, `bash`, `edit`, `write` |
| `claude-code` | `Read`, `Write`, `Edit`, `Glob`, `Grep`, `Bash` |
| `shell-command` | constrained `cat`/`rg` text plus structured `Edit`, `Write`, `Bash` |

Each profile owns its system prompt and an ordered set of presentation
bindings. A binding maps a model-visible function or constrained text command
to a stable internal capability such as `fs.read`. Pi's `read`, Claude Code's
`Read`, and constrained `cat PATH` therefore share one executor without sharing
their model-facing names or argument shapes.

There are deliberately no dedicated `RunTests` or `Finish` actions. Tests run
through structured `Bash`, and ordinary assistant prose completes the task.
Under the shell-command profile, a text-only `cat PATH` or `rg QUERY` response is
converted into a correlated tool call. The grammar is strict and never invokes
a shell; malformed candidate commands return recoverable tool errors.
The constrained command codec is model-facing syntax, not general shell
authority. It parses syntax but never executes a command itself.

`ModelProfile` is authored programmatically from a stable identity, system
prompt, and model-presentation bindings:

```rust
use harness::model_profile::{ModelProfile, claude, shell};

let reviewer = ModelProfile::new(
    "reviewer",
    "Review files with canonical `cat PATH` commands and suggest precise edits.",
)
.bind(shell::cat_read())
.bind(claude::edit());
```

`HarnessBuilder::build()` rejects unknown internal targets, duplicate exposed
names, ambiguous text triggers, and malformed definitions. The compiled
surface is also the runtime allowlist, so guessing an internal ID or a name
from another profile cannot execute it.

## Compile a custom harness

`Harness` statically composes canonical capability providers, individual
functions, and authored profiles into the same CLI. Providers are
workspace-independent; mutable executors are created only when a session
starts. Related functions can share state in one provider, while the common
single-function case uses `.function(...)`:

```rust,no_run
use harness::coding_tools::FilesystemTools;
use harness::model::ModelToolDefinition;
use harness::model_profile::{ModelProfile, pi};
use harness::presentation::StructuredTool;
use harness::tool::{Function, FunctionExecutor, SessionContext, ToolContract,
    ToolId, ToolOutcome, ToolSetupError};
use harness::Harness;

# struct LookupTicket;
# struct LookupExecutor;
# impl FunctionExecutor for LookupExecutor {
#     fn execute(&mut self, _arguments: serde_json::Value) -> ToolOutcome {
#         ToolOutcome::success("example")
#     }
# }
# impl Function for LookupTicket {
#     fn contract(&self) -> ToolContract {
#         ToolContract::new(ToolId::new("project.lookup_ticket"), serde_json::json!({"type":"object"}))
#     }
#     fn start(&self, _context: &SessionContext) -> Result<Box<dyn FunctionExecutor>, ToolSetupError> {
#         Ok(Box::new(LookupExecutor))
#     }
# }
let lookup = StructuredTool::new(
    ToolId::new("project.lookup_ticket"),
    ModelToolDefinition::new("lookup_ticket", "Look up a ticket.", serde_json::json!({"type":"object"})),
);
let profile = ModelProfile::new(
    "project-agent",
    "Use the compiled project and filesystem functions.",
)
.bind(pi::read())
.bind(pi::bash())
.bind(lookup);

let custom = Harness::builder()
    .provider(FilesystemTools)
    .function(LookupTicket)
    .profile(profile)
    .build()?;
# Ok::<(), Box<dyn std::error::Error>>(())
```

The custom binary calls `custom.run_cli()`. Its `--profile` possible values are
derived from that harness rather than hard-coded in the CLI. A sole profile is
the automatic default. With multiple profiles, use
`.default_profile(profile)` to register an explicit default object; otherwise
the CLI requires `--profile`. Duplicate internal IDs, unknown binding targets,
duplicate profile identities, and invalid defaults are rejected before any
model request. See
[`examples/custom_harness.rs`](examples/custom_harness.rs) for a complete
compilable binary.

The default Pi prompt describes the four tool roles and ordinary text
completion:

```text
You are an expert coding assistant operating inside a Pi-style coding agent
harness. Use read to examine files, bash to run commands and search the
workspace, edit for precise changes to existing files, and write for new files
or complete rewrites. ...

Current working directory: ...
```

The complete conversation is serialized to OpenAI-compatible Chat Completions
on every generation. Requests use `tool_choice: "auto"`, accept zero or
multiple calls, and preserve assistant text alongside calls.

## Tool implementations

The Pi tools use lowercase names and Pi-style arguments: `read(path, ...)`,
`write(path, content)`, `edit(path, edits[])`, and `bash(command, timeout?)`,
where timeout is measured in seconds. Batched Pi edits are validated against
the original file and applied atomically. The Claude Code profile uses the
uppercase forms documented below; both surfaces share the same bounded local
executor and mutation checks.

The hybrid codec supports only canonical single-action commands. For example,
paths and queries containing spaces must use the canonical quoting produced by
the codec. Markdown fences, pipelines, redirects, command substitution, and
multiple commands are not part of this typed language.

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
             │                         profile tool calls │
             └──── correlated ToolResult ◄───────────────┘

Conversation ──► prefix cursor/digest ──► payload-free TraceEvent journal
```

The model adapter is stateless. `ModelProfile` selects the prompt and exposed
tool definitions, `CodingAgent` owns the conversation and loop, and
`FilesystemCodingTools` owns workspace access and read stamps. This keeps
provider protocol, model-facing configuration, orchestration, and side effects
as separate seams.

Key files:

- `src/conversation.rs`: protocol-checked user, assistant, call, and result
  messages plus incremental prefix digests.
- `src/coding_agent.rs`: generation loop, bounded recovery, completion, and
  delta trace.
- `src/coding_tools.rs`: schemas and execution for both packaged tool surfaces.
- `src/harness.rs`: static tool/profile composition, validation, and routing.
- `src/model.rs`: OpenAI-compatible transport and bidirectional conversation
  mapping.
- `src/model_profile.rs`: model-facing prompt and tool-surface profiles.
- `src/shell_command.rs`: strict `cat`/`rg` action encoding and decoding.
- `src/lib.rs` and `src/main.rs`: CLI configuration and packaged entry point.

## Development

```bash
cargo fmt --all -- --check
cargo test --all-targets --locked
cargo test --doc --locked
cargo clippy --all-targets --locked -- -D warnings
```

The default tool set follows [Pi's coding agent](https://github.com/earendil-works/pi/tree/main/packages/coding-agent),
and the compatibility profile follows the core local tools in the
[Claude Code tools reference](https://code.claude.com/docs/en/tools-reference).
This project does not claim full behavioral or product parity with either.
