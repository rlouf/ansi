# Contracts

What ansi promises to anything outside one build of it: stored data a later
build must read, and protocols another process speaks. Each contract has a
name that includes its version, a normative document, and test vectors or a
test that holds the code to it. Everything not listed here is internal and
may change in any commit.

| Contract | Document | Held by | Where the version appears |
|---|---|---|---|
| `substrate-v0`: canonical JSON and BLAKE3 addresses | [substrate-v0.md](substrate-v0.md) | `vectors/substrate/`, shared with the Python implementation | in every `b3:` address, implicitly: the bytes hashed are defined here |
| `journal-v0`: events, payload identity, the hash chain | [journal-v0.md](journal-v0.md) | `vectors/journal/` | the leading `0` of every chain value, §4 |
| `ansi-namespace-v0`: legacy 9P tree | [namespace-v0.md](namespace-v0.md) | superseded by `ansi-namespace-v1` | the `version` file at the root and in every session |
| `ansi-namespace-v1`: uniform resource and typed-action 9P tree | [namespace-v1.md](namespace-v1.md) | `vectors/namespace/tree.json` and `vectors/namespace/sessions.json`, checked against a live runtime by `tests/namespace.rs` | the `version` file at the root and in every session |
| Shell protocol v1: host to VM shell controller | `crates/shell-protocol` | the host and the controller compile against one set of types | `hello` and `ready` carry `version`; the controller refuses another |

The durable database also carries a base epoch and a projection epoch
(`crates/dispatch/src/sqlite/schema.rs`). They describe one backend's table
layout, not a contract: projections are rebuilt from the journal, and a
database from another base epoch is refused rather than migrated. A build
rebuilds projections whose epoch is older or newer than its own, so a store
that a newer build has served opens again in an older one. A table that only
the newer build knows stays unless it references a projection table.

The journal level is part of `journal-v0`
([journal-v0.md](journal-v0.md), `runtime.release.started`). It tells an older
build whether it can still read a journal that a newer build has served.

## Changing a contract

A change is **compatible** when every reader written against the current
document keeps working: a new optional field, a new event type, a new file
or directory in the namespace, a new error code a reader can treat as
failure. A compatible change updates the document and its vectors in the
same commit and keeps the version. A new `runtime.` event type that an older
build must index to stay correct is compatible with `journal-v0` only when it
raises the journal level, so that the older build refuses the journal.

Anything else is **incompatible**: removing or renaming a field, a file, or
a path; changing a type, an encoding, or what bytes are hashed; changing
what a file means or what a control file accepts. An incompatible change
needs a new version: a new document beside the old one, new vectors, and
readers that either speak both or refuse the one they do not know by its
version, never by failing somewhere later.

Stored data is never rewritten into a new version. A journal written as
`journal-v0` is `journal-v0` forever; a build that stops reading it must say
so when it opens the database.

The vectors are the arbiter. A test that fails because a vector disagrees
with the code is a contract change until shown otherwise: decide which of
the two kinds it is before touching the vector.
