# call

`call` is the one command that reaches a service: in the VM it is a Bash
script installed in `/usr/local/bin` at startup that operates on the mounted
`/tools` files; in a host shell connected to a session it reaches the same
9P objects through the shell's plugin lease, with no filesystem mount. Both
need Bash and `jq`, carry no provider or credential logic, and preserve
complete results, invocation ids, and journaled recovery.

```sh
call --list
call /tools/web/search --help
call /tools/web/search --schema
call /tools/web/search '{"query":"maintained Rust 9P servers"}'
call /tools/web/search <request.json
call -o search.json --key search-1 web/search '{"query":"9P"}'
```

Syntax: `call [-o FILE] [--force] [--key KEY] [--no-wait] SERVICE [JSON]`.
A relative service name resolves under `/tools`. Options may appear before
or after SERVICE and JSON; `--` ends option parsing, and is needed before a
negative JSON number. `--list` prints the services this session may call.
`--help` on a service prints its help and `--schema` its input schema; read
them before submitting, because the schema carries fixed fields and limits
and `call` inserts no defaults. `--output` aliases `-o`. There are no
service-specific flags. An inline JSON argument takes precedence and leaves
stdin unread; otherwise stdin must supply exactly one JSON value, and
interactive missing input or trailing values are rejected. The service
validates the schema. Framed requests are limited to 64 KiB.

The helper writes one `{id,input}` frame to `SERVICE/call`, reads the
receipt, buffers the blocking `result` into a temporary file, then reads the
terminal `status`. Only a successful result is copied unchanged to stdout.
With `-o`, stdout stays empty: the result is published atomically by a hard
link in the destination directory, so that filesystem must support hard
links, and an existing file, including a symlink, is refused unless `--force`
is given. A failed publication preserves the existing file and reports how
to recover. When stderr is a terminal a successful save prints
`Saved result to FILE` there; redirected stderr stays quiet. Ordinary shell
redirection keeps ordinary shell truncation.

Each call generates a fresh UUID key unless `--key` supplies one. An explicit
key with identical input recovers the same invocation; a different input is
rejected. Success is quiet. After a possibly accepted submission, failures
print the key and any received invocation path on stderr so the request can
be recovered. Retry with the same key and JSON when a receipt was lost; a
fresh call without a key starts a new invocation.

Long-running invocations can be submitted and managed separately:

```sh
invocation=$(call --no-wait --key research web/search '{"query":"9P"}')
call status "$invocation"
call wait "$invocation" -o results.json
call cancel "$invocation"
```

`--no-wait` prints the absolute invocation directory as soon as admission
succeeds. `status` reads its status JSON; `wait` blocks for completion and
delivers only a successful result; `cancel` requests cancellation without
waiting for it. Interrupting `wait` stops only the local wait and cancels
nothing remote.

Exit codes:

- 0: successful result delivered or output file replaced.
- 1: service failed or its outcome is unknown.
- 2: usage or JSON syntax/size validation failed.
- 3: local I/O, protocol, or submission rejection (including service validation).
- 4: service cancelled or local wait interrupted.

Service failure bytes and diagnostics go to stderr, with the invocation path
and key when known. An admission error may surface as a plain filesystem
write error; `call` then points at `--schema` rather than inventing a field
error. Interrupting the helper stops its local reader without writing a
cancellation to the service. Temporary files are removed on handled signals
and errors; SIGKILL or a machine crash can leave one, and atomic replacement
does not promise crash durability. Updating the controller updates the
script on the next VM launch.
