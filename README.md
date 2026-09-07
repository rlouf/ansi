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
go to stderr; intermediate model messages are transient in a terminal and
omitted when stderr is redirected. When both streams are terminals, the final
answer is displayed on stderr with the same indentation as tool results.
Otherwise stdout contains only the exact final answer or artifact. Execution
is YOLO. Ctrl-C cancels input collection or the active turn and returns to zsh.

The session remembers the conversation; each request is a distinct foreground
job, represented by the runtime's existing turn and run IDs. Finishing a job
leaves the session available for the next request.

New interactive shells bind fresh, even with an inherited `ANSI_SESSION`.
Re-sourcing is idempotent. To select an existing conversation explicitly, use
its full session ID:

```zsh
source <(ansi init zsh --session session-ID)
```

`clear` and Ctrl-L clear the terminal and start a fresh conversation in the
current directory. Earlier sessions and native shell history remain available.
Ctrl-L preserves the text you are editing and delegates to the existing
`clear-screen` widget. Use `command clear` to clear the screen alone.

The shell function supplies explicit continuation metadata. Ordinary binary
invocations inherit lineage through `ANSI_SESSION`; delegation is rejected in
v0. `env -u ANSI_SESSION ansi 'A separate request'` removes that parent and
starts an independent one-shot request. Agent-originated recursion and terminal
background submissions are rejected before work is queued. Only one foreground
client may hold a bound session at once. Shell jobs unrelated to ANSI keep their
normal behavior.

The integration records human command text, cwd, timing, and submitted-line
status. It does **not** capture terminal output: pipe or redirect evidence into
the next request explicitly. Human observations precede the instruction as
tagged user data. Agent command outputs stay attached to their actual Bash calls.
Commands actually executed by the agent, including failed commands and
multiline scripts, are inserted into native zsh history at the next prompt.
Up-arrow and Ctrl-R recall them; the journal retains attribution and cwd:

```zsh
ansi history --json
ansi history --after 120
ansi sessions show "$ANSI_SESSION" --last --output
ansi events --session "$ANSI_SESSION"
ansi events --type ansi.shell.job.finished --session "$ANSI_SESSION"
```

Native history persistence and pruning remain controlled by zsh settings. ANSI
wraps `clear-screen` to start a fresh conversation and preserves its original
behavior. Other widgets, keybindings, and hooks remain in place. ANSI does not
replay execution hooks or write to Atuin's database. Other history products
retain their own policies.

Shell-bound model turns have one action tool: Bash. File operations are real
commands, installed service plugins remain leased CLIs, and enabled web access
uses `ansi web search 'query'`, `ansi web open URL`, or `ansi web find URL PATTERN`
inside the agent's shell. Each call runs a fresh `/bin/sh -c` with null stdin;
exports, aliases, cwd changes, and jobs do not persist between calls or change
the human shell. Existing plugin capability grants still apply. Inside Bash,
`ansi` resolves to the running binary and `ANSI_SESSION_STORE` selects the
current journal for inspection; an explicit `--session-store` takes precedence.

Input and the buffered final artifact each have a 1 MiB limit; exceeding a
limit is an error. Recent human observations have a 32 KiB context limit, with
omissions reported and older records retained for inspection. Bash retains up
to 12,000 characters per output stream. Capture retries keep at most 32 human
commands in memory and warn if an unavailable journal forces a drop.
Capture IPC operations have a 250 ms deadline so a stalled served runtime
cannot indefinitely hold up an ordinary shell command.

Each job records `completed`, `failed`, `blocked`, or `cancelled`, with a concise
result and references to artifacts and verification. Only `completed` returns
0; `failed` returns 1, `blocked` returns 3, and `cancelled` returns 130. A review
can complete with findings. A requested repair that was not made fails; missing
required input, access, or verification blocks completion. A successful last
command alone does not make a job successful.

The model reports this result in a final completion envelope, which the runtime
validates and journals. Only its exact output field reaches redirected stdout.
Successful calls show the answer and the usual status line; unsuccessful calls
also show the reason on stderr. Completion metadata and verification references
remain available through journal inspection. Missing or invalid metadata, a
missing output field, or incomplete model transport fails explicitly. References
are model-reported evidence, not independent proof of correctness; absent
verification is marked unverified when inspecting the result. An explicitly
empty output field can represent a valid empty artifact.

Client usage errors return 2, handled HUP/TERM return 129/143, and a broken
output pipe returns 141. Runtime and stream failures remain nonzero even if
the model produced an answer.
Uncatchable termination such as SIGKILL cannot perform client cancellation;
daemon job ownership and supervision belong to v1. Without a controlling tty,
the client cannot infer whether a surrounding script used `&`.

V1 adds background jobs, tty stops, `fg`, completion/join, and worktrees. V2 adds
bare prompts, rewriting, and cyan tint; the `clear-screen` wrapper is the sole
v0 ZLE customization. V3 owns
explicit spawn-environment control, redaction before persistence, and
forgetting/retention. These are outside v0.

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

`ARCHITECTURE.md` has the vocabulary, the layers, and the invariants. The
specifications and their conformance vectors are under `spec/`.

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
