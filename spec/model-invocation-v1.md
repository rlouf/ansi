# ANSI model invocation v1

A `ModelInvocation` is created before provider dispatch. It contains:

- runtime turn and provider-attempt numbers;
- the settled conversation cursor;
- the workspace revision and semantic action domain;
- the exact compiled model surface and schema mode;
- provider/model metadata and options;
- the provider-neutral prompt, conversation, and tools;
- the exact provider-specific JSON payload and its domain-separated hash.

The invocation ID commits to the turn, attempt, conversation chain, workspace
revision, and exact payload hash. Failed and cancelled attempts remain journal
facts. A completed turn names the invocation that produced its assistant
message, and the response derivation links both the compiled prompt and exact
invocation artifact.

`/context` previews a future invocation. `/request` inspects a request that was
actually prepared for dispatch. These are intentionally different operations.
