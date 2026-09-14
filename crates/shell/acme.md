# Acme-style tool interface

An Acme-style interface is a strong fit for agents, but the design should
borrow Acme's model rather than copy its wire semantics literally.

Acme exposes each window as files such as `ctl`, `body`, `event`, `addr`, and
`data`. External programs manipulate the UI with ordinary reads and writes.
That gives an agent tool interface the properties we want: discoverability,
shell composability, inspectability, and no bespoke tool client.

References:

- [Original Acme paper](https://9p.io/sys/doc/acme/acme.html)
- [Acme filesystem manual](https://www.fceia.unr.edu.ar/~hcaste/plan9/man4/acme.html)

## Proposed filesystem

```text
/tools
├── help
├── index
└── search
    ├── help
    ├── ctl
    └── jobs
        └── request-42
            ├── request
            ├── status
            ├── result
            ├── stdout
            ├── stderr
            └── cancel
```

Example usage:

```bash
cat /tools/search/help

printf '%s\n' \
  '{"id":"request-42","query":"Rust 9P servers"}' \
  > /tools/search/ctl

cat /tools/search/jobs/request-42/status
cat /tools/search/jobs/request-42/result
```

This works well for an agent because:

- `find /tools -maxdepth 2` discovers capabilities;
- `cat help` explains a tool at its point of use;
- shell pipelines work naturally;
- every invocation leaves an inspectable record;
- tool implementations and credentials remain outside the sandbox;
- no tool SDK needs to be injected into the agent environment.

## Adaptation for 9P

Acme used 9P, and so does ANSI: the host serves the tool namespace into the
Linux VM over one 9P attachment per participant. 9P has stateful file
identifiers, so a private read/write handle can carry one request from
submission to reply, as `call` does today. The job directories below still
use path-addressed, idempotent operations rather than per-open state, because
guest page caching, interrupted writes, and reconnection after a lost
attachment must neither duplicate nor lose work.

### Caller-generated request IDs

A write cannot conveniently return a generated ID, so the caller supplies one:

```json
{"id":"request-42","query":"Rust 9P servers"}
```

The server deduplicates by ID. If the write is repeated after an interruption,
the tool still runs only once.

The rules are:

```text
same ID + same request      -> return the existing job
same ID + different request -> report a conflict
```

### Immutable request and result files

Once written or produced, these files should not change:

```text
request
result
stdout
stderr
```

Immutable files cooperate much better with client caching than a single
continuously changing `out` file.

### Snapshot status

While the tool is running, `status` can contain:

```json
{"state":"running"}
```

After completion:

```json
{"state":"completed","exit_code":0}
```

A blocking `event` file sounds Acme-like, but client retries, read-ahead,
offsets, and caching make it a poor correctness boundary. An event stream could
be added later for observation, while job paths and status remain authoritative.

### Newline-framed control messages

A client may split one user write into several protocol writes. The server
must assemble bytes by offset and submit only a complete newline-terminated
request. Submission must remain idempotent even if the client repeats an
identical write.

### Errors as data

Filesystem errors should represent filesystem failures. A tool failure should
still produce readable job state:

```json
{
  "state": "failed",
  "error": {
    "code": "RATE_LIMITED",
    "message": "Search provider rejected the request"
  }
}
```

### Explicit cancellation

Cancellation gets its own control file:

```bash
printf 'cancel\n' > /tools/search/jobs/request-42/cancel
```

Cancellation should also be idempotent.

## Lifecycle

```text
write ctl
   │
   ├─ validate and deduplicate
   ├─ create immutable request
   ├─ expose status=running
   └─ execute tool
          ├─ expose result and status=completed
          └─ expose error and status=failed
```

The Acme model is the right product metaphor. Immutable job directories are
the right adaptation for a caching, reconnecting client.

If exact Acme semantics become important, including per-open state and event
streams, 9P's file identifiers make them possible. Path-addressed, idempotent
jobs retain the file-based interface while providing substantially more
reliable behavior.
