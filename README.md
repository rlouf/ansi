# ansi

**An agent is a job.**

ansi lets you work with an agent in your terminal, steer it turn by turn, and
return to the same session later. Every turn, model call, and tool call is
recorded in a durable journal, so you can inspect exactly what happened, fork a
conversation at any turn, and run the same agents on a schedule when nobody is
watching.

## See it work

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
through the same native history as your commands. The existing standalone
REPL is also available with `env -u ANSI_SESSION ansi`.

Outside the integration, `ansi --continue` resumes the most recently active
session in the current workspace; `ansi --resume SESSION` picks one by name or
id, and `ansi --choose`
offers a numbered list. `ansi --name NAME`
names a new session, `/name NAME` names the current one, and `ansi sessions
rename SESSION NAME` names any session. Inside the REPL, `/history`,
`/show N`, `/output N`, and `/request N` replay any turn from the journal.

## Get started

### Install

```bash
./install.sh
```

The source installer requires Cargo, Rust 1.91 or newer, and zsh as the target
shell (`$SHELL`). It builds this checkout with the lockfile, installs without
sudo, and adds an idempotent PATH/integration block to `${ZDOTDIR:-$HOME}/.zshrc`.
It respects `CARGO_INSTALL_ROOT`, then `CARGO_HOME`, then `~/.cargo` for the
installation root. Existing startup content is preserved, including a symlinked
`.zshrc`. A failed build or initializer check leaves startup configuration alone.
After installation, an existing runtime is restarted with the new executable,
preserving its workspace and database. A stopped runtime stays stopped.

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
there is no second prompt or REPL banner. The current directory is sent on every
request while the project root stays fixed. Thinking, tool activity, and status
go to stderr; intermediate model messages are omitted from both streams.
When both streams are terminals, the final
answer is displayed on stderr with the same indentation as tool results.
Otherwise stdout contains only the exact final answer or artifact. Execution
is YOLO. Ctrl-C cancels input collection or the active turn and returns to zsh.

Each turn records its own client mode and execution directory. A session can be
resumed from the standalone REPL with its ordinary tools and agent directory,
then continued from zsh with Bash-only actions and the shell's current directory.
Conversation history stays shared; execution and replay use each turn's context.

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
commands, installed service plugins remain leased CLIs, and enabled web access
uses `web search 'query'`, `web open URL`, or `web find URL PATTERN` inside the
agent's shell. Like plugin commands, `web` is an executable shim that forwards
arguments through the shell's lease; provider credentials stay in the broker.
Each CLI shell turn runs a fresh Bash with null stdin and its own private
controlling terminal. Exports, aliases, and cwd changes do not persist between
calls or change the human shell. Native jobs belong to their launching Bash;
delegated agent jobs also have durable IDs for use across calls.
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

Shell prompts use the REPL's compact activity display, with completed commands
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

After daemon loss, ANSI interrupts started jobs rather than replaying commands
whose effects are unknown. Inspect before sending an explicit follow-up. Queued
jobs can start after recovery; recorded subtree cancellation is completed first.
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
share them. There is no shared token budget.

V2 adds bare prompts, rewriting, and cyan tint; v1 does not customize ZLE. V3
owns spawn-environment controls, redaction before persistence, and forgetting.
Persistent executor shells and non-YOLO prompt staging remain later work.

### Connect a model

Model profiles live in `ansi.toml` in the workspace, then in
`~/.ansi/models.toml`. The default profile serves plain `ansi`; an agent may
name another one.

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
tool_profile = "codex"
```

`api` is `chat-completions` (the default) or `codex-responses`. A Codex profile
reuses the Codex CLI login in `~/.codex/auth.json` and refreshes it when it
expires; run `codex login` once.

Provider responses must finish normally. Truncated, token-limited, filtered,
or cancelled responses fail the turn even when partial answer text arrived.
Codex responses with separate commentary and final-answer phases use only
the final-answer phase as the completed answer.

### Agents

Outside the shell integration, plain `ansi` starts the existing REPL with every workspace tool:
`read`, `write`, `ls`, `edit`, `patch`, `grep`, `ast_grep`, `bash`, and
`web_search` on a Codex model. A workspace may declare its own agents as
Markdown files with YAML frontmatter under `agents/`:

```markdown
---
name: Map
description: Keeps the repository map current.
tools: [read, ls, grep, edit, write]
schedules:
  - cron: "30 21 * * 0"
