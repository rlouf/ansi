"""Records a scenario as an asciicast: a real zsh in a pseudo-terminal types
the scenario's commands, and every byte the terminal receives is kept with
its time.

The ansi on screen is the repository's own build, serving a real runtime.
Two things stand in for what a person's machine has: a scripted model
(fake_model.py), and the test shell controller, which runs the agent's
commands in a Bash on this machine instead of the VM. Everything else,
the commands' output included, happens for real.

    python3 videos/record/record.py 01_agent_is_a_session

writes videos/public/recordings/01_agent_is_a_session.cast.
"""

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
import fcntl
import termios
import time
from pathlib import Path

import fake_model

HERE = Path(__file__).resolve().parent
REPO = HERE.parent.parent
OUT = HERE.parent / "public" / "recordings"
DEMO = Path("/tmp/ansi-demo")
ESCAPES = re.compile(r"\x1b(\[[0-?]*[ -/]*[@-~]|\][^\x07]*\x07|[()][0-9A-B]|[=>])")
PROMPT_MARK = "❯ "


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


class Terminal:
    def __init__(self, env, cwd, width, height):
        self.pid, self.fd = pty.fork()
        if self.pid == 0:
            os.chdir(cwd)
            os.execvpe("zsh", ["zsh", "-i"], env)
        fcntl.ioctl(self.fd, termios.TIOCSWINSZ, struct.pack("HHHH", height, width, 0, 0))
        self.start = time.monotonic()
        self.events = []
        self.screen = ""
        self.last = 0.0

    def pump(self, seconds):
        deadline = time.monotonic() + seconds
        while True:
            left = deadline - time.monotonic()
            if left <= 0:
                return
            ready, _, _ = select.select([self.fd], [], [], left)
            if not ready:
                continue
            try:
                data = os.read(self.fd, 65536)
            except OSError:
                return
            if not data:
                return
            text = data.decode("utf-8", "replace")
            self.events.append([round(time.monotonic() - self.start, 4), "o", text])
            self.screen += text

    def settled(self, timeout):
        """Waits for the prompt to come back and the terminal to go quiet."""
        deadline = time.monotonic() + timeout
        while time.monotonic() < deadline:
            before = len(self.screen)
            self.pump(0.4)
            plain = ESCAPES.sub("", self.screen[-400:]).rstrip("\r\n ")
            if len(self.screen) == before and plain.endswith(PROMPT_MARK.strip()):
                return
        raise TimeoutError("the command did not return to the prompt")

    def type(self, text, rng):
        for character in text:
            os.write(self.fd, character.encode())
            self.pump(rng.uniform(0.03, 0.09))
        self.pump(0.35)
        self.screen = ""
        os.write(self.fd, b"\r")

    def mark(self, label):
        """An asciicast marker: the video times its captions to these."""
        self.events.append([round(time.monotonic() - self.start, 4), "m", label])

    def close(self):
        os.write(self.fd, b"exit\r")
        self.pump(0.5)
        # The recording ends at the last prompt; the exit is not part of it.
        self.events = [event for event in self.events if event[0] <= self.last]
        try:
            os.kill(self.pid, signal.SIGKILL)
        except ProcessLookupError:
            pass


def main(name):
    scenario = load(name)
    bin_dir = binaries()
    shutil.rmtree(DEMO, ignore_errors=True)
    home = DEMO / "home"
    workspace = home / scenario.WORKSPACE
    workspace.mkdir(parents=True)

    script, endpoint, server = fake_model.serve(scenario.MODEL)
    (home / ".ansi").mkdir()
    (home / ".ansi" / "models.toml").write_text(
        f'[[models]]\nname = "default"\nmodel = "scripted"\nurl = "{endpoint}"\ndefault = true\n'
    )
    controller = home / ".ansi" / "shell-controller"
    controller.symlink_to(bin_dir / "ansi-test-shell-controller")
    (home / ".zshrc").write_text(
        "unsetopt prompt_sp\n"
        "PROMPT='%F{blue}%1~%f %F{magenta}❯%f '\n"
    )
    real_home = os.environ["HOME"]
    env = {
        "HOME": str(home),
        "ZDOTDIR": str(home),
        "PATH": f"{bin_dir}:{real_home}/.cargo/bin:/usr/local/bin:/usr/bin:/bin",
        "TERM": "xterm-256color",
        "LANG": "C.UTF-8",
        "RUSTUP_HOME": os.environ.get("RUSTUP_HOME", f"{real_home}/.rustup"),
        "CARGO_HOME": os.environ.get("CARGO_HOME", f"{real_home}/.cargo"),
        "ANSI_SHELL_CONTROLLER": str(controller),
        # The agent's Bash finds the toolchain under the real home.
        "ANSI_HOST_SHELL_HOME": real_home,
        "GIT_CONFIG_GLOBAL": str(home / ".gitconfig"),
    }
    (home / ".gitconfig").write_text(
        "[user]\n\tname = Demo\n\temail = demo@example.com\n[commit]\n\tgpgsign = false\n"
        "[core]\n\thooksPath = /dev/null\n[color]\n\tui = always\n"
    )
    scenario.setup(workspace, env)

    runtime = subprocess.Popen(
        [bin_dir / "ansi", "__shell-host", workspace, home / ".ansi" / "ansi.sqlite"],
        env=env, cwd=workspace, stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL,
    )
    for _attempt in range(200):
        if subprocess.run([bin_dir / "ansi", "status"], env=env, cwd=workspace,
                          capture_output=True).returncode == 0:
            break
        time.sleep(0.05)
    else:
        raise RuntimeError("the runtime did not start")

    terminal = Terminal(env, workspace, scenario.WIDTH, scenario.HEIGHT)
    rng = random.Random(7)
    try:
        terminal.settled(10)
        for step in scenario.STEPS:
            if "mark" in step:
                terminal.mark(step["mark"])
            if "pause" in step:
                terminal.pump(step["pause"])
                continue
            terminal.type(step["type"], rng)
            terminal.settled(step.get("timeout", 300))
            terminal.pump(step.get("hold", 1.2))
            terminal.last = time.monotonic() - terminal.start
        terminal.close()
    finally:
        subprocess.run([bin_dir / "ansi", "stop"], env=env, cwd=workspace, capture_output=True)
        runtime.kill()
        server.shutdown()

    if script.served != len(scenario.MODEL):
        raise RuntimeError(f"the model served {script.served} of {len(scenario.MODEL)} replies")
    OUT.mkdir(parents=True, exist_ok=True)
    cast = OUT / f"{name}.cast"
    header = {"version": 2, "width": scenario.WIDTH, "height": scenario.HEIGHT,
              "title": scenario.TITLE, "workspace": scenario.WORKSPACE, "env": {"TERM": "xterm-256color"}}
    with cast.open("w") as file:
        file.write(json.dumps(header) + "\n")
        for event in terminal.events:
            file.write(json.dumps(event, ensure_ascii=False) + "\n")
    print(f"wrote {cast.relative_to(REPO)}: {len(terminal.events)} events, "
          f"{terminal.events[-1][0]:.1f}s")


if __name__ == "__main__":
    main(sys.argv[1])
