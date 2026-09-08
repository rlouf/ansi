# host

The runtime host: everything that runs agents inside an operating-system
process. It owns the dispatch actor and its lanes, the scheduler, the
interactive host the shell talks to, the server that answers ipc-v0 clients,
project revisions, the Codex login store, and the process executor for
provider processes.

The journal vocabulary the runtime appends is documented in the appendix of
`spec/journal-v0.md`; the `zeta.*` event types and capability ids there are
format identities and keep their names.
