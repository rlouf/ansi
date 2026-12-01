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
    agents/
      help
      new
      self/          # this session: config.json, status, ctl, events, turns/N/
      <child>/       # the same shape for each child it admitted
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

The tree is bound twice. On the private socket, forwarded into the VM, a
connection attaches at the root and walks to the actor whose unguessable name
it was given; the root cannot be listed, so the name is the credential, and a
plugin lease's token is a second name of its session's actor. On the runtime's
own socket a connection attaches by session id, which the host resolves, or at
the root as a trusted client. Neither pathnames nor 9P user names authenticate
a caller; the host binds a service instance to each actor, and the guest cannot
name a different session in its input.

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

ANSI mounts web search for Codex Responses models, the tools of installed
plugins, and the session's `agents/` directory this way. Credentials never
enter the VM. Admission is
journaled before execution, and completion before publishing the result. Inputs
and results live in the existing content-addressed object store; journal events
reference their addresses. Bash can filter results without sending the full
result to the model. Reissuing a key after a runtime restart restores its retained
result; an admission with no completion reports an unknown outcome and is not
replayed. Invocation directories are restored on demand by reissuing the key.

The host keeps one provider and one VM per runtime. Workspaces remain ordinary
host directories. Agent management and MCP adapters are not implemented here.
Execution and persistence belong to the host service, not to this transport.

```sh
cargo test -p ansi-ninep
cargo clippy -p ansi-ninep --all-targets -- -D warnings
```
