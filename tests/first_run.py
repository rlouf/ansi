"""Offline terminal transcripts. Run python3 tests/first_run.py after cargo build."""
import fcntl
import json
import os
from pathlib import Path
import pty
import select
import struct
import subprocess
import tempfile
import termios
import threading
import time
import unittest
from http.server import BaseHTTPRequestHandler, HTTPServer

BIN = Path(os.environ.get("CARGO_TARGET_DIR", Path(__file__).resolve().parents[1] / "target")).resolve() / "debug"
MODEL = "org/model:tag"


class Endpoint(BaseHTTPRequestHandler):
    def log_message(self, *_):
        pass

    def do_GET(self):
        key = self.headers.get("Authorization")
        self.server.requests.append((self.path, key))
        if key == "Bearer bad-key":
            self.send_error(401, "bad-key")
        elif self.server.catalog:
            self.send_response(200)
            self.end_headers()
            self.wfile.write(json.dumps({"data": self.server.models}).encode())
        else:
            self.send_error(404)

    def do_POST(self):
        body = json.loads(self.rfile.read(int(self.headers["Content-Length"])))
        self.server.requests.append((self.path, self.headers.get("Authorization"), body))
        if self.server.redirect:
            self.server.redirect = False
            self.send_response(307)
            self.send_header("Location", "/different/chat/completions")
            self.end_headers()
            return
        self.send_response(200)
        self.send_header("Content-Type", "text/event-stream")
        self.end_headers()
        self.wfile.write(b'data: {"id":"test","choices":[{"index":0,"delta":{"role":"assistant","content":"done"},"finish_reason":"stop"}]}\n\ndata: [DONE]\n\n')


