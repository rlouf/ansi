"""Exercise session clients and shell handoffs against a real prepared VM."""
import fcntl
import http.server
import json
import os
from pathlib import Path
import pty
import select
import signal
import sqlite3
import struct
import subprocess
import sys
import tempfile
import termios
import threading
import time

binary = str(Path(sys.argv[1]).resolve())
requests = []


class Model(http.server.BaseHTTPRequestHandler):
    def log_message(self, *args):
        pass

    def do_POST(self):
        request = json.loads(self.rfile.read(int(self.headers["Content-Length"])))
        requests.append(request)
        text = str([m["content"] for m in request["messages"] if m["role"] == "user"][-1]).split("\n\ncwd:")[0]
        delta = {"role": "assistant"}
        reason = "stop"
        if request["messages"][-1]["role"] != "tool":
            command = "printf '%s:' \"${STATE-unset}\"; helper; pwd"
            if text == "first":
                command = "STATE=agent; helper() { printf function; }; printf initialized"
            if text == "disconnect":
                command = "touch /workspace/model-start; sleep 1; touch /workspace/model-finish; printf survived"
            if text == "handoff-loss":
                command = "touch /workspace/handoff-start; sleep 2; touch /workspace/handoff-finish"
            if text == "blocked":
                command = "touch /workspace/agent-ran; printf resumed"
            delta.update(content="Checking now.", tool_calls=[{
                "index": 0, "id": f"call-{len(requests)}", "type": "function",
                "function": {"name": "bash", "arguments": json.dumps({"command": command})}}])
            reason = "tool_calls"
        else:
            delta["content"] = f"DONE:{text}:" + str(request["messages"][-1]["content"])
        body = ('data: ' + json.dumps({"id": "fixture", "choices": [{"index": 0, "delta": delta, "finish_reason": reason}]}) + '\n\ndata: [DONE]\n\n').encode()
        self.send_response(200)
        self.send_header("Content-Type", "text/event-stream")
        self.send_header("Content-Length", str(len(body)))
        self.end_headers()
        self.wfile.write(body)


class Terminal:
    def __init__(self, root, *args, cwd=None):
        self.log = bytearray()
        self.pid, self.fd = pty.fork()
        if self.pid == 0:
            os.chdir(cwd or root)
            os.environ["TERM"] = "xterm-256color"
            os.environ.pop("ANSI_SESSION", None)
            os.execv(binary, [binary, "--session-store", str(root / "vm.sqlite"), *args])
        fcntl.ioctl(self.fd, termios.TIOCSWINSZ, struct.pack("HHHH", 40, 120, 0, 0))

    def pump(self):
        if select.select([self.fd], [], [], .05)[0]:
            data = os.read(self.fd, 65536)
            if not data:
                raise EOFError(self.log.decode(errors="replace"))
            self.log.extend(data)
            Path(f"/tmp/ansi-shared-live-{self.pid}.log").write_bytes(self.log)
            if b"\x1b[6n" in data:
                os.write(self.fd, b"\x1b[1;1R")

    def wait(self, expected, timeout=30):
        deadline = time.monotonic() + timeout
        while expected.encode() not in self.log:
            assert time.monotonic() < deadline, self.log.decode(errors="replace")
            self.pump()
        end = time.monotonic() + .2
        while time.monotonic() < end:
            try:
                self.pump()
            except EOFError:
                break

    def send(self, text):
        os.write(self.fd, text.encode())

    def close(self):
        if self.pid is None:
            return
        os.close(self.fd)
        try:
            os.kill(self.pid, signal.SIGHUP)
        except ProcessLookupError:
            pass
        deadline = time.monotonic() + 2
        while True:
            done, _status = os.waitpid(self.pid, os.WNOHANG)
            if done: break
            if time.monotonic() > deadline:
                os.kill(self.pid, signal.SIGKILL)
                break
            time.sleep(.02)
        self.pid = None


