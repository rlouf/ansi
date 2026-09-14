# Sessions, environments, shells, and frontend connections

The session owns the conversation, queued turns, activity, and journal. Its
environment determines the workspace, mounted services, and execution backend.
A shell owns process state: variables, functions, options, and working directory.
A frontend owns only presentation, input, and its observation cursor.

`ansi repl --session ID` connects to the runtime already serving that session.
It loads the retained project, agent, and invocation context. It neither creates
a replacement session nor chooses a new execution environment. A frontend UUID
is retained in each submitted message's context. Other frontends replay journal
events through the same renderer and can queue messages while a turn runs.
Observation failure disconnects the frontend; cancellation is a separate request.
Persistent REPL launches use the existing detached runtime service. Explicit local
and ephemeral launches retain their prior lifetime.

`ansi shell --session ID` is a terminal connection to the session's existing VM
Bash. It requests a shell lease before waiting for the current executor command,
so later commands cannot overtake the handoff. An executor command checks its
generation after acquiring the shell's execution lock. The guest checks the
same generation again when dequeuing, and forbids executor commands while the
terminal controls Bash. A frontend that only observes has no execution lease.

An explicit detach waits for Bash's next prompt boundary. Ctrl-C remains a
separate operation. Returning control increments the generation and wakes the
executor. A disconnect revokes the lease to an unowned state; expiry does the
same. Neither event returns control to the executor. Reattaching preserves Bash,
and explicit detach can then return control. Lease state is scoped to the live
runtime and shell process; these are not claims of process-state survival across
a runtime restart.

The first milestone covers shared conversation clients and VM shell handoffs.
Host shell integration keeps its existing proposal/edit/execute protocol.
Attaching a terminal does not select staged mode. A later VM staged-mode increment
must use the same durable proposal and `> ~result` semantics, with proposals owned
by the session and execution checked against the shell lease. No proposal may
execute merely because its controlling frontend disconnected.

Validation includes two simultaneous REPLs, preserved unexported shell state,
waiting at foreground-command boundaries, lease revocation, stale generations,
explicit recovery, and conversation continuation after all original frontends
have disconnected.
