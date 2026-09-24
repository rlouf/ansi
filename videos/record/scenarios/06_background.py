"""Video 6, "Let it work while you do something else": spawn a session,
attach to it from another terminal, keep working, queue a follow-up, and
wait for the answer."""

from csvline import REGRESSION, csvline

TITLE = "Let it work while you do something else"
WORKSPACE = "csvline"
PANES = [
    {"width": 64, "height": 18, "title": "ansi attach tests"},
    {"width": 64, "height": 18, "title": "your shell"},
]


def setup(workspace, env):
    csvline(workspace, env)


MODEL = [
    # Turn 1, spawned.
    {"think": 3.0, "bash": "sed -n '5,10p' src/lib.rs"},
    {"think": 3.0, "bash": "sed -i '7,8s/_next/next/; 8s/push(c)/push(next)/' src/lib.rs"},
    {"think": 2.5, "bash": "cargo test -q --test split 2>&1 | tail -1"},
    {"think": 1.5, "answer": "Fixed: the escape branch kept the backslash.\nAll three tests pass."},
    # Turn 2, sent while you kept working.
    {"think": 1.5, "bash": "cat >> tests/split.rs <<'EOF'" + REGRESSION + "EOF"},
    {"think": 1.2, "bash": "cargo test -q --test split 2>&1 | tail -1"},
    {"think": 1.0, "answer": "Added a regression test for escaped delimiters.\nAll four tests pass."},
]

STEPS = [
    {"pause": 0.8},
    {"mark": "spawn", "pane": 1, "type": "ansi spawn --name tests 'Fix the failing tests'", "hold": 0.8},
    {"mark": "follow", "pane": 0, "type": "ansi attach tests", "settle": False, "hold": 0.5},
    {"mark": "free", "pane": 1, "type": "git log --oneline", "hold": 0.5},
    {"pane": 1, "type": "ansi sessions", "hold": 0.5},
    {"until": "ansi sessions | grep -q completed", "timeout": 60},
    {"pause": 1.5},
    {"mark": "send", "pane": 1, "type": "ansi send tests 'Also add a regression test'", "hold": 0.3},
    {"mark": "wait", "pane": 1, "type": "ansi wait tests", "hold": 3.0},
]
