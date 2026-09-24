"""Video 9, "Plugins, with credentials kept on the host" (pseudo session).

Needs a connected Google account, so it is written by hand. The CLI texts
are ansi's (src/cli/plugins.rs, src/host/plugins/authorize.rs), the tool
list is the bundled manifest's (plugins/gmail/plugin.yaml: three read
tools), and the call follows the README's example. The account and what
the mail says are made up.
"""

TITLE = "Plugins, with credentials kept on the host"
WORKSPACE = "csvline"
WIDTH = 96
HEIGHT = 19

AGENT = """---
name: Triage
description: Summarizes unread mail about csvline.
plugins:
  gmail: [read]
---
Summarize unread threads that mention csvline."""


def script(s):
    you = s.pane()
    s.wait(0.8).mark("install")
    you.type("ansi plugins install gmail")
    you.out("installed gmail in /home/you/.ansi/plugins/gmail")
    s.wait(0.4)
    you.out("gmail needs access to your Google account.")
    you.out("Opening your browser to authorize…")
    s.wait(2.2).mark("connected")
    you.out("✓ Connected you@example.com")
    you.out("  Access: read")
    you.out("  Try in ansi: call /tools/gmail/get_message --schema")
    you.prompt()
    s.wait(1.6).mark("show")
    you.type("ansi plugins show gmail")
    you.out(
        "gmail  Search and read Gmail, download attachments.\n"
        "version   3\n"
        "server    https://gmailmcp.googleapis.com/mcp/v1\n"
        "provider  google\n"
        "directory /home/you/.ansi/plugins/gmail\n"
        "accounts  you@example.com\n"
        "tools\n"
        "  /tools/gmail/get_message\n"
        "  /tools/gmail/get_thread\n"
        "  /tools/gmail/search_threads",
        pause=0.03,
    )
    you.prompt()
    s.wait(2.2).mark("grant")
    you.type("cat agents/triage.md")
    you.out(AGENT, pause=0.03)
    you.prompt()
    s.wait(2.2).mark("use")
    you.type("ansi --agent triage 'What is new?'")
    you.turn(
        ["call --list",
         "echo '{\"query\":\"is:unread csvline\",\"view\":\"THREAD_VIEW_MINIMAL\"}' > /tmp/q",
         "call /tools/gmail/search_threads < /tmp/q | jq -c '.structuredContent'"],
        "Two unread threads mention csvline: a report that escaped tabs split fields,\n"
        "and a question about the next release.",
    )
    you.prompt()
    s.wait(3.0)
