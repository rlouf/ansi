# ansi-plugin

Plugins package server configuration, authentication, tool permissions, input
restrictions, and optional help. They do not generate commands or render results.
The host exposes their tools through its shared filesystem service runtime.

```yaml
name: example
version: 3
description: Search an external service.
server: {transport: http, url: https://example.test/mcp}
auth: {provider: mcp, scopes: [read]}
tools:
  search:
    permission: read
    input_schema:
      type: object
      properties:
        query: {type: string}
        mode: {const: safe}
      required: [query, mode]
      additionalProperties: false
```

`input_schema` restricts the remote tool schema; it defaults to `true`. A tool
may have several policy entries when different input shapes need different
permissions. Only policies allowed by the caller's grants contribute to the
mounted schema. Unknown remote tools are not implicitly authorized.

```rust
use ansi_plugin::{parse_manifest, decide, Decision, Grants, Permission, Source};
let manifest = parse_manifest(br#"
name: example
version: 3
description: Search.
server: {transport: http, url: https://example.test/mcp}
auth: {provider: mcp, scopes: [read]}
tools:
  search: {permission: read}
"#)?;
let policy = &manifest.tools["search"][0];
assert_eq!(decide(policy.permission, &Grants::new([Permission::Read]), Source::Model), Decision::Allowed);
# Ok::<(), ansi_plugin::ManifestError>(())
```

Version-two manifests remain readable: their MCP commands are converted into
tool policies, retaining fixed values, allowed fields, required arguments, and
integer bounds. CLI flags, defaults, output formatting, and HTTP-only commands
are not exposed. New manifests use `tools`; mixing it with `commands` is rejected.

The crate performs no I/O. Connections, credentials, caller identity, invocation
IDs, cancellation, journaling, and content storage belong to the host.
