"""Wire-level tests with a small deterministic 9P peer, no provider needed."""
import asyncio
from contextlib import aclosing
import json
import os
import struct
import subprocess
import sys
import tempfile
from pathlib import Path
import unittest

from ansi import Runtime, TurnFailed, ProtocolError


def string(value):
    data = value.encode()
    return struct.pack("<H", len(data)) + data


def take_string(data, offset):
    n, = struct.unpack_from("<H", data, offset)
    start = offset + 2
    return data[start:start+n].decode(), start+n


QID = bytes(13)
EXAMPLES = json.loads(
    (Path(__file__).resolve().parents[3] / "spec/vectors/namespace/sessions.json").read_text()
)


class FakeRuntime:
    def __init__(self):
        self.controls = []
        self.reads = []
        self.turn_status = b"completed\n"
        self.turn_numbers = iter(())
        self.tasks = set()
        self.version = b"ansi-namespace-v1\n"

    async def serve(self, reader, writer):
        task = asyncio.current_task()
        self.tasks.add(task)
        fids = {}
        replies = {}
        attach = ""
        try:
            while True:
                size, kind, tag = struct.unpack("<IBH", await reader.readexactly(7))
                data = await reader.readexactly(size-7)
                if kind == 100:
                    body, response = struct.pack("<I", 65536) + string("9P2000.L"), 101
                elif kind == 104:
                    fid, _ = struct.unpack_from("<II", data)
                    _, at = take_string(data, 8)
                    attach, _ = take_string(data, at)
                    fids[fid] = ""
                    body, response = QID, 105
                elif kind == 110:
                    fid, newfid, n = struct.unpack_from("<IIH", data)
                    at = 10
                    names = []
                    for _ in range(n):
                        name, at = take_string(data, at)
                        names.append(name)
                    fids[newfid] = "/".join(filter(None, [fids[fid], *names]))
                    body, response = struct.pack("<H", n) + QID*n, 111
                elif kind == 12:
                    body, response = QID + struct.pack("<I", 0), 13
                elif kind == 118:
                    fid, _, n = struct.unpack_from("<IQI", data)
                    record = json.loads(data[16:])
                    self.controls.append((attach, fids[fid], record))
                    if fids[fid] == "sessions/new":
                        replies[fid] = b"/sessions/child-one\n"
                    elif record["op"] == "send":
                        turn = next(self.turn_numbers, 1)
                        run_id = "run-one" if turn == 1 else "run-two"
                        replies[fid] = json.dumps({"queued": {"turn": turn, "run_id": run_id}}).encode()
                    elif record["op"] == "fork":
                        replies[fid] = b'{"session":"forked"}\n'
                    else:
                        replies[fid] = b'{}\n'
                    body, response = struct.pack("<I", n), 119
                elif kind == 116:
                    fid, offset, count = struct.unpack("<IQI", data)
                    path = fids[fid]
                    self.reads.append((attach, path, offset))
                    files = {
                        "version": self.version,
                        "sessions/index": b'{"id":"a"}\n',
                        "sessions/self/status": b'{"status":"waiting","extra":"ok"}\n',
                        "status": b'{"project":{"agents":[{"slug":"researcher"}]}}\n',
                        "sessions/self/turns/1/answer": b"hello\n",
                        "sessions/self/turns/1/status": self.turn_status,
                        "sessions/self/turns/2/answer": b"follow-up\n",
                        "sessions/self/turns/2/status": self.turn_status,
                        "sessions/self/turns/1/item.json": b'{"event_id":"evt-one"}\n',
                        "journal/events/evt-one": b'{"payload":{"input":{"number":42}}}\n',
                    }
                    if path == "sessions/self/events":
                        # Offset on first read is a cursor, then a byte position.
                        # Split a JSON record to exercise client buffering.
                        stream = b'{"cursor":42,"type":"example"}\n'
                        chunk = stream[max(0, offset-41):max(0, offset-41)+5]
                    else:
                        chunk = replies.get(fid, files.get(path, b""))[offset:offset+count]
                    body, response = struct.pack("<I", len(chunk)) + chunk, 117
                elif kind == 120:
                    body, response = b"", 121
                else:
                    raise AssertionError(f"unexpected message {kind}")
                writer.write(struct.pack("<IBH", len(body)+7, response, tag)+body)
                await writer.drain()
        except (asyncio.IncompleteReadError, ConnectionResetError, BrokenPipeError):
            pass
        finally:
            writer.close()
            try:
                await writer.wait_closed()
            except OSError:
                pass
            self.tasks.discard(task)


