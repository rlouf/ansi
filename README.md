# ansi

**The inspectable agent REPL.**

ansi lets you work with a coding agent in an interactive terminal, steer it
turn by turn, and return to the same session later. Every action is recorded,
so you can inspect exactly what happened.

## See it work

Here is an abridged interactive session. The omitted lines are live tool
activity.

```console
$ cd my-project
$ ansi --name parser-fix
/home/me/my-project · gpt-5.6-sol · parser-fix

1 │ Find and fix the failing parser tests

...

Fixed escaped delimiters and added regression coverage.

✓ 4 steps · 1 file edited · 2 commands passed · 18s · /show 1 for details

Session saved as parser-fix (7d2e41).

Next steps:
  Resume it:  ansi --resume parser-fix
  Inspect it: ansi sessions show parser-fix

2 │ Does the fix preserve escaped delimiters?

...

Yes. I added coverage for escaped delimiters and the existing cases still pass.

✓ 2 steps · 1 command passed · 6s · /show 2 for details

^D

$ ansi --resume parser-fix 'Run the full test suite'
...
```

`ansi --continue` resumes the most recently updated session in the current
workspace. At any point, inspect a session without invoking a model:

```bash
ansi sessions list
ansi sessions show parser-fix --last
ansi sessions show parser-fix --last --output
ansi sessions show parser-fix --last --request
```

## Get started

### Install and connect a model

Build and install ansi from this checkout:

```bash
cargo install --path .
```

Sign in with the Codex CLI once, then start the REPL from the repository the
agent should modify:

```bash
codex login
cd /path/to/repository
ansi
```

With no provider flags, ansi reuses the ChatGPT subscription stored by Codex,
refreshes its OAuth tokens when needed, and calls the ChatGPT Codex Responses
endpoint with `gpt-5.6-sol`. Override the subscription model explicitly with
`--model`, or select the provider with `--provider codex`.

The existing OpenAI-compatible Chat Completions adapter remains available for
local servers and API-key-backed endpoints. Supplying `--base-url` infers this
adapter, or it can be selected explicitly:

```bash
ansi --provider openai \
  --base-url http://127.0.0.1:8080/v1 \
  --model your-model
```

### Tools and profiles

The packaged CLI defaults to the Pi tool profile:

```text
read  bash  edit  write  search_web  fetch_url
```

It also includes a Claude Code compatibility profile (`Read`, `Write`, `Edit`,
`Glob`, `Grep`, `Bash`) and a constrained shell-command profile. Profiles own
the system prompt and model-visible syntax. They do not change action meaning
or filesystem authority.

