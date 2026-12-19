# CLI Quick Reference

Every command supports `--help` for detailed flags and examples. Most inspection and operational commands also support `--json` for scripting.

Global flags accepted before subcommands:
- `-C, --workspace PATH` — Target another workspace directory without `cd`.
- `--session-store PATH` — Use a specific SQLite runtime database (default: `~/.ansi/ansi.sqlite`, or `ANSI_SESSION_STORE`).

## Sessions & Interactive

| Command | Purpose |
|---|---|
| `ansi` | Start a new interactive session in the REPL |
| `ansi 'PROMPT'` | Run a single turn (answer on stdout, progress on stderr) |
| `... \| ansi 'PROMPT'` | Pass piped stdin as separate evidence alongside the prompt |
| `... \| ansi -` | Read the prompt instruction itself from stdin |
| `ansi --continue ['PROMPT']` | Resume the most recently active session in this workspace |
| `ansi --resume [SESSION] ['PROMPT']` | Resume a session by name/ID, or omit to pick interactively |
| `ansi --name NAME` | Give a new session a memorable name |
| `ansi --agent SLUG` | Run as a declared agent from `agents/` |
| `ansi --model PROFILE` | Override the model with a named profile |
| `ansi --instructions FILE` | Replace the built-in agent's instructions for one run |
| `ansi --raw` | Bypass `~/.ansi/agents/default.md` and use the built-in agent |
| `ansi --max-steps N` | Limit model calls for a turn |
| `ansi --jsonl 'PROMPT'` | Stream structured JSONL runtime events |
| `ansi --ephemeral` | Use a temporary session database discarded on exit |
| `ansi run <claude\|codex\|bash> [-- ARGS]` | Launch Claude Code, Codex, or Bash interactively inside the VM |
| `ansi attach [SESSION]` | Attach to a session's conversation and live progress (omit to pick interactively) |
| `ansi attach --shell [SESSION]` | Take interactive control of a session's VM Bash shell (`Ctrl-]` returns control) |
| `ansi ls [--all] [--children SESSION]` | List sessions (most recent first). A session parked on a wait shows `waiting on` and what it waits for |
| `ansi show [SESSION] [--turn N \| --last]` | Replay a session or a specific turn. A session with pending mail lists it after the replay |
| `ansi show output [SESSION] [--turn N \| --last]` | Show captured shell output for a turn |
| `ansi show request [SESSION] [--turn N \| --last]` | Show the last model request sent in a turn, including the prompt and tools |
| `ansi show prompts [SESSION] [--turn N]` | Inspect the prompt components across model calls in a turn |
| `ansi show diff [SESSION] --steps A B` | Compare prompt component hashes at two model steps in a turn, numbered from 1 |
| `ansi show diff [SESSION] --instructions FILE` | Recompile a recorded prompt with different instructions offline |
| `ansi rename SESSION NAME` | Assign or update a session's name |
| `ansi history [--session SESSION]` | Inspect recorded command history |

## Background & Delegation

| Command | Purpose |
|---|---|
| `ansi spawn [--name NAME] [--agent SLUG] [--model PROFILE] 'PROMPT'` | Start a background session and print its ID |
| `ansi send SESSION 'TEXT'` | Queue a follow-up turn in an existing session |
| `ansi send --steer SESSION 'TEXT'` | Inject guidance into an active turn before its next step |
| `ansi wait SESSION` | Wait for the latest turn to complete and print its answer |
| `ansi cancel SESSION [--cascade]` | Cancel active work (use `--cascade` to include child sessions) |

## Workspace, Models & Plugins

