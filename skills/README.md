# Use ansi from Codex or Claude Code

The [ansi skill](ansi/SKILL.md) walks a coding agent through setting up an
[ansi project](https://rlouf.github.io/ansi/reference/#quickstart) and adding
a plugin. You can start with an empty directory or bring an existing project.
The runtime has its own installation and model setup.

## Install

Run this command from your project directory and select Codex, Claude Code
or both when prompted.

```sh
npx skills add rlouf/ansi --skill ansi
```

Add `-g` to use the skill across projects, including in an empty directory.
You can also [install it manually](#manual-installation).

## Try it

After installation, open the target directory in your client. Start a prompt
with `$ansi` in Codex or `/ansi` in Claude Code. Try these in order or adapt
one to your project.

> Set up an ansi project in this empty folder. Create a reviewer for README.md
> and check the configuration. Stop before making a model call.

> Build an ansi plugin that lets my reviewer read a team checklist from the
> host. Give it one read-only tool and verify that ansi can discover it.

> Start a background README review with that agent. Give me the session ID
> and the command to collect the result from a second terminal.

The plugin example installs a Python MCP server on the host. Review the
server and its tool permissions before running it.

## Manual installation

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

For a personal installation across projects, use the last column. This makes
the skill available in a new directory before you create any files. Review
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
| How do I set up an ansi project from scratch with a README reviewer? | Explain how to create `ansi.toml` and the agent before checking the project. |
| How do I build a read-only checklist plugin for my ansi agent? | Show how to register the server, verify discovery and grant read access. |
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

Starting in an empty directory, the reviewer ran on ansi 0.10.1 with a
local model fixture. The test covered agent reload, background work,
recovery and a follow-up. ansi discovered the checklist tool, and a direct
MCP call returned the host file's contents using Python 3.12 and `mcp` 1.30.0.
The test skipped VM boot and the in-guest tool call.

Given each client's skill description, local Qwen3 1.7B selected ansi for
the three ansi tasks and skipped both formatting questions. Automatic
selection in a full session depends on the client and model. Hosted OpenAI
and Anthropic models remain unverified.
