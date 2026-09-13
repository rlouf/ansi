# ANSI 9P provider

`ansi-ninep` serves a passive actor filesystem over a private Unix socket using
the pinned `rs9p` transport already tested by the shell prototype. ANSI owns the
provider; `ansi-shell` supplies the VM, mount, and Bash execution.

```text
/
  p-ID/
    help
    self
    skills/help
    tools/help
```

The host may add actor views after the guest attaches. The shell mounts this
root once and binds only the selected actor directory into each session.
All current files are immutable and read-only, including through a writable
kernel mount. Names are host-assigned; a client-provided pathname or 9P user
name is not actor authentication.

The host starts one provider and one VM per runtime, lazily on first use, and
keeps per-session Bash state across model turns. Provider and controller stop
with the owning runtime. Workspaces remain ordinary host directories.

This slice does not implement `call`, agent management, or tool persistence.
Those operations belong to ANSI's runtime/service layer, not to the shell
runner. The older `ansi-filesystem` exchange executes on read and is not used
as the new keyed `call` protocol. No second execution scheduler or journal is
introduced here.

Before writable services are exposed, replace the shared-attachment identity
assumption with a trusted actor binding. The pinned rs9p server also serializes
requests per connection; blocking results require cancellable concurrent
request dispatch so they cannot block unrelated reads or flushes.

```sh
cargo test -p ansi-ninep
cargo clippy -p ansi-ninep --all-targets -- -D warnings
```
