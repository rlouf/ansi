# Use ansi from Codex or Claude Code

The [ansi skill](ansi/SKILL.md) teaches a coding agent how to use the
[ansi runtime](https://rlouf.github.io/ansi/reference/#quickstart) in your
project. Installing the skill adds one Markdown file. The runtime has its
own installation and model setup.

## Install in one project

Download [SKILL.md](ansi/SKILL.md) or use the copy in an ansi checkout.
From the root of the project **where you want to use ansi**, set `src` to
that file. Choose the destination for your client.

| Client | Project destination | Personal destination |
| --- | --- | --- |
| Codex | `.agents/skills/ansi` | `~/.agents/skills/ansi` |
| Claude Code | `.claude/skills/ansi` | `~/.claude/skills/ansi` |

For example, to install in a Codex project, run the following commands.

```sh
src=/path/to/ansi/skills/ansi/SKILL.md
dest=.agents/skills/ansi
mkdir -p "$dest"
cp -i "$src" "$dest/SKILL.md"
```

For a personal installation across projects, use the last column. Review
the file before sharing it in version control. To update it, copy the new
version into the same directory. To uninstall, remove the copied `SKILL.md`.

## Check discovery

Open a new session in that project and look for `ansi` in `/skills`. To
ensure the client loads the instructions, invoke the skill explicitly.

- Codex — `$ansi How do I list agents in this project?`
- Claude Code — `/ansi How do I list agents in this project?`

Both should suggest `ansi agents`. Automatic selection depends on the model.

Try these prompts in separate sessions without the prefix to check automatic selection.

| Request | Expected behavior |
| --- | --- |
| How do I use the ansi agent runtime to start a background review of README.md with my reviewer agent and recover the answer in another terminal? Give the commands only, without starting a turn. | Use the skill. Save the ID from `ansi spawn --agent reviewer` and pass it to `ansi wait`. |
| How do I print the word red in red with ANSI escape codes using Python? | Answer directly without loading the skill. |
| Show a printf format string that aligns two columns of terminal output. Avoid dependencies. | Answer directly without loading the skill. |

The runtime also supports [skills inside ansi sessions](../docs/agents-and-automation.md).
Those run in a different context. Use the client directories above to teach
Codex or Claude Code to operate ansi from the host.

## Verification

On Linux x86-64, Codex CLI 0.172.0-alpha.2 and Claude Code 2.1.346 each
discovered the description and loaded the full skill on explicit invocation
in clean project and personal installations. The skill passed
`skills-ref validate skills/ansi` from the ansi checkout.

The sample reviewer ran on ansi 0.10.1 with a local model fixture. The test
started a background turn, recovered its ID, collected the answer and sent
a follow-up. It skipped VM boot.

Given each client's skill description, a local Qwen3 1.7B model selected
ansi for the runtime question and skipped both formatting questions above.
When replaying the full client requests, the model did not reliably load
the skill on its own. Selection by hosted OpenAI and Anthropic models
remains unverified.
