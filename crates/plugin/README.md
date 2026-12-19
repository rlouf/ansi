# ansi-plugin

Plugins package an MCP endpoint, tool permissions, optional authentication
overrides, declarative webhooks, supervised event listeners, and optional help.
The MCP server supplies its own tool schemas at discovery time; the host mounts
authorized tools through its shared filesystem service runtime and serves
webhooks and listeners through its `[http]` bridge.

```yaml
name: example
version: 1
description: Search an external service.
mcp: https://example.test/mcp
tools:
  search: read
  create_item: write
```

When `auth` is omitted on an `mcp` plugin, it defaults to standard MCP OAuth
discovery. Override `auth` only when using a named provider (such as `google`),
narrowing `scopes`, or naming an `identity` tool.

```rust
use ansi_plugin::{parse_manifest, decide, Decision, Grants, Permission, Source};
let manifest = parse_manifest(br#"
name: example
version: 1
description: Search.
mcp: https://example.test/mcp
tools:
  search: read
"#)?;
let permission = manifest.tools["search"];
assert_eq!(decide(permission, &Grants::new([Permission::Read]), Source::Model), Decision::Allowed);
# Ok::<(), ansi_plugin::ManifestError>(())
```

A plugin may declare any non-empty combination of `mcp` + `tools`, `webhook`
(declarative inbound HTTP endpoint at `POST /hooks/<name>`), and `listener`
(supervised background bridge process; set `http: true` to reverse-proxy
`/hooks/<name>/*` instead of using declarative `webhook`).

Installed MCP plugins can declare [call hooks](../../docs/plugins.md#mcp-call-hooks)
to check a request before dispatch or withhold its result before journaling.
They can also name a [policy](../../docs/plugins.md#policies) for the runtime's
guard. A runtime without a guard does not mount such a plugin.

The crate performs no I/O. Connections, credentials, caller identity, invocation
IDs, cancellation, journaling, and content storage belong to the host.
