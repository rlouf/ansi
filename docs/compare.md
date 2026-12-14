# How does ansi differ from other tools?

**ansi is an agent runtime.** It provides a Linux workspace, controls
which tools an agent can use and keeps the agent working after you
disconnect. You can use its built-in coding harness or run Claude Code
or Codex CLI inside it.

## Claude Code and Codex CLI

[Claude Code](https://code.claude.com/docs/en/quickstart) and
[Codex CLI](https://learn.chatgpt.com/docs/codex/cli) are **coding harnesses**.
Like ansi’s built-in harness, both can edit files, run tests and
[resume a conversation](https://code.claude.com/docs/en/sessions).
Run them directly to use your machine’s tools and their own approval settings.

**For interactive work**, use [`ansi run claude` or `ansi run codex`](coming-from-other-harnesses.md#run-claude-code-or-codex-inside-ansi)
to open the same CLI in your [project’s Linux VM](models-and-environment.md#example-ansitoml).
The VM has no direct internet access. Model and plugin credentials stay
on the host. Edits still change your checkout.

**For automation**, set [`runner: claude` or `runner: codex`](agents-and-automation.md#useful-agent-frontmatter-options)
in the agent’s definition. You can switch harnesses for new sessions
while keeping the same [tool permissions](plugins.md#granting-plugins-to-custom-agents),
[schedules and event subscriptions](agents-and-automation.md#start-the-workspace-runtime).

## Agent SDKs

The [Codex SDK](https://learn.chatgpt.com/docs/codex-sdk) and
[Claude Agent SDK](https://code.claude.com/docs/en/agent-sdk/overview)
give your app **direct control over a specific harness**. Your code can
configure a Codex thread or handle tool approvals for Claude Code.

The [OpenHands SDK](https://docs.openhands.dev/sdk/arch/workspace) lets
you **build your own agent** in Python and choose its tools and workspace.
Its [ACPAgent](https://docs.openhands.dev/sdk/guides/agent-acp) can also
delegate work to ansi through [`ansi acp`](sessions-and-workflows.md#editor-and-tui-clients-acp).

The [ansi Python SDK](../sdk/python/README.md#run-an-agent) is a **client
for the ansi runtime**. Your app calls an agent by name. The runtime
manages its workspace, credentials and tools. You can switch harnesses
without changing the client code.

## LangGraph

[LangGraph](https://docs.langchain.com/oss/python/langgraph/graph-api)
lets you **define a workflow in code**. Nodes run functions, edges decide
what runs next and [checkpoints](https://docs.langchain.com/oss/python/langgraph/persistence)
save workflow state. You can branch, loop or [pause for human input](https://docs.langchain.com/oss/python/langgraph/interrupts).

In ansi, **agents coordinate through events**. An agent can
[wait for an event or a child agent’s result](agents-and-automation.md#event-driven-agent-choreography).
When it arrives, the runtime resumes the same session with its conversation history.

An ansi agent can **keep working while LangGraph is paused**. A node can
start an ansi turn and save the session and turn IDs in graph state.
When the workflow resumes, another node can
[retrieve the result](../sdk/python/README.md#run-an-agent).

*External documentation checked 14 December 2026.*
