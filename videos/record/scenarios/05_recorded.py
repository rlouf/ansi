"""Video 5, "Everything is recorded": the session's turns, the commands
and their output, the exact request, and the journal behind them."""

from csvline import csvline

TITLE = "Everything is recorded"
WORKSPACE = "csvline"
WIDTH = 96
HEIGHT = 19


def setup(workspace, env):
    csvline(workspace, env)


MODEL = [
    {"think": 0.8, "bash": "grep -n 'push(c)' src/lib.rs"},
    {"think": 0.9, "answer": "Line 8 pushes the backslash instead of the escaped character."},
]

STEPS = [
    {"pause": 0.8},
    {"mark": "ask", "type": "ansi --name parser 'Why do escaped delimiters fail?'", "hold": 1.5},
    {"mark": "sessions", "type": "ansi sessions", "hold": 1.8},
    {"mark": "output", "type": "ansi sessions show parser --turn 1 --output", "hold": 2.5},
    {"mark": "request", "type": "ansi sessions show parser --turn 1 --request | grep -m1 'payload address'",
     "hold": 2.5},
    {"mark": "journal", "type": "ansi events --limit 12 | jq -r '\"\\(.cursor)  \\(.type)\"'", "hold": 3.5},
]
