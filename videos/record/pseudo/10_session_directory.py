"""Video 10, "Every session is a directory" (pseudo session).

Needs the VM, so it is written by hand, from the agent's side of the
namespace: the VM root the toolset builds (crates/shell/src/toolset.sh),
/help (src/host/services/namespace.rs), and a session directory as the
namespace contract lists it (spec/namespace-v0.md,
spec/vectors/namespace/tree.json). The identifiers are made up in the
formats ansi uses.
"""

from pseudo import ls_columns, prompt_for

TITLE = "Every session is a directory"
WORKSPACE = "csvline"
WIDTH = 96
HEIGHT = 19
GUEST = "ansi / $ "

ROOT = ("agent agents bin context dev help home lib lib64 now proc run self skills tmp tools "
        "usr workspace").split()
SESSION = "agents config.json ctl events progress questions session.json status turns".split()
HELP = (
    "ANSI environment\n\n"
    "/workspace is your project in the VM and /tmp is private scratch space. Read "
    "/context/current.json for the last prepared model context and /context/pins.json for its "
    "harness-required components. Read /now for the current host time in UTC (RFC 3339), "
    "refreshed on each open. Read /tools/help and tool help/schema files. Use call SERVICE JSON "
    "for tools. Read /agents/help to create and steer child sessions through files. Credentials "
    "remain on the host. Bash preserves its working directory and variables across turns in "
    "the VM."
)


def wrap(text, width):
    """Wraps as a terminal does: at the width, mid-word."""
    lines = []
    for line in text.split("\n"):
        while len(line) > width:
            lines.append(line[:width])
            line = line[width:]
        lines.append(line)
    return "\n".join(lines)


def script(s):
    you = s.pane()
    s.wait(0.8).mark("attach")
    you.type("ansi attach --shell tests")
    you.out("Waiting for shell control · Ctrl-] returns control at the next command boundary")
    s.wait(0.6)
    you.set_prompt(GUEST).prompt()
    s.wait(1.0).mark("root")
    you.type("ls /")
    you.out(ls_columns(ROOT, WIDTH)).prompt()
    s.wait(1.8).mark("help")
    you.type("cat /help")
    you.out(wrap(HELP, WIDTH)).prompt()
    s.wait(3.0).mark("session")
    you.type("ls /agents/self")
    you.out(ls_columns(SESSION, WIDTH)).prompt()
    s.wait(1.8).mark("turns")
    you.type("cat /agents/self/turns/1/input")
    you.out("Fix the failing tests").prompt()
    s.wait(1.2)
    you.type("cat /agents/self/turns/1/status")
    you.out("completed").prompt()
    s.wait(1.8).mark("context")
    you.type("jq -c '{run_id, prompt_object_id}' /context/current.json")
    you.out('{"run_id":"run-4f6d0b2e-8a51-4c73-9d0e-2b7f1c9a6e35",'
            '"prompt_object_id":"b3:9c1e57a2d04b8f36e1a0c95d7b24f8e6103ad9c47e5b2f18a6d3c0e97b41f5a2"}')
    you.prompt()
    s.wait(2.5).mark("tools")
    you.type("ls /tools/gmail")
    you.out("get_message  get_thread  search_threads").prompt()
    s.wait(3.0)
