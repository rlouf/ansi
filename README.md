# ansi

**An agent is a session.**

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

$ ansi --continue 'Does the fix preserve escaped delimiters?'
Yes. The added regression test exercises them.

$ ansi history
...

$ git diff
```

`ansi '<prompt>'` runs in the session's VM shell and blocks until the turn
finishes. Progress is displayed below your command; redirected stdout contains
the final answer and progress goes to stderr. Your workspace is mounted at
`/workspace`, so edits are visible both locally and inside the VM.

To leave an agent working while you use your terminal:

```sh
session=$(ansi spawn 'Fix the failing parser tests')
ansi attach "$session"          # conversation and progress
ansi attach --shell "$session"  # interactive access to its VM shell
```

`spawn` starts a new session, returns immediately, and prints only its session
ID. `--name NAME` gives it an additional name for later attachment or resumption.
Both modes use the same durable runtime. Detaching leaves the agent running.

`ansi --continue` resumes the most recently active session in the current
workspace; `ansi --resume SESSION` picks one by name or id. `ansi --name NAME` names a new session and `ansi
rename SESSION NAME` names any session. `ansi show SESSION
--turn N` replays a turn from the journal, and `ansi show request --last` shows the exact
request a turn sent.

An agent can inspect and manage its own working context directly through `/context/`:

```sh
cat /context/status
cat /context/pins
/context/compact --components b3:... --components b3:... --summary "Checked test output; parser tests pass."
cat /context/objects/b3:...
/context/pin --object-id b3:... --reason "Keep API contract"
/context/restore --object-id b3:...
```

`current.json` describes the last prepared model call: provider-neutral messages
and tools, addressed prompt components with per-component `estimated_tokens`,
active `compactions`, history selection, and any configured prompt
transformation. The history index refers to the timeline supplied to the
builder; it is not a complete journal index. Provider-reported `tokens.input`
and `context_window` are `null` before response; `tokens.estimated_input` sums
the component estimates and `max_output` is the configured output limit.
Provider adapters may further translate this input into their wire format.

`pins.json` lists both harness-required pins (`created_by: "harness"`:
instructions, tool definitions, the current request, and caller context when
present) and agent-authored pins (`created_by: "agent"`). Pins cite component
object IDs and state their creator, scope, authority, and reason. Reference
material remains reference material even when pinned. Harness pins cannot be
compacted or unpinned, and automatic transforms (`StructuralTrim`, `DropOldest`)
never trim or evict pinned components.

`/context/compact`, `/context/restore`, `/context/pin`, and `/context/unpin`
are directly executable commands (backed by the same underlying operations as
`/context/ctl`). Compactions replace completed, non-pinned components
(including earlier completed steps of the current turn) with a derived
`compacted_context` summary identified by its own `b3:...` `object_id` and
linked to the originals via an `AgentCompaction:v1` substrate derivation,
without ever mutating the underlying journal. Mutations take effect on the next
model call in the same turn, persist across turns and restarts, and are
inherited by forked sessions up to the fork cursor. `/context/objects/<id>` is
a non-listable, session-confined directory for paging in immutable trace objects
on demand without uncompacting. See `/context/help` and
[spec/namespace-v1.md](spec/namespace-v1.md).

`current.json` and `pins.json` report `not_prepared` before the first model
call. Snapshots update before each call (and after accepted `/context/ctl`
mutations) and remain stable for the lifetime of an open file. `/context/` is
session-local and is never exposed under another agent's browsable session
directory.

## Get started

### Install

```sh
curl -fsSL https://raw.githubusercontent.com/rlouf/ansi/main/install.sh | sh
```

The installer downloads the latest release, verifies its SHA-256 checksum,
installs `ansi` to `~/.local/bin` without sudo, and configures `.zshrc`
automatically when `$SHELL` is `zsh`. No Rust installation is needed. Release
binaries support Apple Silicon macOS and Linux on x86-64 with glibc. You need
`curl`, `tar`, and either `sha256sum` or `shasum`.

To choose a release or installation root:

```sh
curl -fsSL https://raw.githubusercontent.com/rlouf/ansi/main/install.sh |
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
lockfile, installs both `ansi` and `ansi-shell`, and respects
`CARGO_INSTALL_ROOT`, then `CARGO_HOME`, then `~/.cargo`.

