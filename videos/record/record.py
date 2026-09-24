"""Records a scenario as an asciicast: a real zsh in a pseudo-terminal types
the scenario's commands, and every byte the terminal receives is kept with
its time.

The ansi on screen is the repository's own build, serving a real runtime.
Two things stand in for what a person's machine has: a scripted model
(fake_model.py), and the test shell controller, which runs the agent's
commands in a Bash on this machine instead of the VM. Everything else,
the commands' output included, happens for real.

    python3 videos/record/record.py 01_agent_is_a_session
    python3 videos/record/record.py --probe 01_agent_is_a_session

The first writes videos/public/recordings/01_agent_is_a_session.cast. The
second runs the same steps without a terminal and prints what each one
wrote, for writing a scenario.

A scenario that cannot be recorded here (it needs the VM, a connected
account, or a person at the keyboard) is a pseudo session instead: see
pseudo.py.
"""

import contextlib
import fcntl
import importlib.util
import json
import os
import pty
import random
import re
import select
import shutil
import signal
import struct
import subprocess
import sys
import termios
import time
from pathlib import Path

import fake_model

try:
    import pyte
except ImportError:
    sys.exit("recording needs pyte, which answers the terminal queries ansi makes: pip install pyte")

HERE = Path(__file__).resolve().parent
sys.path.insert(0, str(HERE / "scenarios"))
REPO = HERE.parent.parent
OUT = HERE.parent / "public" / "recordings"
DEMO = Path("/tmp/ansi-demo")
ESCAPES = re.compile(r"\x1b(\[[0-?]*[ -/]*[@-~]|\][^\x07]*\x07|[()][0-9A-B]|[=>])")
PROMPT_MARK = "❯"


def load(name):
    spec = importlib.util.spec_from_file_location(name, HERE / "scenarios" / f"{name}.py")
    module = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(module)
    return module


def binaries():
    subprocess.run(
        ["cargo", "build", "-q", "--bin", "ansi", "--bin", "ansi-test-shell-controller"],
        cwd=REPO, check=True,
    )
    return REPO / "target" / "debug"


class Demo:
    """The home, workspace, environment, model and runtime a scenario runs in."""

    def __init__(self, scenario, bin_dir):
        self.scenario = scenario
        self.bin_dir = bin_dir
        self.home = DEMO / "home"
        self.workspace = self.home / scenario.WORKSPACE
        real_home = os.environ["HOME"]
        self.env = {
            "HOME": str(self.home),
            "ZDOTDIR": str(self.home),
            "PATH": f"{bin_dir}:{real_home}/.cargo/bin:/usr/local/bin:/usr/bin:/bin",
            "TERM": "xterm-256color",
            "LANG": "C.UTF-8",
            "RUSTUP_HOME": os.environ.get("RUSTUP_HOME", f"{real_home}/.rustup"),
            "CARGO_HOME": os.environ.get("CARGO_HOME", f"{real_home}/.cargo"),
            "ANSI_SHELL_CONTROLLER": str(self.home / ".ansi" / "shell-controller"),
            # The agent's Bash finds the toolchain under the real home.
            "ANSI_HOST_SHELL_HOME": real_home,
            "GIT_CONFIG_GLOBAL": str(self.home / ".gitconfig"),
        }

    def ansi(self, *arguments, **options):
        return subprocess.run([self.bin_dir / "ansi", *arguments], env=self.env,
                              cwd=self.workspace, capture_output=True, **options)

    @contextlib.contextmanager
    def running(self):
        shutil.rmtree(DEMO, ignore_errors=True)
        self.workspace.mkdir(parents=True)
        self.model, endpoint, server = fake_model.serve(self.scenario.MODEL)
        ansi_home = self.home / ".ansi"
        ansi_home.mkdir()
        (ansi_home / "models.toml").write_text(
            f'[[models]]\nname = "default"\nmodel = "scripted"\nurl = "{endpoint}"\ndefault = true\n'
        )
        (ansi_home / "shell-controller").symlink_to(self.bin_dir / "ansi-test-shell-controller")
        (self.home / ".zshrc").write_text(
            "unsetopt prompt_sp\n"
            "PROMPT='%F{blue}%1~%f %F{magenta}❯%f '\n"
            + getattr(self.scenario, "ZSHRC", "")
        )
        (self.home / ".gitconfig").write_text(
            "[user]\n\tname = Demo\n\temail = demo@example.com\n[commit]\n\tgpgsign = false\n"
            "[core]\n\thooksPath = /dev/null\n[color]\n\tui = always\n"
        )
        self.scenario.setup(self.workspace, self.env)
        # A scenario that runs `ansi serve` itself starts without one.
        runtime = None
        if getattr(self.scenario, "RUNTIME", True):
            runtime = subprocess.Popen(
                [self.bin_dir / "ansi", "__shell-host", self.workspace, ansi_home / "ansi.sqlite"],
                env=self.env, cwd=self.workspace,
                stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL,
            )
        try:
            for _attempt in range(200 if runtime else 0):
                if self.ansi("status").returncode == 0:
                    break
                time.sleep(0.05)
            else:
                if runtime:
                    raise RuntimeError("the runtime did not start")
            yield self
        finally:
            self.ansi("stop")
            if runtime:
                runtime.kill()
            server.shutdown()
        if getattr(self.scenario, "STRICT", True) and self.model.served != len(self.scenario.MODEL):
            raise RuntimeError(
                f"the model served {self.model.served} of {len(self.scenario.MODEL)} replies"
            )