`search_web` and `fetch_url` use Parallel's
[Search](https://docs.parallel.ai/search/search-quickstart) and
[Extract](https://docs.parallel.ai/extract/extract-quickstart) APIs. To enable
them, export an API key before starting ansi:

```bash
export PARALLEL_API_KEY="your-api-key"
```

Without `PARALLEL_API_KEY`, ansi still starts normally and web-tool calls return
a recoverable configuration error. Search and fetch calls in one ansi session
reuse the same Parallel session identifier.

### Skills

ansi discovers [Agent Skills](https://agentskills.io) packages: directories
holding a `SKILL.md` manifest and optional resources. Discovery looks in
`.ansi/skills` and `.agents/skills` of the workspace and each parent directory
up to the Git root, then in the same two directories under `$HOME`. Add roots
with `--skill-dir PATH` (repeatable; they take precedence) and choose what the
model may activate with `--skills all|none|project|global|only:NAME[,NAME...]`.

```bash
ansi skills list                # effective catalog, shadowed names, diagnostics
ansi skills show NAME           # manifest, location, resources, digest
ansi skills validate PATH       # check one skill directory or SKILL.md
ansi --skills only:reviewer "Review the diff with $reviewer"
```

Inside a session, `/skills` shows the catalog and the active manifests. The
model activates a skill through the `activate_skill` tool and reads its files
through `read_skill_resource`; mentioning `$NAME` in a prompt activates that
skill directly. Every activation and resource read is journaled, and each
model request records the exact catalog and active-skill digests it saw.

### One-shot tasks and pipelines

ansi is also Unix-friendly outside a terminal:

```bash
ansi "fix the parser tests"
{ echo "review this"; git diff; } | ansi
ansi - < build.log
ansi "explain the architecture" > answer.md
ansi --jsonl "fix the tests" > events.jsonl
```

When stdout is a terminal, ansi renders the human transcript. When stdout is
piped, only the final assistant answer is written there; tool activity and
diagnostics go to stderr. `--jsonl` emits newline-delimited structured runtime
events instead: every numbered turn is bracketed by `turn_started` and
`turn_finished` (outcome, steps, elapsed time), each file or search action by
`action_started` and `action_finished`, and each shell command by
`shell_command` and `command_result`, so a run can be reconstructed from the
stream alone.

The prompt rule is: a positional prompt is sent as is and stdin is never read,
so a pipe that stays open cannot block the run. Pass `-` to read the prompt from
stdin, or give no prompt at all, in which case redirected stdin is read in full
as one prompt rather than split into one turn per line. An empty stdin with no
prompt is a usage error. In a terminal, a one-shot run against a stored session
ends with `ansi sessions show SESSION --turn N for details`; with `--ephemeral`
there is nothing to replay and no hint is printed.

### Work in the REPL

Natural-language prompts, user shell processes, model actions, observations,
and rendered output belong to one numbered session history. Human and model
shell policies are intentionally distinct:

```text
!command    run through $SHELL with inherited terminal I/O
!!command   run as captured Action::Bash and include the result in model context
!           open an interactive $SHELL subprocess
```

`!` requires a real input and output terminal, supports interactive programs,
and displays output live. It refreshes verified workspace state when the shell
exits but does not capture terminal output for the model. `!!` retains bounded
captured execution, so this works semantically:

```text
1 │ !!cargo test
2 │ Fix that failure
```

Like ordinary shell escapes, a one-line `!cd` or `!export` changes only its
child shell. Open `!` when a sequence needs persistent shell-local state.

`/help` lists the available commands, and `/help COMMAND` explains one command.
`/history` lists the numbered turns and `/show N` replays one, `/output N`
displays complete captured command output for turn `N`, and `/context` prints
the complete next provider-neutral prompt. `/request` shows the latest exact
dispatched request, `/request N` selects a turn, and `/request diff A B`
compares request components. `/diff` inspects the worktree without consuming a
turn and reports `workspace is not a git repository` outside Git. `/fork`,
`/sessions`, and `/switch` manage context branches; the header gains a
`context NAME` label once a fork or switch makes more than one branch relevant.
Ctrl-C cancels the turn: streamed model output stops and a running shell
command's process group is killed; Ctrl-D or `/quit` exits. Only names in the
command catalog are interpreted by the harness; other slash-prefixed input,
including absolute paths, remains ordinary prompt text. A lone `/word` that
names no command is still sent, after a one-line
`unknown command /word sent as prompt; /help lists commands` notice.

`/diff` is still appended to the canonical event graph; it is simply an
unnumbered inspection event.

Interactive input history persists under `$XDG_STATE_HOME/ansi/history` (or
`~/.local/state/ansi/history`). Ctrl-O opens the current input buffer in
`$VISUAL` or `$EDITOR`. `/history` and `/context` use `$PAGER` when configured,
and interactive `/diff` delegates to Git so its pager and external-diff
configuration remain active. Generate completion scripts with, for example,
`ansi completions bash` or `ansi completions zsh`.

Forks branch agent context but deliberately share the live workspace. The REPL
states that explicitly when forking or switching. An isolated coding fork will
require a separate Git-worktree feature.

### Persistent sessions

Sessions persist by default in `$HOME/.ansi/sessions.sqlite`. Each ansi
invocation starts fresh unless `--continue` resumes the most recently updated
session or `--resume SESSION` selects one by full ID, short ID, or name. Use
`--choose-session` to choose from an interactive list.

```bash
ansi --name auth-fix "Investigate the login regression"
ansi --continue
ansi --resume auth-fix
ansi sessions list
ansi sessions rename auth-fix login-regression
ansi sessions delete login-regression --yes
```

`ansi sessions list` shows recency, names, and the first prompt as a preview
without entering the REPL. Names are unique within a workspace and do not
replace the stable session ID. Use `/sessions` and `/switch NAME_OR_ID` for the
same discovery and selection workflow interactively. `ansi sessions delete
NAME` removes a session's branch heads and metadata; the objects it referenced
stay in the store. It asks for confirmation in a terminal and requires `--yes`
everywhere else.

Every `sessions` command accepts `-C PATH` (`--workspace`) to select the
workspace whose sessions are managed from any directory, and `--json` to emit
one versioned document instead of text. `ansi sessions show NAME` prints the
session metadata and its numbered turns; `--turn N` or `--last` replays one
turn exactly as it was rendered live, `--output` adds the complete captured
stdout and stderr of that turn, and `--request` prints the last dispatched
model request (its exact provider payload and the action domain as JSON).
`--events` pages through the recorded transcript entries instead, one per
submission including unnumbered `/diff` entries, with `--after EVENT` and
`--limit N` for pagination; with `--json` each entry carries its rendered
outputs and journal events.

```bash
ansi store verify     # hashes, links, derivations, indexes, projections
ansi store rebuild    # recompute the disposable event indexes
ansi store prune      # drop objects no branch head reaches, then vacuum
```

Listing, inspecting, and verifying open the store read-only, so an
unsupported file is reported without being modified. Branch heads are
optimistic-concurrency expectations: when another ansi process moves the same
branch, the next write fails with a conflict and the session must be reopened.

The shared database namespaces journals by canonical workspace identity, so a
session from one repository cannot be resumed in another. Fresh sessions are
allocated in memory without opening the journal; an invocation that exits
without recording an event leaves no stored session. Historical context is
reconstructed only when a session is explicitly resumed or selected.

Use another SQLite file when sessions need an explicit location:

```bash
ansi --session-store /path/to/private/ansi-sessions.sqlite
```

Pass `--ephemeral` to keep every session in memory for one process. It cannot
be combined with `--session-store`, `--resume`, `--continue`, or `--name`.

The store uses an append-only orchestration journal with atomic branch-head
pointers. Journal events link independently content-addressed messages, action
domains, tool definitions, actions, observations, and provider outputs. Each
exact model request links its system prompt, conversation prefix, and ordered
tool definitions. A model attempt links that request and its action domain; a
successful provider call records its output before ansi records whether and how
that output was accepted as the assistant response. Transport failures and
rejected provider outputs remain linked to the same attempt. Context
replacements link their source and replacement conversation prefixes through an
exact producer-owned derivation. The canonical conversation is never rewritten.

Before model dispatch or an external effect, a persistent session acquires an
exclusive writer lease and records a cumulative recovery checkpoint. A crashed
turn is recovered against the exact branch head it started from; effects whose
completion cannot be proven become ambiguous and are not run again
automatically. Normal resume streams the compact facts needed to rebuild live
state, while `/request`, `/output`, and event inspection hydrate exact historical
objects only when requested.

The store accepts only the current journal format and never migrates an older
one. A store written by an earlier ansi is refused with a message that names
the file; move it aside to start fresh, or keep using it with an older binary
through `--session-store`. The store contains conversation and capability
history and should be protected like other local development state. On Unix,
ansi restricts the default `$HOME/.ansi` directory to the current user.

Workspace identity is the canonical root path. Symbolic-link aliases collapse
to one identity; moving or renaming a workspace makes its sessions unavailable
until it is moved back.

### Terminal output

Assistant text streams from both the Codex Responses endpoint and compatible
Chat Completions SSE endpoints. Codex response items, including encrypted
reasoning state, are retained in durable conversation history and replayed
verbatim on later turns.

In an interactive terminal, agent activity occupies a transient stack of at
most five rows. Completed reads, searches, edits, commands, and custom
capabilities remain above the current activity; older entries collapse into an
earlier-action count. Durations appear after one second. The stack disappears
when assistant text starts streaming, leaving the answer and a turn summary:

```text
Fixed escaped delimiters and added regression coverage.

✓ 9 steps · 2 files edited · 3 commands passed · 23s · /show 12 for details
```

Failed commands, rejected actions, cancellations, and runtime errors remain
visible. `/show N` replays the complete recorded detail, while `/output N`
displays exact captured stdout and stderr. Outside the REPL the same summary
points at `ansi sessions show SESSION --turn N` for a stored session and at
nothing for an ephemeral one. Raw non-terminal output and `--jsonl` retain
their detailed event behavior. Human `!` commands inherit the terminal and
display their own output live.

## Run a bounded, ephemeral task

Pass a prompt directly and disable persistence when the task should not join the
durable workspace session:

```bash
cd /path/to/repository
ansi --ephemeral "Fix the failing parser tests." \
  --reasoning-effort high \
  --profile pi \
  --constraints baseline
```

Model/tool steps are unlimited by default. For bounded automation, pass
`--max-steps N` to stop a submission after `N` model/tool cycles; exhausting it
exits with status 1 and `model step limit reached after N steps (--max-steps N)`.

Long sessions can apply one deterministic prompt policy:

```bash
# Replace oversized successful historical read/search results with recovery stubs.
ansi --trim-historical-tool-results-over 12000

# Remove the oldest exchanges, then the oldest completed rounds, until the
# deterministic estimate fits.
ansi --max-prompt-tokens 100000
```

The options are mutually exclusive and accept only nonzero limits. Both
policies protect the latest user message and the in-flight round: the last
assistant message and its tool results. Structural trimming also protects tool
errors, mutations, shell and extension output, and replaces only oversized
successful read and search results from earlier rounds, including earlier
rounds of the current task. Token budgeting uses a stable
four-characters-per-token estimate; it removes whole older exchanges first,
then the oldest completed rounds of the remaining exchange, and returns a typed
error if the protected prompt alone cannot fit. Previewing with `/context` applies the policy
without changing the session. A generation that changes context records the
exact source, replacement, parameters, and producer before its model attempt.
Embedded callers can also supply an external summary through
`CodingAgent::compact_context`; it uses the same provenance path. These
policies reduce model input only: canonical history and its CAS audit data are
retained.

At session startup, ansi detects the platform and a small catalog of useful
commands on `PATH`, exposes the typed inventory through the harness session,
and adds the same facts to the Bash tool description. Pass
`--no-environment-discovery` to disable this. Embedded runtimes set the
default with `HarnessBuilder::environment_discovery(false)` and override it per
session with `SessionOptions::environment_discovery`.

`--profile` accepts `pi`, `claude-code`, or `shell-command`; it defaults to
`pi`.

`--reasoning-effort` accepts `none`, `minimal`, `low`, `medium`, `high`, or
`xhigh` and is omitted from the provider request unless explicitly selected.

`--constraints` accepts:

- `baseline`: the profile-authored surface without schema narrowing;
- `static`: the profile-authored JSON Schemas;
- `dynamic`: knowledge-derived schemas narrowed to actions and paths legal for
  the exact turn.

The packaged dynamic compiler removes unavailable built-ins and specializes
read and edit path arguments from the current action domain. Applications can
still implement `ToolSurfaceCompiler` and attach it with
`CodingAgent::with_compiler`. Executor-side authorization and revision checks always
remain active.

For authenticated OpenAI-compatible endpoints, pass the name of the token
environment variable:

```bash
... --provider openai --bearer-token-env OPENAI_API_KEY
```

`ANSI_PROVIDER`, `ANSI_BASE_URL`, and `ANSI_MODEL` supply the same values as
`--provider`, `--base-url`, and `--model` when the flags are omitted.

Progress goes to stderr and the terminal assistant response goes to stdout.
Exit code `0` means completion, `1` means an execution, configuration, or turn
budget failure, and `2` means the command line was invalid.

The `repl_demo` example remains a credential-free visual fixture. It
demonstrates numbered prompts, tool activity, streamed output, line editing,
history, and multiline paste without running a model or executing a command:

![Credential-free ANSI REPL demo](demo/repl-demo.gif)

```bash
cargo run --example repl_demo
```

The public `ansi::ui::line` module owns line editing and rendering. It lowers
input into the UI-independent `ansi::interpreter::Interpreter`, so another UI
can consume the same requests and events without depending on `reedline`.

## How it works

Profiles control the names and shapes a model sees. The runtime lowers those
calls to canonical actions, validates them against observed workspace state,
and records the complete result in the session journal.

```text
Prompt { system instruction, conversation, ordered tools }
  |
  v
ModelRequest <---- provider adapter + request mode
  |
  v
ModelAttempt <---- profile + current action domain
  | provider output                 | transport failure
  v                                 v
ModelOutput -- rejected --------> ModelFailure
  |
  | accepted / projected
  v
ModelResponse
  |
  v
model-visible tool call
  |
  v
canonical action ---> validate ---> world ---> observation
       |                                      |
       +------------- durable journal <-------+
                            |
                      +-----+-----+
                      |           |
                   resume      inspect
```

This separation means the same coding operation can appear as Pi `read`,
Claude Code `Read`, or shell-shaped `cat` without duplicating execution policy.
The runtime offers the model actions justified by what it has observed, then
revalidates every action at execution time.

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
`ActionDomain`. `Trajectory` is derived on demand from normalized session facts:
attempts, responses, action executions, observations, and turn boundaries. It
records the exact conversation cursor, workspace revision, action domain,
compiled model definitions, schema mode, canonical actions, typed observations,
usage, and timing without maintaining a second trace-shaped event stream.

`Prompt` is the exact provider-neutral boundary: one system instruction, one
conversation, and one ordered tool list. The runtime builds it once; provider
adapters only prepare their `ModelRequest` payload from that value. Adapters
are synchronous: `ConversationModel::generate` blocks until the provider
finishes streaming, and the interpreter runs each agent step on a worker
thread so Ctrl-C can trip the shared cancellation token. Embedded
runtimes can inspect the next value with `CodingAgent::preview_prompt`, select a
policy with `CodingAgent::with_prompt_transform`, or set the harness default
with `HarnessBuilder::prompt_transform`.

The agent observes before every model turn and again after actions that may
cause arbitrary workspace mutation. An action domain is pinned for generation,
and all calls in that assistant response are validated against that same domain.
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
argument shape to a stable `ToolId` such as `fs.read`. Pi `read`, Claude
Code `Read`, and `cat PATH` therefore lower to the same canonical `Action::Read`.
Unknown profile targets, duplicate model-visible names, and ambiguous text
triggers are rejected when the runtime is built.

`FilesystemProvider` registers `ToolContract`s for these model-callable entry
points through `HarnessBuilder::world`. The contracts describe stable names and
argument schemas; execution lowers them to typed semantic actions owned by the
world. They are not extension capabilities and never pass through the capability
router.

## Compile a custom ansi runtime

Custom capabilities remain deliberately separate from semantic actions. Their
output can affect the model transcript, but they cannot inject facts into
`KnowledgeState`.

```rust,no_run
use ansi::Harness;
use ansi::capability::{
    Capability, ToolId, CapabilityOutcome, SessionContext, ToolContract,
};
use ansi::provider::model::ModelToolDefinition;
use ansi::surface::presentation::StructuredTool;
use ansi::surface::profile::{ModelProfile, pi};
use ansi::world::filesystem::FilesystemProvider;

# struct LookupTicket;
# impl Capability for LookupTicket {
#     fn contract(&self) -> ToolContract {
#         ToolContract::new(
#             ToolId::new("project.lookup_ticket"),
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
    ToolId::new("project.lookup_ticket"),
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
    .world(FilesystemProvider)
    .capability(LookupTicket)
    .profile(profile)
    .build()?;
# Ok::<(), Box<dyn std::error::Error>>(())
```

See [`examples/custom_harness.rs`](examples/custom_harness.rs) for a complete
binary. A custom binary passes its harness to
`ansi::run_coding_cli_with(custom)`; CLI profile values are derived from that
harness.

A harness is workspace-independent; a session binds it to one directory and
the choices that vary per run. Drive the loop yourself when there is no
terminal:

```rust,no_run
use ansi::prelude::*;
# fn run(harness: Harness, model: impl ConversationModel) -> Result<(), Box<dyn std::error::Error>> {
let session = harness.session(".", SessionOptions::new().profile("pi"))?;
let mut agent = session.into_agent(model, "Fix the failing parser tests.")?;
let answer = loop {
    match agent.step()? {
        CodingStepOutcome::Finished { message_index } => break message_index,
        CodingStepOutcome::Continue { .. } => continue,
    }
};
println!("{}", agent.assistant_text(answer).unwrap_or_default());
println!("{}", serde_json::to_string_pretty(&agent.trajectory())?);
# Ok(())
# }
```

`into_interactive_agent` starts a session that waits for its first user
message instead; `Interpreter` then adds numbered turns, slash commands, and
session persistence on top without a terminal, so another UI can consume the
same requests and events. Everything an embedder needs is re-exported from
`ansi::prelude`; the crate documentation opens with a complete scripted run.
Registering a capability without binding it in a profile is accepted silently:
the capability simply never becomes model-visible.

## Filesystem safety

File operations reject parent traversal, paths outside the canonical root, and
symbolic links in path components. On Unix, semantic file tools retain workspace
directory descriptors, traverse and open without following symbolic links, and
perform replacement or no-clobber creation relative to the retained parent
descriptor. This keeps a concurrent directory rename or replacement from
redirecting a tool outside the workspace it opened. Windows currently uses the
same path validation without an equivalent adversarial reparse-point guarantee.

Overwrites and exact edits name the file revision the model observed; the
executor rehashes the file immediately before atomic replacement and rejects the
action as stale when the content moved. Workspace discovery honors contained
`.gitignore` and `.ignore` files, includes hidden files, and does not consult
parent, global, or `.git/info/exclude` rules. Bash invalidates cached workspace
observations, captures bounded stdout/stderr concurrently, enforces a deadline,
and kills the process group on timeout or cancellation. On Unix, pipe draining
also has a fixed post-termination deadline even if a descendant retains a pipe.

This is not a security sandbox. Bash has the operating-system authority of the
`ansi` process; use an OS or container boundary for untrusted models or
repositories.

## Source layout

```text
src/cli/               argument parsing, model selection, and app composition
src/ui/line/           reedline input, terminal host, and turn summaries
src/interpreter/       UI-independent requests, events, and session coordination
src/transcript/        numbered transcript entries and recorded output
src/semantic/          canonical actions, observations, knowledge, domains
src/world/             world interface, tool contracts, filesystem implementation
src/surface/           profiles, presentations, lowering, compiler boundary
src/runtime/           agent loop, journal and projections, harness, context
src/provider/          conversation protocol, Codex and OpenAI adapters
src/capability/        extension capability API and cancellation
src/effect.rs          durable effect identities and retry contracts
src/store/             content-addressed objects and session journals
crates/substrate/      substrate-v0: canonical JSON and BLAKE3 addressing shared with zeta
spec/                  the substrate specification and its conformance vectors
```

## Development

ansi builds with Rust 1.91 or newer (`rust-version` in `Cargo.toml`). CI runs
every command below on Linux and macOS, plus a build on the minimum version.

```bash
cargo fmt --all -- --check
cargo test --workspace --all-targets --locked
cargo test --workspace --doc --locked
cargo clippy --workspace --all-targets --locked -- -D warnings
RUSTDOCFLAGS="-D warnings" cargo doc --workspace --no-deps --locked
```

## License

Licensed under the [Apache License, Version 2.0](LICENSE).
