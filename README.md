# ansi

**An agent is a job.**

ansi lets you work with an agent in your terminal, steer it turn by turn, and
return to the same session later. Every turn, model call, and tool call is
recorded in a durable journal, so you can inspect exactly what happened, fork a
conversation at any turn, and run the same agents on a schedule when nobody is
watching.

## See it work

![The ansi REPL answering a request and staging commands](demo/repl-demo.gif)

```console
$ cd my-project
$ cargo test 2>&1 | ansi 'Fix the failing parser tests'
Fixed escaped delimiters and added a regression test.

$ ansi 'Does the fix preserve escaped delimiters?'
Yes. The added regression test exercises them.

$ ansi history
...

$ git diff
```

The next human prompt stays in zsh, and executed agent commands are available
through the same native history as your commands.

`ansi --continue` resumes the most recently active session in the current
workspace; `ansi --resume SESSION` picks one by name or id, and `ansi --choose`
offers a numbered list. `ansi --name NAME` names a new session and `ansi
sessions rename SESSION NAME` names any session. `ansi sessions show SESSION
--turn N` replays a turn from the journal, and `--request` on it shows the exact
request that turn sent.

## Get started

### Install

```sh
curl -fsSL https://raw.githubusercontent.com/ansi-ai/ansi/main/install.sh | sh
```

The installer downloads the latest release, verifies its SHA-256 checksum,
installs `ansi` to `~/.local/bin` without sudo, and configures zsh. No Rust
installation is needed. Release binaries support macOS on Apple Silicon and
Intel, and Linux on x86-64 with glibc. You need zsh, curl, tar, and either
`sha256sum` or `shasum`.

To choose a release or installation root:

```sh
curl -fsSL https://raw.githubusercontent.com/ansi-ai/ansi/main/install.sh |
  ANSI_VERSION=v0.1.0 ANSI_INSTALL_ROOT="$HOME/.local" sh
```

`ANSI_VERSION` is a published release tag; omit it for the latest release.
`ANSI_INSTALL_ROOT` defaults to `~/.local`, with the executable placed in its
`bin` directory. If a release was just published, its binaries may still be
building; retry once the release workflow finishes.

To build from a checkout instead:

```sh
./install.sh --source
```

Source installation requires Cargo and Rust 1.91 or newer. It builds with the
lockfile and respects `CARGO_INSTALL_ROOT`, then `CARGO_HOME`, then `~/.cargo`.

Both modes require zsh as the target shell (`$SHELL`) and add an idempotent
PATH/integration block to `${ZDOTDIR:-$HOME}/.zshrc`. Existing startup content
is preserved, including a symlinked `.zshrc`. Failed downloads, checksum
verification, or initializer checks leave startup configuration unchanged.
An existing runtime is restarted with the new executable, preserving its
workspace and database. A stopped runtime stays stopped.

Open a new zsh after installation. To opt in from the current interactive zsh
when the binary is already on PATH:

```zsh
source <(ansi init zsh)
ansi 'Explain this repository'
git diff | ansi 'Review this change' > review.md
ansi 'Fix the issue you found'
ansi history
```

The shell stays in the same window. Each call continues its bound conversation;
there is no second prompt. The current directory is sent on every
request while the project root stays fixed. Thinking, tool activity, and status
go to stderr; intermediate model messages are omitted from both streams.
When both streams are terminals, the final
answer is displayed on stderr with the same indentation as tool results.
Otherwise stdout contains only the exact final answer or artifact. Execution
is YOLO. Ctrl-C cancels input collection or the active turn and returns to zsh.

Each turn records its own execution directory. Conversation history stays
shared; execution and replay use each turn's context.

The session remembers the conversation; each request is a distinct foreground
job, represented by the runtime's existing turn and run IDs. Finishing a job
leaves the session available for the next request.

New interactive shells bind fresh, even with an inherited `ANSI_SESSION`.
Re-sourcing is idempotent. To select an existing conversation explicitly, use
its full session ID:

```zsh
source <(ansi init zsh --session session-ID)
```

