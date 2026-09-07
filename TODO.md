# V0 implementation checklist

The agreed design is in [notes.md](notes.md). This checklist covers v0 only:
an opt-in zsh integration, a continuing foreground agent conversation, explicit
`ansi 'prompt'` calls, Bash as the only action tool, pipes, shared native shell
history, and YOLO execution.

Implementation authorized by Remi. Commit each logical change. Complete the
tests for each slice first, implement it, update its documentation, and pass
the relevant tests and pre-commit before moving to the next slice. Check off
behavior only when it is implemented and verified.

## 1. Establish the implementation boundaries and test fixtures

- [x] Read the applicable Rust skills before source changes and use the
  repository's existing module boundaries, types, and test patterns.
- [x] Run the existing workspace tests once and record any baseline failures.
  Baseline: one interactive-host skill fixture counted personal skill diagnostics;
  its assertion now scopes the expected diagnostic to its temporary workspace.
- [x] Map the smallest interfaces for shell binding, invocation context,
  submitted/completed command records, and history cursors.
  Reuse the existing CLI, host backend, journal, executor, and renderer.
- [x] Define a shared CAS command-record contract for human and agent execution
  using the existing object store and journal. Human capture writes one completed
  record with start/end metadata; agent lifecycle records remain separate and
  immutable, linked by execution ID and referenced by journal events.
- [x] Distinguish continuing session identity from each request's job/turn
  identity using the existing run lifecycle. Do not introduce the v1 job table
  or child-session machinery to represent foreground work.
- [x] Define the public CLI grammar for `ansi init zsh`, explicit binding to
  an existing session, `ansi 'prompt'`, and history inspection.
  Preserve quoted arguments and the literal-prompt `--` escape.
- [x] Define client statuses for completion, usage/runtime failure,
  interruption, unsupported requests, and broken pipes. Do not use the last
  captured Bash command's status as the agent client's status.
- [x] Use the existing runtime completion record for the final answer and
  client status. Accept plain text, JSON literals, and empty answers without a
  model-authored envelope. Zero reports turn completion; objective fulfillment
  and verification declarations are deferred beyond v0.
- [x] Define bounded stdin, observation-context, and output-retention policies.
  Oversized explicit input must produce a clear error rather than silent loss.
- [x] Extend existing fake-model/streaming fixtures so behavior tests require
  no live provider, user credentials, or network service.
- [x] Isolate shell tests with temporary HOME, ZDOTDIR, history, state, and
  session storage. Use a controlling PTY where a test needs actual terminal
  behavior; clean up every owned process and file without touching dotfiles.
- [x] Assign independent work to agents only after shared interfaces are
  settled, with disjoint edit ownership and one integration pass.

## 2. Bind the existing shell to a continuing session

- [x] Add behavior tests for fresh initialization, explicit existing-session
  binding, idempotent re-sourcing, and two foreground prompts sharing context.
- [x] Verify those prompts have distinct job/turn identities in the same
  session. Completion, failure, blocking, and cancellation end the invocation
  while leaving the conversation available for another request.
- [x] Implement `source <(ansi init zsh)` in the current shell, with additive
  hooks and a small invocation function. Initialization must not open a new
  shell, start a REPL, or run a model turn.
- [x] Keep binding and import state owned by the interactive shell. A new
  nested interactive shell binds fresh despite inherited `ANSI_SESSION`,
  unless the user explicitly selects an existing session.
- [x] Separately preserve invocation lineage through `ANSI_SESSION`.
  `env -u ANSI_SESSION ansi '…'` starts without that inherited parent;
  integration must not silently restore it.
- [x] Identify registered human continuation explicitly. Do not infer it
  from a tty, inherited lineage alone, or the globally latest conversation.
- [x] Permit one active foreground turn per binding. Reject unsupported
  background agent requests and model-originated delegation before enqueueing
  any work, including synchronous recursive submissions.
- [x] Test wrapper-preserved lineage, deliberate removal, separate terminals,
  nested shells, concurrent submissions, and rejected recursion without a
  queued child or a deadlock. Ordinary shell jobs must remain usable.
- [x] Reuse existing local/attached runtime submission and resume behavior.
  A one-shot client's exit must not discard its bound conversation.
- [x] Send the actual invocation cwd to execution on every request, separately
  from the stable project root; test it by changing directory between turns.
