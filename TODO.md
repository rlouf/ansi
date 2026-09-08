# V1 implementation checklist

Design: [notes.md](notes.md).

The milestone is **`&` → `Stopped (tty input)` → `fg` → `Done` → `history`**.
`ansi 'task' &` must work for both humans and models, without requiring a
separate background flag. YOLO skips command approval, not clarification.
Start from `91b40e4`, with 570 passing tests and per-turn invocation context.
For each slice, write the behavior tests first, implement, update documentation,
and pass the relevant checks before continuing.

## Terminal frontend refinements

- [x] Keep the final visible completed activity tail above shell/job answers,
  preserve its compaction boundary, and remove unfinished activity. Keep
  intermediate messages omitted and redirected stdout byte-exact.
- [x] Separate color from redraw, respect terminal capabilities, and invalidate
  stale screen positions after resize or background/foreground transitions.
- [ ] Add native zsh job completion and unambiguous short job IDs without
  starting a runtime during completion or changing native history/widgets.

## 1. Prove native background execution before building the job layer

Native process tests cover Bash and zsh SIGTTIN stops, foreground/background
resumption, exact exit status, model source completion, and explicit pipeline
and file destinations. The private executor terminal is connected to durable
admission; it never wraps the human's terminal.

- [x] Add real process/PTY fixtures for human `ansi 'task' &`, `jobs`, `fg`,
  `bg`, and `wait`. Assert actual process state and exit status, not printed
  imitations of shell notifications.
- [x] Prove a model's `Bash("ansi 'task' &")` returns while the child is still
  running, without losing admission or keeping the capture pipe open forever.
- [x] Prove synchronous `Bash("ansi 'task'")` waits and returns the child's
  answer/status, and `ansi 'task' & p=$!; wait "$p"` waits for completion in
  the same shell. Admission must not masquerade as successful completion.
- [x] Preserve stdin pipelines, explicit output files, background pipelines
  and compound commands, quoting, ordinary shell jobs, and error statuses.
  Distinguish tool capture channels from user-selected output destinations.
- [x] Settle executor process-group and output ownership with these tests.
  Keep native `&`; any necessary source processing must use a shell parser,
  not regexes or a table of commands that invoke other commands.

## 2. Admit durable jobs and separate execution from clients

Implemented in the existing runtime: automatic session hosting, retained
revisions, idempotent admission, isolated input snapshots, durable questions,
exactly-once joins, subtree cancellation/recovery, and shared limits. Tests cover
client detachment, one input owner, native history, synchronous recursion with
one slot and a shared lock, explicit deadlines, missing usage after restart,
and admission racing with cancellation. The CLI registers the native launcher;
embedded hosts preserve ordinary execution.

- [x] Distinguish registered human foreground continuation from delegation.
  Human background requests create children; model requests create children
  synchronously or asynchronously. Preserve explicit invocation lineage.
- [x] Keep session, job/run, parent job, client attachment, process ID, and
  native shell job number distinct. Provide stable full IDs and preserve existing session naming.
- [x] Persist parentage, objective/input references, selected project revision,
  invocation context, and limits before execution becomes eligible. Retried
  admission must return the same job rather than create another child.
- [x] Reuse the existing runtime server, lease, backend, and journal. Start or
  attach atomically under concurrent clients; automatic job hosting must not
  activate unrelated schedules or reload the global project for each child.
- [x] Keep execution alive after client suspension or terminal loss. Choose
  and document one consistent unexpected-disconnect policy; EOF cannot
  distinguish SIGKILL from a crash or lost connection.
- [x] Reattach through durable output cursors without blocking the daemon on
  stopped/slow readers. Recover interrupted daemon work without replaying
  effects whose outcome is unknown.

## 3. Give children bounded context and return one result

- [x] Pin the last completed parent turn and distinguish its conversational
  snapshot from the child's execution snapshot. Exclude in-flight fragments
  and later parent messages.
- [x] Supply the objective, explicit stdin, a bounded source-labelled brief,
  and stable history/output references. Keep full parent history fetchable
  rather than preloading it into every child.
- [x] Keep job parentage separate from REPL transcript forks; preserve existing
  REPL behavior without using full-prefix inheritance for delegated jobs.
- [x] Record a terminal job result with status, concise answer, and relevant
  branch/artifact references. Preserve ordinary final text and v0's documented
  runtime-status meaning; do not require a model-authored completion envelope.
- [x] Append exactly one compact child result to its parent across retries,
  reconnects, repeated waits, and multiple clients. Keep the full trace in the
  child, and expose the join at a coherent prompt boundary.
- [x] Preserve provenance: human command observations are delimited user-turn
  evidence; synchronous child output belongs to the actual Bash tool result.
  Record asynchronous results honestly without fabricating model tool calls.

## 4. Isolate background edits in worktrees

Snapshot tests cover staged-versus-working contents, untracked and ignored
files, subdirectories, unusual path names, and preservation of the parent's
index, HEAD, and working files. Non-repositories, unborn branches, unfinished
Git operations, sparse checkouts, and submodules are rejected explicitly.

- [x] Give background repository edits their own branch/worktree. Foreground
  human work stays in the selected tree; foregrounding or attaching a child
  changes its view, not its execution directory.
- [x] Define synchronous-child and non-repository workspace policies before
  accepting those mutations; never silently share a mutable parent directory.
- [x] Define and test dirty tracked files, untracked files, ignored files,
  unsupported repository states, and subdirectory mapping. Do not silently
  substitute clean HEAD for the files the parent was working with.
- [x] Record original HEAD, input snapshot, branch, worktree, and invocation
  cwd. Preserve the human's index, branch, and working files during setup.
