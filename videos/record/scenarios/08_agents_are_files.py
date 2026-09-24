"""Video 8, "Agents are Markdown files": an agent declared in the repo runs
on its schedule under `ansi serve`, with nobody at the keyboard."""

from csvline import csvline

TITLE = "Agents are Markdown files"
WORKSPACE = "csvline"
RUNTIME = False
PANES = [
    {"width": 100, "height": 4, "title": "ansi serve"},
    {"width": 100, "height": 15, "title": "csvline"},
]

AGENT = """---
name: Map
description: Keeps the repository map current.
schedules:
  - cron: "* * * * *"
---
Refresh MAP.md so it describes every top-level directory.
"""


def setup(workspace, env):
    csvline(workspace, env)
    (workspace / "agents").mkdir()
    (workspace / "agents" / "map.md").write_text(AGENT)


MODEL = [
    {"think": 1.0, "bash": "ls -d */"},
    {"think": 1.2, "bash": "printf '%s\\n' '# Map' '' "
        "'- agents/: agents that run on a schedule' "
        "'- src/: the line splitter' "
        "'- tests/: its integration tests' > MAP.md"},
    {"think": 0.8, "answer": "MAP.md now describes agents/, src/ and tests/."},
]

STEPS = [
    {"pause": 0.8},
    {"mark": "file", "pane": 1, "type": "cat agents/map.md", "hold": 2.5},
    {"mark": "agents", "pane": 1, "type": "ansi agents", "hold": 1.5},
    {"mark": "serve", "pane": 0, "type": "ansi serve", "settle": False, "hold": 2.0},
    {"until": "ansi sessions | grep -q completed", "timeout": 150},
    {"pause": 0.5},
    {"mark": "ran", "pane": 1, "type": "ansi sessions", "hold": 2.0},
    {"mark": "map", "pane": 1, "type": "cat MAP.md", "hold": 3.0},
]
STRICT = False
