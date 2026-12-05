"""Wire-level tests with a small deterministic 9P peer, no provider needed."""
import asyncio
from contextlib import aclosing
import json
import struct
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


class FakeRuntime:
    def __init__(self):
        self.controls = []
        self.reads = []
        self.turn_status = b"completed\n"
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
                    if record["op"] == "send":
                        replies[fid] = b'{"queued":{"turn":1,"run_id":"run-one"}}\n'
                    else:
                        replies[fid] = b'{}\n'
                    body, response = struct.pack("<I", n), 119
                elif kind == 116:
                    fid, offset, count = struct.unpack("<IQI", data)
                    path = fids[fid]
                    self.reads.append((attach, path, offset))
                    files = {
                        "version": self.version,
                        "status": b'{"project":{"agents":[{"slug":"researcher"}]}}\n',
                        "sessions/self/turns/1/answer": b"hello\n",
                        "sessions/self/turns/1/status": self.turn_status,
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
