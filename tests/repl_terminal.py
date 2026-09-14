"""Drive a real terminal conversation; optionally exercise the prepared VM backend."""
import argparse
import fcntl
import http.server
import json
import os
from pathlib import Path
import pty
import select
import signal
import struct
import subprocess
import tempfile
import termios
import threading
import time


def main():
    parser = argparse.ArgumentParser()
    parser.add_argument("binary", type=Path)
    parser.add_argument("--vm", action="store_true")
    args = parser.parse_args()
    requests = []

    class Model(http.server.BaseHTTPRequestHandler):
        protocol_version = "HTTP/1.0"

        def log_message(self, *args):
            pass

        def do_POST(self):
            request = json.loads(self.rfile.read(int(self.headers["Content-Length"])))
            requests.append(request)
            users = [m["content"] for m in request["messages"] if m["role"] == "user"]
            text = str(users[-1])
            delta = {"role": "assistant"}
            reason = "stop"
            if request["messages"][-1]["role"] != "tool":
                command = "export REPL_PROOF=retained; printf first"
                if "second" in text:
                    command = "printf '%s:%s' \"${REPL_PROOF-missing}\" \"${HUMAN_LOCAL-missing}\""
                if "interrupt" in text:
                    command = "touch /workspace/started; sleep 30" if args.vm else "touch started; sleep 30"
                if "recover" in text:
                    command = "printf recovered"
                delta.update(content="I will check this now.", tool_calls=[{
                    "index": 0, "id": f"call-{len(requests)}", "type": "function",
                    "function": {"name": "bash", "arguments": json.dumps({"command": command})}}])
                reason = "tool_calls"
            else:
                delta["content"] = "SECOND_DONE" if "second" in text else "RECOVERED_DONE" if "recover" in text else "FIRST_DONE"
            chunk = {"id": "fixture", "choices": [{"index": 0, "delta": delta, "finish_reason": reason}]}
            body = f"data: {json.dumps(chunk)}\n\ndata: [DONE]\n\n".encode()
            self.send_response(200)
            self.send_header("Content-Type", "text/event-stream")
            self.send_header("Content-Length", str(len(body)))
            self.end_headers()
            self.wfile.write(body)

    server = http.server.ThreadingHTTPServer(("127.0.0.1", 0), Model)
    threading.Thread(target=server.serve_forever, daemon=True).start()
    with tempfile.TemporaryDirectory(prefix="ansi-repl-test-") as directory:
        root = Path(directory)
        (root / "ansi.toml").write_text(f'[[models]]\nname="test"\nmodel="test"\nurl="http://127.0.0.1:{server.server_port}/v1/chat/completions"\ndefault=true\n')
        binary = str(args.binary.resolve())
        pid, fd = pty.fork()
        if pid == 0:
            os.chdir(root)
            os.environ["TERM"] = "xterm-256color"
            os.environ.pop("NO_COLOR", None)
            os.environ.pop("ANSI_SESSION", None)
            command = [binary, "--ephemeral"]
            if args.vm:
                command = [binary, "--session-store", str(root / "vm.sqlite"), "--vm", "first"]
            os.execv(binary, command)
        fcntl.ioctl(fd, termios.TIOCSWINSZ, struct.pack("HHHH", 40, 120, 0, 0))
        transcript = bytearray()

        def pump(duration=0.1):
            if select.select([fd], [], [], duration)[0]:
                chunk = os.read(fd, 65536)
                if not chunk:
                    raise EOFError(transcript.decode(errors="replace"))
                transcript.extend(chunk)
                if b"\x1b[6n" in chunk:
                    os.write(fd, b"\x1b[1;1R")

        def wait(text, timeout=30):
            deadline = time.monotonic() + timeout
            while text.encode() not in transcript:
                assert time.monotonic() < deadline, transcript.decode(errors="replace")
                pump()
            until = time.monotonic() + 0.4
            while time.monotonic() < until:
                pump()

        try:
            if not args.vm:
                until = time.monotonic() + 1
                while time.monotonic() < until:
                    pump()
                os.write(fd, b"first\r")
            wait("FIRST_DONE", 90)
            if args.vm:
                assert b"\x1b[96m1 " in transcript or b"\x1b[38;5;14m1 " in transcript, "initial numbered prompt is not cyan"
            if args.vm:
                attach_pid, attach_fd = pty.fork()
                if attach_pid == 0:
                    os.chdir(root)
                    os.execv(binary, [binary, "--session-store", str(root / "vm.sqlite"), "shell", "--session", "session-"])
                attached = bytearray()
                def attach_wait(expected):
                    deadline = time.monotonic() + 15
                    while expected not in attached:
                        assert time.monotonic() < deadline, attached.decode(errors="replace")
                        if select.select([attach_fd], [], [], .1)[0]:
                            attached.extend(os.read(attach_fd, 65536))
                try:
                    attach_wait(b"ansi ")
                    os.write(attach_fd, b"printf 'human:%s\\n' \"$REPL_PROOF\"; HUMAN_LOCAL=shared\r")
                    attach_wait(b"human:retained")
                    os.write(attach_fd, b"sleep 30\r")
                    time.sleep(.2)
                    os.write(attach_fd, b"\x03")
                    os.write(attach_fd, b"printf INTERRUPT_OK\\n\r")
                    attach_wait(b"INTERRUPT_OK")
                    os.write(attach_fd, b"\x1d")
                    attach_wait(b"Detached.")
                    _, status = os.waitpid(attach_pid, 0)
                    assert os.waitstatus_to_exitcode(status) == 0
                finally:
                    os.close(attach_fd)
                    try:
                        os.kill(attach_pid, signal.SIGKILL)
                        os.waitpid(attach_pid, 0)
                    except ProcessLookupError:
                        pass
            os.write(fd, b"second\r")
            wait("SECOND_DONE")
            assert "first" in json.dumps(requests[2]["messages"])
            if args.vm:
                assert "retained:shared" in json.dumps(requests[3]["messages"])
            os.write(fd, b"interrupt\r")
            deadline = time.monotonic() + 15
            while not (root / "started").exists():
                assert time.monotonic() < deadline, transcript.decode(errors="replace")
                pump()
            os.write(fd, b"\x03")
            until = time.monotonic() + 2
            while time.monotonic() < until:
                pump()
            os.write(fd, b"recover\r")
            wait("RECOVERED_DONE")
            assert b"\x1b[38;5;14m" in transcript, "original cyan prompt color missing"
            assert b"I will check this now.\r\n\r\n" in transcript, "commentary needs a blank line"
            os.write(fd, b"/quit\r")
            deadline = time.monotonic() + 20
            while True:
                done, status = os.waitpid(pid, os.WNOHANG)
                if done:
                    assert os.waitstatus_to_exitcode(status) == 0, transcript.decode(errors="replace")
                    break
                assert time.monotonic() < deadline
                try:
                    if fd is not None:
                        pump()
                    else:
                        time.sleep(.1)
                except (OSError, EOFError):
                    if fd is not None:
                        os.close(fd)
                        fd = None
                    time.sleep(0.1)
            print("PASS: multi-turn terminal conversation, interrupt, recovery, explicit exit" + (", persistent VM Bash" if args.vm else ""))
        finally:
            Path("/tmp/ansi-repl-terminal.log").write_bytes(transcript)
            if fd is not None:
                os.close(fd)
            if args.vm:
                subprocess.run([binary, "--session-store", str(root / "vm.sqlite"), "stop"], cwd=root, capture_output=True, timeout=20)
            try:
                os.kill(pid, signal.SIGKILL)
                os.waitpid(pid, 0)
            except ProcessLookupError:
                pass
            server.shutdown()


if __name__ == "__main__":
    main()