Use `ansi --new` to start a fresh conversation in the current directory without
calling the model, or `ansi --new 'prompt'` to start it with a request. Run this
in the owning shell, outside a pipeline or subshell. Earlier sessions and native
shell history remain available. `clear` and Ctrl-L keep their normal behavior
and do not change the conversation.

The shell function supplies explicit continuation metadata. Ordinary binary
invocations inherit lineage through `ANSI_SESSION` and create child jobs.
`env -u ANSI_SESSION ansi 'A separate request'` removes that parent and starts
an independent one-shot request. Only one foreground client may submit to a
bound session at once. Background children have independent sessions.

The integration keeps human command text, cwd, and start time in memory during
execution, then records them with the end time and submitted-line status in one
capture call when the shell returns to its prompt.

The integration does **not** capture terminal output. Shell hooks see the
command line and its exit status; the bytes a command prints go directly to the
terminal, and only the terminal emulator or a PTY placed in front of the shell
can read them. ANSI does not put itself in that path. Pipe or redirect evidence
into the next request explicitly:

```zsh
cargo test 2>&1 | ansi 'Why do these tests fail?'
```

Human observations precede the instruction as tagged user data. Agent command
outputs stay attached to their actual Bash calls.
Commands actually executed by the agent, including failed commands and
multiline scripts and descendant jobs, are inserted into native zsh history at
the next free prompt after an ANSI turn or child completion. Ordinary commands
and inspection calls do not poll agent history; output pipelines and unsuccessful
turns still trigger import. A completion sets a notice checked by the existing
prompt hook; it does not interrupt an editor or launch a process on idle prompts.
Up-arrow and Ctrl-R recall them; the journal retains attribution and cwd:

```zsh
ansi history --json
ansi history --after 120
ansi history --object b3:... # use an object_id or output_object_id from history
ansi sessions show "$ANSI_SESSION" --last --output
ansi events --session "$ANSI_SESSION"
ansi events --type runtime.attempt.completed --session "$ANSI_SESSION"
```

Human and agent commands become immutable CAS records as they are captured,
before a subsequent prompt selects them as context. Human commands have one
completed record containing both timestamps; agent start and completion have
separate records linked by execution ID. Repeated identical commands remain
distinct executions. Journal events reference those records, and `ansi history --json`
includes their `object_id` values. `ansi history --object ADDRESS` returns the
original record as JSON without running a model or requiring a current session.
Agent records also reference captured output, bounded to 12,000 characters per
stream with explicit truncation flags. Human terminal output is still supplied
through explicit input.

This development storage format does not migrate earlier inline command
records. Start a new interactive shell after upgrading from an earlier build;
its fresh binding uses the new format.

Native history persistence and pruning remain controlled by zsh settings. ANSI
leaves widgets and keybindings untouched and adds its capture hooks alongside
existing hooks. ANSI does not
replay execution hooks or write to Atuin's database. Other history products
retain their own policies.