class Terminal:
    """One pane: a zsh in a pseudo-terminal, and what it has shown."""

    def __init__(self, env, cwd, width, height, clock):
        self.pid, self.fd = pty.fork()
        if self.pid == 0:
            os.chdir(cwd)
            os.execvpe("zsh", ["zsh", "-i"], env)
        fcntl.ioctl(self.fd, termios.TIOCSWINSZ, struct.pack("HHHH", height, width, 0, 0))
        self.clock = clock
        self.events = []
        self.screen = ""
        # A terminal answers queries such as the cursor position, which
        # ansi's REPL asks for; pyte keeps the screen state to answer them.
        fd = self.fd

        class Answering(pyte.Screen):
            def write_process_input(self, data):
                if os.environ.get("RECORD_DEBUG"):
                    print(f"answer {data!r} at {self.cursor.y},{self.cursor.x}", file=sys.stderr)
                os.write(fd, data.encode())

        self.emulator = Answering(width, height)
        self.stream = pyte.Stream(self.emulator)

    def received(self, data):
        text = data.decode("utf-8", "replace")
        self.events.append([self.clock.now(), "o", text])
        self.screen += text
        self.stream.feed(text)

    def quiet_at_prompt(self):
        plain = ESCAPES.sub("", self.screen[-400:]).rstrip("\r\n ")
        return plain.endswith(PROMPT_MARK)

    def close(self):
        try:
            os.write(self.fd, b"\x03exit\r")
        except OSError:
            pass


class Clock:
    def __init__(self):
        self.start = time.monotonic()

    def now(self):
        return round(time.monotonic() - self.start, 4)


class Session:
    """Every pane of a recording, read together on one clock."""

    def __init__(self, demo, panes):
        self.clock = Clock()
        self.panes = [Terminal(demo.env, demo.workspace, pane["width"], pane["height"], self.clock)
                      for pane in panes]
        self.last = 0.0

    def pump(self, seconds):
        deadline = time.monotonic() + seconds
        by_fd = {pane.fd: pane for pane in self.panes}
        while True:
            left = deadline - time.monotonic()
            if left <= 0:
                return
            ready, _, _ = select.select(list(by_fd), [], [], left)
            for fd in ready:
                try:
                    data = os.read(fd, 65536)
                except OSError:
                    data = b""
                if data:
                    by_fd[fd].received(data)
                else:
                    del by_fd[fd]
            if not by_fd:
                time.sleep(max(0, deadline - time.monotonic()))
                return

    def settled(self, pane, timeout):
        """Waits for a pane's prompt to come back and the terminal to go quiet."""
        deadline = time.monotonic() + timeout
        while time.monotonic() < deadline:
            before = len(pane.screen)
            self.pump(0.4)
            if len(pane.screen) == before and pane.quiet_at_prompt():
                return
        raise TimeoutError("the command did not return to the prompt")

    def type(self, pane, text, rng):
        for character in text:
            os.write(pane.fd, character.encode())
            self.pump(rng.uniform(0.03, 0.09))
        self.pump(0.35)
        pane.screen = ""
        os.write(pane.fd, b"\r")

    def keys(self, pane, data):
        pane.screen = ""
        os.write(pane.fd, data.encode())

    def mark(self, label):
        """An asciicast marker in the first pane: captions are timed to these."""
        self.panes[0].events.append([self.clock.now(), "m", label])

    def close(self):
        for pane in self.panes:
            pane.close()
        self.pump(0.5)
        # The recording ends at the last step; the exits are not part of it.
        for pane in self.panes:
            pane.events = [event for event in pane.events if event[0] <= self.last]
            try:
                os.kill(pane.pid, signal.SIGKILL)
            except ProcessLookupError:
                pass