- [x] Report the child's changes relative to its input snapshot. Retain its
  worktree for inspection; merging and deletion remain explicit actions.
- [x] Recover partial setup failures and distinguish worktree isolation from
  read-only enforcement. Do not infer read-only access from objective wording.

## 5. Implement clarification and real foreground handoff

- [x] Expose clarification through a shell command while keeping Bash as the
  only model action tool. Settle the command contract and explicit question
  routing; arbitrary `read -p` does not currently reach a human client.
- [x] Persist pending questions and answers with IDs and actor provenance.
  Separate waiting-for-input from a stopped client; permit only one input
  owner to answer, including after reconnect or from multiple attachments.
- [x] Read the controlling tty without consuming piped evidence. Verify a
  background read receives SIGTTIN and `fg` resumes the same question.
- [x] Keep progress out of unrelated foreground programs and unfinished shell
  input. Resume the shared activity renderer from its recorded cursor.
- [x] Return a nonzero outcome if a strict filter needs a decision. Route a
  child's question explicitly to its agent supervisor, which can answer or
  escalate through its own question; never treat PTYs as automatic escalation.
- [x] Prevent ordinary short tool timeouts from expiring while waiting for
  human input or a child, while honoring explicit deadlines and cancellation.

## 6. Supervise the tree and prevent scheduler deadlocks

- [x] Propagate explicit cancellation, SIGINT, and SIGTERM to the addressed
  subtree; prevent new children after ancestor cancellation. Document Ctrl-Z,
  terminal-loss, and unexpected-disconnect behavior separately.
- [x] Validate model-originated admission against its active executor lease.
  Enforce parentage and limits in the runtime, not in prompt instructions.
- [x] Release or transfer execution capacity when a parent waits on a child
  or input, and reacquire it on resumption. Account for authored locks as well
  as worker slots; timeouts must not be the deadlock-resolution mechanism.
- [x] Bound depth, outstanding jobs, concurrent execution, and shared model
  token spend. Children draw from the parent's allowance rather than minting
  fresh budgets; they cannot raise human-configured limits.
- [x] Reserve model budget before calls and reconcile reported usage. Missing
  usage must not make calls free; validate any hard bound against supported
  provider limits before documenting it.
- [x] Test saturated lanes with synchronous parents, recursive cancellation,
  admission/cancellation races, quota exhaustion, restart, and retained budget
  reservations before enabling unrestricted recursive delegation.

## 7. Expose inspection and one shared history

- [x] Add `ansi jobs` and `ansi attach`, plus canonical commands for result
  inspection, durable waiting, explicit follow-up/answers, and cancellation.
  Keep native `jobs`, `%1`, `fg`, `bg`, and `wait` owned by the shell.
- [x] Support durable job references across terminals and independent Bash
  calls without claiming native process state survives between those calls.
- [x] Project descendant executed commands into the originating shell's
  history, retaining actor/job/cwd and actual outcomes in structured records.
  Import once per execution ID in journal order at a free prompt.
- [x] Notify idle parent shells of child completion through the existing
  conditional import mechanism; do not restore a process on every idle prompt.
- [x] Preserve history cursors across partial imports, reconnects, and multiple
  attachments. Keep unavailable outcomes distinguishable from successful runs.
- [x] Preserve normal history policies, ordinary jobs, clear/Ctrl-L, and editing.
  Do not add Atuin-specific code, custom job-number rewriting, or ZLE behavior.

## 8. Validate the complete experience and document it

- [x] Run the thesis demo with a deterministic provider: background child,
  actual missing-information stop, `jobs`, `fg`, completion status, one parent
  result, and the child's executed commands in native `history`.
- [x] Demonstrate synchronous and parallel model children through Bash, exact
  pipeline artifacts, subtree cancellation, client suspension, terminal loss,
  and attachment from another terminal.
- [x] Keep v0 foreground calls, literal prompts, REPL sessions, per-turn
  mode/cwd, CAS records, explicit reset, cancellation, and renderer tests passing.
- [x] Update README, ARCHITECTURE, notes, TODO, and affected IPC/journal/public
  API documentation. Record exact exit, detach, workspace, and budget semantics.
- [x] Run focused tests per slice, the full workspace/all-target suite, and
  required pre-commit checks. Use isolated HOME/configuration/history and
  report which OS/shell combinations were actually exercised.
- [x] Verify no personal dotfiles or installation were changed, no unmanaged
  test processes remain, and every checked item has observable evidence.

## Verification — 2026-09-08

- Workspace/all-target tests: **607 passed**, none ignored, using temporary
  HOME/configuration/history and an isolated `target/side-v1` build directory.
- Workspace documentation tests: **234 passed**, none ignored.
- Required pre-commit: formatting and workspace/all-target/all-feature Clippy.
- Core library builds without default features. This configuration reports
  unused CLI-only helpers; the all-feature Clippy gate passes with warnings denied.
- Native process/TTY probes exercised macOS Bash and zsh; the complete installed
  integration path exercised zsh. Linux execution was not verified here.
- Recovery tests cover unknown effects, cancellation propagation after a crash,
  partial setup inspection, retained reservations, and admission/cancellation
  races. A deterministic inherited-descriptor test covers runtime lease release.
- Test teardown now stops custom-store hosts in both fixture HOME and workspace.
  Leftover hosts from earlier fixture runs were stopped; personal installation,
  dotfiles, and shell history were not changed.

## Outside v1

- V2: bare-prompt recognition, canonical rewriting, and cyan tint through
  custom ZLE behavior.
- V3: explicit spawn-environment controls, redaction before persistence, and
  `ansi forget` with its journal/CAS retention semantics.
- Later work: non-YOLO prompt staging, persistent executor shells, general
  terminal-output capture, and vendor wrappers.