Shell-bound model turns have one action tool: Bash. File operations are real
commands, and installed services are reached with `call /tools/...`. When the selected
model profile uses `api = "codex-responses"`, the agent's shell also has `web
search 'query'`, `web open URL`, and `web find URL PATTERN`; search runs
through the Responses endpoint, so chat-completions profiles have no `web`
program. Like plugin commands, `web` is an executable shim that forwards
arguments through the shell's lease; provider credentials stay in the broker.
When `ansi 'prompt'` runs at an interactive prompt, the turn's commands are
staged in that same zsh: each one is typed into your line editor and waits
there. Enter on the unchanged command runs it and continues the turn. You can
edit or clear the line freely, including with Ctrl-C; Up recalls the original
staged command from history. A dim `ansi · waiting` appears when the line is
empty and a command is pending. Ordinary commands run locally while the agent
waits. Submitting a different command with an output redirection to `~result`
or `tee ~result` interrupts the turn and runs it as a human command. Its output
is not returned as the model's tool result. The next prompt briefly shows
`ansi · interrupted` before returning to its current status. `ansi cancel` explicitly stops the
turn. Because the command runs as your own line, `cd`, exports, functions,
and history behave as if you had typed it.
The model reads only what a command writes to `~result`, a fresh file per
command, plus the exit status and cwd: `cargo test |& tee ~result` says the
model will read both streams while you watch them, `git log > ~result` reads
quiet stdout alone, and a bare command hands back only its exit status. The
model is told never to send stderr into the file silently, so errors always
reach your terminal. Nothing is copied off it. `ansi --yolo 'prompt'` runs each staged command as soon as it
appears, and `ANSI_YOLO=1` makes that the default for a shell. The prompt comes
back at once; the answer prints when the model finishes, and `ansi cancel`
stops the turn. A small bridge process per shell relays commands and results.
Completed intermediate responses print above the prompt with a muted `ansi`
label before the next action. Final answers render as Markdown through `glow`
when it is installed, with no pager; otherwise they print as plain text.
When stdout is not a terminal, such as `git diff | ansi 'Review' > review.md`,
the turn blocks instead and each command runs in a fresh Bash with null stdin and
its own private controlling terminal, where exports, aliases, and cwd changes do
not persist between calls or change the human shell. Native jobs belong to their
launching Bash; delegated agent jobs also have durable IDs for use across calls.
Existing plugin capability grants still apply. Inside Bash,
`ansi` resolves to the running binary and `ANSI_SESSION_STORE` selects the
current journal for inspection; an explicit `--session-store` takes precedence.

Input and the buffered final artifact each have a 1 MiB limit; exceeding a
limit is an error. Recent human observations have a 32 KiB context limit, with
omissions reported and older records retained for inspection. Bash retains up
to 12,000 characters per output stream. Human capture has no retry buffer: a
failed write warns and drops that record. A shell that exits before returning
to its prompt does not persist its last command. Commands inside one submitted
compound line are not captured individually before an ANSI call in that line.
Capture IPC operations have a 250 ms deadline so a stalled served runtime
cannot indefinitely hold up an ordinary shell command.

The final model response is the answer or artifact, with no required JSON
wrapper. Redirected stdout preserves its exact text, including JSON, whitespace,
and an intentionally empty answer. Intermediate model messages never enter the
artifact. Runtime records retain the final answer and execution state for
inspection and replay.

Shell turns use a compact activity display, with completed commands
stacked above the current thinking or running line. Tools and activity stay on
stderr, leaving redirected stdout for the final answer.
In terminals, failures stay in that stack as `✗ failed · $ command`.
When the turn ends, its visible completed rows and collapsed-history count stay
above the final answer; the active thinking or running row disappears. Attached
jobs use the same presentation. The stack remains bounded to five rows while
working, and detailed turn inspection retains the full captured output.

A nonempty `NO_COLOR` disables colors while keeping compact redraw and text
attributes. `TERM=dumb` uses plain output and simple line input in the REPL.
Redraw follows the size of the output terminal, including terminal stderr when
stdout is redirected. After a resize or resume, rendering starts below the
current cursor to protect shell output. An older activity frame may remain in
scrollback because its position is no longer safe to erase.

A normally completed turn returns 0. Runtime failure, incomplete model transport,
an exhausted step budget, or oversized output returns 1; Ctrl-C returns 130.
Zero means the turn completed, not that a requested repair was independently
verified. An explanation that a task could not be completed is still an answer.
The exit status of the last Bash command does not determine the client's status.
Objective-level outcomes and artifact/verification declarations are deferred.

Client usage errors return 2, missing input in a strict filter returns 3,
handled TERM returns 143, and a broken output pipe returns 141. Runtime and
stream failures remain nonzero even if the model produced an answer.

### Agent jobs

The integrated foreground client and background jobs automatically start or
attach to a detached host. You do not need to run `ansi serve` first. Automatic
hosting processes explicit sessions only; `ansi serve` enables scheduled agents.

```zsh
ansi 'Fix the failing parser tests' &
jobs
fg %1                       # attach the native job, including a pending question
ansi jobs                   # durable jobs across terminals
ansi show job-ID            # status, question, branch, changes, and trace reference
ansi attach job-ID          # replay and follow the existing turn
ansi wait job-ID > answer   # wait for the latest submitted turn's exact artifact
ansi send job-ID 'Also add a regression test'
ansi cancel job-ID          # cancel this job and its descendants
```

Job commands accept the full `job-…` ID printed by `ansi jobs` or a unique prefix.
Ambiguous prefixes require more characters. Zsh Tab completion shows each job's
status and objective and inserts its full ID. The installed shell integration
registers completion with your existing `compinit` setup, in either startup
order. Completion reads the selected local store without starting a host or
submitting work; unavailable or locked stores produce no candidates. An explicit
`--session-store` takes precedence over the shell's bound store.

`%1`, `jobs`, `fg`, `bg`, and
`wait` belong to the shell and keep their ordinary meanings. Without a
controlling tty, ANSI cannot detect a human script's `&`; an invocation with
inherited lineage still delegates. New interactive zsh shells bind fresh, while
ordinary ANSI invocations inherit their parent from the environment.

All delegated jobs, including synchronous model children, run in their own Git
branch and worktree under the repository's sibling `.ansi-jobs` directory. The
input snapshot includes dirty tracked and non-ignored untracked files, preserves
the parent's index and HEAD, and maps a subdirectory invocation into the child.
Ignored files are not copied. Unborn repositories, unfinished Git operations,
sparse checkouts, and submodules are rejected. Outside Git, foreground human
requests work but delegation is rejected. Worktrees isolate ordinary edits;
they are not a filesystem sandbox or an enforced read-only grant.

`ansi show` reports changes relative to the input snapshot. Attaching never
relocates or merges the job. Completed and failed worktrees remain available;
inspect and apply their changes explicitly. Partial setup failures remain in
`ansi jobs` with their destination, and the same admission key cannot replay
setup. Untracked output paths are reported separately from tracked diff stats.

A child receives the objective, explicit stdin, a bounded brief from completed
parent turns and recent human command observations, plus references to older
history. It does not inherit in-flight fragments or subsequent parent messages.
Each finished child turn returns one compact result to the parent's next prompt;
its full transcript stays in the child. `ansi sessions show job-ID --json` and
`ansi history --session job-ID --json` work from another worktree.

The model uses the same commands through its sole Bash action tool:

```sh
git diff | ansi 'Review this diff' > review.md
ansi 'Check the tests' > tests.txt &
ansi 'Check the docs' > docs.txt &
wait
```

A synchronous child returns its final answer and runtime status. Native `wait`
works within the Bash call that launched those processes; later calls use
`ansi jobs` and `ansi wait job-ID`. Bare sentences are not recognized. Children
inherit their parent's pinned agent, instructions, and step budget; model
invocations cannot override these with CLI options. For asynchronous output,
use explicit files or inspect the durable child result; the original Bash
capture ends when its source completes.

YOLO skips command approval, but a missing decision can still block work. The
model runs `ansi ask 'Which target should I use?'`; the client reads `/dev/tty`
without consuming piped evidence. A background read really stops on SIGTTIN;
`fg` resumes the same question. Only one live client owns its input. A model
supervisor receives a needs-input result and can run `ansi answer job-ID '…'`
followed by `ansi wait job-ID`, or ask its own question. Ordinary `read -p`
does not route to the human. Piped/file stdin combined with redirected stdout
is a strict filter: needing a decision ends that turn with status 3 and no artifact.

Ctrl-Z, terminal loss, SIGKILL, and unexpected disconnect detach the client;
daemon work continues. `ansi attach` replays recorded progress from another
terminal. Ctrl-C, SIGTERM, and explicit cancellation cancel the addressed run's
descendants. Waiting on input or children suspends the ordinary tool timeout
and yields both execution capacity and authored locks; resumption reacquires
them. An explicit Bash timeout still expires: it stops the waiting shell and
detaches admitted jobs, which remain inspectable and explicitly cancellable.

After daemon loss, ANSI interrupts every job the lost runtime had claimed rather
than replaying commands whose effects are unknown, and cancels the queued
children of an interrupted or cancelled parent, since nothing will join them.
Inspect before sending an explicit follow-up. Other queued jobs can start after
recovery; recorded subtree cancellation is completed first.
Stopping the runtime drains active work, but does not discard unrelated queued
requests. No disconnect implicitly merges or deletes a worktree.

The default tree limits are depth 4, 16 outstanding turns, and 2 executing
workers. An authored root agent can set `jobs` in its frontmatter:

```yaml
jobs:
  max_depth: 4
  max_outstanding: 16
  max_executing: 2
