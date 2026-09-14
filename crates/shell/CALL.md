# call

`call` is a Bash script installed in `/usr/local/bin` at VM startup. It uses
`jq` and the existing filesystem protocol; it has no provider or credential
logic. Updating the controller updates the script on the next VM launch.

```sh
call /tools/web/search '{"query":"maintained Rust 9P servers"}'
call /tools/web/search <request.json
call -o search.json --key search-1 /tools/web/search '{"query":"9P"}'
```

Syntax: `call [-o FILE] [--key KEY] SERVICE [JSON]`.
Options may appear before or after SERVICE and JSON; `--` terminates option parsing.
Use `--` before negative JSON numbers. `--help` prints usage, examples, and recovery
semantics to stdout without accessing a service. `--output` aliases `-o`.
There are no service-specific flags. An inline JSON argument takes precedence
and leaves stdin unread. Otherwise stdin must supply exactly one JSON value;
interactive missing input and trailing values are rejected. The service remains
responsible for schema validation. Framed requests are limited to 64 KiB.

The helper writes one `{id,input}` frame to `SERVICE/call`, reads the receipt,
and buffers the blocking `result` into a temporary file. It then reads terminal
`status`. Only successful results are copied unchanged to stdout. With `-o`,
stdout stays empty: a temporary file in the destination directory replaces the
destination atomically after success. Relative paths use the working directory.
Ordinary shell redirection has normal shell truncation behavior.

Each call generates a fresh UUID key unless one is supplied. An explicit key
and identical input recover the same invocation. A different input is rejected.
Success is quiet. After a possibly accepted submission, failures include the key
and any received invocation path on stderr so the request can be recovered.

Exit codes:

- 0: successful result delivered or output file replaced.
- 1: service failed or its outcome is unknown.
- 2: usage or JSON syntax/size validation failed.
- 3: local I/O, protocol, or submission rejection (including service validation).
- 4: service cancelled or local wait interrupted.

Service failure bytes and diagnostics go to stderr. Interrupting the helper
stops its local reader, without writing cancellation to the service. Temporary
files are removed on handled signals and errors. SIGKILL or a machine crash can
leave temporary files; atomic replacement does not promise crash durability.
