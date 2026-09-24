"""Video 3, "Every command runs in a VM" (pseudo session).

Needs the Linux VM, so it is written by hand. The texts are ansi's: the
command lines are what the activity display prints for them, and the
agent's commands only use what the VM's sandbox provides (it has no git or
cargo; see crates/shell/src/toolset.sh). The answers are the model's, and
the model is scripted here as everywhere in this series.
"""

TITLE = "Every command runs in a VM"
WORKSPACE = "csvline"
WIDTH = 96
HEIGHT = 19


def script(s):
    you = s.pane()
    s.wait(0.8).mark("ask")
    you.type("ansi 'Read /help, then tell me where you are running'")
    you.turn(
        ["cat /help", "ls /", "ls /workspace"],
        "I'm in a Bash inside a Linux VM that starts at /. Your project is mounted\n"
        "read/write at /workspace; my home and /tmp are private, and credentials stay\n"
        "on the host.",
    )
    you.prompt()
    s.wait(1.8).mark("write")
    you.type("ansi --continue 'Put a one-line summary in /workspace/NOTES.md'")
    you.turn(
        ["echo 'csvline: splits lines, with escapes' > /workspace/NOTES.md"],
        "Wrote /workspace/NOTES.md.",
    )
    you.prompt()
    s.wait(1.4).mark("host")
    you.type("cat NOTES.md")
    you.out("csvline: splits lines, with escapes")
    you.prompt()
    s.wait(3.0)