```

The first use pins these positive limits for the root session; descendants
share them. There is no shared token budget. Spawn-environment controls,
redaction before persistence, forgetting, and persistent executor shells are
not implemented. Approval applies to staged commands at an interactive prompt;
turns whose stdout is not a terminal still run their commands without asking.

### Connect a model

Model profiles live in `ansi.toml` in the workspace, then in
`~/.ansi/models.toml`. The default profile serves plain `ansi`; an agent may
name another one. `--model PROFILE` overrides either selection for the
invocation (and subsequent turns in the same REPL process):

```sh
ansi 'Explain this project' --model qwen
ansi --agent map --model qwen 'Map the dependencies'
```

The argument is a profile name, not a provider model ID. Project profiles
take precedence over user profiles with the same name. The override is
archived with the invocation's agent definition; it does not edit agent
files or change the configured default. Model-delegated children inherit
their parent's selection and cannot override it.

```toml
[[models]]
name = "default"
model = "gpt-5.6-sol"
url = "http://127.0.0.1:8080/v1/chat/completions"
default = true

[[models]]
name = "codex"
model = "gpt-5.1-codex"
api = "codex-responses"
```

`api` is `chat-completions` (the default) or `codex-responses`. A Codex profile
reuses the Codex CLI login in `~/.codex/auth.json` and refreshes it when it
expires; run `codex login` once.

Provider responses must finish normally. Truncated, token-limited, filtered,
or cancelled responses fail the turn even when partial answer text arrived.
Codex responses with separate commentary and final-answer phases use only
the final-answer phase as the completed answer.

### Agents

Every turn has one action tool, Bash: the model reads, searches, edits, and runs
by writing shell commands. It runs `/bin/bash --noprofile --norc -c`, without
your dotfiles, in the turn's directory, with bounded capture and a timeout. Web
access uses shell commands; installed services use `call /tools/...`, rather than
extra model tools. A workspace may declare its own agents as Markdown files with YAML
frontmatter under `agents/`:

```markdown
---
name: Map
description: Keeps the repository map current.
schedules:
  - cron: "30 21 * * 0"
