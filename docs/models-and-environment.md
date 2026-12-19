# Models & Workspace Environment

ansi separates **personal credentials** from **shared project settings**:

- **`~/.ansi/models.toml`** — Your personal model profiles and API keys (never committed to git).
- **`./ansi.toml`** — Commit-safe project configuration: VM base image, OS packages, external runners, optional team model profiles (referencing env vars only), and optional HTTP ingress.

Project profiles in `./ansi.toml` take precedence over personal profiles in `~/.ansi/models.toml` with the same name.

## Connecting a model

### Zero-config auto-detection

If you haven't created a config file yet, ansi automatically checks for existing credentials in this order:

1. `ANTHROPIC_API_KEY` (Anthropic Claude)
2. `OPENAI_API_KEY` (OpenAI)
3. `GEMINI_API_KEY` (Google Gemini)
4. `OPENROUTER_API_KEY` (OpenRouter)
5. A readable ChatGPT login in `$CODEX_HOME/auth.json` (defaults to `~/.codex/auth.json`)

If one is present, you can start using `ansi` immediately with no setup step.

### Guided interactive setup (`ansi init`)

To choose a specific provider, model, or local server (like Ollama or LM Studio), run:

```sh
ansi init
```

Setup shows the active selection first. Keep it with Enter or choose another
profile. The menu numbers are independent of automatic priority.

1. Anthropic (API Key)
2. OpenAI (API Key)
3. Codex Subscription, available with a file-backed ChatGPT login
4. OpenAI-compatible endpoint (API Key), including keyless local servers
5. Additional options for Gemini, browser sign-in and Codex recheck

**Codex.** Setup inspects the local token and account fields offline. A CLI
binary, an API-key login or a keychain-only login is insufficient. Over SSH,
run `codex login status` and, if needed, `codex login --device-auth` on the
remote host. Use file-backed storage and recheck in setup. Keep the same
`CODEX_HOME` in future sessions. ansi reuses and refreshes the original login.
The profile contains no tokens. ChatGPT subscription limits apply separately
from OpenAI API billing.

**Compatible servers.** Pick a detected server or enter a base URL such as
`https://gateway.example/v1`. Setup masks your input and displays the URL only
after validation.
Confirm that the displayed destination ends in
`/v1/chat/completions`, or supply the full Chat Completions URL. Omit embedded
credentials, queries and fragments. Use HTTPS for remote hosts. Loopback
HTTP such as `http://127.0.0.1:11434` works without a key.

Choose `OPENAI_COMPATIBLE_API_KEY`, a dedicated environment variable, or paste
a hidden key. OpenRouter supports `OPENROUTER_API_KEY`. Setup keeps
`OPENAI_API_KEY` separate. Catalog lookup sends the selected credentials to
the server's models endpoint. Catalog and verification requests stop at redirects.
Use the final endpoint URL. If discovery fails, retry credentials, edit
the URL or enter an ID like `org/model:tag` manually.

**Review.** Check the name, model, destination, credential source and global
default. Project defaults still take precedence. Replacing a profile needs
confirmation. Enter saves without a live test. Choose **Test and save** for
a potentially billable request. If it fails, retry, edit, save unverified or
cancel. Saved profiles live in `~/.ansi/models.toml` with mode 0600.

Supported providers:

| Provider | `--provider` ID | Authentication |
|---|---|---|
| **ChatGPT / Codex** | `codex` | Browser OAuth (`~/.codex/auth.json`, works with ChatGPT Plus / Pro / Team) |
| **Anthropic** | `anthropic` | API key (`ANTHROPIC_API_KEY` or saved in `~/.ansi/models.toml`) |
| **OpenAI** | `openai` | API key (`OPENAI_API_KEY` or saved in `~/.ansi/models.toml`) |
| **Google Gemini** | `gemini` | API key (`GEMINI_API_KEY` or saved in `~/.ansi/models.toml`) |
| **OpenAI-compatible** | `openai-compatible` | OpenRouter, Ollama, LM Studio, llama.cpp, vLLM, or any custom base URL |