- [x] Persist explicit shell/standalone mode and cwd on each requested turn,
  atomically with its queue binding, through both local and IPC submission.
  Keep dispatch/IPC context opaque; validate it in the host. Test client switching,
  turn-specific replay, queued context across restart/retry, and idempotency
  conflicts when context changes. Do not infer mode from historical shell events.
- [x] Keep shared launch/input/cancellation and one-shot orchestration in the
  CLI entry module, arguments in the argument module, and terminal editing and
  REPL state in the REPL module. Reuse the same host and activity presenter.
- [x] Rotate explicitly with `ansi --new`, optionally followed by a prompt.
  Keep `clear`, Ctrl-L, and all ZLE widgets untouched. Preserve previous sessions,
  native history, and an active compound line's starting session. Validate reset
  arguments first and preserve the old binding when import or rebinding fails.

## 3. Give the agent Bash-only actions

- [x] Persist agent command records through the same CAS contract as human
  commands, retaining actual job/call identity and available output references.
  Preserve the distinction between unexecuted calls and executed actions.
- [x] Supply each agent executor's own session identity as invocation
  lineage, retaining the existing execution-environment behavior otherwise.
  Test lineage propagation without introducing an environment allowlist.
- [x] Keep agent tool stdin separate from the human terminal and prompt pipe;
  tools must not consume evidence input or block reading the user's tty.
- [x] Configure shell-bound sessions so the actual model action-tool schema
  exposes Bash alone, including when plugins or web search are configured.
- [x] Perform file reads and edits through real commands or scripts. Expose
  every enabled non-shell capability through a real CLI/proxy first, including
  web search when enabled. Reuse existing capability implementations behind
  those commands; do not introduce a generic plugin framework.
- [x] Give enabled CLI proxies an argument grammar, stream contract, exit
  status, existing grants, and the same recording path as commands.
- [x] Test a read, edit, failed command, multiline script, and each enabled
  proxy. Inspect the model request and verify there are no hidden native
  read/edit/search tools or fabricated command equivalents.
- [x] Record actual execution start and completion, cwd, command status,
  tool outcome, actor/session/job/call identity, executing shell/workspace
  context, and available output references.
  Distinguish a planned call, a spawn failure, an executed command, and an
  interrupted execution with an unknown outcome. Keep command and tool
  outcomes separate from the terminal job outcome.

## 4. Make explicit prompts, pipes, and presentation work

- [x] Write tests for prompt-only, prompt plus pipe/file stdin, empty input,
  multiline/unicode input, oversized input, and a pipe whose writer stays open.
- [x] Keep the argv instruction separate from tagged stdin evidence. Never
  read terminal stdin to EOF or silently ignore piped material with a prompt.
- [x] Make Ctrl-C cancel both input collection and an active turn. Test return
  to a usable prompt and a subsequent successful request after cancellation.
- [x] Put the final answer/artifact on stdout and thinking, tool activity,
  progress, and status on stderr. Test independent redirection of both streams.
- [x] Keep intermediate model messages transient and indented in a terminal,
  and omit them from redirected stderr. When both streams are terminals, render
  the final answer on stderr with tool-result indentation; otherwise preserve
  its exact stdout bytes. Keep completion bookkeeping in journal inspection.
- [x] Reuse the existing REPL presentation for visible activity. Detect terminal
  styling on the stream actually rendered; remove repeated REPL headers and
  resume hints from shell-bound calls.
- [x] Keep the blank line after the closing status and flush output before
  handing control back to the shell prompt.
- [x] Test `git diff | ansi 'review this' > review.md` and verify that the file
  contains only the answer, with commentary and failures routed correctly.
- [x] Test runtime failure, interrupted execution, downstream early close,
  broken stdout/stderr, and client disconnect. Define cleanup and error
  reporting without leaving active work or a blocked shell unnoticed.
- [x] Read the committed runtime final answer for live output and replay;
  remove the completion envelope and derived shell-job event. Preserve runtime,
  transport, stream, cancellation, step-budget, and output-limit failures even
  if answer text was produced. Keep Bash as the only model action tool.
- [x] Test ordinary, JSON-looking, multiline, Unicode, and empty final answers,
  exact artifact bytes, retained final answers, transient commentary, and failed
  intermediate commands followed by normal completion. A plain explanation of
  an unfulfilled objective may exit zero; do not infer success from the last
  command or infer failure by parsing the model's prose.

