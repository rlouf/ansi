# ANSI sessions CLI v1

## Status

This document specifies listing, read-only inspection, renaming, and namespace
deletion of durable ANSI sessions without entering the REPL, dispatching a
model request, or executing a workspace action.

The command family mirrors the existing `%history`, `%show`, `%output`, and
`%request` REPL operations. It additionally exposes committed journal events
and runtime checkpoints for automation.

## Goals

- Let humans and supervising agents list, inspect, rename, and delete stored
  sessions from an ordinary non-interactive process.
- Provide stable structured output that does not require scraping ANSI's
  terminal renderer or a tmux pane.
- Reuse the existing workspace-local session selector and journal projection.
- Distinguish committed history from in-flight or interrupted checkpoints.
- Preserve the store's read-only, deterministic replay guarantees for listing
  and inspection.

## Non-goals

- Detecting whether an ANSI, shell, or tmux process is alive.
- Following output as a live byte stream.
- Resuming, forking, or cancelling a session.
- Securely erasing content-addressed objects or defining store garbage
  collection.
- Replaying provider requests or external effects.
- Reading sessions belonging to a different workspace by default.
- Defining a general query language over content-addressed objects.

## Command surface

The `sessions` namespace uses action subcommands:

```text
ansi sessions list
ansi sessions show SESSION
ansi sessions show SESSION [--turn TURN | --last]
ansi sessions show SESSION (--turn TURN | --last) --output
ansi sessions show SESSION [--turn TURN | --last] --request
ansi sessions show SESSION --events [--after EVENT] [--limit N]
ansi sessions rename SESSION NAME
ansi sessions delete SESSION [--yes]
```

Bare `ansi sessions` remains an alias for `ansi sessions list`. This preserves
the current interface while making the operation explicit beside `show`,
`rename`, and `delete`.

Every command accepts the session-store and JSON options. The CLI-wide
workspace selector may appear before or after the namespace:

```text
ansi [-C PATH | --workspace PATH] \
  sessions [--session-store PATH] [--json] <SUBCOMMAND>
```

`--json` is global within the `sessions` command, so these two forms are
equivalent:

```text
ansi sessions --json show auth-fix --last
ansi sessions show auth-fix --last --json
```

The canonical documentation form places `--json` before the subcommand.

`SESSION` is resolved by full ID, unambiguous short ID, or case-insensitive
workspace-local name using the same resolver as `--resume`, `%switch`, and
`sessions rename`.

`TURN` is the user-visible numbered turn in the selected session lineage.
`EVENT` is the stable workspace event number already stored by the journal
projection. Turn and event numbers are not interchangeable.

## Workspace and store selection

By default, ANSI canonicalizes the current directory and uses it as the
workspace identity. `-C PATH` or `--workspace PATH` selects another workspace
without requiring a shell `cd`; it is a global ANSI option and does not alter
the invoking shell. The default store remains `$HOME/.ansi/sessions.sqlite`.
`--session-store PATH` selects another store but does not bypass workspace
namespacing. It is likewise global across interpreter, session, and store
commands even when documented next to a particular namespace.

Running `list` or `show` must not:

- create a missing store or parent directory;
- allocate a fresh session;
- change the active-session setting;
- update session metadata or recency;
- write a journal event, ref, index, or checkpoint;
- observe or refresh the live filesystem world.

A missing store is equivalent to an empty session catalog for `ansi sessions`
and `sessions list`, but is an unknown-session error for `show`, `rename`, and
`delete`.

## `sessions list`

`list` emits sessions in descending update order with stable ID, optional name,
first-prompt preview, update time, last event, snapshot state, and checkpoint
count. Human output remains compact. JSON output uses a versioned envelope:

```json
{
  "schema": "ansi.session_catalog.v1",
  "workspace_root": "/repo",
  "sessions": [
    {
      "id": "session-01J...",
      "name": "auth-fix",
      "preview": "Investigate the login regression",
      "updated_at_millis": 1787330123000,
      "last_event": 7,
      "snapshot_state": "settled",
      "checkpoint_count": 0
    }
  ]
}
```

An empty catalog succeeds with an empty `sessions` array.

## Session snapshot

Each invocation reads one consistent SQLite snapshot. A concurrent writer may
commit before or after that snapshot; inspection must never combine a new head
with an old event index or otherwise expose a torn projection.

The selected session consists of the lineage from its branch head to the
workspace session root. Events belonging only to sibling forks are excluded.
Shared ancestors appear normally.

ANSI also loads runtime checkpoint refs for the selected session. Checkpoints
contain model invocations prepared before provider dispatch and effect
lifecycle facts committed before external execution. They are not part of the
settled session lineage until the enclosing REPL event commits.

The public snapshot state is:

```text
settled     no runtime checkpoint refs remain
unsettled   one or more runtime checkpoint refs remain
```

`unsettled` deliberately does not mean `running`. The writer may still be
active, may have been cancelled, or may have exited unexpectedly. Process
liveness belongs to the process supervisor, such as tmux or the invoking
shell.

