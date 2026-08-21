# ANSI CLI v1

## Status

This document specifies the command grammar shared by ANSI's interpreter,
session management, store administration, generated completions, and future
harness inspection. More specific specifications define resource schemas and
behavior behind this grammar.

## Goals

- Preserve `ansi [PROMPT]` as the shortest path to the primary product.
- Give administrative features a predictable resource-and-action hierarchy.
- Separate execution options, shared workspace options, and command-local
  projections.
- Make non-interactive behavior explicit and stable for supervising agents.
- Avoid optional option values and other parsing ambiguities around `PROMPT`.
- Ensure inspection commands never dispatch a model or execute workspace
  actions.

## Non-goals

- Reproducing every provider or profile's internal configuration surface.
- Making REPL magic commands use the external CLI hierarchy.
- Defining session journal, Agent Skills, harness recipe, or JSON payload
  internals already owned by their respective specifications.
- Adding an explicit `run` subcommand merely to mirror administrative commands.

## Command grammar

ANSI's root is the interpreter. Omitting a subcommand enters an interactive
REPL or performs one submission:

```text
ansi [SHARED_OPTIONS] [RUN_OPTIONS] [PROMPT]
ansi [SHARED_OPTIONS] <COMMAND> ...
```

The v1 namespaces are:

```text
ansi sessions [list|show|rename|delete]
ansi store <verify|rebuild>
ansi completions SHELL
```

The harness work described in `notes.md` follows the same grammar when it is
promoted into a versioned specification:

```text
ansi harness list
ansi harness show HARNESS
ansi harness diff BEFORE AFTER
```

The command namespace is reserved only when it is the first non-option token.
Use `--` when a literal prompt begins with an option or equals a command name:

```bash
ansi -- "sessions"
ansi -- "--explain-this"
```

ANSI does not add a parallel `ansi run` spelling in v1. The bare invocation is
the product's primary interface, and duplicating it would split option help and
completion behavior without adding capability.

## Naming rules

Top-level nouns identify a coherent resource or administrative domain.
Subcommands are actions:

- `list` discovers a collection;
- `show` reads one resource or a selected projection;
- `rename` and `delete` explicitly mutate resource metadata or reachability;
- `verify` checks invariants without mutation;
- `rebuild` replaces only documented derived state;
- `diff` compares two immutable resolutions.

Consistency is semantic rather than grammatical. `sessions` is plural because
the bare namespace lists a collection; `store` is singular because one store
is selected; `completions` names generated shell-completion artifacts. Names
should not be churned solely to make every namespace the same grammatical
number.

## Shared options

Interpreter, session, and future workspace-bound harness commands share:

```text
-C PATH, --workspace PATH
```

Interpreter, session, and store commands share:

```text
--session-store PATH
```

`--workspace` selects the canonical workspace without changing the invoking
shell's directory. It determines filesystem authority, session namespacing,
project skill discovery, and workspace-relative harness resolution.

`--session-store` selects the SQLite store and defaults to
`$HOME/.ansi/sessions.sqlite`. Selecting another store never bypasses workspace
namespacing.

These options may appear before or after a namespace that uses them. Canonical
documentation places them before the namespace:

```bash
ansi -C /repo --session-store /state/ansi.sqlite sessions list
```

A command must not silently accept and ignore an irrelevant shared option.
Store-wide `verify` and `rebuild` do not accept workspace selection;
`completions`, `--help`, and `--version` accept neither workspace nor store
selection.

## Interpreter invocation

### Input modes

With no prompt and terminal stdin/stdout, ANSI opens the REPL:

```bash
ansi
```

With a positional prompt, ANSI performs one submission and exits:

```bash
ansi "fix the parser tests"
```

When stdin is redirected and a positional prompt exists, ANSI appends the
complete stdin value as clearly delimited input context:

```bash
git diff | ansi "review this patch"
```

When stdin is redirected and no positional prompt exists, the complete stdin
value is the one-shot prompt:

```bash
ansi < build.log
```

Redirected stdin is read once in full. It is never interpreted as one REPL turn
per line. Empty redirected stdin does not add an input-context delimiter.

### Session lifecycle

