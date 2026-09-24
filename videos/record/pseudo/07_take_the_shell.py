"""Video 7, "Take over the shell" (pseudo session).

Needs the VM and a person at the keyboard, so it is written by hand. The
messages are ansi's (src/cli/terminal.rs): "Waiting for shell control …",
"Returning control when the command finishes; Ctrl-C interrupts." and
"Detached.", and the attached shell's prompt is the one the guest sets
(PS1='ansi \\w \\$ ', crates/shell/src/shell.rs). Ctrl-] is not echoed.
"""

from pseudo import prompt_for

TITLE = "Take over the shell"
WORKSPACE = "csvline"
WIDTH = 96
HEIGHT = 19
GUEST = "ansi /workspace $ "
LINE_8 = "8:                fields.last_mut().unwrap().push(c);"


def script(s):
    you = s.pane()
    s.wait(0.8).mark("ask")
    you.type("ansi --name tests 'Find where escapes are handled, and keep your place'")
    you.turn(
        ["cd /workspace", "export FOCUS=src/lib.rs", "rg -n 'push\\(c\\)' $FOCUS"],
        "Escapes are handled in src/lib.rs; line 8 pushes the backslash instead of the\n"
        "escaped character. I'm in /workspace with FOCUS set to that file.",
    )
    you.prompt()
    s.wait(1.5).mark("attach")
    you.type("ansi attach --shell tests")
    you.out("Waiting for shell control · Ctrl-] returns control at the next command boundary")
    s.wait(0.6)
    you.set_prompt(GUEST).prompt()
    s.wait(1.0).mark("state")
    you.type("echo $FOCUS")
    you.out("src/lib.rs").prompt()
    s.wait(0.8)
    you.type("rg -n 'push\\(c\\)' $FOCUS")
    you.out(LINE_8).prompt()
    s.wait(1.0).mark("mine")
    you.type("export REVIEWED=yes")
    you.prompt()
    s.wait(1.2).mark("return")
    you.write("\r\nReturning control when the command finishes; Ctrl-C interrupts.\r\n")
    s.wait(0.4)
    you.write("\r\nDetached.\r\n")
    you.set_prompt(prompt_for(WORKSPACE)).prompt()
    s.wait(1.5).mark("continue")
    you.type("ansi --continue 'Fix line 8 if I reviewed it'")
    you.turn(
        ["echo $REVIEWED", "sed -i '8s/push(c)/push(next)/' $FOCUS"],
        "You set REVIEWED=yes, so I fixed line 8 of src/lib.rs.",
    )
    you.prompt()
    s.wait(3.0)
