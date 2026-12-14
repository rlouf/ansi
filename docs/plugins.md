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

## Web search

When using a `codex-responses` model profile, ansi automatically mounts `/tools/web/search` inside the VM (routed through your host credentials), so agents can search the web without giving the VM general internet access.

---

**Next:** Create reusable agents, skills, hooks, and scheduled workflows in [Custom Agents, Skills & Automation](agents-and-automation.md).
