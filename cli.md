# CLI help and guidance

ANSI's CLI is mechanically competent, but it is not yet as helpful as CLIs known for excellent developer experience. Against that standard, the current experience is roughly 5/10: the parser surface is solid, while product explanation and workflow guidance are sparse.

## What already works

- The `sessions`, `skills`, and `store` hierarchy is small and coherent.
- Short and long help are distinct.
- Defaults, environment variables, and enumerated values are exposed.
- Argument conflicts and usage errors generally produce appropriate exit codes.
- Human-readable and JSON output modes are available.
- Shell completion scripts can be generated.

## Where the experience falls short

### Help describes syntax rather than teaching ANSI

The top-level help provides a one-line description followed immediately by the command and option inventory. It does not establish a mental model, show the common invocation forms, provide a minimal example, or point to deeper documentation.

The rendered usage is also misleading:

```text
ansi [OPTIONS] [PROMPT] [COMMAND]
```

`PROMPT` and `COMMAND` are alternatives, not values users normally provide in sequence. The intended forms should be presented separately:

```text
ansi [OPTIONS]
ansi [OPTIONS] 'PROMPT'
ansi <COMMAND> [OPTIONS]
```

### Important options are unexplained

`ansi sessions show` exposes `--turn`, `--last`, `--output`, `--request`, `--events`, `--after`, and `--limit` without help text. A user can see the switches but cannot infer the default behavior, their relationships, or the workflows they support.

Skills help lists the selector grammar but does not explain:

- discovery roots and precedence;
- project versus global scope;
- how `--skill-dir` affects discovery;
- how `only:NAME[,NAME...]` behaves;
- how `$skill-name` activates a skill in a prompt;
- how listing, inspecting, validating, and activating fit together.

The store commands likewise assume that users already understand the durable content store, what verification covers, which data rebuilding changes, and when rebuilding is appropriate.

### The displayed interface is not always trustworthy

Global options appear in help for commands that reject or ignore them. For example, completions advertises `-C` and `--session-store`, then rejects them at runtime. Help should display only valid combinations, and accepted options should never be silently irrelevant.

There is also an ambiguity between root commands and one-shot prompts. A typo such as:

```console
$ ansi skils
```

is treated as a prompt, invokes the agent, and exits successfully instead of suggesting `ansi skills`. Near-matches to administrative commands should produce a correction while retaining an explicit escape hatch for literal prompts, such as:

```text
Did you mean `ansi skills`?
To send `skils` as a literal prompt, run `ansi -- skils`.
```

### Commands do not guide the next action

Human-facing empty states and errors stop after describing the current state:

```text
No sessions in this workspace.
```

```text
no selected skills
```

```text
error: skill NAME is not selected
```

These are correct but inert. The CLI should recommend one or two contextually useful commands, in the style of workflow-oriented developer tools:

```text
No sessions in this workspace.

Next steps:
  Start an interactive session: ansi
  Start a named session:       ansi --name NAME
```

Other useful continuations include:

- missing session: suggest `ansi sessions list`;
- missing skill: suggest `ansi skills list` and, when relevant, a selector;
- valid skill package: suggest inspecting it and show the activation syntax;
- empty skill catalog: identify the roots checked and show where to create or add a skill;
- generated completion script: show how to install or source it for the selected shell;
- created session: show how to resume and inspect it.

Suggestions should be limited to human-facing output, preferably when stdout is a terminal. JSON and other machine-readable output must remain stable and free of guidance text.

## Target help design

Use two complementary layers:

1. Keep `-h` compact and scannable.
2. Make `--help` explanatory, with a mental model, invocation forms, common workflows, examples, and pointers to deeper help.

A stronger top-level long help would begin along these lines:

```text
ANSI is a terminal coding agent for interactive and one-shot work.

Usage:
  ansi [OPTIONS]
  ansi [OPTIONS] 'PROMPT'
  ansi <COMMAND> [OPTIONS]

Examples:
  ansi
  ansi 'Explain this repository'
  ansi --continue
  ansi sessions list
  ansi skills list
```

Group root options by user intent rather than presenting one undifferentiated list. Likely groups are model selection, agent behavior, environment and integrations, skills, sessions, and output.

Subcommand long help should explain the underlying concept before enumerating flags. In particular:

- `sessions show` should document its default view and give examples for inspecting a turn, output, request, and paginated events;
- `skills` should explain discovery, precedence, selection, validation, and activation as one workflow;
- `store` should explain verification versus rebuilding and the safety implications of each;
- `completions` should include installation examples for supported shells.

## Implementation order

1. Make usage and option visibility accurate.
2. Add descriptions for every public argument and flag.
3. Handle near-miss root commands without accidentally invoking the agent.
4. Add example-led long help and intentional option headings.
5. Add contextual next steps to successful results, empty states, and recoverable errors.
6. Snapshot the complete help tree and representative error output.

Help tests should verify rendered behavior, not merely assert that selected words are present. Golden or snapshot coverage should include:

- top-level `-h` and `--help`;
- every administrative command and subcommand;
- empty session and skill states;
- missing session and skill errors;
- conflicting options;
- near-miss root commands;
- TTY human output versus JSON and piped output.

The goal is not to add prose everywhere. It is to ensure that every help screen explains the task at hand, every displayed invocation is valid, and every human-facing outcome leaves the user oriented toward the next useful action.