### Non-interactive / scripted setup

You can also configure a provider in one command (useful in dotfiles or automation):

```sh
ansi init --provider anthropic --api-key-env ANTHROPIC_API_KEY
ansi init --provider openai-compatible --url http://127.0.0.1:11434 --model qwen3-coder
```

For `--provider codex`, sign in before running the script. A missing login
returns an error without starting browser authorization.

Scripted setup still verifies by default. Pass `--no-verify` to skip generation
and `--model` to skip discovery. Use `--api-key-env NAME` or `--api-key-stdin`
for credentials and `--no-default` for a secondary profile.

### Checking and testing profiles

```sh
ansi models              # List resolved profiles, source file, and credential status
ansi models doctor       # Verify credentials and ping every configured endpoint live
ansi models doctor claude
```

### Switching models

Use any configured profile name (not a raw provider model ID):

```sh
# For a single run or REPL session
ansi --model claude 'Audit this module'

# Override a declared agent's model for one run
ansi --agent reviewer --model codex 'Review the last commit'
```

Inside the interactive REPL, switch anytime with `/model PROFILE` (or type `/model` to see which profile is active).

### Manual `models.toml` / `ansi.toml` format

If you prefer editing TOML by hand, profiles live in `[[models]]` blocks:

```toml
[[models]]
name = "claude"
model = "claude-sonnet-4-6"
api = "anthropic-messages"
api_key_env = "ANTHROPIC_API_KEY"
default = true

[[models]]
name = "codex"
model = "gpt-5.3-codex"
api = "codex-responses"

[[models]]
name = "local"
model = "qwen3-coder"
url = "http://127.0.0.1:11434/v1/chat/completions"
```

Supported `api` values:
- `chat-completions` *(default)* — OpenAI, Gemini, OpenRouter, Ollama, LM Studio, vLLM, and other OpenAI-compatible servers.
- `anthropic-messages` — Anthropic Messages API (defaults to `https://api.anthropic.com/v1/messages` and `ANTHROPIC_API_KEY`).
- `codex-responses` — ChatGPT / Codex Responses API (reuses and refreshes `~/.codex/auth.json`; also enables `/tools/web/search` inside the VM).

Optional fields on `[[models]]`: `url`, `api_key_env`, `api_key` (use only in `~/.ansi/models.toml`, never commit), `thinking`, `default`, and `[models.headers]` for custom HTTP headers.

---

## Customizing the workspace VM (`ansi.toml`)

Out of the box, ansi's Linux micro-VM uses a clean `debian:trixie-slim` development image with `bash`, `git`, `ripgrep`, `fd-find`, `jq`, `python3`, `patch`, `build-essential`, `pkg-config`, and `ca-certificates` baked in.

If your project needs a specific language toolchain (Rust, Node.js, Python 3.12, Go), extra OS packages, or baked-in external runners (`claude`, `codex`), initialize a commit-safe `ansi.toml`:

```sh
ansi init --project
```

`ansi init --project` detects `Cargo.toml`, `pyproject.toml`, `requirements.txt`, `package.json`, and `go.mod`, suggests a matching OCI image, and asks whether to bake in external runners.

### Example `ansi.toml`

```toml
[vm]
image = "rust:1-slim"
packages = ["ripgrep", "jq", "pkg-config", "libssl-dev"]
runners = ["claude", "codex"]
# setup = "cargo install cargo-nextest"
cpus = 4
memory_mib = 4096
```

**How this benefits your team:**
- **Built once, cached locally.** ansi unpacks the OCI image, installs `packages` / `runners` / `setup` once, and caches the resulting read-only rootfs. Sessions boot fast without hitting the network again.
- **Fast incremental builds.** `/cache` inside the VM persists across turns for Cargo, Go, and pip build caches.
- **No host pollution.** Project dependencies stay inside the VM instead of colliding with whatever is installed on your laptop.

