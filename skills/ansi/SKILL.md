---
name: ansi
description: Use for the ansi agent runtime (rlouf/ansi). Set up an ansi project from scratch, configure agents and models, build custom ansi plugins, connect MCP servers and grant read-only tools. Also covers installing and troubleshooting ansi, connecting from Python with ansi-runtime and running background turns with ansi spawn, ansi ls and ansi wait. Skip ANSI colors, escape sequences and terminal formatting.
---

# Build a project with ansi

For usage questions, explain the steps without changing files or starting turns.
For a Python client connecting to an existing runtime, see **Connect from Python**.
For host setup and project work, open a terminal in the user's chosen
project. Check `pwd`, `git status --short` in a Git checkout, and
`command -v ansi`. Check `ansi --version` and the relevant `--help`.
See **Host setup** below if needed.

For a new project, make one agent useful before adding integrations. For
a plugin request, go straight to **Create a plugin** and reuse the existing
project and agent. Report the files and grants you changed, the checks you
ran and anything still needed for a live run.

## Start a project from scratch

1. Create and enter the requested directory, or work in the existing root.
   Inspect `ansi.toml`, `agents/` and `plugins/` first. Preserve existing
   files and grants. Skip steps already done and avoid `--force`.
2. In an empty directory, the following commands create a review project.
   Adapt the sample file, agent slug and instructions to the user's task.
   Skip the sample README when working on real files.

```sh
ansi init --project --yes
test -e README.md || printf '%s\n' '# My project' > README.md
ansi new agent reviewer --no-edit
```

`ansi init --project --yes` creates a shareable `ansi.toml` with commented
examples. Defaults work for this review. To choose a VM image and runners
interactively, use `ansi init --project` without `--yes` on first setup.
For an existing file, edit its `[vm]` settings in place.

3. Replace the placeholder text in the newly created `agents/reviewer.md`.
   The filename supplies the slug. Make the task and expected output concrete.

```markdown
---
name: Reviewer
description: Review project documentation for missing or stale instructions.
---
Read the requested files without editing. Cite each finding by path and line.
Suggest one concrete fix per finding.
```

4. Run `ansi agents`, `ansi models` and `ansi doctor`. Look for `reviewer`,
   a ready model and any VM warnings. On an empty project `ansi agents` can
   report a missing directory until the first agent exists.
5. If no model is ready, have the user run `ansi init` privately. This sets up
   `~/.ansi/models.toml`. Keep credentials out of the project, chat and logs.
   To pin an agent to a profile, add `model: PROFILE` to its header using a
   name from `ansi models`. `ansi models doctor PROFILE` contacts the provider.
6. If `ansi runtime status` shows an active runtime, use `ansi runtime reload`
   after agent edits and start a fresh session. VM changes require a restart
   after active work finishes. When a live test is wanted, run
   `ansi --agent reviewer 'Review README.md for missing setup steps'`.
   Expect a specific finding about the sample file. Model calls can incur
   charges. The first run may download VM files and prepare a Linux image.

The guest sees the real project at `/workspace`. Shell edits persist on the
host even if you asked the agent to avoid edits. Check the diff after a run.
By default `agents/`, `skills/`, `events/`, `plugins/` and `ansi.toml` are
read-only in the guest. `[sandbox].read_only` replaces that list.

## Create a plugin

Identify the service, the specific operation and which agent needs it.
Run `ansi plugins list` and inspect existing definitions with
`ansi plugins show NAME`. Choose the simplest fit.

- **Existing manifest.** Review the local YAML file and run
  `ansi plugins install PATH --no-connect`. If authentication is required,
  have the user complete `ansi plugins connect NAME` privately.
- **Existing MCP server.** Run `ansi plugins add NAME URL --read-only` with
  the trusted HTTP endpoint. Add `--project` for a shared definition in
  `plugins/NAME/plugin.yaml`. For a local server, use
  `ansi plugins add NAME --allow TOOL:read -- PROGRAM ARG`. Substitute the
  actual tool name and command. Use `--env VAR` before `--` for required
  host environment variables. Keep secret values out of the command.