class FirstRun(unittest.TestCase):
    def setUp(self):
        tmp = tempfile.TemporaryDirectory()
        self.addCleanup(tmp.cleanup)
        self.home = Path(tmp.name)
        self.profile = self.home / ".ansi/models.toml"
        self.env = dict(HOME=tmp.name, PATH=os.environ["PATH"], TERM="dumb",
                        CODEX_HOME=str(self.home / "custom"),
                        ANSI_SHELL_CONTROLLER=str(BIN / "ansi-test-shell-controller"))
        self.auth = self.home / "custom/auth.json"
        self.auth.parent.mkdir()
        self.server = HTTPServer(("127.0.0.1", 0), Endpoint)
        self.server.requests = []
        self.server.catalog = True
        self.server.models = [{"id": MODEL}]
        self.server.redirect = False
        threading.Thread(target=self.server.serve_forever, daemon=True).start()
        self.addCleanup(self.server.server_close)
        self.addCleanup(self.server.shutdown)
        self.url = f"http://127.0.0.1:{self.server.server_port}/proxy/v1"

    def start(self, *args):
        self.master, self.slave = pty.openpty()
        self.addCleanup(os.close, self.master)
        self.addCleanup(os.close, self.slave)
        fcntl.ioctl(self.slave, termios.TIOCSWINSZ, struct.pack("HHHH", 24, 80, 0, 0))
        self.out = b""
        self.pos = 0
        self.proc = subprocess.Popen([BIN / "ansi", *args], env=self.env, cwd=self.home,
                                     stdin=self.slave, stderr=self.slave, stdout=self.slave)
        self.addCleanup(self.proc.wait)
        self.addCleanup(self.proc.kill)

    def expect(self, text, reply=None):
        deadline = time.monotonic() + 10
        while text.encode() not in self.out[self.pos:]:
            if time.monotonic() > deadline or self.proc.poll() is not None:
                self.drain()
                self.assertIn(text.encode(), self.out[self.pos:], self.out)
                break
            self.drain()
        self.pos = self.out.index(text.encode(), self.pos) + len(text.encode())
        if reply is not None:
            os.write(self.master, reply if isinstance(reply, bytes) else (reply + "\n").encode())

    def drain(self):
        if select.select([self.master], [], [], 0.1)[0]:
            self.out += os.read(self.master, 65536)

    def finish(self, code=0):
        self.assertEqual(self.proc.wait(timeout=12), code, self.out)
        self.drain()
        for key in [b"bad-key", b"good-key", b"other-secret", b"fake-access"]:
            self.assertNotIn(key, self.out)
        self.assertTrue(termios.tcgetattr(self.slave)[3] & termios.ECHO)

    def custom_url(self):
        self.expect("4. OpenAI-compatible endpoint")
        self.expect("Select [1-5]", "4")
        # A developer may already be running Ollama or LM Studio.
        self.expect("URL")
        if b"Custom URL..." in self.out:
            row = self.out.split(b"Custom URL...")[0].splitlines()[-1]
            self.expect("Select", row.strip().split(b".")[0].decode())
        self.expect("URL (hidden until validated): ")

    def endpoint(self):
        self.custom_url()
        os.write(self.master, self.url.encode() + b"\r")
        self.expect(self.url + "/chat/completions")
        self.expect("Authentication")

    def test_rejected_urls_and_remote_destination(self):
        self.start("init")
        self.custom_url()
        for url in ["https://user:other-secret@example.org", "https://example.org/?key=bad-key",
                    "https://example.org/#good-key", "http://example.org/v1"]:
            os.write(self.master, url.encode() + b"\r")
            self.expect("error:")
            self.expect("URL (hidden until validated): ")
        os.write(self.master, b"https://example.org/api/v1/chat/completions\r")
        self.expect("https://example.org/api/v1/chat/completions")
        self.expect("Authentication")
        self.expect("OPENAI_COMPATIBLE_API_KEY")
        self.assertNotIn(b"No API key", self.out)
        self.expect("Select", "1")
        self.expect("API key: ", b"\x03")
        self.finish(130)
        self.assertFalse(self.profile.exists())

    def test_no_scripted_browser(self):
        self.auth.write_text('{"OPENAI_API_KEY":"other-secret"}')
        out = subprocess.run([BIN / "ansi", "init", "--provider", "codex", "--no-verify",
                              "--model", "offline"], stdin=subprocess.DEVNULL,
                             cwd=self.home, env=self.env, capture_output=True, timeout=5)
        self.assertNotEqual(out.returncode, 0)
        self.assertIn(b"codex login --device-auth", out.stderr)
        self.assertNotIn(b"other-secret", out.stderr + out.stdout)
        self.assertFalse(self.profile.exists())

    def test_profile_created_during_review(self):
        self.start("init")
        self.endpoint()
        self.expect("Select", "")
        self.expect("Model (newest first)")
        self.expect("Select", "")
        self.expect("Finish")
        self.profile.parent.mkdir(exist_ok=True)
        other = '[[models]]\nname="local"\nmodel="other"\ndefault=true\n'
        self.profile.write_text(other)
        self.expect("Select", "")
        self.expect("Profiles changed during setup")
        self.assertNotEqual(self.proc.wait(timeout=5), 0)
        self.assertEqual(self.profile.read_text(), other)

    def test_scripted_codex_with_custom_home(self):
        self.auth.write_text('{"tokens":{"access_token":"fake-access","account_id":"user"}}')
        out = subprocess.run([BIN / "ansi", "init", "--provider", "codex", "--no-verify",
                              "--model", "offline", "--no-default"], stdin=subprocess.DEVNULL,
                             cwd=self.home, env=self.env, capture_output=True, timeout=5)
        self.assertEqual(out.returncode, 0, out.stderr)
        self.assertIn(b"Saved profile", out.stdout)
        self.assertNotIn(b"fake-access", out.stderr + out.stdout + self.profile.read_bytes())
        self.assertNotIn("default", self.profile.read_text())

    def test_shadowed_global_default(self):
        self.profile.parent.mkdir()
        original = '[[models]]\nname="shared"\nmodel="personal"\ndefault=true\n'
        self.profile.write_text(original)
        (self.home / "ansi.toml").write_text('[[models]]\nname="shared"\nmodel="project"\n')
        self.env["OPENAI_API_KEY"] = "other-secret"
        self.start("init")
        self.expect('Active profile "shared"')
        self.expect('personal (~/.ansi/models.toml)')
        self.expect("Keep this selection", "")
        self.finish()
        self.assertEqual(self.profile.read_text(), original)

    def test_live_retry_stays_at_reviewed_destination(self):
        self.server.redirect = True
        self.env["OPENAI_COMPATIBLE_API_KEY"] = "good-key"
        self.server.models.insert(0, {"id": "echo-good-key"})
        self.start("init")
        self.endpoint()
        self.expect("Select", "")
        self.expect("Model (newest first)")
        self.expect("Select", "")
        self.expect("Finish")
        self.expect("Select", "4")
        self.expect("Live test failed")
        self.assertEqual(len(self.server.requests), 2)
        self.assertFalse(self.profile.exists())
        self.expect("Select", "2")
        self.expect("Live test passed")
        self.finish()
        self.assertEqual([r[0] for r in self.server.requests],
                         ["/proxy/v1/models"] + ["/proxy/v1/chat/completions"] * 2)
        self.assertNotIn("good-key", self.profile.read_text())

    def test_invalid_controller(self):
        self.env.update(ANSI_SHELL_CONTROLLER=str(self.home / "missing"))
        self.start("init")
        self.expect("ANSI_SHELL_CONTROLLER is not executable")
        self.expect("Session blocked")
        self.expect("Select", "3")
        self.finish(130)

    def test_bad_key_and_manual_fallback(self):
        self.server.catalog = False
        self.env.update(OPENAI_API_KEY="other-secret", OPENAI_COMPATIBLE_API_KEY="bad-key")
        self.start("init")
        self.expect("Keep this selection", "n")
        self.endpoint()
        self.expect("Select", "")
        self.expect("Catalog rejected credentials")
        self.expect("Select", "")
        self.expect("Select", "2")
        self.expect("API key: ", b"good-key\r")
        self.expect("Catalog unavailable")
        self.expect("Select", "")
        self.expect("Model ID:", MODEL)
        self.expect("Global profile name", "")
        self.expect("Make this the global default", "y")
        self.expect("Finish")
        self.expect("Select", "")
        self.finish()
        self.assertIn(b"live access unverified", self.out)
        self.assertEqual(self.server.requests, [("/proxy/v1/models", "Bearer bad-key"),
                                                ("/proxy/v1/models", "Bearer good-key")])
        self.assertIn(MODEL, self.profile.read_text())
        self.assertEqual(self.profile.stat().st_mode & 0o777, 0o600)

    def test_explicit_live_consent(self):
        self.env["OPENAI_COMPATIBLE_API_KEY"] = "good-key"
        self.start("init")
        self.endpoint()
        self.expect("Select", "")
        self.expect("Model (newest first)")
        self.expect("Select", "")
        self.expect("Test and save")
        self.assertEqual(self.server.requests, [("/proxy/v1/models", "Bearer good-key")])
        self.expect("Select", "4")
        self.expect("Live test passed")
        self.finish()
        get, post = self.server.requests
        self.assertEqual(post[:2], ("/proxy/v1/chat/completions", "Bearer good-key"))
        self.assertEqual(post[2]["model"], MODEL)
        self.assertNotIn("good-key", self.profile.read_text())

    def test_decline_replacement(self):
        self.profile.parent.mkdir()
        original = '[[models]]\nname="local"\nmodel="old"\ndefault=true\n'
        self.profile.write_text(original)
        self.start("init")
        self.expect("Keep this selection", "n")
        self.endpoint()
        self.expect("Select", "")
        self.expect("Model (newest first)")
        self.expect("Select", "")
        self.expect("Global profile name", "")
        self.expect("Replace the existing global profile?", "")
        self.finish(130)
        self.assertEqual(self.profile.read_text(), original)

    def test_raw_cancel(self):
        self.env.update(TERM="xterm", NO_COLOR="1")
        self.start("init")
        self.expect("4. OpenAI-compatible", b"\x03")
        self.finish(130)
        self.assertIn(b"\x1b[?25h", self.out)
        self.assertFalse(self.profile.exists())

    def test_blocked_host(self):
        self.env.pop("ANSI_SHELL_CONTROLLER")
        self.env.update(PATH=str(self.home), ANSI_VFKIT=str(self.home / "missing"),
                        OPENAI_API_KEY="other-secret")
        self.start("init")
        self.expect("Checking host")
        self.expect("Cold cache")
        self.expect("Session blocked")
        self.expect("Select", "2")
        self.expect("Session blocked")
        self.expect("Select", "")
        self.expect("Keep this selection", "")
        self.finish()
        self.assertIn(b"Fix the VM issues", self.out)
        self.assertNotIn(b"Ready", self.out)

    def test_scripted_rejects_openai_key_for_custom_host(self):
        self.env["OPENAI_API_KEY"] = "other-secret"
        out = subprocess.run([BIN / "ansi", "init", "--provider", "openai-compatible",
                              "--url", self.url, "--api-key-env", "OPENAI_API_KEY"],
                             cwd=self.home, env=self.env, capture_output=True, timeout=10)
        self.assertNotEqual(out.returncode, 0)
        self.assertNotIn(b"other-secret", out.stderr + out.stdout)
        self.assertEqual(self.server.requests, [])

    def test_inline(self):
        self.start("explain-first-run")
        self.endpoint()
        self.expect("Select", "")
        self.expect("Model (newest first)")
        self.expect("Select", "")
        self.expect("Finish")
        self.expect("Select", "")
        self.expect("done")
        self.finish()
        get, post = self.server.requests
        self.assertEqual(get, ("/proxy/v1/models", None))
        self.assertEqual(post[:2], ("/proxy/v1/chat/completions", None))
        self.assertEqual(post[2]["model"], MODEL)
        self.assertIn("explain-first-run", str(post[2]))

    def test_codex_recheck(self):
        self.auth.write_text('{"OPENAI_API_KEY":"other-secret"}')
        self.start("init")
        self.expect("3. Codex unavailable")
        self.expect("Select", "5")
        self.expect("codex login --device-auth")
        self.auth.write_text('{"tokens":{"access_token":"fake-access","account_id":"user"}}')
        self.expect("Select", "2")
        self.expect("3. Codex Subscription")
        self.expect("default 3", "")
        self.expect("Use existing login", "")
        self.expect("model catalog?", "")
        self.expect("Model ID", "")
        self.expect("Finish")
        self.expect("Select", "")
        self.finish()
        self.assertNotIn("fake-access", self.profile.read_text())
        self.assertIn("codex-responses", self.profile.read_text())

    def test_priority_and_keep(self):
        self.env["OPENAI_API_KEY"] = "other-secret"
        self.auth.write_text('{"tokens":{"access_token":"fake-access","account_id":"user"}}')
        self.start("init")
        self.expect('Active profile "openai"')
        self.expect("Keep this selection", "")
        self.finish()
        self.assertFalse(self.profile.exists())

    def test_cancel_secret(self):
        self.auth.write_text("{")
        self.profile.parent.mkdir()
        original = '[[models]]\nname="local"\nmodel="old"\ndefault=true\n'
        self.profile.write_text(original)
        self.start("init")
        self.expect('Active profile "local"')
        self.expect("Keep this selection", "n")
        self.endpoint()
        self.expect("Select", "2")
        self.expect("API key: ", b"bad-key\x03")
        self.finish(130)
        self.assertEqual(self.profile.read_text(), original)
        self.assertEqual(self.server.requests, [])


if __name__ == "__main__":
    unittest.main()