## 5. Record human commands and preserve prompt roles

- [x] Persist one completed human CAS record from `precmd`, with both timestamps
  and a journal reference, even when no agent prompt follows. Remove the capture
  retry buffer; failed writes warn and drop the record. An exit before `precmd`
  leaves no record. Successful events must reference durable objects.
- [x] Test capture without any model invocation, exact source/cwd/timing/status,
  zero capture calls in `preexec`, one in `precmd`, and no calls on idle prompts.
  Cover write failure and recovery on the next command. Retain lower-level CAS
  lifecycle, execution identity, idempotence, and missing-object checks.
- [x] Build bounded prompt observations from the retained command records and
  preserve their CAS references. Test dereferencing original executions omitted
  from a prompt, correct human user-turn provenance, and real agent call IDs.
  Automatic human terminal-output capture remains out of scope.
- [x] Write hook tests for success/failure, empty submissions, editing Ctrl-C,
  redraws, multiline commands, pipelines, and ordinary background launches.
- [x] In `preexec`, keep submitted source, cwd, start time, actor, and submission
  ID in memory. In `precmd`, capture status first and persist only an active
  submission, clearing the active marker without queueing a retry.
- [x] Preserve shell status and existing hooks. Keep capture additive, bounded,
  and quiet; an unavailable runtime must not make ordinary commands unusable
  or silently turn capture failures into user-command failures.
- [x] Record submitted-line outcomes honestly: do not invent per-stage exit
  codes or treat a background launch status as eventual job completion.
- [x] Make completed observations available before the next separately submitted
  agent request, with stable identities preventing duplicate ingestion. Keep
  the submitted line as the capture unit, including compound lines.
- [x] Put human command observations above the instruction in the user turn,
  structurally delimited with actor, command, cwd, status, and any available
  output. Escape content as data; never fabricate tool calls/results for it.
- [x] Keep agent command results attached to their actual Bash call IDs.
  Reject out-of-scope child execution rather than synthesizing child results.
- [x] Bound recent context and retain addressable older records. Provide a
  real CLI inspection surface usable by the human and through Bash, returning
  retained records with their provenance.
- [x] Test hostile delimiter/role text, multiple intervening commands, missing
  output, and on-demand history reads. Metadata alone must never imply the
  model received arbitrary terminal output.

## 6. Import agent executions into native zsh history

- [x] Resolve CAS-backed command records for history inspection and native
  import. Verify exact executed source and existing execution-ID deduplication
  survive the storage change, including repeated source and capture retries.
- [x] Write isolated terminal tests showing an executed command becomes
  reachable through native up-arrow and Ctrl-R at the next human prompt.
- [x] Import from the parent shell with `builtin print -rS -- "$command"`.
  Never execute imported text or fake another run by replaying execution hooks.
- [x] Import only after an ANSI turn, using one flag and a per-binding notice for
  pipeline subshells. Skip ordinary prompts, inspection, help, and initialization.
  Cover successful/failed turns, piped output, and incomplete-import retry.
- [x] Import actual executions, including unsuccessful commands
  and multiline/heredoc source. Preserve exact source without provenance
  suffixes; keep attribution and cwd in the journal.
- [x] Skip pending and unexecuted records without blocking later eligible
  imports once their execution state is known.
- [x] Advance a per-shell import cursor after successful insertion. Deduplicate
  by execution ID, not source text; repeated executions of the same command
  remain distinct journal records.
- [x] Test repeated hooks, partial import failure, reconnect, re-sourcing, and
  stale cursors without lost eligible records or duplicate import.
- [x] Leave native history persistence/pruning to the user's zsh settings.
  Preserve existing widgets and keybindings without wrapping `clear-screen`.
  Add no Atuin-specific code, exporters, or other history-product adapters.

## 7. Install from source with shell integration

- [x] Add an executable `install.sh` that builds and installs ANSI from the
  checkout using Cargo and the lockfile, until GitHub release binaries exist.
  Resolve the source directory relative to the script so invocation works
  from another directory.
- [x] Require a zsh setup and return a clear error for unsupported shells
  before building or changing startup files. Check the target user's shell,
  not merely the interpreter executing `install.sh`.
- [x] Check build prerequisites and report actionable failures. Document the
  required Rust version; install into a user-writable location without sudo.
