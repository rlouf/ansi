# ansi

**ansi** is a small Rust reference harness for measuring
knowledge-derived coding-agent action contracts. Its runtime separates the
world, authoritative knowledge, model-facing profiles, and canonical actions:

```text
World.observe -> Observation -> KnowledgeState
                              -> ActionContract

ModelProfile + ActionContract -> ActionCompiler -> model surface
model output -> profile lowering -> Action -> World.execute -> Observation
```

The packaged CLI defaults to the Pi profile:

```text
read  bash  edit  write
```

It also includes a Claude Code compatibility profile (`Read`, `Write`, `Edit`,
`Glob`, `Grep`, `Bash`) and a constrained shell-command profile. Profiles own
the system prompt and model-visible syntax. They do not change action meaning
or filesystem authority.

## Run it

Run the agent from the repository it should modify:

```bash
cd /path/to/repository
cargo run --manifest-path /path/to/ansi/Cargo.toml --locked -- run \
  --task "Fix the failing parser tests." \
  --base-url http://127.0.0.1:8080/v1 \
  --model your-model \
  --reasoning-effort high \
  --profile pi \
  --constraints unconstrained \
  --max-turns 20
```

`--profile` accepts `pi`, `claude-code`, or `shell-command`; it defaults to
`pi`. `hybrid-typed-shell` remains an alias for `shell-command`.

`--reasoning-effort` accepts `none`, `minimal`, `low`, `medium`, `high`, or
`xhigh` and is omitted from the provider request unless explicitly selected.

`--constraints` accepts:

- `unconstrained`: the compatibility baseline;
- `static`: the profile-authored JSON Schemas;
- `dynamic`: the explicit `.txt` integration boundary.

The packaged `.txt` compiler currently reports a typed unsupported-integration
error because this crate does not guess an external `.txt` API. Applications
can implement `ActionCompiler` and attach it with `CodingAgent::with_compiler`.
Executor-side contract and revision checks always remain active.

For authenticated endpoints, pass the name of the token environment variable:

```bash
... --bearer-token-env OPENAI_API_KEY
```

Progress goes to stderr and the terminal assistant response goes to stdout.
Exit code `0` means completion, `1` means an execution/configuration failure,
and `2` means the turn budget expired.

## Try the terminal REPL

Run the model-backed REPL from the repository it should modify:

```bash
cd /path/to/repository
cargo run --manifest-path /path/to/ansi/Cargo.toml --locked -- repl \
  --base-url http://127.0.0.1:8080/v1 \
  --model your-model \
  --profile pi \
  --constraints unconstrained \
  --max-turns 20
```

Natural-language prompts share one conversation and workspace. Prefix an
explicit command with `!` to execute it through the same semantic world used
by the agent. `%help` lists the available commands; `%history`, `%show`,
`%fork`, `%sessions`, `%switch`, `%context`, and `%diff` inspect or manage the
active session. Ctrl-C requests cancellation of streamed model output, and
Ctrl-D or `%quit` exits.

Named sessions live for the duration of the process by default. To restore
them in a later invocation, select an explicit state file:

```bash
... repl --session-store /path/to/private/ansi-sessions.cbor
```

The state file contains conversation and capability history and should be
stored accordingly. Assistant text streams when the OpenAI-compatible endpoint
supports Chat Completions SSE responses. Piped input is also supported for
scripts.

The `repl_demo` example remains a credential-free visual fixture. It
demonstrates numbered prompts, tool activity, streamed output, line editing,
history, and multiline paste without running a model or executing a command:

```bash
cargo run --example repl_demo
```

The public `ansi::repl` module also exposes `AnsiAgentBackend`, which connects
the terminal events to an interactive `CodingAgent` without coupling the
renderer to a provider implementation.

## Semantic runtime

`FilesystemWorld` is the sole workspace authority for a built-in session. It
assigns stable `FileRef`s, hashes current file and workspace revisions,
revalidates mutations immediately before applying them, and emits typed
observations:

```text
Action
  Read | Write | Edit | Glob | Search | Bash

Observation
  WorkspaceObserved | FileRead | FileWritten | EditApplied
  FilesFound | SearchCompleted | CommandFinished
  ActionRejected
```