### VM compute resources & overrides

Defaults are **4 vCPUs** and **4096 MiB RAM**. You can adjust them in `[vm]` in `ansi.toml` or via environment variables (`ANSI_VM_CPUS` from `1` to `64`, `ANSI_VM_MEMORY_MIB` from `256` to `65536`).

After changing VM settings or upgrading `ansi`, restart the running runtime so the new settings take effect:

```sh
ansi runtime restart
```

### Workspace sharing scope

One lightweight VM serves all sessions in the runtime. By default, the VM shares the invoking workspace's parent directory with its trusted guest launcher so sibling projects can reuse the same VM without restarting — while each session's Bash shell is confined strictly to its own project at `/workspace`. Override the shared root with `ANSI_SHELL_WORKSPACE_ROOT` if needed.

### What a session cannot write (`[sandbox]`)

A session's shell can write anywhere in `/workspace` except the files ansi loads as the project's definition. By default these five paths are mounted read-only in every shell: `agents/`, `skills/`, `events/`, `plugins/` and `ansi.toml`. An agent can read its own instructions, the model profiles and the event schemas, but it cannot change them, and so cannot change what it is allowed to do.

You edit those files from your own terminal, outside the VM, and the change applies when the runtime loads a new revision (`ansi runtime reload`). A running agent also takes its model profiles from the revision it was loaded with, not from `ansi.toml` on disk.

To protect a different set of paths, or none, list them in `ansi.toml`:

```toml
[sandbox]
# Paths relative to the workspace, on one line. A trailing / marks a directory.
read_only = ["agents/", "ansi.toml", "policies/"]
# read_only = []   # leave the whole workspace writable
```

Four things to know:

- In a project, meaning a workspace with `agents/` or `ansi.toml`, a protected path that does not exist yet is created empty when a shell opens, so an agent cannot create it either. You will see empty `skills/`, `events/` or `plugins/` directories appear; git ignores empty directories. An empty `agents/` declares no agents, and an empty `ansi.toml` reads as no `ansi.toml`.
- Outside a project, a missing path is left alone, so running `ansi` in a plain directory leaves nothing behind.
- A trailing `/` tells ansi to create a directory rather than a file. `agents`, `skills`, `events` and `plugins` are always directories, with or without it.
- A path that is a symbolic link, or lies under one, cannot be protected, and a shell refuses to open. Replace the link or remove the path from the list. When the list changes, the next command in a running session opens a fresh shell, and says so.

### Trial of a new release (`[runtime]`)

When a runtime restarts with a release that is not the permanent release of its store, that release starts on trial. It becomes permanent when it is healthy at the end of the trial period. The period is ten minutes. To set another period, add this to `ansi.toml`:

```toml
[runtime]
trial_seconds = 1800   # 0 makes a new release permanent at once
```

The value is a number of seconds from 0 to 86400. The runtime reads it when it starts. See [the CLI reference](cli-reference.md#runtime--tooling) for what `ansi runtime status` shows during a trial.

### Platform notes

- **macOS (Apple Silicon):** Uses `vfkit` (resolved from `ANSI_VFKIT`, `PATH`, or Homebrew).
- **Linux (`x86_64` and `aarch64`):** Uses QEMU with KVM (`/dev/kvm`). See [Linux VM setup](../crates/shell/LINUX.md) for prerequisites.
- **Disposable runs:** Pass `ansi --ephemeral` whenever you want a run's sessions kept in a temporary database that is discarded on exit (commands still execute inside the VM).

## Checking workspace health

Run `ansi doctor` anytime to verify your entire setup in one command:

```sh
ansi doctor
```

It checks `ansi.toml`, your resolved model profile, VM readiness, declared agents and hooks, installed plugins, discovered skills, and the integrity of your local session journal.

---

**Next:** Give your agents access to external services safely in [Plugins & External Tools (MCP)](plugins.md).
