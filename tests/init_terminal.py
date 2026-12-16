"""Run guided init in real 80-column terminals with disposable credentials."""

import fcntl
import http.server
import json
import os
from pathlib import Path
import pty
import re
import select
import struct
import subprocess
import sys
import tempfile
import termios
import threading
import time
import unittest


BINARY, CONTROLLER = (str(Path(arg).resolve()) for arg in sys.argv[1:])
OPENAI = "ordinary-openai-fixture"
LOGIN = "fixture-chatgpt-token"
KEY = "compatible-fixture-key"


class Terminal:
    """Only stdin and stderr are terminals. Keep stdout separately for assertions."""

    def __init__(self, home, args, **extra):
        self.master, self.slave = pty.openpty()
        fcntl.ioctl(self.slave, termios.TIOCSWINSZ, struct.pack("HHHH", 30, 80, 0, 0))
        self.output = ""
        self.pos = 0
        env = dict(HOME=str(home), TERM="dumb", PATH=os.environ["PATH"],
                   ANSI_SHELL_CONTROLLER=CONTROLLER, NO_COLOR="1")
        env.update(extra)
        self.process = subprocess.Popen(
            [BINARY, *args], cwd=home, env=env, start_new_session=True,
            stdin=self.slave, stdout=subprocess.PIPE, stderr=self.slave,
        )

    def close(self):
        if self.process.poll() is None:
            self.process.kill()
        self.process.wait()
        self.process.stdout.close()
        os.close(self.master)
        os.close(self.slave)

    def read(self, timeout):
        if select.select([self.master], [], [], timeout)[0]:
            self.output += os.read(self.master, 65536).decode(errors="replace").replace("\r", "")
            return True
        return False

    def wait_for(self, pattern):
        deadline = time.monotonic() + 10
        while not (match := pattern.search(self.output, self.pos)):
            if time.monotonic() >= deadline or (not self.read(0.1) and self.process.poll() is not None):
                raise AssertionError(f"waiting for {pattern.pattern!r}\n{self.output}")
        self.pos = match.end()
        return match

    def expect(self, text, answer=None):
        self.wait_for(re.compile(re.escape(text)))
        if answer is not None:
            os.write(self.master, answer if isinstance(answer, bytes) else (answer + "\r").encode())

    def select(self, title, number):
        self.expect(title)
        self.expect("): ", str(number))

    def provider(self, number):
        self.expect("Provider")
        self.expect(": ", str(number))

    def endpoint(self):
        self.provider(4)
        # Another service might be listening on a well-known local port.
        match = self.wait_for(re.compile(r"(\d+)\. Enter a custom URL|Endpoint URL: "))
        if number := match[1]:
            self.expect("): ", number)
            self.expect("Endpoint URL: ")

    def custom(self, url, key_choice):
        self.endpoint()
        os.write(self.master, (url + "\r").encode())
        self.expect(url.rstrip("/") + "/chat/completions")
        self.select("Authentication", key_choice)

    def finish(self, status=0):
        self.process.wait(timeout=15)
        while self.read(0):
            pass
        assert self.process.returncode == status, self.output
        assert termios.tcgetattr(self.slave)[3] & termios.ECHO, "terminal echo was left off"
        stdout = self.process.stdout.read().decode()
        assert all(secret not in self.output + stdout for secret in (OPENAI, LOGIN, KEY)), self.output
        return stdout


