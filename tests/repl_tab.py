"""Exercise Tab expansion and input restoration in a real REPL terminal."""
import fcntl
import http.server
import json
import os
from pathlib import Path
import pty
import select
import signal
import struct
import sys
import tempfile
import termios
import threading
import time


class Model(http.server.BaseHTTPRequestHandler):
    def log_message(self, *args):
        pass

    def do_POST(self):
        self.rfile.read(int(self.headers['Content-Length']))
        command = "sleep 30\nprintf 'TAB_EXPANSION_MARKER'"
        chunk = {'id': 'fixture', 'choices': [{'index': 0, 'delta': {
            'role': 'assistant', 'tool_calls': [{'index': 0, 'id': 'slow-command',
            'type': 'function', 'function': {'name': 'bash',
            'arguments': json.dumps({'command': command})}}]},
            'finish_reason': 'tool_calls'}]}
        body = f'data: {json.dumps(chunk)}\n\ndata: [DONE]\n\n'.encode()
        self.send_response(200)
        self.send_header('Content-Type', 'text/event-stream')
        self.send_header('Content-Length', str(len(body)))
        self.end_headers()
        self.wfile.write(body)


def main():
    binary = str(Path(sys.argv[1]).resolve())
    server = http.server.ThreadingHTTPServer(('127.0.0.1', 0), Model)
    threading.Thread(target=server.serve_forever, daemon=True).start()
    with tempfile.TemporaryDirectory(prefix='ansi-tab-test-') as directory:
        root = Path(directory)
        (root / 'ansi.toml').write_text(
            '[[models]]\nname="test"\nmodel="test"\ndefault=true\n'
            f'url="http://127.0.0.1:{server.server_port}/v1/chat/completions"\n')
        pid, fd = pty.fork()
        if pid == 0:
            os.chdir(root)
            os.environ.update(TERM='xterm-256color', HOME=directory,
                              XDG_STATE_HOME=directory)
            for name in ('ANSI_SESSION', 'ANSI_AGENT_EXECUTION', 'ANSI_SESSION_STORE',
                         'ANSI_SHELL_CONTROLLER', 'NO_COLOR'):
                os.environ.pop(name, None)
            os.execv(binary, [binary, '--ephemeral'])
        fcntl.ioctl(fd, termios.TIOCSWINSZ, struct.pack('HHHH', 40, 80, 0, 0))
        transcript = bytearray()

        def wait(text, start=0):
            deadline = time.monotonic() + 20
            while text not in transcript[start:]:
                assert time.monotonic() < deadline, transcript.decode(errors='replace')
                if select.select([fd], [], [], .1)[0]:
                    chunk = os.read(fd, 65536)
                    assert chunk, transcript.decode(errors='replace')
                    transcript.extend(chunk)
                    if b'\x1b[6n' in chunk:
                        os.write(fd, b'\x1b[1;1R')

        try:
            wait('│'.encode())
            os.write(fd, b'go\r')
            wait(b'sleep 30')
            assert b'TAB_EXPANSION_MARKER' not in transcript
            os.write(fd, b'draft\t')
            wait(b'TAB_EXPANSION_MARKER')
            os.write(fd, b'\t')
            wait(b'running', len(transcript))
            assert transcript.count(b'TAB_EXPANSION_MARKER') == 1
            start = len(transcript)
            os.write(fd, b'\x03')
            wait(b'draft', start)
            os.write(fd, b'\x15/quit\r')
            deadline = time.monotonic() + 10
            while True:
                done, status = os.waitpid(pid, os.WNOHANG)
                if done:
                    assert os.waitstatus_to_exitcode(status) == 0
                    break
                assert time.monotonic() < deadline, transcript.decode(errors='replace')
                if select.select([fd], [], [], .1)[0]:
                    try:
                        chunk = os.read(fd, 65536)
                        transcript.extend(chunk)
                        if b'\x1b[6n' in chunk:
                            os.write(fd, b'\x1b[1;1R')
                    except OSError:
                        time.sleep(.1)
            settings = termios.tcgetattr(fd)
            assert settings[3] & termios.ICANON
            assert settings[3] & termios.ECHO
            print('PASS: Tab reveals full command once; typeahead, Ctrl-C, and terminal modes survive')
        finally:
            os.close(fd)
            try:
                os.kill(pid, signal.SIGKILL)
                os.waitpid(pid, 0)
            except ProcessLookupError:
                pass
            server.shutdown()


if __name__ == '__main__':
    main()
