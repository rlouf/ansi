"""Video 4, "One tool: Bash": the model reads, searches, edits and tests
through shell commands, and the request it was sent offers nothing else."""

from csvline import csvline

TITLE = "One tool: Bash"
WORKSPACE = "csvline"
WIDTH = 96
HEIGHT = 19


def setup(workspace, env):
    csvline(workspace, env)


MODEL = [
    {"think": 1.0, "bash": "grep -rn 'escape' src tests | head -5"},
    {"think": 1.0, "bash": "sed -n '5,10p' src/lib.rs"},
    {"think": 1.2, "bash": "sed -i '7,8s/_next/next/; 8s/push(c)/push(next)/' src/lib.rs"},
    {"think": 0.8, "bash": "cargo test -q --test split 2>&1 | tail -1"},
    {"think": 0.8, "bash": "git diff --stat"},
    {"think": 0.9, "answer":
        "Searched, read, edited and tested with shell commands: the escape branch now\n"
        "keeps the escaped character, and all three tests pass."},
]

STEPS = [
    {"pause": 0.8},
    {"mark": "ask", "type": "ansi --name parser 'Fix escaped delimiters'", "hold": 2.5},
    {"mark": "request", "type": "ansi sessions show parser --last --request | grep -m1 -A1 'Available tools'",
     "hold": 3.5},
]