`KnowledgeState` changes only through `Observation`. It retains current file
identities, revisions, and read snapshots needed to derive the next
`ActionContract`. Full turn history lives in
`Trajectory`, which records the exact conversation cursor, workspace revision,
contract, compiled model definitions, constraint mode, canonical actions,
typed observations, usage, and timing.

The agent observes before every model turn and again after actions that may
cause arbitrary workspace mutation. A contract is pinned for generation and
all calls in that assistant response are validated against that same contract.
Generation constraints never replace live executor revalidation.

## Profiles and surfaces

Profiles are authored programmatically:

```rust
use ansi::surface::profile::{ModelProfile, claude, shell};

let reviewer = ModelProfile::new(
    "reviewer",
    "Review files with canonical `cat PATH` commands and suggest precise edits.",
)
.bind(shell::cat_read())
.bind(claude::edit());
```

A structured or constrained-text presentation maps a model-visible name and
argument shape to a stable `CapabilityId` such as `fs.read`. Pi `read`, Claude
Code `Read`, and `cat PATH` therefore lower to the same canonical `Action::Read`.
Unknown profile targets, duplicate model-visible names, and ambiguous text
triggers are rejected when the runtime is built.

## Compile a custom ansi runtime

Custom capabilities remain deliberately separate from semantic actions. Their
output can affect the model transcript, but they cannot inject facts into
`KnowledgeState`.

```rust,no_run
use ansi::Harness;
use ansi::capability::{
    Capability, CapabilityContract, CapabilityId, CapabilityOutcome, SessionContext,
};
use ansi::provider::model::ModelToolDefinition;
use ansi::surface::presentation::StructuredTool;
use ansi::surface::profile::{ModelProfile, pi};
use ansi::world::filesystem::FilesystemProvider;

# struct LookupTicket;
# impl Capability for LookupTicket {
#     fn contract(&self) -> CapabilityContract {
#         CapabilityContract::new(
#             CapabilityId::new("project.lookup_ticket"),
#             serde_json::json!({"type": "object"}),
#         )
#     }
#     fn execute(
#         &self,
#         _context: &SessionContext,
#         _arguments: serde_json::Value,
#     ) -> CapabilityOutcome {
#         CapabilityOutcome::success("example")
#     }
# }
let lookup = StructuredTool::new(
    CapabilityId::new("project.lookup_ticket"),
    ModelToolDefinition::new(
        "lookup_ticket",
        "Look up a ticket.",
        serde_json::json!({"type": "object"}),
    ),
);
let profile = ModelProfile::new(
    "project-agent",
    "Use the compiled project and filesystem functions.",
)
.bind(pi::read())
.bind(pi::bash())
.bind(lookup);

let custom = Harness::builder()
    .provider(FilesystemProvider)
    .capability(LookupTicket)
    .profile(profile)
    .build()?;
# Ok::<(), Box<dyn std::error::Error>>(())
```

See [`examples/custom_harness.rs`](examples/custom_harness.rs) for a complete
binary. A custom binary calls `custom.run_cli()`; CLI profile values are derived
from that harness.

## Filesystem safety

File operations reject parent traversal, paths outside the canonical root, and
symbolic links in path components. Writes and exact edits require a fresh read
snapshot for existing files and use atomic replacement. Bash clears read
authority, captures bounded stdout/stderr concurrently, enforces a deadline,
and kills the process group on timeout.

This is not a security sandbox. Bash has the operating-system authority of the
`ansi` process; use an OS or container boundary for untrusted models or
repositories.

## Source layout

```text
src/semantic/          canonical actions, observations, knowledge, contracts
src/world/             world interface and filesystem implementation
src/surface/           profiles, presentations, lowering, compiler boundary
src/runtime/           harness composition, agent loop, trajectory
src/provider/          conversation protocol and OpenAI-compatible adapter
src/capability/        capability contracts and extension execution
```

## Development

```bash
cargo fmt --all -- --check
cargo test --all-targets --locked
cargo test --doc --locked
cargo clippy --all-targets --locked -- -D warnings
RUSTDOCFLAGS="-D warnings" cargo doc --no-deps --locked
```