class Wizard(unittest.TestCase):
    def setUp(self):
        directory = tempfile.TemporaryDirectory()
        self.addCleanup(directory.cleanup)
        self.home = Path(directory.name).resolve()
        self.profile = self.home / ".ansi/models.toml"

    def run_cli(self, *args, **env):
        tty = Terminal(self.home, args or ["init"], **env)
        self.addCleanup(tty.close)
        return tty

    def login(self):
        path = self.home / "custom codex/auth.json"
        path.parent.mkdir()
        path.write_text(json.dumps({"tokens": {"access_token": LOGIN, "account_id": "test"}}))
        return path

    def test_subscription_and_api_key(self):
        login = self.login()
        original = login.read_bytes()
        tty = self.run_cli(OPENAI_API_KEY=OPENAI, CODEX_HOME=str(login.parent))
        tty.provider(3)
        labels = ["1  Anthropic (API Key)", "2  OpenAI (API Key)", "3  Codex Subscription",
                  "4  OpenAI-compatible endpoint (API Key)"]
        self.assertEqual(sorted(labels, key=tty.output.index), labels)
        self.assertIn("Current   openai", tty.output)
        tty.expect("Fetch the model list from this provider? [y/N]: ", "")
        tty.expect("Model ID [gpt-5.3-codex]: ", "")
        tty.expect("personal default? [Y/n]: ", "")
        tty.select("Next step", 1)
        self.assertEqual(tty.finish(), "")
        self.assertIn("unverified", tty.output)
        self.assertIn("$CODEX_HOME/auth.json", tty.output)
        self.assertNotIn("API key (hidden)", tty.output)
        saved = self.profile.read_text()
        self.assertIn('api = "codex-responses"', saved)
        self.assertNotIn("api_key", saved)
        self.assertNotIn(LOGIN, saved)
        self.assertEqual(self.profile.stat().st_mode & 0o777, 0o600)
        self.assertEqual(original, login.read_bytes())

    def test_sign_in_elsewhere_and_recheck(self):
        tty = self.run_cli(CODEX_HOME=str(self.home / "custom codex"))
        tty.provider(5)
        self.assertNotIn("3  Codex Subscription", tty.output)
        tty.select("More options", 1)
        tty.expect("codex login --device-auth")
        self.login()
        tty.select("ChatGPT login", 1)
        tty.expect("Fetch the model list from this provider? [y/N]: ", "")
        tty.expect("Model ID [gpt-5.3-codex]: ", "")
        tty.select("Next step", 1)
        tty.finish()

    def test_keep_project_and_decline_overwrite(self):
        self.profile.parent.mkdir()
        self.profile.write_text('[[models]]\nname="openai"\nmodel="existing"\ndefault=true\n')
        original = self.profile.read_bytes()
        (self.home / "ansi.toml").write_text('[[models]]\nname="project"\nmodel="team"\ndefault=true\n')
        keep = self.run_cli()
        keep.provider("")
        keep.finish()
        self.assertIn("project / team (ansi.toml)", keep.output)
        self.assertEqual(original, self.profile.read_bytes())
        tty = self.run_cli(OPENAI_API_KEY=OPENAI)
        tty.provider(2)
        tty.select("Authentication", 1)
        tty.expect("Fetch the model list from this provider? [y/N]: ", "n")
        tty.expect("Model ID [gpt-4.1]: ", "")
        tty.expect("Personal profile name [openai]: ", "")
        tty.expect("personal default? [y/N]: ", "")
        tty.select("Next step", 1)
        tty.expect("Replace the existing personal profile? [y/N]: ", "")
        tty.finish(130)
        self.assertEqual(original, self.profile.read_bytes())

    def test_ctrl_c_restores_echo_and_cancels(self):
        tty = self.run_cli(TERM="xterm-256color")
        tty.provider(1)
        tty.expect("Paste a hidden key", b"\r")
        tty.expect("API key (hidden): ", KEY.encode() + b"\x03")
        tty.finish(130)
        self.assertFalse(self.profile.exists())

    def test_bad_endpoint_and_ordinary_openai_key_are_refused(self):
        tty = self.run_cli("init", "--no-verify", OPENAI_API_KEY=OPENAI,
                           OPENAI_COMPATIBLE_API_KEY=KEY)
        tty.endpoint()
        os.write(tty.master, b"http://remote.example/v1\r")
        tty.expect("Use an HTTPS URL")
        tty.expect("Endpoint URL: ", "https://gateway.example/v1/chat/completions")
        tty.expect("Requests will go to")
        tty.expect("https://gateway.example/v1/chat/completions")
        tty.select("Authentication", 3)
        tty.expect("Environment variable name [OPENAI_COMPATIBLE_API_KEY]: ", "OPENAI_API_KEY")
        tty.expect("Use a separate key")
        tty.expect("Environment variable name [OPENAI_COMPATIBLE_API_KEY]: ", "")
        tty.expect("Fetch the model list from this provider? [Y/n]: ", "n")
        tty.expect("Model ID: ", "org/test:latest")
        tty.expect("personal default? [Y/n]: ", "")
        tty.select("Next step", "invalid")
        tty.expect("Choose a listed number")
        self.assertFalse(self.profile.exists())
        tty.expect("): ", "1")
        tty.finish()
        self.assertNotIn("Send one test request", tty.output)
        saved = self.profile.read_text()
        self.assertIn('api_key_env = "OPENAI_COMPATIBLE_API_KEY"', saved)
        self.assertNotIn(OPENAI, saved)
        self.assertNotIn(KEY, saved)

    def test_missing_controller_can_be_rechecked_without_losing_setup(self):
        tool = self.home / "controller"
        tty = self.run_cli(ANSI_SHELL_CONTROLLER=str(tool), GEMINI_API_KEY=KEY)
        tty.expect("Set ANSI_SHELL_CONTROLLER to an executable")
        tool.symlink_to(CONTROLLER)
        tty.expect("Recheck this computer? [y/N]: ", "y")
        tty.expect("Using the shell controller")
        tty.provider("")
        tty.finish()
        self.assertFalse(self.profile.exists())

    def test_blocked_host_does_not_prevent_saving_or_claim_readiness(self):
        tty = self.run_cli(ANSI_SHELL_CONTROLLER=str(self.home / "absent"))
        tty.expect("Recheck this computer? [y/N]: ", "n")
        tty.provider(5)
        tty.select("More options", 2)
        tty.select("Authentication", 1)
        tty.expect("API key (hidden): ", KEY)
        tty.expect("Fetch the model list from this provider? [y/N]: ", "n")
        tty.expect("Model ID [")
        tty.expect("]: ", "gemini-fixture")
        tty.select("Next step", 1)
        tty.finish()
        self.assertIn("Host setup is incomplete", tty.output)
        self.assertNotIn("Start a session", tty.output)
        self.assertIn("gemini-fixture", self.profile.read_text())

    def server(self):
        calls = []

        class Model(http.server.BaseHTTPRequestHandler):
            def log_message(self, *args):
                pass

            def do_GET(self):
                calls.append((self.path, self.headers.get("Authorization")))
                self.send_error(404)

            def do_POST(self):
                data = json.loads(self.rfile.read(int(self.headers["Content-Length"])))
                auth = self.headers.get("Authorization")
                calls.append((self.path, auth, data["model"]))
                if auth == "Bearer rejected":
                    self.send_error(401, KEY)
                    return
                chunk = {"id": "test", "choices": [{"index": 0, "finish_reason": "stop",
                          "delta": {"role": "assistant", "content": "model-reply"}}]}
                self.send_response(200)
                self.send_header("Content-Type", "text/event-stream")
                self.end_headers()
                self.wfile.write(f"data: {json.dumps(chunk)}\n\ndata: [DONE]\n\n".encode())

        server = http.server.ThreadingHTTPServer(("127.0.0.1", 0), Model)
        threading.Thread(target=server.serve_forever, daemon=True).start()
        self.addCleanup(server.server_close)
        self.addCleanup(server.shutdown)
        return f"http://127.0.0.1:{server.server_port}/v1", calls

    def test_endpoint_and_rejected_key(self):
        url, calls = self.server()
        tty = self.run_cli(OPENAI_API_KEY=OPENAI)
        tty.custom(url, 2)
        tty.expect("API key (hidden): ", "rejected")
        tty.expect("Fetch the model list from this provider? [Y/n]: ", "n")
        tty.expect("Model ID: ", "org/test:latest")
        tty.expect("personal default? [Y/n]: ", "")
        tty.expect("Next step")
        self.assertEqual(calls, [])
        tty.expect("): ", "2")
        tty.expect("No verified reply")
        tty.select("Next step", 3)
        tty.select("Authentication", 2)
        tty.expect("API key (hidden): ", KEY)
        tty.select("Next step", 2)
        tty.expect("Model replied")
        tty.select("Next step", 1)
        self.assertEqual(tty.finish(), "")
        self.assertEqual(calls, [
            ("/v1/chat/completions", "Bearer rejected", "org/test:latest"),
            ("/v1/chat/completions", f"Bearer {KEY}", "org/test:latest"),
        ])
        self.assertNotIn(OPENAI, self.profile.read_text())
        self.assertIn(KEY, self.profile.read_text())

    def test_inline_resumes_exactly_once_after_catalog_failure(self):
        url, calls = self.server()
        tty = self.run_cli("--ephemeral", "Please reply once")
        tty.custom(url, 1)
        tty.expect("Fetch the model list from this provider? [Y/n]: ", "y")
        tty.select("Model catalog", 1)
        tty.expect("Model ID: ", "fixture")
        tty.select("Next step", 1)
        self.assertIn("model-reply", tty.finish())
        self.assertEqual(calls, [("/v1/models", None), ("/v1/chat/completions", None, "fixture")])
        self.assertEqual(tty.output.count("2  Choose a model"), 1)
        self.assertNotIn("api_key", self.profile.read_text())


if __name__ == "__main__":
    unittest.main(argv=[sys.argv[0]], verbosity=2)
