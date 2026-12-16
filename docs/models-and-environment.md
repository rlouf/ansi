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
5. A ChatGPT login in `$CODEX_HOME/auth.json` or, by default, `~/.codex/auth.json`

If one is present, you can start using `ansi` immediately with no setup step.

### Guided interactive setup (`ansi init`)

To choose a specific provider, model, or local server (like Ollama or LM Studio), run:

```sh
ansi init
```

The wizard checks the host and detects credentials and local servers without sending a model request. It shows the current default and its source. Use `k` to keep a working profile, or pick a provider. The menu order is independent of automatic selection.

| Choice | Provider | `--provider` ID | Authentication |
|---|---|---|---|
| 1 | Anthropic (API Key) | `anthropic` | `ANTHROPIC_API_KEY` or a hidden key prompt |
| 2 | OpenAI (API Key) | `openai` | `OPENAI_API_KEY` with separate API billing |
| 3 | Codex Subscription | `codex` | Existing file-backed ChatGPT login |
| 4 | OpenAI-compatible endpoint (API Key) | `openai-compatible` | A separate key, or no key for a local model |
| 5 | More options | `gemini`, `codex` | Google Gemini with `GEMINI_API_KEY`, or sign in to Codex |

**Codex on a remote host.** Choice 3 appears only when ansi can read a ChatGPT login for the user running setup. A Codex binary, an API-key login or credentials stored only in the system keychain won't enable the shortcut. Use choice 5 for browser login. Over SSH, open another terminal on that host and run `codex login status`. If needed, run `codex login --device-auth` and follow the instructions. Choose **Recheck the login on this host**. ansi reads and refreshes the original login and stores only the model settings in its own profile.

**Compatible servers.** Choose a detected server or enter a base URL such as `http://127.0.0.1:8000/v1` or `https://gateway.example.com/v1`. A full Chat Completions URL also works. Use HTTPS for remote servers. Omit credentials, queries and fragments. Check the displayed destination before choosing a credential. Use `OPENAI_COMPATIBLE_API_KEY` or a server-specific variable. OpenRouter uses `OPENROUTER_API_KEY`. The wizard keeps `OPENAI_API_KEY` for OpenAI. Local servers such as Ollama, LM Studio, llama.cpp and vLLM may work without a key.

**Model selection and testing.** Fetching the catalog sends credentials to the selected provider. You can skip it or enter an ID such as `org/model:tag` if discovery fails. Review the destination, model, credential source and default before saving. A live test is optional and may use quota or credits. You can retry, correct a key or URL, save unverified or cancel. Pasted keys are stored in the private profile file (mode `0600`). Environment references store only the variable name. Existing personal profiles require confirmation before replacement, and project profiles keep precedence.

### Non-interactive / scripted setup

You can also configure a provider in one command (useful in dotfiles or automation):

```sh
ansi init --provider anthropic --api-key-env ANTHROPIC_API_KEY
ansi init --provider openai-compatible --url http://127.0.0.1:11434 --model qwen3-coder
```

Scripted setup still verifies by default. Supply an explicit `--model` and `--no-verify` to skip both discovery and the live test. For noninteractive Codex setup, sign in first.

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