A normal invocation creates a fresh persistent session. These mutually
exclusive options select another lifecycle:

```text
--name NAME          name the fresh persistent session
--resume SESSION     resume an exact full ID, short ID, or name
--continue           resume the most recently updated workspace session
--choose-session     choose a stored session interactively
--ephemeral          keep the fresh session in memory for this process
```

`--resume` always requires a value. V1 removes the optional-valued
`--resume [SESSION]` form because the parser cannot reliably distinguish an
optional selector from positional `PROMPT`. `--choose-session` owns the picker
without consuming a possible prompt.

`--choose-session` requires terminal stdin and stdout. Without `PROMPT`, ANSI
enters the chosen session's REPL. With `PROMPT`, ANSI chooses first, performs
one submission in that session, and exits. A one-shot follow-up may likewise be
supplied after `--resume SESSION` or `--continue`.

`--ephemeral` conflicts with `--session-store`, `--name`, `--resume`,
`--continue`, and `--choose-session`. `--name`, `--resume`, `--continue`, and
`--choose-session` conflict with one another.

### Model and harness selection

The interpreter accepts:

```text
--provider PROVIDER
--base-url URL
--model MODEL
--reasoning-effort EFFORT
--harness HARNESS
--profile PROFILE
--constraints MODE
--bearer-token-env NAME
--max-steps N
```

`--harness` selects the complete execution recipe. `--profile` remains the
narrower model prompt and presented tool surface. Provider endpoint and token
options retain the validation rules documented by their adapters. ANSI never
prints the value of the bearer-token environment variable.

`--max-steps` is a positive per-submission bound. Omitting it means unlimited
model/tool cycles; it does not imply unlimited external authority or retry
permission.

### Skill selection

Interpreter skill options are defined by
[ANSI Agent Skills v1](agent-skills-v1.md):

```text
--skills all|none|project|global|only:NAME[,NAME...]
--exclude-skill NAME
--skill-dir PATH
```

`--exclude-skill` and `--skill-dir` are repeatable. Skill selection affects
new model requests in the current process and never widens executor authority.

V1 does not add a top-level `skills` namespace. Discovery and activation
diagnostics remain available through `/skills`; a future non-interactive skill
catalog should use `ansi skills list|show` rather than ad hoc root flags.

### Output modes

The default output contract depends on stdout intentionally:

- terminal stdout renders the human transcript and compact activity;
- redirected stdout emits only the final assistant answer;
- progress and diagnostics go to stderr in non-terminal mode.

Streaming structured output uses the explicit flag:

```text
--jsonl
```

Each line is one versioned runtime event. V1 uses `--jsonl`, not `--json`, for
the interpreter because the output is a stream that may be consumed before the
submission completes. Finite administrative commands use `--json` for one
complete JSON document.

Every line has the envelope:

```json
{
  "schema": "ansi.runtime_event.v1",
  "event": {}
}
```

The tagged `event` projection is a public runtime type and must not expose the
crate-private `ReplOutput` serialization layout directly.

An implementation that must preserve the existing interpreter `--json` flag
may retain it as a deprecated alias for `--jsonl`. Help and new documentation
show only `--jsonl`; the alias must not affect `sessions --json` or
`store --json`.

## Session administration

The complete session command and JSON projection contract is defined by
[ANSI sessions CLI v1](sessions-cli-v1.md). Its shape is:

```text
ansi sessions
ansi sessions list
ansi sessions show SESSION [PROJECTION_OPTIONS]
ansi sessions rename SESSION NAME
ansi sessions delete SESSION [--yes]
```

Bare `ansi sessions` aliases `sessions list`. List and show are deterministic,
read-only store projections and never instantiate a model or workspace world.
Rename changes only workspace-local metadata. Delete removes namespace refs and
deletes no content-addressed objects.

Finite session output uses `--json`, never `--jsonl`.

## Store administration

The store namespace contains explicit maintenance actions:

```text
ansi store verify
ansi store rebuild
```

`verify` is read-only and checks content hashes, derivations, refs, indexes,
workspace roots, session projections, and provider payload hashes. `rebuild`
may replace disposable indexes and catalogs but never rewrites canonical
objects, journal events, derivations, branch heads, metadata, or provider
requests.