def panes_of(scenario):
    if hasattr(scenario, "PANES"):
        return scenario.PANES
    return [{"width": scenario.WIDTH, "height": scenario.HEIGHT}]


def play(demo, session):
    rng = random.Random(7)
    for pane in session.panes:
        session.settled(pane, 10)
    for step in demo.scenario.STEPS:
        pane = session.panes[step.get("pane", 0)]
        if "mark" in step:
            session.mark(step["mark"])
        if "pause" in step:
            session.pump(step["pause"])
        elif "run" in step:
            # Off camera: prepares state the next steps show.
            subprocess.run(["zsh", "-c", step["run"]], env=demo.env, cwd=demo.workspace,
                           check=True, capture_output=True)
        elif "until" in step:
            # Off camera: waits, with the terminals still recording, until a
            # condition holds, such as a scheduled run having finished.
            deadline = time.monotonic() + step.get("timeout", 120)
            while subprocess.run(["zsh", "-c", step["until"]], env=demo.env,
                                 cwd=demo.workspace, capture_output=True).returncode != 0:
                if time.monotonic() > deadline:
                    raise TimeoutError(f"never true: {step['until']}")
                session.pump(0.5)
        elif "keys" in step:
            session.keys(pane, step["keys"])
        else:
            session.type(pane, step["type"], rng)
        if step.get("settle", "type" in step):
            session.settled(pane, step.get("timeout", 300))
        session.pump(step.get("hold", 1.2 if "type" in step or "keys" in step else 0))
        session.last = session.clock.now()


def record(name):
    scenario = load(name)
    demo = Demo(scenario, binaries())
    panes = panes_of(scenario)
    with demo.running():
        session = Session(demo, panes)
        try:
            play(demo, session)
        finally:
            session.close()
    OUT.mkdir(parents=True, exist_ok=True)
    for index, (pane, terminal) in enumerate(zip(panes, session.panes)):
        cast = OUT / (f"{name}.cast" if index == 0 else f"{name}.{index}.cast")
        header = {"version": 2, "width": pane["width"], "height": pane["height"],
                  "title": pane.get("title", scenario.TITLE), "workspace": scenario.WORKSPACE,
                  "env": {"TERM": "xterm-256color"}}
        with cast.open("w") as file:
            file.write(json.dumps(header) + "\n")
            for event in terminal.events:
                file.write(json.dumps(event, ensure_ascii=False) + "\n")
        print(f"wrote {cast.relative_to(REPO)}: {len(terminal.events)} events")
    print(f"{session.last:.1f}s")


def probe(name):
    scenario = load(name)
    demo = Demo(scenario, binaries())
    with demo.running():
        for step in scenario.STEPS:
            command = step.get("type") or step.get("run")
            if not command:
                continue
            result = subprocess.run(["zsh", "-ic", command], env=demo.env, cwd=demo.workspace,
                                    stdin=subprocess.DEVNULL,
                                    capture_output=True, text=True, timeout=300)
            print(f"$ {command}\n{result.stdout}", end="")
            if result.stderr.strip():
                print("[stderr]", ESCAPES.sub("", result.stderr)[-2000:])
            print(f"[exit {result.returncode}]\n")


if __name__ == "__main__":
    if sys.argv[1] == "--probe":
        probe(sys.argv[2])
    else:
        record(sys.argv[1])
