# ANSI context transform v1

A `ContextTransform` replaces only the conversation supplied to subsequent
model requests. The canonical session conversation remains append-only.

Each transform records a stable ID, producer, producer-owned version, exact
source conversation, and exact replacement conversation. Its addressed
artifact links two `ansi.conversation_prefix.v1` objects in source then
replacement order. Each prefix links every `ansi.conversation_message.v1`
component in order, including components introduced by an earlier transform.

Session replay applies a transform only when its source cursor exactly matches
the currently projected model conversation. Later messages extend both the
canonical and model-visible projections. A prepared `ModelInvocation` commits
to the model-visible cursor and separately addresses its system prompt,
conversation prefix, request options, tool definitions, and wire payload.

Compaction is therefore inspectable and replayable, but never rewrites or
deletes the history from which its replacement was produced.
