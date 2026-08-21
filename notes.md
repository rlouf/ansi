# Content-addressed session storage

Status: implemented as SQLite session-store format 3.

The content-addressed store sits underneath the canonical session event graph
rather than replacing it. Runtime code continues to use typed Rust values;
canonical encoding and generic object envelopes belong at the persistence
boundary. The store is one transactional SQLite database, not a loose-files
blob store.

## 1. Introduce objects, derivations, and refs

Add a small storage vocabulary:

```text
Object      immutable typed payload identified by its content
Derivation  immutable explanation of how an output was produced
Ref         mutable name pointing at an immutable object
```

Create domain-specific identifier newtypes for objects and derivations. Mint
full BLAKE3 addresses from versioned, domain-separated canonical bytes. Define
one canonical encoding and pin it with golden test vectors so field ordering,
number formatting, and schema changes cannot silently alter identity.

The initial SQLite schema should contain immutable objects, derivations and
their ordered inputs, and named refs. Inserts are idempotent. Reads and imports
must recompute and verify addresses. Keep schema version and creation metadata
outside identity-bearing bytes.

Do not replace `Action`, `Observation`, `ConversationMessage`, or other runtime
types with stringly typed graph values. Serialize those types into versioned
object schemas only when crossing the storage boundary.

## 2. Record prompt provenance as an object graph

Represent every exact model invocation as a prompt object linking separately
addressed components:

```text
system prompt
conversation prefix
model tool definitions
ActionContract + workspace revision
provider request options
        -> prompt request
        -> model response
        -> tool call
        -> observation
```

Record derivations for prompt compilation, model response projection, tool
lowering, capability or action execution, and knowledge refresh. Provider-only
continuation state remains part of the relevant assistant-response object but
does not become authoritative semantic knowledge.

`%context` renders the exact compiled components that would form the next
invocation without mutating the session. Every completed invocation persists
its exact prefix, system prompt, model surface, contract, request metadata,
response, calls, lowered actions, and observations as linked objects and
derivations. Prompt inspection, component-level diff, and replay by object id
can be added later; creating and inspecting provenance must never invoke a
model.

## 3. Content-address repeated heavy values

Move repeated or potentially large values out of `SessionEvent` deltas and
checkpoints first:

- conversation messages and provider continuation items;
- `ActionContract` and compiled model tool definitions;
- actions and authoritative observations, including file and command output;
- durable `ReplOutput` payloads;
- checkpoint manifests.

Session deltas and checkpoints should become small manifests of object ids.
Componentize checkpoints rather than storing each complete snapshot as one
opaque blob; otherwise a one-message change would still duplicate the whole
snapshot. Preserve power-of-two checkpoints initially and measure restore cost
before changing their cadence.

Deduplication is a storage property, not an execution cache. Never reuse model,
Bash, edit, write, or other effectful results merely because their inputs have
the same addresses. Pure compilation products may be cached later if their
complete inputs and implementation version are part of the key.

## 4. Make branch heads atomic refs

Store each parent-linked session event as an immutable object and point named
session refs at event ids:

```text
session/main   -> event object id
session/fork-3 -> event object id
```

Move a branch ref with compare-and-swap semantics: the write supplies the head
it observed and the requested new head. A stale writer receives a conflict
instead of silently discarding another append. Forking creates a new ref at an
existing event; switching changes only the active ref selected by the frontend.
Branch-local prompt numbers remain derived from event ancestry and are not
part of global storage identity.

Commit all objects, derivations, the new event, and the ref move in one SQLite
transaction. A failed transaction must leave neither an advanced branch head
nor a partially durable turn.

## 5. Append instead of rewriting the CBOR store

Whole-file CBOR persistence is replaced by incremental SQLite appends. One turn
writes only previously unseen objects, its derivations, one session-event
object, and one branch-ref update. Startup restores the selected head by finding
the nearest checkpoint and replaying later delta manifests.

Format 3 includes a one-time importer for version-2 CBOR stores. It retains the
old file with a `.v2.cbor` suffix and validates restoration before replacing it.
Tests cover transaction rollback, stale writers, verified reads, corruption,
fork/switch restoration, legacy import, and deduplication of repeated contracts
and tool definitions.

Garbage collection is a later, explicit operation. It should mark from all
session refs and other retained roots, traverse event and object links, and
only then sweep unreachable objects. Hash-chain notarization, remote stores,
and automatic model-result memoization are outside this plan.