- **New tool.** Use the working example below. For incoming events, see the
  [webhook example](https://github.com/rlouf/ansi/blob/main/examples/pr-triage-automation/README.md).

### Build a read-only tool from scratch

This example lets the reviewer consult a team checklist outside the project.
The stdio server runs as the host user, including during discovery. Review
the code before running it. Keep it outside the writable workspace and use
a fresh directory and plugin name. Use Python 3.10+ with `venv` on the host.

```sh
dir="$HOME/.local/share/ansi/review-kit"
python3 -m venv "$dir/.venv"
"$dir/.venv/bin/python" -m pip install 'mcp>=1.12,<2'
printf '%s\n' 'Check installation steps, a working example and a license.' > "$dir/checklist.txt"
```

Save the following as `$dir/server.py`. The tool reads one fixed, nonsecret
file. Keep stdout for MCP traffic. When adapting it, validate inputs and
classify any operation with side effects as `write`.

```python
from pathlib import Path

from mcp.server.fastmcp import FastMCP
from mcp.types import ToolAnnotations

server = FastMCP("review-kit")

@server.tool(annotations=ToolAnnotations(readOnlyHint=True))
def checklist() -> str:
    """Return the team's README review criteria."""
    return Path(__file__).with_name("checklist.txt").read_text(encoding="utf-8")

if __name__ == "__main__":
    server.run(transport="stdio")
```

Register the server from the same host shell. This makes the plugin available
across the user's projects. ansi writes `~/.ansi/plugins/review-kit/plugin.yaml`
with paths specific to this machine. Keep them out of shared project config.

```sh
ansi plugins add review-kit --allow checklist:read -- "$dir/.venv/bin/python" -I "$dir/server.py"
ansi plugins show review-kit
ansi plugins doctor review-kit
```

Expect `checklist` with permission `read` and one verified tool. The health
check verifies discovery. To test the result, grant the tool and call it.

### Grant access and verify

The built-in interactive agent can use ready plugins. Declared agents start
without grants. In `agents/reviewer.md`, add this to the YAML header. If
`plugins` already exists, merge the entry into it.

```yaml
plugins:
  review-kit: [read]
```

A grant covers all enabled tools of that class in the plugin. Inspect them
first. A `read` label cannot sandbox host code. A granted write can change
external data using host credentials. Tool results may enter model context.

Run `ansi agents` and reload an active runtime. In a **new** session, test
with `ansi --agent reviewer 'Run /tools/review-kit/checklist and quote its output'`.
The result should mention installation, an example and a license.
For routine reviews, tell the agent to run `/tools/review-kit/checklist`
before reviewing the README. Reload after editing its instructions.

- If the tool is missing, check `ansi plugins show review-kit`, the agent
  grant and `/tools/review-kit/help` inside the guest. Use
  `ansi plugins configure NAME --allow TOOL:read` for a missing read tool.
- For an untrusted project stdio plugin, inspect its manifest and command
  before `ansi plugins install ./plugins/NAME`. Installation copies the
  manifest and optional help. Install the server code separately on the host.
- For startup errors, check the interpreter and script paths, dependencies,
  required environment variables and `ansi plugins doctor NAME`.

## Start a turn or reconnect

Use `ansi spawn` to start a background turn. Give the user the session ID
it prints. To collect the answer later, use the same workspace and account
in another terminal. Only wait if the user wants the result now.

```sh
# First terminal
ansi spawn --agent reviewer 'Review README.md for stale instructions'

# In another terminal, find the printed ID and replace the placeholder
ansi ls
sid='session-REPLACE_WITH_ID'
ansi wait "$sid"
```

| Intent | Command |
| --- | --- |
| Inspect progress or the last turn | `ansi show "$sid" --last` |
| Queue another turn | `ansi send "$sid" 'Which section needs revision?'` |
| Guide an active turn before its next step | `ansi send --steer "$sid" 'Focus on installation'` |
| Rejoin interactively | `ansi attach "$sid"` |
| Stop active work | `ansi cancel "$sid"` |

Detaching leaves the session running. Cancellation does not undo edits or
external writes. If a submission loses its connection, inspect `ansi ls`,
`ansi runtime queue` and `ansi show "$sid"` before retrying to avoid duplicate work.

## Connect from Python

Use Python 3.10+ and a clean virtual environment. Install the
[Python SDK](https://rlouf.github.io/ansi/reference/sdk/) with
`python -m pip install ansi-runtime` and use `from ansi import Runtime`.
Install the runtime separately on the workspace host. If the import fails,
check `python -m pip show ansi-runtime ansi`. The unrelated `ansi` terminal
library shares the import name. Keep the two packages in separate environments.

## Host setup

Check `uname -sm`. Use an existing installation when possible.

- **Darwin arm64**. Run `brew install rlouf/tap/ansi`. Homebrew includes
  `vfkit`. For an existing installation check `command -v vfkit` and use
  `type -a ansi` to spot an older copy shadowing the Homebrew binary.
- **Linux x86_64 or aarch64**. Check `command -v "qemu-system-$(uname -m)"`
  and `test -r /dev/kvm && test -w /dev/kvm` as the regular user. On Debian
  or Ubuntu the QEMU packages are `qemu-system-x86` and `qemu-system-arm`,
  respectively. If KVM is unavailable, use a host with virtualization or an
  existing trusted runtime. See [Linux setup](https://github.com/rlouf/ansi/blob/main/crates/shell/LINUX.md).
- **Windows**. The [WSL2 installer](https://github.com/rlouf/ansi#windows-via-wsl2-experimental)
  is experimental and also needs KVM inside the distribution.

The [release installer](https://github.com/rlouf/ansi/blob/main/install.sh)
supports Linux and Apple Silicon. Review it before running. To install in
`~/.local/bin` without editing shell startup files, run these commands on the host.

```sh
curl -fsSL https://raw.githubusercontent.com/rlouf/ansi/main/install.sh | sh -s -- --no-shell-init
export PATH="$HOME/.local/bin:$PATH"
ansi --version
```

## Troubleshoot

- For a missing session, check the project path, user and session store.
  Reuse any original `--session-store` override. Check `ansi runtime status`
  and `ansi doctor` before restarting. Finish active work before
  `ansi runtime restart` after an upgrade.
- For a missing companion, reinstall matching release binaries together.
  For VM errors, recheck the platform prerequisites above.
- For an existing remote runtime, put `--connect` first, for example
  `ansi --connect unix:///absolute/path/to/socket status`. TCP gives every
  client full runtime access without authentication or TLS. Prefer a Unix
  socket or loopback through a trusted SSH tunnel. Never expose the listener
  to a public network.

See the [searchable reference](https://rlouf.github.io/ansi/reference/)
for more commands and the [remote guide](https://github.com/rlouf/ansi/blob/main/docs/remote-runtime.md)
for connection and retry semantics.