---
Refresh MAP.md so it describes every top-level directory.
```

Frontmatter accepts `name`, `description`, `enabled`, `session`, `model`,
`executor`, `accepts`, `publishes`, `returns`, `skills`, `schedules`, `retry`,
`base_dir`, `locks`, `plugins`, `jobs`, and `max_model_calls`. Any other key
is an error when the workspace loads. There is no `tools` key: every agent has
the same Bash tool, and service access follows the agent's grants.

`ansi --agent map` opens a session as that agent, with its instructions.
`--instructions FILE` replaces the built-in agent's instructions for one
run. Skills are `skills/<name>/SKILL.md` files in the
workspace or under `~/.ansi/skills`; `/skills` lists them, with a note for any
that do not parse or are shadowed. Every agent is told where its skills are
and reads the ones it needs: the built-in agent sees all of them, and a
declared agent sees the ones its `skills:` list names, or all of them when
the list is absent. A name that matches no skill is an error when the
workspace loads.

### Plugins

A plugin packages an MCP server, authentication, tool permissions, and help.
Install one and connect an account once:

```bash
ansi plugins install gmail
```

Both the VM REPL and a host shell connected to an ANSI session use the same
interface:

```bash
call --list
call /tools/gmail/search_threads --schema
call /tools/gmail/search_threads '{"query":"is:unread","view":"THREAD_VIEW_MINIMAL"}'
call -o search.json /tools/gmail/search_threads <request.json
```

In the VM, `call` operates on mounted files. In the host shell, it accesses the
same 9P service objects through a session lease; macOS needs no filesystem mount.
Both paths preserve complete MCP results, invocation IDs, and journaled recovery.
Host-side `call` needs Bash and jq. Results can be filtered locally or saved without
entering the model's context. `-o` saves atomically; add `--force` to replace an
existing file. `--no-wait` returns an invocation path for `call status`, `call wait`,
or `call cancel`. Interrupting a wait does not cancel remote work.

The built-in agent may use installed plugins. Declared agents select their grants:

```yaml
plugins:
  gmail: [read, write]
  linear: [read]
