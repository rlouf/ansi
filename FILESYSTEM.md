# Filesystem services

The architectural direction is in [PROTOCOL.md](PROTOCOL.md) and the 9P agent
interface in [observations.md](observations.md). This slice implements
transport-independent service contracts and runtime command execution. Service
submission over a mounted namespace, sessions, and OS-enforced process
isolation are not implemented yet.

## Boundaries

- `ansi-filesystem` defines `Service`, request observers, per-open exchanges,
  and an explicitly mounted namespace. It has no dependencies and serves no
  transport of its own; `crates/ninep` serves the host's 9P views.
- `src/host/filesystem` decodes operation arguments and binds an authorized
  workspace to the runtime. It owns no worker or persistence machinery.
- `src/host/runtime/exec.rs` admits work through Dispatch, records input/output
  objects in the existing CAS, and uses the runtime's existing claim, heartbeat,
  cancellation, and completion paths. It calls `ansi-executor` for subprocesses.

For this migration step, exec uses a reserved `__ansi_exec` queue target and the
existing session-message admission transaction. These records consequently
appear in session projections. Generalizing admission beyond agent turns is a
follow-up; there is no separate filesystem scheduler or database.

## Runtime execution contract

The exchange buffers arguments until a first read, returns immutable reply
bytes, and permits reuse after EOF. Runtime request identity is scoped to the
canonical workspace path. Reusing an identity with identical arguments recovers
accepted work; different arguments fail. Accepted commands use the existing
dispatch, CAS, cancellation, and completion paths. A lost lease after execution
has started is reported as uncertain and does not automatically repeat the
command.

## Validation

```sh
cargo test -p ansi-filesystem
cargo test --lib filesystem_exec
```

## Next steps

- [x] Transport-independent service contracts and exchange lifecycle.
- [x] Exec acceptance, CAS results, explicit cancellation, and recovery through
  the existing runtime.
- [x] Real subprocess tests and transport-independent exchange tests.
- [ ] Expose service execution through the 9P namespace and test cache
  visibility, retries, and restart behavior.
- [ ] Generalize durable admission so exec is not represented as an agent turn.
- [ ] Move current shell callers onto the same domain operation while preserving
  plugin leases, staged human execution, child jobs, and shell history.
- [ ] Add session operations and event streams, then another independent service.
- [ ] Define OS isolation, stdin/environment capabilities, large-output access,
  operation deadlines, and mount revocation.