server = http.server.ThreadingHTTPServer(("127.0.0.1", 0), Model)
threading.Thread(target=server.serve_forever, daemon=True).start()
clients = []
with tempfile.TemporaryDirectory(prefix="ansi-shared-") as directory:
    root = Path(directory)
    (root / "ansi.toml").write_text(f'[[models]]\nname="test"\nmodel="test"\nurl="http://127.0.0.1:{server.server_port}/v1/chat/completions"\ndefault=true\n')
    def terminal(*args, **kwargs):
        client = Terminal(root, *args, **kwargs)
        clients.append(client)
        return client
    try:
        owner = terminal("--vm", "first")
        owner.wait("DONE:first", 90)
        elsewhere = root / "elsewhere"
        elsewhere.mkdir()
        peer = terminal("repl", "--session", "session-", cwd=elsewhere)
        peer.wait("DONE:first")
        peer.send("peer\r")
        peer.wait("DONE:peer")
        assert b"agent:function" in peer.log, peer.log.decode(errors="replace")
        owner.wait("DONE:peer")
        shell = terminal("shell", "--session", "session-")
        shell.wait("ansi ")
        shell.send("STATE=human; cd /tmp; printf 'human-ready\\n'\r")
        shell.wait("human-ready")
        shell.send("sleep 1; touch /workspace/human-finished\r")
        time.sleep(.2)
        shell.send("\x1d")
        shell.wait("Detached.")
        assert (root / "human-finished").exists(), "detach interrupted the running command"
        shell.close()
        peer.send("changed\r")
        peer.wait("DONE:changed")
        assert b"human:function/tmp" in peer.log, peer.log.decode(errors="replace")
        orphan = terminal("shell", "--session", "session-")
        orphan.wait("ansi ")
        orphan.close()
        owner.send("blocked\r")
        time.sleep(.8)
        assert not (root / "agent-ran").exists(), "disconnect silently resumed execution"
        recovery = terminal("shell", "--session", "session-")
        recovery.wait("Waiting for shell control")
        time.sleep(.3)
        recovery.send("\x1d")
        recovery.wait("Detached.")
        owner.wait("DONE:blocked")
        assert (root / "agent-ran").exists()
        recovery.close()
        owner.send("handoff-loss\r")
        deadline = time.monotonic() + 10
        while not (root / "handoff-start").exists():
            assert time.monotonic() < deadline
            owner.pump()
        pending = terminal("shell", "--session", "session-")
        pending.wait("Waiting for shell control")
        pending.close()
        owner.wait("DONE:handoff-loss")
        assert (root / "handoff-finish").exists(), "pending handoff loss interrupted the command"
        (root / "agent-ran").unlink()
        owner.send("blocked\r")
        time.sleep(.8)
        assert not (root / "agent-ran").exists(), "pending handoff loss resumed execution"
        recovery = terminal("shell", "--session", "session-")
        recovery.wait("ansi ")
        recovery.send("\x1d")
        recovery.wait("Detached.")
        deadline = time.monotonic() + 10
        while not (root / "agent-ran").exists():
            assert time.monotonic() < deadline
            owner.pump()
        recovery.close()
        peer.send("disconnect\r")
        deadline = time.monotonic() + 10
        while not (root / "model-start").exists():
            assert time.monotonic() < deadline
            peer.pump()
        peer.close()
        owner.wait("DONE:disconnect")
        assert (root / "model-finish").exists(), "frontend loss cancelled the turn"
        owner.send("/quit\r")
        time.sleep(.3)
        owner.close()
        replacement = terminal("repl", "--session", "session-")
        replacement.wait("DONE:disconnect")
        replacement.send("reattached\r")
        replacement.wait("DONE:reattached")
        assert b"human:function/tmp" in replacement.log
        with sqlite3.connect(root / "vm.sqlite") as db:
            rows = db.execute("select session_id,payload_bytes from journal_entries where event_type='session.message.requested'").fetchall()
        assert len({row[0] for row in rows}) == 1, rows
        frontends = {json.loads(row[1])["context"]["frontend_id"] for row in rows}
        assert len(frontends) == 3, frontends
        print("PASS: two REPLs, shared shell state, boundary handoff, orphan recovery, frontend attribution, runtime survives disconnect")
    finally:
        for i, client in enumerate(clients):
            Path(f"/tmp/ansi-shared-{i}.log").write_bytes(client.log)
            client.close()
        subprocess.run([binary, "--session-store", str(root / "vm.sqlite"), "stop"], cwd=root, capture_output=True, timeout=20)
        server.shutdown()
