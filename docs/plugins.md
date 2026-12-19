# Plugins & External Tools (MCP)

Plugins connect your agents to external services — issue trackers, email, documents, databases, internal APIs, or any [Model Context Protocol (MCP)](https://modelcontextprotocol.io) server — without exposing credentials to the VM or bloating every prompt with tool schemas.

## Why plugins work differently in ansi

In most harnesses, adding two or three MCP servers injects dozens of JSON tool definitions into *every single model turn*, eating context tokens and returning raw megabyte payloads straight into chat history. And local credentials often live in the same environment where the agent executes commands.

In **ansi**:
- **Credentials stay on your host.** OAuth tokens, bearer tokens, and environment variables never enter the Linux VM.
- **Tools appear as ordinary commands.** Granted tools are mounted inside the VM at `/tools/<plugin>/<tool>`. The agent reads `/tools/<plugin>/help` only when needed and runs tools just like any Unix command:

  ```sh
  /tools/linear/list_issues --team ENG | jq '.[0:5]'
  ```

- **Big responses stay out of context.** Because tools are shell executables, the agent can filter results with `jq`, `rg`, or save them to `/tmp` instead of dumping entire payloads into the model window.
- **Per-agent least privilege.** You decide which tools are `read` vs `write` when configuring a plugin, and each custom agent declares exactly which plugins and permission classes it is allowed to use. Unpermitted tools aren't even mounted.

## Adding any MCP server (zero YAML)

Use `ansi plugins add` to connect any remote **HTTP MCP** server or local **stdio MCP** server interactively — no hand-written config required.

### Remote HTTP MCP server

```sh
# Auto-detects auth (OAuth, bearer, header, or none), discovers tools,
# and opens an interactive tool & permission picker:
ansi plugins add https://mcp.example.com/mcp

# Or pick a name and preset non-interactively:
ansi plugins add linear https://mcp.linear.app/mcp --read-only
ansi plugins add my-api https://api.example.com/mcp --auth bearer
```

### Local stdio MCP server

Put the host-side server command after `--`, and list any host environment variables to forward with `--env`:

```sh
ansi plugins add postgres --env DATABASE_URL -- npx -y @modelcontextprotocol/server-postgres
```

The stdio server runs on the host (where `DATABASE_URL` lives), while the agent inside the VM only sees the allowed commands under `/tools/postgres/`.

> **Project vs global plugins:** By default, plugins install globally under `~/.ansi/plugins/`. Pass `--project` to write an HTTP plugin under `./plugins/<name>` so your team shares the definition in git. *(For security, project-scoped stdio plugins require an explicit `ansi plugins install ./plugins/<name>` before executing commands on your host.)*

## Installing a local manifest

ansi ships without default plugins. If you already have a plugin definition, pass the directory containing `plugin.yaml` or the path to a YAML manifest.

```sh
ansi plugins install ./plugins/my-api
ansi plugins install ./my-api.yaml --no-connect
```

ansi copies the manifest to `~/.ansi/plugins/<name>/` and connects the plugin if needed. Use `--no-connect` to defer that step until you run `ansi plugins connect <name>`.

For manifests that use `auth.provider: google`, supply your Google OAuth client via `ANSI_GOOGLE_CLIENT_ID` and `ANSI_GOOGLE_CLIENT_SECRET` or `~/.ansi/oauth/google.json` with `client_id` and `client_secret`.

## Managing tools, accounts & health

### Inspect and adjust permissions

```sh
ansi plugins list                          # Installed plugins and auth status
ansi plugins show linear                   # Enabled tools, permissions, accounts
ansi plugins show linear --all             # Also query disabled tools on the server
ansi plugins configure linear              # Interactive picker to enable/disable tools
ansi plugins configure linear --allow create_issue:write
ansi plugins configure linear --deny delete_issue
ansi plugins configure linear --read-only  # Restrict to read-only tools
ansi plugins configure linear --prune      # Remove tools no longer on the server
```

### Run live health checks

```sh
ansi plugins doctor          # Check auth, connectivity, and tool drift for all plugins
ansi plugins doctor linear
```

### Manage credentials and multiple accounts

```sh
ansi plugins connect linear
ansi plugins connect linear --account work@example.com --default
ansi plugins connect my-api --token "$API_TOKEN"
printf '%s' "$API_TOKEN" | ansi plugins connect my-api --token-stdin

ansi plugins accounts linear
ansi plugins default linear work@example.com
ansi plugins disconnect linear
ansi plugins remove linear
```

Removing a plugin keeps its OAuth accounts connected. To disconnect an account after removal, use the provider key printed by `ansi plugins remove`.

## Granting plugins to custom agents

The built-in interactive agent can use any ready installed plugin. Declared agents in `agents/*.md` start with **no plugin access** unless you explicitly grant permissions in their YAML frontmatter:

```yaml
---
name: Triage
description: Summarizes incoming Linear issues.
plugins:
  linear: [read]
---
Check new issues and draft a daily summary.
```

Permission classes are `read` and `write`. Changing grants takes effect cleanly without leaking credentials into the VM.

## What a server learns about the caller

Every `tools/call` that ansi sends names the session it comes from, in the request's `_meta` under the `ansi` key:

```json
{
  "method": "tools/call",
  "params": {
    "name": "create_comment",
    "arguments": {"issue": "REM-12", "body": "..."},
    "_meta": {
      "ansi": {
        "session_id": "agent/liaison/evt-41",
        "agent": "liaison",
        "revision_id": "b3f0...",
        "root_session_id": "agent/liaison/evt-41"
      }
    }
  }
}
```

| Field | Meaning |
| --- | --- |
| `session_id` | The session making the call. Always present. |
| `agent` | The declared agent's slug. Absent when a person calls from their own shell. |
| `revision_id` | The project revision the session runs under: the agent's own, or for a person's session the revision the runtime serves when the session opens. |
| `root_session_id` | The session at the root of the delegation tree; equal to `session_id` when the session was not delegated. |

HTTP servers also receive the same values as headers, so a proxy can read them without parsing the body: `Ansi-Session-Id`, `Ansi-Agent`, `Ansi-Revision-Id` and `Ansi-Root-Session-Id`. Stdio servers get `_meta` only.

The host sets these values. The model cannot set or change them: a `_meta` member in a tool's arguments is dropped before the call is sent, and an `Ansi-*` header configured on a plugin's connection is replaced on calls and removed from every other request. A server or a guard in front of one can therefore scope a policy, an approval or a budget to a session, an agent or a delegation tree.

## MCP call hooks

An installed plugin can check a mounted tool call on the host while using an
unmodified HTTP or stdio server. For example, check whether a session still
owns a request, then check again when a slow read finishes. Add either or both
hooks alongside `mcp` and `tools` in `plugin.yaml`.

```yaml
hooks:
  before-call: [check-request, authorize]
  after-call: [check-request, release]
  env: [REQUEST_DB]
```

Review the command before running `ansi plugins install ./plugins/example`.
Hooks run as the host user. A workspace manifest alone cannot enable them.
Install the executable separately on the runtime's `PATH` or in the installed
plugin directory. The installer copies only the manifest and optional help.
Use a single executable name or an argument list. ansi starts the program
directly in the installed plugin directory, with `PATH`, `HOME` and the named
host variables that are set. The server's `mcp.env` list is independent.

Read **one JSON object** from stdin through EOF. The host supplies the same
caller fields described above, or `null` for a call without a session. The
arguments exclude the reserved `_meta` field.

```json
{
  "phase": "before-call",
  "plugin": "example",
  "tool": "search",
  "arguments": {"query": "release notes"},
  "caller": {"session_id": "s1", "root_session_id": "s1", "agent": "liaison", "revision_id": "b3f0"},
  "context": null,
  "result": null
}
```

Write `{"allow":true}` or `{"allow":false}` to stdout and exit successfully.
The before hook may include a private JSON value, for example
`{"allow":true,"context":{"request":"r7"}}`. Only the matching after hook
receives it. The server, agent and journal never see this context.

* `before-call` runs after normal permission and schema checks. A veto
  prevents dispatch. Hooks cannot grant access or rewrite a call.
* `after-call` receives the same call with the phase changed, the saved
  `context` (default `null`) and the MCP `result`, including tool errors.
  A veto withholds the result from both the agent and the journal.
  **The remote action may already have completed.** Check writes before dispatch.
* Missing executables, unsuccessful exits, invalid decisions, output over
  16 KiB or a timeout of five seconds per hook produce `permission_denied`.
  Hook diagnostics stay private. Local cancellation also stops a pending hook.
* Hooks apply to mounted tool invocations. Discovery and connection checks
  run independently. A transport failure has no result to check, so ansi
  skips the after hook and suppresses remote diagnostics when one is configured.

## Policies

A manifest can name a policy that governs every call to the plugin's tools.

```yaml
policy: policy.rbr
```

The path is relative to the installed plugin directory and cannot leave it.
Put the policy there yourself. `ansi plugins install` copies only the manifest
and optional help. Agents run in the VM and cannot write to that directory.
A workspace manifest cannot name a policy, because the agents it would govern
can edit workspace files.

ansi does not read the policy. A runtime built with a policy guard loads and
enforces it. A runtime without a guard, which includes the released binaries,
refuses to mount the plugin and gives the reason in the session's
`/tools/help`. Its tools never run unguarded.

With a guard:

* The guard loads the policy each time the plugin is mounted, together with
  the tools the manifest authorizes and their schemas. A policy that does not
  load leaves the plugin unmounted.
* The guard decides each call after grants, schema checks and the
  `before-call` hook. It sees the same caller fields as a server does, and
  the database that journals the caller's session, so a guard that keeps
  state on disk can keep it per runtime. A call it stops never reaches the
  server. The agent receives the policy's
  message with one of three codes: `policy_denied`, `approval_required` when
  a person must approve first, or `policy_unavailable` when the policy could
  not decide.
* The guard is told how every call it permitted ended: the result, a tool
  error, or nothing known when the transport failed or the call was
  cancelled. An `after-call` hook can withhold a result from the agent, but
  not from the guard.

* The journal names each decision. The call's `ansi.action.finished` event
  carries `policy`, with the decision (`permitted` or one of the three codes)
  and the record the guard chose to publish, such as the policy's digest and
  the rule that spoke. The agent does not see the record.

The interface is `CallGuard` and `CallPolicy` in
[`ansi-host`](../crates/host/src/namespace/services/mcp/guard.rs).

### Building a runtime with a guard

ansi depends on no policy engine, so its own build needs nothing beyond this
repository. To enforce policies, build the runtime from a crate of your own
that links the engine. Name the binary `ansi-runtime`.

```toml
[dependencies]
ansi = { git = "https://github.com/rlouf/ansi", rev = "..." }

[[bin]]
name = "ansi-runtime"
path = "src/main.rs"
```

```rust
fn main() -> std::process::ExitCode {
    let guard = std::sync::Arc::new(my_engine::Guard::new());
    // The first guard named for a process stays. Stop if it is not this one.
    if let Err(error) = ansi::host::configure_call_guard(guard) {
        eprintln!("error: {error}");
        return std::process::ExitCode::FAILURE;
    }
    ansi::runtime_main()
}
```

Install the binary beside `ansi`, in place of the released `ansi-runtime`.
The `ansi` command starts its sibling for every command that needs the
workspace, so sessions, scheduled agents and `ansi runtime serve` all run
with the guard. The engine is compiled with the features ansi sets on
`serde_json`: `arbitrary_precision` and `preserve_order`. See the
[allow-list example](../crates/ansi/examples/guarded_runtime.rs) for a
complete binary.

## Web search

When using a `codex-responses` model profile, ansi automatically mounts `/tools/web/search` inside the VM (routed through your host credentials), so agents can search the web without giving the VM general internet access.

---

**Next:** Create reusable agents, skills, hooks, and scheduled workflows in [Custom Agents, Skills & Automation](agents-and-automation.md).