## `sessions show`

With no nested view, `show` prints session metadata followed by the compact
numbered input history. This is the non-interactive equivalent of selecting a
session and running `%history`, with the snapshot state and checkpoint count
added to the header.

```text
$ ansi sessions show auth-fix
session  session-01J...  auth-fix
updated  2m ago
state    settled
head     event 7

1  Investigate the login regression
2  Fix the refresh race and run the focused tests
```

The overview is intentionally compact. Callers select `--turn` or `--last`
when they need the full answer and action presentation; this prevents an
accidental dump of a long session into an agent context.

### Turn projection

`show SESSION --turn TURN` renders the complete recorded input and human-facing
outputs for that numbered turn using the same plain-text semantics as `%show
TURN`. It does not use a pager and emits no ANSI styling when stdout is not a
terminal.

`show SESSION --last` selects the latest numbered turn. It is an error when the
session has no numbered turns. `--turn` and `--last` conflict.

### Command-output projection

`show SESSION --turn TURN --output` renders every captured `Action::Bash`
result associated with the selected turn, including command, outcome, exit
status when present, stdout, stderr, duration, timeout state, and truncation
flags. `--last --output` selects the latest numbered turn. Human output matches
`%output TURN`.

Inherited `!command` and interactive `!` subprocess output was never captured
for the model and cannot be reconstructed. If a turn contains no captured
command result, the command succeeds with an empty `commands` array in JSON
mode and a concise notice in human mode.

### Provider-request projection

`show SESSION --request` selects the most recently prepared provider request in
the committed lineage. `show SESSION --turn TURN --request` selects the latest
attempt for that turn; `--last --request` scopes it to the latest numbered turn.
Human output matches `%request` and `%request TURN`.

The view includes the exact stored provider payload and its provenance; it
does not prepare a new request. A prepared invocation still present only as a
runtime checkpoint is excluded from the default committed request view and is
available through `sessions show SESSION --events`.

If no matching request exists, the command returns a not-found error. It never
falls back to a request from a sibling session.

### Event projection

`show SESSION --events` emits the selected committed lineage in ascending event
order, followed by a separately identified collection of current runtime
checkpoints. It is the diagnostic and automation surface; ordinary status and
result inspection should prefer the overview and turn projections.

`--after EVENT` excludes committed events whose stable event number is less
than or equal to `EVENT`. It does not filter checkpoints, because checkpoints
do not yet have committed event numbers.

`--limit N` limits committed events after `--after` has been applied. The
limit must be non-zero. Checkpoints are always included and do not count
toward the limit. Results remain ordered oldest to newest so a caller can save
the last returned event number as its next cursor.

`--events` conflicts with `--turn`, `--last`, `--output`, and `--request`.
`--after` and `--limit` require `--events`. `--output` requires either `--turn`
or `--last`. `--request` may be used with or without a turn selector.

Human mode prints a compact event summary and checkpoint lifecycle. JSON mode
retains typed payloads. It must not expose SQLite implementation details,
internal ref names, or content-store row identifiers as public API.

## `sessions rename`

`rename SESSION NAME` changes only the workspace-local display name. It uses
the same selector and uniqueness rules as `--resume` and does not change the
stable session ID, branch head, recency, or recorded history.

Successful JSON rename emits:

```json
{
  "schema": "ansi.session_rename.v1",
  "id": "session-01J...",
  "old_name": "auth-fix",
  "name": "login-regression"
}
```

## `sessions delete`

`delete SESSION` is namespace deletion, not secure physical erasure. In one
transaction it removes the selected session's branch-head ref and metadata ref,
clears an active-session setting that points to it, and updates disposable
indexes to the graph still reachable from remaining session heads. The session
immediately disappears from `list`, cannot be selected by `show`, and cannot be
resumed. Its former name becomes available for reuse.

Content-addressed objects are not deleted by this operation. They may be shared
with another session or remain unreachable in the store. A future explicit
`ansi store gc` operation may reclaim objects that are unreachable from every
workspace root, session head, metadata ref, checkpoint, and other retained
provenance root. `sessions delete` must never claim secure erasure or offer a
`--purge` shortcut around reachability analysis.

V1 provides no public restore guarantee. Unreachable object retention protects
the integrity of shared content and separates namespace mutation from garbage
collection; it is not a user-visible trash system. A future restore feature
would require an explicit tombstone root and retention policy rather than
depending on incidental orphaned objects.

Deletion is rejected while the session has runtime checkpoints. The user must
allow the live process to finish or resume the session so ANSI can classify and
recover interrupted effects before removing its namespace.

In a terminal, `delete` prints the resolved name, short ID, last event, and the
namespace-only deletion semantics, then asks for confirmation. `--yes` skips
the prompt. Non-interactive stdin and `--json` require `--yes`; ANSI never
silently interprets end-of-file as confirmation.

Successful JSON deletion emits:

```json
{
  "schema": "ansi.session_deletion.v1",
  "id": "session-01J...",
  "name": "auth-fix",
  "last_event": 7,
  "objects_deleted": 0
}
```

