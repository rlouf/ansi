"""Writes a pseudo session: an asciicast authored by hand, for a scene this
machine cannot record (it needs the VM, a person at the keyboard, or a
connected account).

A pseudo session is built from the same pieces a real recording shows:
the zsh prompt the recorder uses, typing at the recorder's pace, and ansi's
activity display drawn with the escape sequences real recordings contain.
Its text should come from ansi's source (help text, messages, listings),
so what it shows is what ansi prints. Its cast header says "pseudo": true,
and the video labels it a simulated session.

    python3 videos/record/pseudo.py 03_vm
"""

import importlib.util
import json
import random
import sys
from pathlib import Path

HERE = Path(__file__).resolve().parent
OUT = HERE.parent / "public" / "recordings"

DIM, RESET = "\x1b[2m", "\x1b[0m"
CLEAR_LINE = "\r\x1b[2K"


def prompt_for(directory):
    return f"\x1b[34m{directory}\x1b[39m \x1b[35m❯\x1b[39m "


class Pane:
    def __init__(self, session, width, height, title, prompt):
        self.session = session
        self.width = width
        self.height = height
        self.title = title
        self.prompt_text = prompt
        self.events = []

    def write(self, text):
        self.events.append([round(self.session.clock, 4), "o", text])

    def set_prompt(self, text):
        """The prompt of whatever shell the pane is now in."""
        self.prompt_text = text
        return self

    # What a person does.

    def prompt(self):
        self.write(self.prompt_text)
        return self

    def type(self, command, then=None):
        """Types a command at the prompt and presses return."""
        for character in command:
            self.write(character)
            self.session.wait(self.session.rng.uniform(0.03, 0.09))
        self.session.wait(0.35)
        self.write("\r\n")
        return self

    def keys(self, shown):
        """A control key, echoed the way the terminal shows it (e.g. ^C)."""
        self.write(shown)
        return self

    # What the terminal shows.

    def out(self, text, pause=0.0):
        """Prints text, a line at a time."""
        for line in text.split("\n"):
            self.write(line + "\r\n")
            if pause:
                self.session.wait(pause)
        return self

    def turn(self, commands, answer, think=1.0, run=0.6):
        """One ansi turn as its activity display draws it: thinking, each
        command running and then ran, and the answer."""
        self.write("\r\n")
        for command in commands:
            self.status("◌ thinking", think)
            self.status(f"◌ running · $ {command}", run)
            self.write(f"{CLEAR_LINE}{DIM}  ✓ ran · $ {command}{RESET}\r\n")
        self.status("◌ thinking", think)
        self.write(CLEAR_LINE)
        for word_line in answer.split("\n"):
            words = word_line.split(" ")
            for index, word in enumerate(words):
                self.write(word if index == 0 else " " + word)
                self.session.wait(0.04)
            self.write("\r\n")
        return self

    def status(self, text, seconds):
        self.write(f"{CLEAR_LINE}{DIM}  {text}{RESET}")
        self.session.wait(seconds)


def ls_columns(names, width):
    """Lays names out as GNU ls does on a terminal: sorted down columns,
    two spaces apart, in as many columns as fit the width."""
    names = sorted(names)
    for columns in range(len(names), 0, -1):
        rows = -(-len(names) // columns)
        grid = [names[column * rows:(column + 1) * rows] for column in range(columns)]
        grid = [column for column in grid if column]
        widths = [max(len(name) for name in column) for column in grid]
        if sum(widths) + 2 * (len(grid) - 1) <= width:
            lines = []
            for row in range(rows):
                cells = []
                for index, column in enumerate(grid):
                    if row < len(column):
                        last = index == len(grid) - 1 or row >= len(grid[index + 1])
                        cells.append(column[row] if last else column[row].ljust(widths[index] + 2))
                lines.append("".join(cells).rstrip())
            return "\n".join(lines)
    return "\n".join(names)


class Session:
    def __init__(self, scenario):
        self.clock = 0.0
        self.rng = random.Random(7)
        self.marks = []
        panes = getattr(scenario, "PANES", None) or [
            {"width": scenario.WIDTH, "height": scenario.HEIGHT}]
        self.panes = [
            Pane(self, pane["width"], pane["height"], pane.get("title", scenario.TITLE),
                 pane.get("prompt", prompt_for(scenario.WORKSPACE)))
            for pane in panes
        ]

    def wait(self, seconds):
        self.clock += seconds
        return self

    def mark(self, label):
        self.marks.append([round(self.clock, 4), "m", label])
        return self

    def pane(self, index=0):
        return self.panes[index]


def build(name):
    spec = importlib.util.spec_from_file_location(name, HERE / "pseudo" / f"{name}.py")
    scenario = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(scenario)
    session = Session(scenario)
    for pane in session.panes:
        pane.prompt()
    scenario.script(session)
    OUT.mkdir(parents=True, exist_ok=True)
    for index, pane in enumerate(session.panes):
        events = pane.events + (session.marks if index == 0 else [])
        events.sort(key=lambda event: event[0])
        cast = OUT / (f"{name}.cast" if index == 0 else f"{name}.{index}.cast")
        header = {"version": 2, "width": pane.width, "height": pane.height,
                  "title": pane.title, "workspace": scenario.WORKSPACE, "pseudo": True,
                  "env": {"TERM": "xterm-256color"}}
        with cast.open("w") as file:
            file.write(json.dumps(header) + "\n")
            for event in events:
                file.write(json.dumps(event, ensure_ascii=False) + "\n")
        print(f"wrote {cast.relative_to(HERE.parent.parent)}: {len(events)} events")
    print(f"{session.clock:.1f}s")


if __name__ == "__main__":
    build(sys.argv[1])