- [x] Verify the installed binary provides working `ansi init zsh` output
  before enabling integration. Do not report a complete installation when
  the shell integration is unavailable.
- [x] Configure the installed binary's PATH and load its zsh integration in
  the appropriate `.zshrc`, respecting `ZDOTDIR` and quoted paths. Preserve
  existing configuration and make repeated installs idempotent.
- [x] Tell the user how to activate integration in the current shell or open
  a new zsh session. Installation must not start a model turn.
- [x] Test with temporary install roots and startup files: unsupported shell,
  missing prerequisites, failed build/init, successful installation, repeated
  installation, custom `ZDOTDIR`, and paths with spaces. Failed build/init must
  leave startup configuration unchanged.
- [x] Document `./install.sh` as the source-install path and include a real
  build/install smoke test in an isolated location after integration exists.

## 8. Finish documentation and acceptance

- [x] Document and verify the capture-to-CAS path, journal lifecycle references,
  shared human/agent record contract, and prompt references. Add validation
  evidence for this storage change; earlier checks do not establish it works.
- [x] Update CLI help, README, and architecture documentation for the delivered
  behavior. Document setup, explicit binding, invocation lineage, pipes,
  inspection, and cancellation. State that explicit spawn-environment control,
  redaction, and `forget` are all deferred to v3.
- [x] Document the limits: human command output requires explicit input;
  execution uses isolated shell calls with existing environment behavior;
  agent cwd, exports, aliases, and jobs do not persist across calls or mutate
  human state. Persistent execution within an agent job is a later feature;
  changing human shell state requires an explicit action in that shell.
- [x] Document session versus turn/run identity, plain final responses, and
  runtime-based exit statuses without objective-verification claims.
  A completed review with findings is successful; an unfulfilled repair is not.
- [x] Document native-history scope and preserve external history tools'
  policies without claiming their databases are populated by native import.
- [x] Run the end-to-end v0 demo with a continuing conversation, human command
  observations, piped evidence, a real file change through Bash, separate
  output streams, native recall, and cancellation followed by another turn.
- [x] Run the relevant focused tests at each slice, then the complete
  `cargo test --workspace --all-targets` suite and required repository checks.
  After documentation updates, run `uvx pre-commit run --all-files` and resolve
  failures. Record test coverage and any environment-specific limits.
- [x] Review the diff for unrequested changes, leaked fixtures/secrets, stray
  processes, and accidental modifications to personal history or dotfiles.
- [x] Report the completed checklist with validation evidence. Do not mark
  an unmet requirement complete merely because a narrower demo works.

### Validation evidence

Shell and REPL separation validation:

- All 570 workspace/all-target tests passed across 37 suites, including all
  47 CLI tests, with isolated home, configuration, and state directories.
- A shell → standalone → shell regression first reproduced the inherited
  Bash-only tool schema, then passed for local and attached hosts. Live output,
  actual command directories, conversation continuity, and replay are checked.
- Queued turns retain their own context after later submissions, restart, and
  retry. IPC accepts opaque objects; the host rejects malformed invocation
  fields, and dispatch rejects changed context under the same idempotency key.
- The embedded zsh integration remains byte-for-byte unchanged. Formatting and
  workspace/all-target/all-feature Clippy pass through pre-commit.

Shell hook simplification and explicit rotation validation:

- All 566 workspace/all-target tests passed across 37 suites, including all
  47 CLI tests, with isolated home, configuration, and state directories.
- The new capture regression first failed against eager `preexec` recording,
  then passed with zero capture calls in `preexec`, one at completion, and no
  ordinary-prompt history polling. Failed writes are dropped without retry.
- Direct requests, input/output pipelines, and a turn that exhausts its step
  budget import executed commands once. Inspection and help skip import;
  incomplete imports retain their cursor and recover without duplicate recall.
- A controlling-PTY test verifies Ctrl-L preserves the binding, original
  `clear-screen` widget, keybinding, and editing buffer. Other tests verify
  conversation continuity across `clear`, explicit reset with/without a prompt,
  compound-line attribution, retained history, and validation before rebinding.
- Formatting and workspace/all-target/all-feature Clippy passed through
  `uvx pre-commit run --all-files`.

Plain-response simplification validation:

- The complete workspace/all-target suite passed: 563 tests across 37 suites,
  with isolated home, configuration, and state directories.
