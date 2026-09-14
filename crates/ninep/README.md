# ANSI 9P provider

`ansi-ninep` serves actor views and host-provided services over a private Unix
socket. It reuses the pinned `rs9p` wire codec, with concurrent request dispatch
so blocking result reads do not hold up unrelated requests or flushes.
`ansi-shell` supplies the shared VM, mounts, and Bash execution.

```text
/
  p-ID/
    help
    self
    skills/help
    tools/
      help
      web/search/
        help
        input.schema.json
        call
        <invocation-id>/
          input
          status
          result
          ctl
```

The broker mounts this root once and binds only the selected actor subtree into
each session. The shared attachment itself is privileged: neither pathnames nor
9P user names authenticate a caller. The host binds a service instance to each
authorized actor; the guest cannot supply a different session ID in the input.
The broker mount and its socket must remain inaccessible to agent processes.

The VM's `call` command wraps this protocol without changing it:

```sh
call /tools/web/search '{"query":"9P filesystem services"}'
call -o /workspace/search.json --key search-1 /tools/web/search <request.json
```

See [the command contract](../shell/CALL.md) for output and recovery behavior.

A read-only open of `call` returns help. A writable open allocates nothing.
Writing one complete JSON line admits an invocation; reading the same handle
returns its path. Close the handle after reading the receipt. Requests are
bounded to 64 KiB and carry an idempotency key:

```sh
exec 3<> /tools/web/search/call
printf '%s\n' '{"id":"search-1","input":{"query":"9P filesystem services"}}' >&3
read -r invocation <&3
exec 3>&-
jq '.metadata.sources' "$invocation/result"
```

Reusing the key with the same input recovers the invocation; changing the input
is rejected. `result` blocks until completion, then returns a JSON document and
EOF. Cancelling a read or closing the receipt handle does not cancel the work.
Write `cancel` followed by a newline to `ctl` to request cancellation. Status and
result reads are stable within an open handle. Synthetic files report size zero;
read them to EOF rather than using their stat size. Linux mounts use `cache=none`.

ANSI currently mounts web search for Codex Responses models, reusing its existing
host web client and authentication. Credentials never enter the VM. Admission is
journaled before execution, and completion before publishing the result. Inputs
and results live in the existing content-addressed object store; journal events
reference their addresses. Bash can filter results without sending the full
result to the model. Reissuing a key after a runtime restart restores its retained
result; an admission with no completion reports an unknown outcome and is not
replayed. Invocation directories are restored on demand by reissuing the key.
There is currently a limit of 128 retained invocations per live session.

The host keeps one provider and one VM per runtime. Workspaces remain ordinary
host directories. Agent management and MCP adapters are not implemented here.
Execution and persistence belong to the host service, not to this transport.

```sh
cargo test -p ansi-ninep
cargo clippy -p ansi-ninep --all-targets -- -D warnings
```
