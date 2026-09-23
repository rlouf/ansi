#!/usr/bin/env python3
"""A host-side stand-in for the VM shell controller, for the integration tests.

The runtime insists on executing agent commands in a VM and speaks to that
VM through a controller process over newline-delimited JSON on stdin and
stdout. The tests point `ANSI_SHELL_CONTROLLER` at this script instead, so
a runtime starts without any VM prepared and every command runs in a
persistent Bash on the host, one per session, starting in the session's
workspace. The frames and replies mirror the guest protocol: `hello`,
`open`, `exec`, `abort`, `close`, `shutdown`, and a refusal for `terminal`.
"""

import json
import os
import select
import signal
import subprocess
import sys
import threading
import time
import uuid

WRITE_LOCK = threading.Lock()
SESSIONS = {}
SESSIONS_LOCK = threading.Lock()


def send(reply):
    with WRITE_LOCK:
        sys.stdout.write(json.dumps(reply) + "\n")
        sys.stdout.flush()


class Session:
    """One persistent Bash whose state survives between commands."""

    def __init__(self, workspace):
        self.lock = threading.Lock()
        self.aborted = False
        cwd = workspace if workspace and os.path.isdir(workspace) else "/"
        # The guest clears its environment; nothing of the runtime's leaks in.
        environment = {
            "HOME": os.environ.get("ANSI_HOST_SHELL_HOME", os.path.expanduser("~")),
            "PATH": os.environ.get("PATH", "/usr/local/bin:/usr/bin:/bin"),
            "SHELL": "/bin/bash",
            "TMPDIR": os.environ.get("TMPDIR", "/tmp"),
            "USER": os.environ.get("USER", "agent"),
            "LOGNAME": os.environ.get("LOGNAME", "agent"),
            "LANG": "C.UTF-8",
            "TERM": "dumb",
        }
        self.bash = subprocess.Popen(
            ["bash", "--noprofile", "--norc"],
            stdin=subprocess.PIPE,
            stdout=subprocess.PIPE,
            stderr=subprocess.STDOUT,
            cwd=cwd,
            env=environment,
            start_new_session=True,
        )

    def alive(self):
        return self.bash.poll() is None

    def kill(self):
        self.aborted = True
        if self.alive():
            try:
                os.killpg(self.bash.pid, signal.SIGKILL)
            except ProcessLookupError:
                pass
        try:
            self.bash.wait(timeout=5)
        except subprocess.TimeoutExpired:
            pass

    def run(self, command, timeout_ms):
        """Runs one command and returns (exit_code, output) or raises on loss."""
        token = uuid.uuid4().hex
        # The marker is written by printf with octal escapes, so it never
        # depends on how bash quotes control characters.
        script = "{\n" + command + "\n}\n" + f"printf '\\036%s\\036{token}\\036\\n' \"$?\"\n"
        self.bash.stdin.write(script.encode())
        self.bash.stdin.flush()
        deadline = time.monotonic() + (timeout_ms or 3_600_000) / 1000
        buffer = b""
        fd = self.bash.stdout.fileno()
        needle = b"\x1e" + token.encode() + b"\x1e"
        while True:
            end = buffer.find(needle)
            if end >= 0:
                head = buffer[:end]
                start = head.rfind(b"\x1e")
                exit_code = int(head[start + 1 :].strip() or b"0")
                return exit_code, head[:start].decode("utf-8", "replace")
            remaining = deadline - time.monotonic()
            if remaining <= 0:
                self.kill()
                raise TimeoutError(f"command timed out after {timeout_ms} ms")
            ready, _, _ = select.select([fd], [], [], min(remaining, 0.25))
            if not ready:
                if not self.alive():
                    raise ConnectionError("shell exited")
                continue
            chunk = os.read(fd, 65536)
            if not chunk:
                raise ConnectionError("shell exited")
            buffer += chunk


def handle_exec(frame):
    session_id = frame.get("session")
    with SESSIONS_LOCK:
        session = SESSIONS.get(session_id)
    if session is None:
        send({"type": "error", "id": frame.get("id"), "session": session_id, "error": "unknown session"})
        return
    with session.lock:
        try:
            exit_code, output = session.run(frame.get("command", ""), frame.get("timeout_ms"))
        except (TimeoutError, ConnectionError, BrokenPipeError, ValueError) as error:
            reason = "shell session aborted" if session.aborted and not isinstance(error, TimeoutError) else str(error)
            reply = {"type": "result", "id": frame.get("id"), "session": session_id, "terminal": True, "error": reason}
            if isinstance(error, TimeoutError):
                reply["code"] = "timed_out"
            send(reply)
            return
    send({"type": "result", "id": frame.get("id"), "session": session_id, "exit_code": exit_code, "output": output})


def main():
    for line in sys.stdin:
        line = line.strip()
        if not line:
            continue
        frame = json.loads(line)
        kind = frame.get("type")
        request_id = frame.get("id")
        session_id = frame.get("session")
        if kind == "hello":
            send({"type": "ready", "version": 1})
        elif kind == "open":
            with SESSIONS_LOCK:
                previous = SESSIONS.pop(session_id, None)
                SESSIONS[session_id] = Session(frame.get("workspace"))
            if previous is not None:
                previous.kill()
            send({"type": "opened", "id": request_id, "session": session_id})
        elif kind == "exec":
            threading.Thread(target=handle_exec, args=(frame,), daemon=True).start()
        elif kind in ("abort", "close"):
            with SESSIONS_LOCK:
                session = SESSIONS.pop(session_id, None)
            if session is not None:
                session.kill()
            send({"type": "aborted" if kind == "abort" else "closed", "id": request_id, "session": session_id})
        elif kind == "terminal":
            send({"type": "error", "id": request_id, "session": session_id, "error": "terminal attachment is not available in the host test controller"})
        elif kind == "shutdown":
            with SESSIONS_LOCK:
                sessions = list(SESSIONS.values())
                SESSIONS.clear()
            for session in sessions:
                session.kill()
            send({"type": "shutdown_complete"})
            return
        else:
            send({"type": "error", "id": request_id, "session": session_id, "error": f"unexpected frame {kind!r}"})


if __name__ == "__main__":
    main()
