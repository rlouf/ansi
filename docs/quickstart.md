# Quickstart Tour

This tour walks you from installation to the workflows that make **ansi** different: safe execution without permission popups, Unix-style piping, background sessions you can steer, stepping directly into the agent's shell, and full session replay.

It takes about 10 minutes.

## 1. Install ansi

### macOS on Apple Silicon

Install ansi with [Homebrew](https://brew.sh/). The [ansi formula](https://github.com/rlouf/homebrew-tap) verifies the release checksum and installs `vfkit` and completions for Bash, Zsh and Fish.

```sh
brew install rlouf/tap/ansi
ansi --version
```

If you’re switching from the shell installer, use `type -a ansi` to check that `$(brew --prefix)/bin/ansi` comes before `~/.local/bin/ansi` on your `PATH`.

To upgrade later, finish active work, run `brew update` and `brew upgrade rlouf/tap/ansi`, then run `ansi runtime restart`. To remove all installed versions, run `ansi runtime stop` followed by `brew uninstall --force rlouf/tap/ansi`. Your configuration and session history stay in place.

### Linux and the shell installer

On Linux (`x86_64` or `aarch64`), [set up QEMU and KVM](../crates/shell/LINUX.md). The shell installer also works on Apple Silicon Macs with `vfkit`.

```sh
curl -fsSL https://raw.githubusercontent.com/rlouf/ansi/main/install.sh | sh
```

The installer checks the release checksum and installs ansi to `~/.local/bin` without `sudo`. It sets up `PATH` and completions for Zsh and prints setup instructions for other shells. To build from source, run `./install.sh --source` from a checkout with Rust 1.91+.

On your first run, `ansi` automatically downloads a small (~15 MB) Linux micro-VM boot bundle and caches a clean development rootfs. Subsequent sessions start fast and reuse that cache.

### Linux VM startup

If the first command on Linux fails with `channel is empty and sending half is closed`, check the boot bundle. The 0.10.1 guest can exit with `Resource busy` while opening the executor port. Use a release that includes the [Linux guest startup fix](https://github.com/rlouf/ansi/pull/76) and its rebuilt boot bundle.

## 2. Connect a model

If ansi already finds a default profile, a supported API key or a ChatGPT login through Codex, you can skip to step 3. To check the host or choose a provider, run the wizard.

```sh
ansi init
```

1. **Check the host.** The wizard checks QEMU and access to `/dev/kvm` on Linux or vfkit on Apple Silicon. You can apply the suggested fix in a second terminal and recheck, or finish model setup first. A missing boot bundle downloads on first launch.
2. **Choose a provider.** Press Enter to keep a working default. Choose **1** for Anthropic, **2** for OpenAI, **3** for a detected Codex subscription, **4** for a compatible server or **5** for Gemini and Codex sign-in. Type `?` for help. On a DGX Spark over SSH, sign in with `codex login --device-auth` as the Linux user running ansi, then recheck in the wizard.
3. **Review and save.** You can browse the provider's catalog or enter a model ID manually. Confirm the destination and credential source. Save without testing or choose a live request, which can use subscription quota or API credits. Personal profiles live in `~/.ansi/models.toml`.

On a first interactive launch with no default, `ansi` runs the same wizard. If the host is ready it continues your session, including any prompt you supplied. The session itself makes model requests even if you skipped the setup test.

Run local checks at any time.

```sh
ansi doctor
```

`ansi doctor` checks workspace configuration, model profiles, VM readiness, agents, plugins, skills and the local database. For a live request to one profile, run `ansi models doctor NAME`. See [model setup](models-and-environment.md#guided-interactive-setup-ansi-init) for compatible endpoints and credential storage.

## 3. Start an interactive session

`cd` into any git repository and run:

```sh
ansi
```

This opens a durable interactive session in your terminal. Ask it something real:

```text
1 │ What does this repository do, and how are the tests organized?
```

Watch what happens:
- **No approval popups.** The agent runs shell commands (`ls`, `rg`, `git log`, `cargo test`, `pytest`, etc.) automatically inside an isolated Linux VM where your project is mounted at `/workspace`. Your home directory, SSH keys, and API keys stay outside the VM on your host.
- **Compact live progress.** While a command runs, `ansi` shows a compact status line. Press **Tab** to expand the full command being executed.
- **Real edits.** Any file the agent modifies under `/workspace` updates your actual working tree immediately.

Try a few built-in slash commands while you're in the REPL:

| Command | What it does |
|---|---|
| `/show [N \| output \| request]` | Replay a turn, its shell output, or its model request right inside the REPL |
| `/diff` | Show the current `git diff` in your workspace (color-highlighted on a TTY) |
| `/cost` | Show token usage for the session |
| `/model [PROFILE]` | Show or switch the active model profile mid-session |
| `/compact [FOCUS]` | Summarize earlier turns to free up context (optionally focusing on what to keep) |
| `/fork TURN` | Branch the conversation from an earlier turn to try another approach |
| `/skills` | List skills available to the agent |
| `/help` | Show all REPL commands and shortcuts |
| `/quit` | Exit the REPL (`Ctrl-D` works too) |

You can also type `@` followed by `Tab` to autocomplete workspace file paths, press `Tab` while a command runs to reveal its full text, or press `Ctrl-T` to toggle a live peek of streaming reasoning and recent command excerpts.

> **Why `/fork` is handy:** About to try a risky refactor? If turn 4 went down a dead end, run `/fork 3` to branch cleanly from turn 3 without losing either attempt.

Exit the REPL with `Ctrl-D` or `/quit`. Your session is saved automatically.

## 4. Use ansi like a Unix tool

You don't have to live inside a TUI. Pass a prompt directly and `ansi` runs a single turn, prints the final answer to **stdout**, keeps progress on **stderr**, and returns a meaningful exit code:

```sh
# Pipe failing test output straight to the agent
cargo test 2>&1 | ansi 'Fix the failing parser tests'

# Review a diff and save the result to a file
git diff | ansi 'Review this change for bugs and edge cases' > review.md
```

When you pass a prompt *and* pipe stdin, `ansi` keeps the piped data separate as evidence — it never confuses test output with instructions.

Want to ask a follow-up in that same session? Use `--continue`:

```sh
ansi --continue 'Does your fix handle escaped delimiters? Add a test if not.'
```

Give important sessions a memorable name so you can jump back to them anytime:

```sh
ansi --name auth-refactor 'Audit the token refresh flow'
# Later, even after closing your terminal:
ansi --resume auth-refactor
```

## 5. Run work in the background — and steer it live

Need the agent to grind through a longer task while you keep using your terminal? Use `spawn`:

```sh
ansi spawn --name tests 'Fix the failing integration tests and run the suite'
```

`spawn` starts the session in the background, prints its session ID, and returns your prompt immediately. From any terminal, you can:

```sh
# Watch the conversation live (detach with Ctrl-D; the agent keeps working)
ansi attach tests

# Nudge the agent mid-turn before its next step
ansi send --steer tests 'Skip the snapshot tests for now, focus on the timeout failure'

# Or queue a follow-up turn for after the current one finishes
ansi send tests 'Summarize the root cause in 3 bullets'

# Wait for the active turn to finish and print the answer
ansi wait tests
```

Leaving `ansi attach` never kills the agent. If you need to stop it, run `ansi cancel tests`.

## 6. Step directly into the agent's shell

Every session has its own persistent Bash shell inside the VM — its working directory, environment variables, and shell state survive across turns.

Sometimes it's faster to check something yourself than to describe it in English. Take over the agent's live shell:

```sh
ansi attach --shell tests
```

Control transfers cleanly as soon as the agent's current command finishes:
- You land in the **exact same Bash process** — same directory, same variables, same `/workspace`.
- While you hold the shell, the agent pauses politely.
- Run whatever commands, debuggers, or tests you want.
- Press **`Ctrl-]`** to hand control back to the agent. It picks up right where you left off, with any state you changed intact.

*(Tip: `Ctrl-]` returns control to the agent; `Ctrl-C` interrupts a running command as usual. Don't type `exit` unless you want to close that Bash process.)*

## 7. Inspect everything that happened

Every turn, command, output, and model request is recorded in a local durable journal. You never have to wonder "what did the agent actually run?" or "what did the prompt look like?"

```sh
ansi ls                      # List sessions in this workspace
ansi show --last             # Replay the last turn
ansi show output --last      # See captured shell output from the last turn
ansi show request --last     # See the exact prompt & tools sent to the model
```

You can inspect any past session by name, ID, or short ID prefix (`ansi show tests --turn 2`), even when the runtime is stopped.

## 8. Try your next step

Now that you've seen the core loop, pick where you want to go next:

- **Understand the design & benefits:** Read [How ansi Works](how-ansi-thinks.md).
- **Build with Codex or Claude Code.** [Install the optional ansi skill](../skills/README.md) to create a project, write your first agent and give it a custom tool.
- **Coming from Claude Code, Codex, or Cursor?** Read [Coming from Other Harnesses](coming-from-other-harnesses.md) — including how to run `ansi run claude` or `ansi run codex` inside ansi's sandboxed VM.
- **Connect external services (Linear, Gmail, Postgres, any MCP server):** Read [Plugins & External Tools](plugins.md).
- **Customize your project's VM & toolchain (`ansi.toml`):** Run `ansi init --project` and see [Models & Workspace Environment](models-and-environment.md).
- **Create reusable or scheduled agents:** Run `ansi new agent reviewer` and see [Custom Agents, Skills & Automation](agents-and-automation.md).
- **Use ansi inside Zed, Toad, JetBrains, or Neovim:** See [Editor Integration (ACP)](sessions-and-workflows.md#editor-and-tui-clients-acp).