class SdkTests(unittest.IsolatedAsyncioTestCase):
    async def asyncSetUp(self):
        self.peer = FakeRuntime()
        self.server = await asyncio.start_server(self.peer.serve, "127.0.0.1", 0)
        host, port = self.server.sockets[0].getsockname()
        self.address = f"{host}:{port}"

    async def asyncTearDown(self):
        self.server.close()
        await self.server.wait_closed()
        tasks = list(self.peer.tasks)
        for task in tasks:
            task.cancel()
        await asyncio.gather(*tasks, return_exceptions=True)

    async def test_session_examples_match_the_wire(self):
        ops = EXAMPLES["operations"]
        self.assertEqual(self.peer.version.decode().strip(), EXAMPLES["version"])
        async with Runtime.connect(self.address) as rt:
            self.assertEqual(await rt.sessions(), [{"id": "a"}])
            self.assertIn(ops["list"]["root"], [path for _, path, _ in self.peer.reads])
            send = EXAMPLES["typed_send"]
            session = await rt.spawn(send["agent"], session_id="a")
            turn = await session.send(send["text"], key=send["key"], input=send["input"])
            self.assertEqual(self.peer.controls[-1], ("a", ops["send"]["session"], send))
            self.assertEqual((await session.status())["status"], "waiting")
            self.assertEqual(self.peer.reads[-1][1], ops["show"]["session"])
            await turn.cancel()
            self.assertEqual(self.peer.controls[-1], ("a", ops["cancel"]["session"], EXAMPLES["turn_cancel"]))
            fork = ops["fork"]
            self.assertEqual((await session.fork(fork["request"]["turn"])).id, "forked")
            self.assertEqual(self.peer.controls[-1][2], {"op": "fork", "turn": 1})
            for op in ("name", "command", "bind"):
                fields = dict(ops[op]["request"])
                fields.pop("id")
                fields["op"] = fields.pop("action")
                await session.namespace.call(ops[op]["session"], fields)
                self.assertEqual(self.peer.controls[-1], ("a", "sessions/self/ctl", fields))

    async def test_delegate_sends_explicit_context_unless_asked_for_the_brief(self):
        admit, example = EXAMPLES["operations"]["admit"], EXAMPLES["explicit_admit"]
        async with Runtime.connect(self.address) as rt:
            session = await rt.session("a")
            child = await session.delegate(
                example["objective"], input=example["input"], key=example["key"])
            self.assertEqual(self.peer.controls[-1], ("a", admit["session"], example))
            self.assertEqual(child.id, "child-one")
            await session.delegate("review", stdin="evidence", key="told", parent_context="brief")
            self.assertEqual(self.peer.controls[-1][2], {
                "objective": "review", "key": "told", "stdin": "evidence",
                "parent_context": "brief",
            })
            with self.assertRaises(ValueError):
                await session.delegate("review", parent_context="everything")
            self.assertEqual(len(self.peer.controls), 2)

    async def test_send_reconnect_and_result(self):
        async with Runtime.connect(self.address) as rt:
            self.assertEqual(await rt.agents(), [{"slug": "researcher"}])
            session = await rt.spawn("researcher", session_id="session-one")
            turn = await session.send("test", key="stable-key")
            self.assertEqual(turn.id, 1)
            self.assertEqual(turn.run_id, "run-one")
            self.assertEqual(self.peer.controls[-1], (
                "session-one", "sessions/self/ctl",
                {"op": "send", "text": "test", "agent": "researcher", "key": "stable-key"},
            ))
        async with Runtime.connect(self.address) as rt:
            session = await rt.session("session-one")
            turn = await session.turn(1)
            self.assertEqual(await turn.result(), "hello")
            # No new turn was submitted by reattachment.
            self.assertEqual(len(self.peer.controls), 1)

    async def test_python_client_examples(self):
        example = Path(__file__).resolve().parents[3] / "examples/python-client"
        with tempfile.TemporaryDirectory() as directory:
            async def run(*args, expected=0):
                command = [sys.executable]
                env = {**os.environ, "ANSI_ENDPOINT": self.address}
                if sys.flags.isolated:
                    command.append("-I")  # Package checks use the installed SDK.
                else:
                    env["PYTHONPATH"] = str(Path(__file__).resolve().parents[1])
                result = await asyncio.to_thread(
                    subprocess.run, [*command, example / args[0], *args[1:]],
                    cwd=directory, env=env, capture_output=True, text=True, timeout=10,
                )
                self.assertEqual(result.returncode, expected, result.stderr)
                return (result.stderr if expected else result.stdout).strip()

            self.peer.turn_numbers = iter([1, 1, 2])
            receipt = await run("receipt.py", "submit")
            Path(directory, "receipt.json").unlink()  # Lost the reply, kept the request.
            self.assertEqual(await run("receipt.py", "retry"), receipt)
            self.assertEqual(self.peer.controls[0], self.peer.controls[1])
            self.assertEqual(await run("receipt.py", "follow-up"), "follow-up")
            self.assertEqual(await run("receipt.py", "collect"), "hello")
            self.assertEqual(len(self.peer.controls), 3)
            self.assertEqual({s for s, _, _ in self.peer.controls}, {json.loads(receipt)["session"]})
            self.assertIn("completed\nhello", await run("backend.py"))
            self.peer.turn_status = b"failed\n"
            self.assertIn("turn 1: failed", await run("backend.py", expected=1))

    async def test_cursor_stream_reassembles_records(self):
        async with Runtime.connect(self.address) as rt:
            session = await rt.session("session-one")
            async with aclosing(session.events(after=41)) as events:
                self.assertEqual(await anext(events), {"cursor":42, "type":"example"})
            offsets = [offset for _, path, offset in self.peer.reads
                       if path == "sessions/self/events"]
            self.assertEqual(offsets[:2], [41, 46])

    async def test_terminal_failure_is_not_an_empty_success(self):
        self.peer.turn_status = b"failed\n"
        async with Runtime.connect(self.address) as rt:
            session = await rt.session("session-one")
            with self.assertRaises(TurnFailed):
                await (await session.turn(1)).result()

    async def test_unknown_namespace_version_refused(self):
        self.peer.version = b"ansi-namespace-v999\n"
        with self.assertRaises(ProtocolError):
            async with Runtime.connect(self.address):
                pass


    async def test_unix_socket_and_tcp_url_are_equivalent(self):
        with tempfile.TemporaryDirectory() as directory:
            socket = Path(directory) / "runtime.sock"
            server = await asyncio.start_unix_server(self.peer.serve, path=socket)
            try:
                async with Runtime.connect(f"tcp://{self.address}") as tcp:
                    expected = await tcp.status()
                async with Runtime.connect(f"unix://{socket}") as local:
                    self.assertEqual(await local.status(), expected)
                    session = await local.spawn("researcher", session_id="local-session")
                    self.assertEqual(await session.run("hello"), "hello")
                    self.assertEqual(self.peer.controls[-1][0], "local-session")
            finally:
                server.close()
                await server.wait_closed()

    def test_invalid_endpoints(self):
        for endpoint in ("http://localhost:5640", "localhost", "unix://relative",
                         "tcp://localhost:0", "tcp://localhost:5640/path"):
            with self.subTest(endpoint=endpoint), self.assertRaises(ValueError):
                Runtime.connect(endpoint)


    async def test_structured_input_is_sent_and_read_back(self):
        async with Runtime.connect(self.address) as rt:
            session = await rt.spawn("reviewer", session_id="typed-session")
            turn = await session.send("review", input={"number": 42}, key="typed")
            self.assertEqual(self.peer.controls[-1][2]["input"], {"number": 42})
            self.assertEqual(await turn.input(), {"number": 42})
            self.assertEqual(await session.run("follow-up"), "hello")
            self.assertNotIn("input", self.peer.controls[-1][2])