`install.sh` does not require `zsh`. When `$SHELL` is `zsh`, both modes add an
idempotent PATH/integration block to `${ZDOTDIR:-$HOME}/.zshrc`, preserving
existing startup content including a symlinked `.zshrc`. Pass `--no-shell-init`
to skip editing shell startup files. On bash, fish, and other shells, the
installer completes without modifying rc files and prints PATH and completion
setup instructions (`ansi completions SHELL`). Failed downloads, checksum
verification, or initializer checks leave startup configuration unchanged.
An existing runtime is restarted with the new executable, preserving its
workspace and database. A stopped runtime stays stopped.

### Use the CLI

No shell integration is required. These commands work from any supported shell:

```sh
ansi 'Explain this repository'
git diff | ansi 'Review this change' > review.md
ansi --continue 'Fix the issue you found'
ansi spawn --name tests 'Fix the failing tests'
ansi attach tests
ansi attach --shell tests
```

A prompt runs one turn and returns its exit status. Plain `ansi` in a terminal
starts a new session and attaches to it in the REPL, waiting for input before
starting a model turn.
While a command runs, press Tab to reveal its full text. At the prompt, Tab
completes input.
When the current turn spawns subagents, the live display shows their count and
how many are running, queued, completed, failed, or cancelled.
Use `--continue` or `--resume SESSION` for a follow-up; ordinary invocations
start a fresh conversation. `spawn` always starts a new background session in
the selected workspace.

Agent commands execute automatically in the VM. There is no host command staging,
YOLO flag, command injection, or agent history import into your login shell.
Send local output as evidence explicitly through stdin. The runtime retains
agent commands and results for inspection.

Services are reached directly from the agent's shell as executable commands under
`/tools/...`. Profiles using `api = "codex-responses"` expose `/tools/web/search`;
search runs through the Responses endpoint. Provider credentials stay on the host.

On first use, ANSI prepares the VM before reading stdin, so piped evidence
survives setup. The bundled VM supports Apple Silicon macOS and Linux with KVM. Other
platforms can use `--ephemeral` for a temporary development run. This option
does not automatically prepare a VM; a configured VM backend is still used.

When `$SHELL` is `zsh`, the installer configures PATH and Zsh completions using
`ansi completions zsh`. Restart shells that loaded an older integration after
upgrading. For bash, fish, or other shells, use `ansi completions SHELL`.

One-shot invocations print the final answer without a numbered prompt or turn
summary. Commands and tool results keep the REPL's compact activity display;
the final answer appears when the turn ends.
Quiet pipelines keep progress on stderr and the final answer on stdout.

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

### Background sessions

```sh
session=$(ansi spawn --name tests 'Fix the failing tests')
ansi wait "$session"                      # wait for the latest turn
ansi send tests 'Also add a regression test' # queue a follow-up and return
ansi attach tests                         # conversation and progress
ansi cancel tests                         # stop active work
ansi show tests --last                     # inspect the latest turn
```

`send`, `wait`, and `cancel` accept session names, IDs, or unique prefixes.
`wait` follows the latest turn submitted when it starts; it does not wait for
future submissions. `send` prints the session ID after queuing the follow-up.
Cancelling a session stops its active turns; `--cascade` also stops descendants.
A later `send` or `--resume` can continue the conversation. `spawn` uses the selected workspace.

`ansi ls` lists workspace sessions. Use `ansi ls --children SESSION`
to list direct children across workspaces. Delegation creates child sessions
with `session-…` IDs; historical `job-…` IDs remain valid. Each request adds a
turn to its session, and cancelling a turn leaves the session available.

