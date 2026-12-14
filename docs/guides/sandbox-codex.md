# How do I run Codex CLI inside a Linux microVM?

Run `ansi run codex` in a terminal in your project. Codex runs inside the VM with access to your mounted checkout. ansi disables the CLI’s usual approval prompts and internal sandbox, so start with a disposable directory.

## Check the host

[Install ansi](../quickstart.md) on a supported host. For Linux, check the [boot bundle requirement](../quickstart.md#linux-vm-startup) if you have 0.10.1.

- **Apple Silicon Mac** — install `vfkit`. The Homebrew formula for ansi includes it.
- **Linux x86_64 or aarch64** — [install QEMU](../../crates/shell/LINUX.md), enable hardware virtualization and check that your regular user can read and write `/dev/kvm`. A cloud VM needs nested virtualization.

For model calls, sign in with Codex on the host or configure `OPENAI_API_KEY` there before starting the runtime. The host proxies requests. Keep keys, SSH files and other secrets outside the project.

## Check a real edit

```sh
mkdir codex-check
cd codex-check
printf '%s\n' 'colour=blue' > settings.txt
ansi doctor
ansi run codex
```

The first launch needs network access on the host to prepare the cached image and install Codex. When its prompt appears, ask it to do one thing.

```text
Change blue to green in /workspace/settings.txt. Read the file back.
```

Press **Ctrl-]** to detach. In your host terminal, check the file.

```sh
cat settings.txt
```

Expect `colour=green`. Files written under `/workspace` change the checkout and survive a VM restart. Keep output you need there. Treat guest temporary files and running processes as disposable.

## Choose what Codex can reach

- **Files.** Normal project files are writable. By default, ansi protects `agents/`, `skills/`, `events/`, `plugins/` and `ansi.toml` from edits. Read-only files are still visible. Configure additional [protected paths](../models-and-environment.md#what-a-session-cannot-write-sandbox) on the host.
- **Network.** Live sessions have no general internet access. Model calls and granted tools go through the host. Put dependencies in the [VM image setup](../models-and-environment.md#example-ansitoml) if an install needs the internet.

If the VM is already running without Codex, add `runners = ["codex"]` under `[vm]` in `ansi.toml`. Once active work is finished, run `ansi runtime restart` and retry. A custom base image needs `npm` available to install the runner.

See [Where the files live](../book.md#where-the-files-live) and [running Claude Code, Codex or Bash](../sessions-and-workflows.md#running-claude-code-codex-or-bash-directly-in-the-vm).
