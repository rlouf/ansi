---
name: ansi
description: Use for the ansi agent runtime (rlouf/ansi). Install ansi, configure agents, launch background turns with ansi spawn, recover session IDs with ansi ls, collect results with ansi wait, or troubleshoot the runtime. Skip ANSI colors, escape sequences, terminal formatting and unrelated coding tasks.
---

# Run agents with ansi

For a question about usage, explain the commands without starting a turn.
For hands-on work, use a host terminal in the project the user selected.
Check `pwd`, `git status --short` in a Git checkout, and `command -v ansi`.
If installed, check `ansi --version` and the relevant subcommand’s `--help`.

## Check the host and install if needed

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

Run `ansi models` and `ansi doctor` in the target directory. If no model is
ready, have the user complete `ansi init` privately. Keep secrets out of
prompts, logs and project files. `ansi models doctor` contacts providers.
Model calls can incur charges. The first local session downloads VM boot
files and prepares a Linux image.

## Choose an agent and scope its access

The guest sees the real project at `/workspace`. Shell edits persist on the
host. Use a disposable checkout for risky work and inspect the diff afterward.
An instruction to avoid edits still leaves the shell able to write files.
By default `agents/`, `skills/`, `events/`, `plugins/` and `ansi.toml` are
read-only in the guest. `[sandbox].read_only` replaces that list.

List existing definitions with `ansi agents`. To add a reviewer, run
`ansi new agent reviewer --no-edit` only if that slug is unused. On the host,
replace the scaffold in `agents/reviewer.md` with instructions like these.

```markdown
---
name: Reviewer
description: Review proposed changes and report likely regressions.
---
Read the requested files without editing. Cite each finding by path and line.
```

The filename supplies the slug. Optionally add `model: PROFILE` using a
profile from `ansi models`. Run `ansi agents` to validate the definition.
If `ansi runtime status` shows a running workspace, reload with
`ansi runtime reload`. Start a new session to pick up the revision.

Declared agents start without plugin grants. The built-in interactive agent
can use ready plugins. Inspect `ansi plugins list` and `ansi plugins show NAME`.
Grant only required tools and permissions. For example, `plugins: {linear: [read]}`
in the agent header allows reads through an installed Linear plugin.
Host-side credentials let a granted write change external data even though
the guest has no direct internet access.

## Start a turn or reconnect

For a foreground review run `ansi --agent reviewer 'Review the changes'`.
For background work, save the ID printed by `spawn` and give it to the user.
Only wait if the user wants the result now.

```sh
sid=$(ansi spawn --agent reviewer 'Review README.md for stale instructions')
printf '%s\n' "$sid"
```

In another terminal, return to the same workspace and account. Use `ansi ls`
to recover the ID if needed. Set `sid` to that ID, then collect the answer.

```sh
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