- All 44 CLI tests passed, including native history recall and Ctrl-L, exact
  final-only pipelines, literal JSON, empty answers, incomplete transport,
  step-budget exhaustion, cancellation, and next-turn recovery.
- Host and projection checks cover committed final-answer replay, intermediate
  commentary, no derived shell-job facts, and the 1 MiB UTF-8 output boundary.
  Command capture and CAS tests remain passing in the combined worktree.
- Formatting and workspace/all-target/all-feature Clippy passed through
  `uvx pre-commit run --all-files`. The commit was also tested independently
  of the pending CAS work: library, CLI, and interactive-host tests passed.


CAS capture validation:

- All 21 focused shell tests passed, including capture before any model call,
  local and IPC persistence, immutable lifecycle states, execution-ID retry
  behavior, object/journal write failures, and missing-object errors.
- Human prompt observations retain CAS references; records omitted by the
  context budget remain readable with `ansi history --object`. Agent output
  references resolve, retain real call/run identity, and mark truncation at
  12,000 characters per stream. Native import and cancellation/recovery checks
  passed with the storage change.
- The complete workspace/all-target suite passed: 564 tests across 37 suites,
  using temporary home,
  configuration, and state directories. The ordinary-home focused run encountered
  the already-known incompatible installed plugin manifest; personal configuration
  was left unchanged.
- The new host append API's documentation example passed. `uvx pre-commit run
  --all-files` passed formatting and workspace/all-target/all-feature Clippy.

Earlier v0 validation:

- `cargo test --workspace --all-targets`: 556 passed across 37 suites, none
  failed or ignored. The final run used a temporary HOME, ZDOTDIR, configuration,
  and state directory, with the existing Cargo/Rustup toolchain paths preserved.
  In-process host fixtures read the home plugin store; an ordinary-HOME run
  encountered an incompatible installed plugin manifest. Personal configuration
  was left untouched. The web fixture now makes accepted sockets blocking
  explicitly so its request reads do not race on macOS.
- `uvx pre-commit run --all-files`: formatting and workspace/all-target/all-feature
  clippy passed. Focused provider tests also passed, including documentation tests.
- Twelve real controlling-PTY checks passed in isolated zsh sessions: native
  recall, preserved editing behavior, piped evidence, blocking/cancellation
  statuses, recovery to another prompt, and early background rejection.
- CLI regressions cover exact final-only pipeline output after multiple model
  messages and tool calls; terminal renderer tests cover transient commentary,
  matching indentation, plain styling, and every stdout/stderr terminal combination.
- Installer coverage includes sixteen isolated cases and a real source-build
  installation into temporary startup and install paths. No personal dotfiles
  or history files were modified, and no test processes remain.
- Validation ran on macOS with zsh. The Linux PTY command branch and saturated
  Unix-socket behavior have portable code/tests but were not exercised on Linux.

## Release boundaries

V0 uses ordinary final response text and runtime-based client statuses. It does
not require model-authored objective outcomes, artifact lists, or verification
references; those remain a later extension.

V0 includes immutable human and agent command records in the CAS at capture
time, referenced by the journal and subsequent prompt observations. This adds
no automatic human terminal-output capture or new storage service.

V1 owns the job-control demo: `&`, `Stopped (tty input)`, `fg`, completion, and
shared history. Background children, supervision, worktrees, and running-job
attachment are outside this v0 implementation.

V2 owns recognizing bare agent prompts, rewriting
them into canonical invocations, and showing the live cyan instruction tint.
Its executable history stores the canonical source that ran and retains the
original bare wording as provenance; replay after command-resolution changes
must still invoke ANSI. V0 does not customize ZLE or add bare-prompt rewriting.
Session rotation is explicit through `ansi --new`.

V3 owns explicit spawn-environment control, redaction before persistence, and
`ansi forget`, including session retirement, derived-content cleanup, and
prevention of stale reads/writes or history re-import after forgetting. Its
storage design must address hash-chained journal entries and shared immutable
objects without breaking unrelated history. None of this is a v0 prerequisite;
v0 only adds the invocation lineage required for correct session behavior.

Prompt-staged non-YOLO approval, a persistent execution shell per agent job,
general terminal-output capture, and per-vendor agent wrappers are separate
later work. Persistent agent execution does not imply shared human shell state
or automatic execution-state inheritance between jobs in one conversation.
