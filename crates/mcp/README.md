# ANSI MCP client

`ansi-mcp` owns the existing Streamable HTTP connection, initialization,
paginated tool discovery, calls, and connection shutdown. It builds on `rmcp`;
it does not implement a second MCP stack or add new transports.

Callers supply a bearer token or a credential-aware HTTP client. Credential
storage, OAuth setup, authorization policy, sessions, and journaling remain
host responsibilities.

`list_tools` returns native MCP tool descriptions, preserving schemas,
annotations, and metadata. `call_tool` returns the complete `CallToolResult`,
including non-text content, structured content, metadata, and `is_error`.
Tool-level errors remain results; transport and JSON-RPC failures return
`McpError`, whose classification does not depend on plugin or CLI types.

The existing host `mcp` module is a compatibility adapter for plugins: it maps
error classifications, projects discovery into `ToolCatalogue`, and preserves
the established text/JSON rendering behavior. New protocol consumers can use
this crate directly without depending on those presentation choices.
