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
    context/
      help
      status, pins               # read-only TSV views
      current.json, pins.json
      compact, restore, pin, unpin  # executable #!/run/ansi-invoke stubs
      ctl                        # raw JSONL control file
    events/
      help
      publish, wait, cancel      # executable #!/run/ansi-invoke stubs
    sessions/
      help
      spawn, send, cancel, answer # executable #!/run/ansi-invoke stubs
      new                        # raw JSONL admission control
      self/                      # this session: config.json, status, ctl, events, turns/N/
      <child>/                   # the same shape for each child it admitted
    tools/
      help
      web/search                 # executable #!/run/ansi-invoke stub
    .actions/
      <group>/<name>/
        action.json
        call
        <invocation-id>/
          input, status, result, ctl
```

The tree is bound twice. On the private socket, forwarded into the VM, a
connection attaches at the root and walks to the actor whose unguessable name
it was given; the root cannot be listed, so the name is the credential, and a
plugin lease's token is a second name of its session's actor. On the runtime's
own socket a connection attaches by session id, which the host resolves, or at
the root as a trusted client. Neither pathnames nor 9P user names authenticate
a caller; the host binds a service instance to each actor, and the guest cannot
name a different session in its input.

Executable stubs invoke `/run/ansi-invoke` directly as a shebang interpreter:

```sh
/tools/web/search --query "9P filesystem services"
/tools/web/search --ansi-output /workspace/search.json --ansi-key search-1 --ansi-input - <request.json
/context/compact --components b3:... --summary "Tests pass"
/sessions/spawn --objective "Check tests"
/events/publish --type build.done --payload '{"ok":true}'
```

See [spec/namespace-v1.md](../../spec/namespace-v1.md) for the full namespace
and invocation contract.

Under `/.actions/<group>/<name>/`, `action.json` declares the tool's schema and
metadata, and `call` accepts one complete JSON line (bounded to 64 KiB) with an
optional idempotency `key` and `input` payload. Synchronous built-in commands (`/context/*`, `/sessions/*`, `/events/*`) return their JSON result
immediately on the same handle; asynchronous external tools (`/tools/*`) return
an invocation path whose `result` blocks until completion and whose `ctl`
accepts `cancel\n`. Reusing an idempotency key with the same input recovers the
invocation; changing the input is rejected. Status and result reads are stable
within an open handle. Synthetic files report size zero; read them to EOF rather
than using their stat size. Linux mounts use `cache=none`.

ANSI mounts web search for Codex Responses models, the tools of installed
plugins, and the session's `context/`, `events/`, and `sessions/` commands this
way. Credentials never enter the VM. External tool admission is journaled before
execution, and completion before publishing the result. Inputs and results live
in the existing content-addressed object store; journal events reference their
addresses. Bash can filter results without sending the full result to the model.
Reissuing a key after a runtime restart restores its retained result; an
admission with no completion reports an unknown outcome and is not replayed.
Invocation directories are restored on demand by reissuing the key.

The host keeps one provider and one VM per runtime. Workspaces remain ordinary
host directories. Agent management and MCP adapters are not implemented here.
Execution and persistence belong to the host service, not to this transport.

```sh
cargo test -p ansi-ninep
cargo clippy -p ansi-ninep --all-targets -- -D warnings
```