| Command | Purpose |
|---|---|
| `ansi init` | Guided setup for a model provider (`~/.ansi/models.toml`) |
| `ansi init --project` | Create a commit-safe `./ansi.toml` with detected VM presets |
| `ansi doctor` | Run health checks across config, model, VM, agents, plugins, skills, and journal |
| `ansi models` | List resolved model profiles and credential readiness |
| `ansi models doctor [PROFILE]` | Verify credentials and ping configured model endpoints live |
| `ansi new agent <SLUG>` | Scaffold and validate `agents/<slug>.md` (`--dir`, `--global`, `--schedule`, `--on`, `--plugin`) |
| `ansi new skill <NAME>` | Scaffold and validate `skills/<name>/SKILL.md` (`--bin`, `--global`) |
| `ansi agents` | List declared workspace agents |
| `ansi agents graph [--dot]` | Render the agent ↔ event choreography graph |
| `ansi plugins add <URL \| NAME -- CMD>` | Add an HTTP or stdio MCP server interactively (zero YAML) |
| `ansi plugins install <PATH> [--no-connect]` | Install a local YAML manifest or a directory containing `plugin.yaml` |
| `ansi plugins list` | List installed plugins and auth readiness |
| `ansi plugins show PLUGIN [--all]` | Inspect a plugin's tools, permissions, and accounts |
| `ansi plugins configure PLUGIN` | Enable/disable tools or adjust `read`/`write` permissions |
| `ansi plugins doctor [PLUGIN]` | Live connectivity, auth, and tool-drift checks |
| `ansi plugins connect / disconnect / accounts / default / remove` | Manage plugin credentials and installation |
| `ansi events [emit \| tail -f \| trace \| root \| descendants \| requeue]` | Inspect, emit, follow, trace, or retry journal events |

## Runtime & Tooling