`objects_deleted` is always `0` in v1 and makes the namespace-only behavior
machine-visible.

## JSON representation

`sessions show --json` emits one document, not JSONL. Every successful show
projection uses this envelope:

```json
{
  "schema": "ansi.session_inspection.v1",
  "session": {
    "id": "session-01J...",
    "name": "auth-fix",
    "workspace_root": "/repo",
    "preview": "Investigate the login regression",
    "created_at_millis": 1787330000000,
    "updated_at_millis": 1787330123000,
    "head_event": 7,
    "snapshot_state": "settled",
    "checkpoint_count": 0
  },
  "view": {
    "kind": "history",
    "turns": []
  }
}
```

`view` is a tagged union whose `kind` is one of:

- `history`, with ordered compact turn records;
- `turn`, with one complete recorded turn;
- `command_output`, with ordered captured command results;
- `request`, with one exact stored model invocation and provider request;
- `events`, with ordered committed events and current checkpoints.

Public JSON types must be explicitly versioned projections. The CLI must not
serialize crate-private `ReplLogEntry` or Rust enum layouts directly, because
routine internal refactors must not silently change this interface.

A compact history turn contains at least:

```json
{
  "turn": 2,
  "event": 7,
  "parent_event": 4,
  "input": {
    "kind": "text",
    "text": "Fix the refresh race and run the focused tests"
  }
}
```

A complete turn additionally contains ordered, typed presentation outputs and
the provider-neutral agent journal facts committed by that REPL event. Streamed
assistant deltas may be coalesced into one `assistant_text` field in the public
projection, but the resulting text must exactly match the recorded final
assistant message.

An events view has this shape:

```json
{
  "kind": "events",
  "events": [],
  "checkpoints": [
    {
      "kind": "effect_started",
      "effect_id": "effect-..."
    }
  ],
  "next_after": 7
}
```

`next_after` is the final committed event number returned, or the supplied
`--after` cursor when no committed event was returned. Repeated polling may
return identical checkpoints and callers must treat them as idempotent facts.

## Human output

Human output is deterministic plain text when redirected. On a terminal ANSI
may apply the same restrained styling used by the REPL, but content and line
ordering must not depend on styling.

Inspection never invokes `$PAGER`. A caller that wants paging can pipe the
result explicitly. Diagnostics go to stderr; successful content goes to
stdout.

## Errors and exit status

The existing CLI conventions apply:

- `0` for a successful inspection, including an empty history or command list;
- `1` for a store I/O, validation, corruption, projection failure, rejected
  unsettled deletion, or declined confirmation;
- `2` for invalid syntax, an unknown or ambiguous session selector, an invalid
  cursor, a missing selected turn/request, or missing `--yes` when confirmation
  cannot be requested.

JSON mode writes no partial success document after a fatal error. Errors remain
human-readable on stderr in v1; a future shared CLI error schema may add
machine-readable diagnostics.

## Security and privacy

The session store may contain prompts, source excerpts, command output,
provider payloads, and encrypted reasoning state. Inspection does not redact
these values and must document that its output is as sensitive as the store.

Inspection never prints bearer tokens or transport headers that ANSI does not
store as part of the provider request. Output truncation already recorded by
the runtime remains visible and is never presented as complete output.

## Implementation boundary

Session loading and public projection belong below both the CLI and REPL
renderers. The CLI should not simulate terminal input or instantiate a model to
reuse `%show`. The REPL commands and non-interactive commands should instead
share pure selection and projection helpers, then choose human or JSON
rendering at the frontend boundary.

Loading inspection state performs deterministic journal replay only. It must
not construct `FilesystemWorld`, refresh `KnowledgeState` from disk, recover an
effect, or call a provider.

Rename and delete use explicit store transactions and never instantiate a
model or workspace world. Delete computes reachability for disposable indexes
without deleting content-addressed objects.

## Acceptance criteria

- `ansi sessions show NAME` lists only the selected session lineage.
- `show NAME --turn TURN` and `%show TURN` contain the same recorded input and
  output.
- `show NAME --turn TURN --output` and `%output TURN` expose the same captured
  commands.
- `show NAME --turn TURN --request` returns the exact stored request without
  provider access.
- full, short, and named selectors behave exactly like `--resume`.
- JSON output conforms to `ansi.session_inspection.v1` and is deterministic.
- inspection leaves the database byte-for-byte unchanged when no concurrent
  writer is active.
- inspection does not change session recency or the active-session setting.
- a concurrent committed write is observed atomically on one side of the
  inspection snapshot.
- checkpoint refs produce `snapshot_state: "unsettled"` without claiming
  process liveness.
- sibling-fork events never appear in the selected lineage.
- rename changes only metadata and preserves the stable ID and recency.
- delete requires confirmation, rejects unsettled checkpoints, removes the
  session namespace atomically, and deletes no content-addressed objects.
- deleting one fork preserves shared ancestors reachable from another head.
- missing stores, corrupt stores, invalid turns, and ambiguous selectors return
  the specified exit status and do not panic.
