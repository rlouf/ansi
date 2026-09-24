"""Video 1, "An agent is a session": pipe failing tests in, get a fix, ask
a follow-up in the same session, and look at the diff."""

from csvline import REGRESSION, csvline

TITLE = "An agent is a session"
WORKSPACE = "csvline"
WIDTH = 96
HEIGHT = 19

def setup(workspace, env):
    csvline(workspace, env)


MODEL = [
    # Turn 1: the failing test output arrives on stdin.
    {"think": 1.2, "bash": "sed -n '5,10p' src/lib.rs"},
    {"think": 1.4, "bash": "sed -i '7,8s/_next/next/; 8s/push(c)/push(next)/' src/lib.rs"},
    {"think": 0.9, "bash": "cat >> tests/split.rs <<'EOF'" + REGRESSION + "EOF"},
    {"think": 0.8, "bash": "cargo test -q --test split 2>&1 | tail -1"},
    {"think": 1.0, "answer":
        "Fixed escaped delimiters: the escape branch kept the backslash, not the escaped character.\n"
        "Added a regression test; all four tests pass."},
    # Turn 2: the follow-up, in the same session.
    {"think": 1.0, "bash": "cargo test -q --test split escape 2>&1 | tail -1"},
    {"think": 0.9, "answer":
        "Yes. Both `escaped_delimiter_stays_in_field` and the new regression test\n"
        "exercise escaped delimiters, and both pass."},
]

STEPS = [
    {"pause": 1.0},
    {"mark": "pipe", "type": "cargo test -q 2>&1 | ansi 'Fix the failing parser tests'", "hold": 2.5},
    {"mark": "continue", "type": "ansi --continue 'Does the fix preserve escaped delimiters?'",
     "hold": 2.5},
    {"mark": "diff", "type": "git diff --stat", "hold": 3.5},
]