Both commands require an existing selected store. They use `--json` for one
complete result document with schema identity `ansi.store_verification.v1` or
`ansi.store_rebuild.v1`. A future physical reclamation command is named
`ansi store gc`; it must have a separate reachability and confirmation contract
and is not implied by `sessions delete`.

## Completion generation

```text
ansi completions bash|elvish|fish|powershell|zsh
```

Completion generation writes only the script to stdout, diagnostics to stderr,
and does not open a workspace or session store. Broken-pipe termination is a
successful early consumer exit.

## Relationship to the REPL

The REPL stays flat because an active workspace and session already provide
context:

```text
/history
/show N
/output N
/request [N]
/request diff A B
/context
/diff
/sessions
/switch SESSION
/fork N
/skills
/quit
```

Equivalent external inspection is explicit about the selected session:

```text
/history       -> ansi sessions show SESSION
/show N        -> ansi sessions show SESSION --turn N
/output N      -> ansi sessions show SESSION --turn N --output
/request       -> ansi sessions show SESSION --request
/request N     -> ansi sessions show SESSION --turn N --request
/sessions      -> ansi sessions list
```

The external CLI does not simulate REPL input to reuse these operations. Both
frontends share pure journal selection and projection helpers.

## JSON and schema policy

Every machine-readable public type has an explicit schema identity. Finite
commands emit exactly one JSON document; streaming interpreter mode emits one
JSON event per line. Public schemas must not depend directly on crate-private
Rust enum serialization.

Successful stdout contains only the requested human or structured result.
Diagnostics and errors go to stderr. A fatal error must not leave a partial
finite JSON document on stdout.

Session content, provider requests, command output, and encrypted reasoning
state are sensitive. JSON mode does not imply redaction.

## Exit status

All commands use:

- `0` for successful completion;
- `1` for execution, provider, store, projection, confirmation-declined, or
  other runtime failure;
- `2` for invalid command syntax, conflicting options, invalid selectors, or a
  required non-interactive confirmation that was not supplied.

Cancellation of an active interpreter submission returns `1`. A clean Ctrl-D,
`/quit`, successful completion-script broken pipe, or completed read-only
inspection returns `0`.

## Safety invariants

- Only the root interpreter path dispatches models or executes workspace
  actions.
- `sessions list|show`, `store verify`, `completions`, and future
  `harness list|show|diff` are effect-free with respect to the workspace and
  providers.
- Mutating administrative behavior requires an explicit action such as
  `rename`, `delete`, or `rebuild`.
- Commands never infer permission to install software, authenticate a provider,
  retry an ambiguous effect, or securely erase shared content.
- Shared options affect selection only and are never silently ignored.

## Help and completion behavior

Root help presents the interpreter first, then administrative namespaces. Run
options are grouped as model, harness/profile, session lifecycle, skills,
limits, and output rather than one alphabetical list.

Each namespace help shows its actions and only relevant shared options. Help
uses the canonical option spelling and indicates aliases or deprecations
without showing duplicate primary forms.

Generated completions include discovered static profiles and shells. Dynamic
session, skill, or harness names may be offered only through bounded,
read-only lookup that produces no unsolicited diagnostics.

## Acceptance criteria

- `ansi`, `ansi PROMPT`, and redirected-stdin modes retain their documented
  interactive and one-shot behavior.
- a literal prompt matching a command name works after `--`.
- `-C PATH` selects the same canonical workspace for interpreter, session,
  skill, and harness behavior without changing the parent shell.
- `--session-store PATH` is honored consistently by every store-backed command.
- `--resume` requires a selector and never consumes `PROMPT` ambiguously.
- `--choose-session` is the only session-picker spelling.
- interpreter `--jsonl` emits versioned newline-delimited events; finite
  administrative `--json` emits one versioned document.
- every inspection and maintenance command obeys its model, workspace-effect,
  and store-mutation contract.
- REPL and external session inspection select identical recorded facts.
- all commands use exit statuses `0`, `1`, and `2` consistently.
- help and completion output expose the canonical grammar in this document.