Delegated sessions run in the selected workspace and can be inspected with
`ansi show SESSION`. A successful exit means the turn completed, not that the
requested outcome was independently verified.


### Connect a model

Model profiles live in `ansi.toml` in the workspace, then in
`~/.ansi/models.toml`. The default profile serves plain `ansi`; an agent may
name another one. `--model PROFILE` overrides either selection for the
invocation (and subsequent turns in the same REPL process):

```sh
ansi init                        # guided model setup (~/.ansi/models.toml)
ansi init --project              # create a commit-safe ./ansi.toml for this workspace
ansi models                      # list resolved profiles and credential readiness
ansi models doctor               # verify credentials and probe endpoints live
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
name = "claude"
model = "claude-sonnet-4-6"
api = "anthropic-messages"
api_key_env = "ANTHROPIC_API_KEY"

[[models]]
name = "codex"
model = "gpt-5.1-codex"
api = "codex-responses"
```

`api` is `chat-completions` (the default), `anthropic-messages`, or
`codex-responses`. An `anthropic-messages` profile defaults to
`https://api.anthropic.com/v1/messages` and reads `ANTHROPIC_API_KEY` unless
overridden by `api_key_env` or `api_key`. For authenticated `chat-completions`,
OpenAI-compatible, or Anthropic endpoints, configure `api_key_env` (the
environment variable holding the credential), `api_key`, and optional
`[models.headers]` entries. A Codex profile reuses the Codex CLI login in
`~/.codex/auth.json` and refreshes it when it expires; run `codex login` once.
Unknown keys in `[[models]]` are rejected when profiles load.

Provider responses must finish normally. Truncated, token-limited, filtered,
or cancelled responses fail the turn even when partial answer text arrived.
Codex responses with separate commentary and final-answer phases use only
the final-answer phase as the completed answer.

### Agents

Every turn has one action tool, Bash: the model reads, searches, edits, and runs
by writing shell commands. It runs `/bin/bash --noprofile --norc -c`, without
your dotfiles, in the turn's directory, with bounded capture and a timeout. The
VM has no direct network interface, so web search and external services are
reached as executable commands under `/tools/...` (such as `/tools/web/search`
on Codex Responses profiles and installed plugins), rather than extra model tools. A
workspace may declare its own agents as Markdown files with YAML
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

Frontmatter accepts `name` (defaults to filename slug), `description`,
`enabled`, `session` (defaults to `per-event`), `model`, `executor`,
`subscribes` (exact event types, shell globs, or `{event, where}` payload
filters), `publishes`, `skills`, `schedules`, `retry`, `base_dir`, `locks`,
`plugins`, `jobs`, `max_model_calls`, and `output` (opt-in JSON Schema for
structured final turns, optionally auto-publishing an `event`). `subscribes`,
`publishes`, and `schedules` accept a single string or list
shorthand. Optional payload JSON Schemas live under `events/<event_type>.json`.
Any other key is an error when the workspace loads. There is no `tools` key:
every agent has the same Bash tool, and service access follows the agent's
grants.

`ansi new agent <slug>` scaffolds a validated `agents/<slug>.md` (or directory-backed `agents/<slug>/AGENT.md` with `--dir`, or `~/.ansi/agents/<slug>.md` with `--global`), and `ansi new skill <name>` scaffolds `skills/<name>/SKILL.md` (with optional `--bin` helper); both open `$VISUAL`/`$EDITOR` in interactive terminals (`--no-edit` skips, `--edit` forces) and re-validate on close.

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

In the VM, granted plugin tools are directly executable under `/tools/<plugin>/<tool>`,
with `/tools/help` documenting shared invocation flags and `/tools/<plugin>/help`
describing that plugin's granted tools (plus an optional `HELP.md` beside `plugin.yaml`).
In a host shell attached to an ANSI session, `ansi-invoke` reaches the same 9P objects
through the shell's plugin lease with no mount:

```bash
cat /tools/gmail/help
/tools/gmail/search_threads --help
/tools/gmail/search_threads --query "is:unread" --view THREAD_VIEW_MINIMAL
/tools/gmail/search_threads -o search.json --input - <request.json
# Or from a leased host shell:
ansi-invoke list
ansi-invoke /tools/gmail/search_threads --query "is:unread"
```

Results can be filtered locally or saved without entering the model's context.
[spec/namespace-v1.md](spec/namespace-v1.md) documents the flags, recovery rules,
and exit codes.

The built-in agent may use installed plugins. Declared agents select their grants:

```yaml
plugins:
  gmail: [read, write]
  linear: [read]
```

Only tools covered by allowed policies are exposed. Read the tool's `--help` and
`--describe` for fixed fields and limits; `ansi-invoke` does not insert defaults. Tools requiring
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
ansi ls                                  # sessions of this workspace, most recent first
ansi show --last                         # replay the last turn of the most recent session
ansi show request --last                 # exact model request for the last turn
ansi show request SESSION --turn 2       # exact model request for a specific turn
ansi show output --last                  # captured shell output for the last turn
ansi agents                              # agents declared in agents/
ansi events --session SESSION --limit 20 # journal events (--json for JSONL)
ansi journal export [--output PATH]      # export a lossless, hash-chain-verified journal-v0 archive
ansi journal import [PATH]               # import a journal-v0 archive across database base epochs
ansi queue                               # queue items and their status
ansi serve                               # run the workspace's agents: schedules fire, events route
ansi acp                                 # serve ACP v1 over stdio for Zed, Toad, JetBrains, Neovim
ansi status                              # is a runtime serving this database?
ansi stop
```

### Editor and TUI clients (ACP)

`ansi acp` speaks the [Agent Client Protocol](https://agentclientprotocol.com)
(ACP v1, newline-delimited JSON-RPC 2.0 over stdio), so external editors and
terminal UIs can drive ANSI sessions without maintaining a custom UI. Sessions
created or resumed over ACP use the same durable runtime and VM as the CLI, so
they appear in `ansi ls` and can be inspected or shell-attached with
`ansi attach --shell SESSION`.

In **Zed** (`settings.json`):

```json
{
  "agent_servers": {
    "ansi": {
      "command": "ansi",
      "args": ["acp"]
    }
  }
}
```

With **[Toad](https://github.com/batrachianai/toad)** (standalone terminal ACP UI):

```sh
toad acp "ansi acp"
```

Supported ACP methods include `initialize`, `authenticate`, `session/new`,
`session/load` (with durable history replay), `session/list`, `session/prompt`
(streaming `agent_thought_chunk`, `agent_message_chunk`, `tool_call`, and
`tool_call_update` notifications), and `session/cancel`. Pass `--agent`,
`--model`, `--max-steps`, or `--ephemeral` to configure new ACP sessions.

`ansi journal export [--output PATH]` and `ansi journal import [PATH]` provide
lossless, hash-chain-verified `journal-v0` backup and migration across database
base epochs.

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

While a server is running, plain `ansi` attaches to it: a turn is a line
written to the session's `ctl` in the runtime's 9P namespace and followed by
reading the session's `events` file. `ansi ls`, `ansi show`, `ansi events`, and
`ansi queue` read the shared database read-only.

## The VM

```sh
cd /path/to/project
ansi 'Read /help, then inspect this project'
```

Every agent Bash command runs in a Linux VM: one-shot, interactive, and
ephemeral sessions alike, with no host-shell fallback. ANSI prepares and
caches the VM on first use (newly prepared images include `git`) and reuses the
image after; on macOS it uses `vfkit` (auto-resolved from `PATH` or Homebrew,
overridable with `ANSI_VFKIT`), and on Linux QEMU with KVM (see
[the Linux launcher notes](crates/shell/LINUX.md)). One VM serves every
session in the runtime. By default the VM scopes its host share to the invoking
workspace's parent directory, sharing one VM across sibling projects
without exposing `/` or unrelated home directories
(`ANSI_SHELL_WORKSPACE_ROOT` overrides it). Each session has its own persistent
Bash that starts at `/`, where `/help`, `/self`, `/skills`, `/tools`, and
`/agents` describe the environment, with the invoking workspace mounted
read/write at `/workspace`; edits there change the host project. Shell
variables and directory changes persist within a session, and after shell state
is lost the replacement shell starts at `/` again. Bash state lasts until the
runtime exits; closing a frontend leaves its session and its Bash alive, and
`ansi stop` stops the runtime with its VM. Set `ANSI_VM_CPUS` (default `1`,
`1..=64`) and `ANSI_VM_MEMORY_MIB` (default `1024`, `256..=65536`) to configure
VM resources. Run `ansi restart` after upgrading an older runtime or changing
VM settings. [The backend notes](src/host/shell_backend/README.md) cover scope
and overrides.

### Attaching to a session

```bash
ansi attach SESSION_ID          # conversation and progress
ansi attach --shell SESSION_ID  # take control of its VM Bash
```

An attached REPL reads nothing from disk: the session's turns, history, pinned
project, and skills all arrive through the runtime's socket, discovered from the
session database. VM shell attachment requires access to the runtime host's
local terminal socket.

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
`ansi attach --shell SESSION_ID`, inspect the shell, then use Ctrl-] to return
control. Lease generations reject stale input and queued execution after handoff.
Typing `exit` ends Bash and loses its process state.

Raw human terminal input is not inserted into the model conversation.
Agent execution waits while a person controls that session's shell.

See [the frontend and ownership design](src/host/shell_backend/FRONTENDS.md).

### Execution slots

Human prompts have two reserved execution slots. Delegated agents share eight
separate slots; waiting parents release their slots while their children run.
Scheduled and event-triggered agents retain four background slots.

Set `ANSI_INTERACTIVE_SLOTS` and `ANSI_SUBAGENT_SLOTS` to positive integers before
starting the runtime to override these defaults. Restart an existing runtime to
apply changes, for example:

```sh
ANSI_INTERACTIVE_SLOTS=2 ANSI_SUBAGENT_SLOTS=8 ansi restart
```

Delegation trees also default to `jobs.max_executing: 8`, configurable in an
agent's manifest. Limits recorded in already-admitted jobs remain unchanged.
There are no per-provider concurrency limits.

## How it works

The runtime is a journal-v0 store in SQLite with queues,
attempts, and claims (`crates/dispatch`), a provider-neutral agent runner
(`crates/agent`), agent manifests (`crates/manifest`), and a 9P file server
(`crates/ninep`), all over content-addressed substrate identities
(`crates/substrate`). Every session is a directory: the model inside the VM
and the person at the terminal read and steer it through the same files,
and there is no other protocol. ansi adds the interactive host, which
attaches to that runtime's socket whether the runtime is a detached server
or one the client started inside its own process for an `--ephemeral` run.
Only the runtime process opens the store. The shell
boundary (`crates/executor`) is where the one action, a bash command, runs
with bounded capture, so a sandbox is a wrapper command rather than a change
to the agent.

The specifications and their conformance vectors are under `spec/`.

## Development

```bash
cargo fmt --all -- --check
cargo clippy --workspace --all-targets --all-features -- -D warnings
cargo test --workspace --all-targets
```

On GitHub, pull requests and `main` are tested on Linux, with a build on
the minimum supported Rust version; macOS runs on `main` and on request,
because its minutes cost ten times as much. The dependency audit runs
when the dependency set changes and weekly.

## License

Apache-2.0