```

Only tools covered by allowed policies are exposed. Read the service's help and
schema for fixed fields and limits; `call` does not insert defaults. Tools requiring
human approval are not exposed through this interface. Changing grants revokes new
admissions through existing handles. Credentials stay on the host, and MCP
connections are shared across calls.

`ansi plugins list`, `show`, `accounts`, `connect`, `disconnect`, and `remove`
manage packages and connected accounts. Version-three manifests declare `tools`
with permissions and optional input JSON Schemas. Existing version-two manifests
are converted to tool policies when loaded; their program names and CLI renderers
are retired. Legacy HTTP-only commands are not mounted as MCP tools.

The bundled packages are `gmail`, `drive`, `linear`, and `granola`. Gmail and Drive
share a Google credential; Linear and Granola register with their own servers.
Connecting Gmail or Drive requires `ANSI_GOOGLE_CLIENT_ID` and
`ANSI_GOOGLE_CLIENT_SECRET`, or `~/.ansi/oauth/google.json` containing `client_id`
and `client_secret`, until a maintained registration ships.

### One-shot tasks and pipelines

A prompt argument runs one turn and prints the answer:

```bash
ansi 'Explain this repository'
git diff | ansi 'Review this' > review.md
cat prompt.txt | ansi -     # `-` reads the instruction from stdin
ansi --jsonl 'Run the tests' # newline-delimited runtime events
ansi --max-steps 3 'Try once or twice'
```

For one-shot requests, stdout contains the answer and stderr carries the trace.
With an explicit prompt, redirected stdin is separate evidence; with `-` or no
prompt, redirected stdin supplies the instruction. Outside a bound shell,
`--ephemeral` keeps the run's sessions in a temporary database.

### Sessions

Every workspace shares one runtime database, `~/.ansi/ansi.sqlite`
(`--session-store PATH` overrides it). A session belongs to one agent and one
workspace. Its turns are queue items on the runtime's journal; its model
calls, tool calls, and the exact prompt each call used are recorded as the
turn runs, so a session interrupted mid tool call is resumed with that call
marked as interrupted rather than re-run.

### Inspect and serve

```bash
ansi sessions list                       # sessions of this workspace, most recent first
ansi sessions show SESSION --last        # replay the last turn
ansi sessions show SESSION --turn 2 --request
ansi agents                              # agents declared in agents/
ansi events --session SESSION --limit 20 # journal events, one JSON object per line
ansi queue                               # queue items and their status
ansi serve                               # run the workspace's agents: schedules fire, events route
ansi status                              # is a runtime serving this database?
ansi stop
```

`ansi serve` owns the runtime for the shared database in the foreground and
runs the workspace's declared agents on their schedules. Stop it with Ctrl-C or
`ansi stop` from another terminal.

A server keeps a separate lane for interactive turns, served before scheduled
work, so a person's turn never waits behind a batch. A foreground runtime
claims interactive turns only and never fires schedules.

Integrated shell turns automatically start or attach to a detached runtime.
That automatic host handles explicit sessions without firing project schedules;
opening a shell alone does not start it. Concurrent clients share the runtime
lease, and each turn pins its own archived project revision. `ansi status` and
`ansi stop` inspect and stop the automatic host too.
Running `ansi serve` while that host is running explicitly activates its
workspace's schedules without interrupting existing session work.

While a server is running, plain `ansi` attaches to it: turns are submitted to
the server over its Unix socket and followed through its event notifications,
while history and inspection read the shared database directly. `--local`
insists on running the runtime in this process, which is refused
while a server holds the database; `--attach SOCKET` names a server explicitly.

## How it works

The runtime is the one zeta built: a journal-v0 store in SQLite with queues,
attempts, and claims (`crates/dispatch`), a provider-neutral agent runner
(`crates/agent`), agent manifests (`crates/manifest`), and an ipc-v0 transport
(`crates/ipc`), all over content-addressed substrate identities
(`crates/substrate`). ansi adds the interactive host, which talks to that runtime over its
ipc-v0 socket whether the runtime is a detached server, a remote one reached
through SSH, or one the client started inside its own process for a `--local`
or `--ephemeral` run. Only the runtime process opens the store. The shell
boundary (`crates/executor`) is where the one action, a bash command, runs
with bounded capture, so a sandbox is a wrapper command rather than a change
to the agent.

The specifications and their conformance vectors are under `spec/`.

## Development

```bash
cargo fmt --all -- --check
cargo test --workspace --all-targets --locked
cargo test --workspace --doc --locked
cargo clippy --workspace --all-targets --locked -- -D warnings
RUSTDOCFLAGS="-D warnings" cargo doc --workspace --no-deps --locked
```

CI runs every command above on Linux and macOS, plus a build on the minimum
supported Rust version.

## License

Apache-2.0

## Linux VM execution (Apple Silicon)

```sh
cd /path/to/project
ansi --vm 'Read /help, then inspect this project'
```

ANSI prepares and caches the VM on first use; subsequent runs reuse the image.
Homebrew is required for vfkit. Source builds also prepare the Linux executor
automatically. One VM serves all agent sessions within the runtime, with the
selected project at `/workspace` and ANSI's 9P environment at `/help`, `/self`,
`/skills`, and `/tools`. VM conversations use `~/.ansi/vm.sqlite`; add
`--continue` to resume a previous conversation. On a terminal, the REPL stays
open for follow-ups; Ctrl-D or `/quit` exits. Bash state lasts until the runtime exits.
See [the backend notes](src/host/shell_backend/README.md) for scope and overrides.

Persistent REPLs are clients of a background runtime. Closing a frontend leaves
its session and VM Bash alive. Explicit `--local` and `--ephemeral` runs keep their
process lifetime. Stop the VM runtime with:

```bash
ansi --session-store ~/.ansi/vm.sqlite stop
```

Attach another conversational frontend or take control of an existing VM Bash:

```bash
ansi repl --session SESSION_ID
ansi shell --session SESSION_ID
```

An attached REPL reads nothing from disk: the session's turns, history, pinned
project, and skills all arrive through the runtime's socket. `--attach SOCKET`
names that socket directly, which is enough to drive a runtime on another
machine through an SSH-forwarded Unix socket:

```bash
ssh -N -L /tmp/ansi.sock:/home/me/.ansi/runtime/ansi.sock build-box &
ansi repl --session SESSION_ID --attach /tmp/ansi.sock
```

The remote socket path is the `Socket:` line of `ansi status` on that machine.
Turns still run where the runtime runs; `ansi shell` and the staged zsh
integration remain local to the runtime's host.

Both commands accept an unambiguous session ID prefix. They locate sessions in
the default host and VM journals; use `--session-store PATH` before the command
for a custom journal. REPL attachment loads the session's retained project,
agent and execution context, even from a different current directory. Multiple
REPLs can submit queued messages and observe activity. Inputs record their
frontend ID in the journal. Attaching does not move execution to another environment.

A VM session must have executed Bash at least once before terminal attachment.
Shell control transfers after the current command finishes. The process,
unexported variables, functions, and working directory are preserved. Agent
commands wait while you control the shell; other sessions can continue.

**Ctrl-]** explicitly returns execution to the agent at the next command boundary.
It does not interrupt a running command. **Ctrl-C** is the separate interruption
action. A lost terminal connection leaves execution unowned: reconnect with
`ansi shell --session SESSION_ID`, inspect the shell, then use Ctrl-] to return
control. Lease generations reject stale input and queued execution after handoff.
Typing `exit` ends Bash and loses its process state.

Terminal attachment is separate from staged mode. Existing host zsh proposals,
edits, and `> ~result` rules remain unchanged; VM staged integration is a separate
increment. Raw human terminal input is not inserted into the model conversation.

See [the frontend and ownership design](src/host/shell_backend/FRONTENDS.md).
