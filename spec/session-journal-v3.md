# ANSI session journal v3

The SQLite setting `ansi.session_store.version` is exactly `3`. ANSI rejects
other versions and does not contain migration or compatibility readers.

Each canonical workspace has one addressed `ansi.session_root.v3`. Session
events are immutable `ansi.session_event.v1` objects. An event identifies its
parent, user input, rendered output, and ordered agent-journal facts. Branch
refs select event heads; session metadata refs select rebuildable catalog
entries.

The workspace event index is a projection used to assign compact local event
numbers. Rebuilding it walks every branch head to its ancestors and emits a
deterministic topological order. Rebuilding must not change objects,
derivations, roots, or branch heads.

Verification checks the complete event index, every branch projection, and
every provider-request payload hash. A valid replay is deterministic and does
not perform model, filesystem, process, or capability effects.