---
Refresh MAP.md so it describes every top-level directory.
```

`ansi --agent map` opens a session as that agent, with its instructions and
its tool selection. `--instructions FILE` replaces the built-in agent's
instructions for one run. Skills are `skills/<name>/SKILL.md` files in the
workspace or under `~/.ansi/skills`; `/skills` lists them, with a note for any
that do not parse or are shadowed. Every agent is told where its skills are
and reads the ones it needs: the built-in agent sees all of them, and a
declared agent sees the ones its `skills:` list names, or all of them when
the list is absent. A name that matches no skill is an error when the
workspace loads.

### Plugins

A plugin makes an external service available to the model as a program in
its shell, backed by the service's MCP server. Install one and connect an
account in the browser once:

```console
$ ansi plugins install gmail
installed gmail in ~/.ansi/plugins/gmail
gmail needs access to your Google account.
Opening your browser to authorize…
✓ Connected remi@example.com
  Access: read
```

Inside a session the agent runs `gmail search 'from:ilvens newer_than:30d'`,
`gmail thread get THREAD_ID`, or `gmail attachment download MESSAGE_ID
ATTACHMENT_ID --output proposal.pdf` in its shell, and reads the plugin's
skill for the rest. The program is not on your login shell's PATH; from the
REPL, `!!gmail search 'is:unread'` runs it and shows the model the result,
and `gmail --help` describes every command. The token stays in
`~/.ansi/credentials`, attached by ansi after the command passes policy;
the shell never sees it. `ansi plugins list`, `show`, `accounts`,
`connect`, `disconnect`, and `remove` manage what is installed.

One plugin service per `ansi` process serves every shell in it. It keeps
the connection to each server open across turns and caches the server's
tool catalogue for a day, so a command pays a handshake once. Credentials
belong to the provider, not the plugin: Gmail and Drive share one Google
connection, and connecting the second asks Google again for both sets of
scopes. Plugins on servers of their own, like Linear and Granola, are
connected one by one.

The built-in agent may use every installed plugin. A declared agent names
what it may use in its frontmatter, `read` by default:

```yaml
plugins:
  gmail: [read, write]
  linear: [read]
```

Commands that act toward other people, such as sending, are never run for
the model; they return `approval_required` and the person runs the command
from the REPL. Four read-only plugins ship with ansi: `gmail`, `drive`,
`linear`, and `granola`. Linear and Granola connect with a browser sign-in
and nothing else, because their servers register clients dynamically.
Connecting Gmail or Drive needs a Google OAuth client: set `ANSI_GOOGLE_CLIENT_ID` and
`ANSI_GOOGLE_CLIENT_SECRET`, or write `~/.ansi/oauth/google.json` with
`client_id` and `client_secret`, until a maintained registration ships.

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

### Work in the REPL

```text
!command    run through $SHELL with inherited terminal I/O
!!command   run captured; the output enters the model's context
!           open an interactive $SHELL subprocess
```

`/help` lists the commands. `/history` lists the numbered turns and `/show N`
replays one, `/output N` displays complete captured command output, `/context`
prints the next prompt, `/request N` shows the exact request a turn sent and
`/request diff A B` compares two, `/diff` shows the worktree without consuming
a turn, and `/skills` lists the discovered skills. `/sessions`, `/switch`,
`/name`, and `/fork N` manage sessions: a fork is a new session that inherits
the parent's turns up to `N`. Ctrl-C cancels the turn; Ctrl-D or `/quit` exits.

Input history persists under `$XDG_STATE_HOME/ansi/history`. `/history`,
`/context`, and `/request` use `$PAGER` when configured, and `/diff` delegates
to Git. Generate completion scripts with `ansi completions bash` or
`ansi completions zsh`.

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
work, so a person's turn never waits behind a batch. A REPL running its own
runtime claims interactive turns only and never fires schedules.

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
insists on running the runtime in the REPL's own process, which is refused
while a server holds the database; `--attach SOCKET` names a server explicitly.

## How it works

The runtime is the one zeta built: a journal-v0 store in SQLite with queues,
attempts, and claims (`crates/dispatch`), a provider-neutral agent runner
(`crates/agent`), agent manifests (`crates/manifest`), and an ipc-v0 transport
(`crates/ipc`), all over content-addressed substrate identities
(`crates/substrate`). ansi adds the REPL, the interactive host that runs a
session on that runtime in the same process, and the `Executor` boundary
(`crates/executor`) where a tool call's effects happen, so a sandbox can
replace the local filesystem without touching the agent.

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