| Command | Purpose |
|---|---|
| `ansi runtime serve` | Run the workspace runtime in the foreground (fires schedules and routes events) |
| `ansi runtime status` | Report whether a runtime is active, its ansi version, its releases and what it is running |
| `ansi runtime reload [--json]` | Hot-reload declared agents, event schemas, and schedules without restarting |
| `ansi runtime stop` | Stop the active runtime (and its VM) |
| `ansi runtime restart [--within DURATION \| --now]` | Restart an active runtime at a turn boundary (apply upgrades or VM setting changes) |
| `ansi runtime restart --check [--json]` | Report what a restart with this executable would do, and change nothing |
| `ansi runtime restart --with PATH [--check]` | Restart with another executable: a directory that contains `ansi-runtime`, or the path of `ansi-runtime` |
| `ansi runtime restart --previous [--check]` | Go back to the release before the one that serves the store, from its kept executables |
| `ansi runtime restart --previous --from-snapshot` | Start that release on the snapshot of the journal, and move the store as it is to one side |
| `ansi runtime queue` | List queued items and their status |
| `ansi runtime journal export [-o FILE]` | Export a verified JSONL backup of the journal |
| `ansi runtime journal import [FILE]` | Import a verified JSONL journal into an empty database |
| `ansi --connect ENDPOINT status` | Inspect a provisioned runtime over a Unix socket or trusted TCP connection. See [remote commands](remote-runtime.md#cli-and-acp) |
| `ansi 9p ls [PATH]` | List the runtime's [9P namespace](../spec/namespace-v1.md) |
| `ansi 9p read PATH` | Read a file such as `version` or `status` from the trusted root |
| `ansi 9p --session ID read PATH` | Read a file on a session attachment, such as `sessions/self/status` |
| `ansi 9p follow --after CURSOR journal/stream` | Stream journal entries after a durable cursor |
| `ansi acp` | Serve the Agent Client Protocol (ACP v1) over stdio for editors/TUIs |
| `ansi completions <SHELL>` | Generate shell completions (`zsh`, `bash`, `fish`, `powershell`, `elvish`) |

### Reload and restart

`ansi runtime reload` changes what runs, and `ansi runtime restart` changes what
runs it. The guide [Change a runtime that has live sessions](guides/change-a-live-runtime.md)
gives the procedure for each: check, change, examine the status, go back. The
paragraphs below are the reference for each flag.

The store decides which release serves it. Each store has one serving release,
and every start of the runtime uses it: a client starts the serving release,
whatever release the client itself is from. New executables on the disk, from
an installation or a build, change nothing. `ansi runtime restart` is the
command that changes the serving release: it serves the store with the release
of the executable that runs it. With no runtime, it changes the release that
the next start uses, and says so.

`ansi runtime restart` first waits for the turns that run to reach a turn
boundary. While it waits, the runtime starts no new turn, except a delegated
turn whose parent turn runs; queued work runs after the restart, one time. A
parked session does not delay a restart. `--within` sets the limit of the wait
as a whole number and a unit, such as `30s`, `10m` or `1h`. The default is
`5m`. After the limit, the turns that still run are interrupted and are not
run again. `--now` does not wait. `ansi runtime status` shows `Draining` while
the runtime holds turns back. If the restart never comes, the runtime starts
turns again by itself.

`ansi runtime restart --check` reads the store and asks the runtime for its
status. It shows the release that serves the store and the release of this
executable, whether this executable builds the projections again, the journal
level before and after, whether the release that served the store can open it
again, and the turns a restart waits for. It exits with code 1 when this
executable cannot open the store, and gives the cause.

### Restart with another executable

`ansi runtime restart --with PATH` restarts with another executable, such as a
build in a worktree, without an installation. PATH is a directory that contains
`ansi-runtime`, or the path of `ansi-runtime`. The client of that executable
does the restart, with its own checks and its own VM files. Before anything
stops, ansi asks that executable for its check. When the executable cannot open
the store, or cannot check a restart, ansi refuses and the runtime that runs
continues. `--with PATH --check` shows the check of that executable and changes
nothing. A release that starts this way is recorded and starts on trial as any
other release.

### Go back to the release before

`ansi runtime restart --previous` goes back to the release before the serving
release: the permanent release while the serving release is not permanent,
otherwise the previous release. The steps are those of a restart: check, wait
for a turn boundary, stop, start, trial. The release starts from its kept
executables and builds the projections again when it needs to. No journal entry
is lost, and the sessions, the waits and the mail are the same. The same
command goes forward again, because the release that served the store is then
the release before the current one. `--previous --check` shows the release and
the effect, and changes nothing.

After `--previous`, that release is the serving release of the store: a client
of another release, such as the installed one, starts it from its kept
executables. `ansi runtime restart` without `--previous` serves the store with
the release of the client that runs it.

A release cannot read a store that is above its journal level. `--previous`
then starts nothing. It shows the snapshot that the release can read, the number
of journal entries after the snapshot and the sessions that they belong to.
`--previous --from-snapshot` starts the release on the snapshot: ansi moves the
store as it is to one side, the release imports the snapshot into a new store,
and the runtime starts on it. ansi does not remove the store that it moved;
`ansi runtime status` gives its path.

A session cannot restart the runtime that runs it: `ansi runtime restart`
refuses in the shell of a session. The boundary itself is the VM. A session's
shell has no ansi executable and no store, and its attachment has no `ctl` file.

### The releases of a store

`ansi runtime status` also shows the releases of the store. A runtime records
its release when it starts on a store: the version, the path and the digest of
`ansi-runtime` and `ansi`, the epochs, the journal level and the VM files. The
list is `releases.json` in the state directory. The permanent release is the
release that is proved on the store: the first release of a store, and after it
each release that passed its trial. The previous release is the release that
the permanent release replaced. The list also names the serving release, which
is the permanent release or else the release on trial. A client starts the
serving release from the executables beside the client when they are that
release, and otherwise from the kept executables. A runtime of another release
that starts on the store, such as `ansi runtime serve` after an installation,
gives its place to the serving release. When the kept executables of the
serving release cannot be used, ansi starts no other release in its place: it
gives the cause, and `ansi runtime restart` selects a release. ansi keeps the
executables of the releases
that the list names, by digest, in its data directory:
`$XDG_DATA_HOME/ansi/releases`, or `~/.local/share/ansi/releases`, or
`~/Library/Application Support/ansi/releases` on macOS. An installer that
replaces the executables on the disk does not remove them. A kept executable is
a hard link, or a copy when a link is not possible, and ansi checks it against
its digest before it uses it. The kept executables of a release are removed
when no store lists that release. VM files are recorded, not kept.

### The trial of a new release

A release that is not the permanent release of the store starts on trial.
`ansi runtime restart` says so, and `ansi runtime status` shows the release on
trial and the time that remains. `ansi runtime restart --check` says whether
this executable would start on trial. The release on trial does a self-check:
it answers its status with counters it can read, it has no pending maintenance
failure, and it reads the head of the journal. When it is healthy at the end of
the trial period, it becomes the permanent release, and the release it replaces
becomes the previous release. Until then the permanent release does not change.
The period is ten minutes; `trial_seconds` in the `[runtime]` section of
`ansi.toml` sets another one, and zero makes a new release permanent at once.
Each start of the release on trial starts the period again. The first release
of a store has no trial, and a restart with the permanent release has none.
Sessions do the same work during a trial as after it.

A start of the release on trial fails in three cases: the runtime exits before
it is ready, its start before did not end with a clean stop, or it was not
healthy at a check during the trial. The start that follows a failed start uses
the permanent release: ansi checks its kept executables against their digests
and starts them. `ansi runtime serve` under a service manager follows the same
rule, and the process that the service manager watches becomes the permanent
release. The release on trial is still the serving release: the start after
that one is a new attempt. A release with three failed starts in ten minutes
has failed its trial. The permanent release is then the serving release again,
and the failed release does not start again until a person runs `ansi runtime
restart` with it. A runtime that is slow to become ready is not a failed start; only an exit
is.

### Snapshots and the journal level

A release that raises the journal level of a store first saves the journal: a
verified export, as `ansi runtime journal export` writes it, in `snapshots/` in
the state directory. The release list records the path, the digest and the
cursor of the last entry, and `ansi runtime status` lists the snapshots. A
release that cannot save the journal does not serve the store, and that start
is a failed start. `ansi runtime
restart` finds a journal that does not verify before it stops the runtime, and
the runtime continues. ansi keeps a snapshot until the release that raised the
level is permanent and one more release has replaced it. A restart that does
not raise the journal level saves no snapshot.

The permanent release does not serve a store that is above its journal level.
ansi then starts no runtime, gives the cause and names the snapshot that the
permanent release can read. `ansi runtime status` shows
the failed starts of the release on trial, the release that failed its trial,
the causes, and why the permanent release cannot serve the store. The runtime
log has the same causes. `ansi runtime restart` exits with code 1 when the
permanent release serves the store in the place of its own release.

### Health

`ansi runtime status` reports `degraded` and exits with code 1 when background
maintenance fails or runtime counters cannot be read. It shows the failure cause
and the selected retry delay while maintenance retries. With `--json`, `health`
contains the maintenance error and retry delay; `runtime_error` explains unreadable
counters, whose `runtime` value is `null`. A responsive runtime can still be stopped
or restarted while degraded. Successful maintenance clears its error.
If both an agent result and its fallback failure cannot be saved, health identifies
the queue item and both errors. The runtime retains the result in memory and
retries persistence; stopping before it can save the result reports an error.

## Interactive REPL Commands & Shortcuts

| Input | Purpose |
|---|---|
| `/show [N \| output [N] \| request [N]]` | Inspect a recorded turn, its command output, or its model request |
| `/diff` | Show workspace `git diff` (with unified diff colors on TTY) |
| `/cost` | Show token usage |
| `/model [PROFILE]` | Show or switch the active model profile |
| `/compact [FOCUS]` | Compact earlier history into a summary |
| `/fork TURN` | Fork the session from a completed turn number |
| `/skills` | List available skills |
| `/help` | Show REPL help |
| `/quit` | Exit the REPL |
| `Tab` | Complete `/commands`, `$skills`, and `@file` paths at the prompt; expand running commands or toggle reasoning peek |
| `Ctrl-T` | Toggle live peek for streaming reasoning and recent command excerpts |
| `Ctrl-O` | Edit the current draft in `$VISUAL` or `$EDITOR` |
| `Ctrl-C` | Cancel the running turn, or clear the current draft |
| `Ctrl-D` | Exit the REPL |
| `Ctrl-]` | Return control to the agent from `ansi attach --shell` (or detach `ansi run`) |

## Common Environment Variables

| Variable | Purpose |
|---|---|
| `ANTHROPIC_API_KEY`, `OPENAI_API_KEY`, `GEMINI_API_KEY`, `OPENROUTER_API_KEY` | Provider API keys (auto-detected when no profile is configured) |
| `ANSI_SESSION_STORE` | Default path to the SQLite runtime database (default: `~/.ansi/ansi.sqlite`) |
| `ANSI_VM_CPUS` | VM vCPU count (`1`–`64`, default `4`) |
| `ANSI_VM_MEMORY_MIB` | VM memory in MiB (`256`–`65536`, default `4096`) |
| `ANSI_VM_IMAGE` | Override the VM's OCI base image |
| `ANSI_VFKIT` | Explicit path to `vfkit` on macOS |
| `ANSI_SHELL_WORKSPACE_ROOT` | Explicit host directory shared with the VM |
| `ANSI_INTERACTIVE_SLOTS`, `ANSI_SUBAGENT_SLOTS` | Override concurrent execution slot limits (defaults: `2` interactive, `8` subagents) |
| `NO_COLOR` | Disable terminal colors when non-empty |
