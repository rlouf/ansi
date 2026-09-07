# ansi-plugin

`ansi-plugin` is the pure model of an external-service plugin: a manifest
that maps a small, curated command line onto the tools of one MCP server,
the projection from arguments to a tool call and from a result to text, and
the rule that decides whether a caller may run a command. It performs no
I/O. The host owns the server, the credential, the approval, and the journal.

## Contents

- Manifest parsing and validation from exact YAML bytes, with the plugin's
  identity as the content address of those bytes.
- Curated commands: positional and flag arguments, defaults, integer bounds,
  repeatable flags, fixed input values, and renamed targets.
- A command-line grammar built from the manifest, so `--help` is real.
- Two backends per command: one catalogued tool, or one authenticated HTTP
  request whose URL is a template over the arguments.
- Input validation against the tool's JSON Schema from the server's catalogue.
- Renderers: text, one text field verbatim, table with paging cursor,
  readable conversation, named fields, and a decoded file for a
  caller-chosen path; `--json` for the structured result.
- Permission classes and the one decision rule: a person's own command is
  its own approval; the model needs the matching grant, and sensitive or
  destructive commands return `approval_required`.
- Stable error codes with distinct exit statuses.

## Flow

```rust,ignore
let manifest = ansi_plugin::parse_manifest(&bytes)?;
let planned = ansi_plugin::plan(&manifest, &catalogue, &argv)?;
let Planned::Call(plan) = planned else { /* print help */ };
match ansi_plugin::decide(plan.permission, &grants, source) { /* ... */ }
let result = /* the host performs plan.call */;
let rendered = ansi_plugin::render(&plan, &result)?;
```

## Manifest

```yaml
name: gmail
version: 2
description: Search and read Gmail, download attachments.
skill: SKILL.md
server: {transport: http, url: https://gmailmcp.googleapis.com/mcp/v1}
auth: {provider: google, scopes: [https://www.googleapis.com/auth/gmail.readonly]}
commands:
  search:
    tool: search_threads
    permission: read
    args:
      - {field: query, positional: true}
      - {field: pageSize, flag: limit, kind: int, default: 20, max: 50}
      - {field: pageToken, flag: cursor}
    fixed: {view: THREAD_VIEW_MINIMAL}
    output: {table: [id, date, from, subject], rows: threads, cursor: nextPageToken}
  attachment.download:
    http: {method: GET, url: "https://gmail.googleapis.com/gmail/v1/users/me/messages/{messageId}/attachments/{id}"}
    permission: read
    args:
      - {field: messageId, positional: true}
      - {field: id, positional: true}
    output: {file: data, encoding: base64url, flag: output}
```

An argument is named for the tool's input field or the URL placeholder it
fills. Positional arguments take their order from the list; a flag argument
is `--<field>` in kebab case unless `flag` names it. Dotted command names
become nested subcommands: `thread.get` is run as `gmail thread get`.
`--json` and `--account` are accepted by every command and are not
declared. `version` is `2`.
