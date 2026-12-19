"""Async client for the ansi trusted 9P namespace (Python 3.10+)."""
from __future__ import annotations

import asyncio
from contextlib import asynccontextmanager
import json
import struct
import uuid
from typing import AsyncIterator
from urllib.parse import urlsplit


class ProtocolError(RuntimeError):
    """Invalid or unsupported 9P response."""


class TurnFailed(RuntimeError):
    """The turn reached a non-success terminal state."""


class RemoteError(OSError):
    """An errno reported by the remote 9P server."""


def _string(value: str) -> bytes:
    data = value.encode("utf-8")
    return struct.pack("<H", len(data)) + data


def _parts(path: str) -> list[str]:
    path = path.removeprefix("/")
    parts = path.split("/") if path else []
    if any(p in ("", ".", "..") for p in parts):
        raise ValueError(f"invalid namespace path: {path}")
    return parts


class _Connection:
    """One outstanding request per connection; streams own their connection."""

    def __init__(self, reader, writer):
        self.reader, self.writer = reader, writer
        self.msize = 65536
        self.next_fid = 1

    async def exchange(self, kind: int, reply: int, body: bytes) -> bytes:
        tag = 0xFFFF if kind == 100 else 1
        size = len(body) + 7
        if size > self.msize:
            raise ValueError("9P request exceeds negotiated msize")
        self.writer.write(struct.pack("<IBH", size, kind, tag) + body)
        await self.writer.drain()
        size, actual, received_tag = struct.unpack(
            "<IBH", await self.reader.readexactly(7)
        )
        if not 7 <= size <= self.msize or received_tag != tag:
            raise ProtocolError("invalid 9P response header")
        data = await self.reader.readexactly(size - 7)
        if actual == 7:  # Rlerror: Linux wire errno, not host errno
            if len(data) != 4:
                raise ProtocolError("invalid Rlerror")
            number, = struct.unpack("<I", data)
            raise RemoteError(number, f"9P server error {number}")
        if actual != reply:
            raise ProtocolError(f"expected message {reply}, got {actual}")
        return data

    async def attach(self, name: str):
        data = await self.exchange(
            100, 101, struct.pack("<I", self.msize) + _string("9P2000.L")
        )
        if len(data) < 6:
            raise ProtocolError("short version response")
        msize, n = struct.unpack_from("<IH", data)
        if data[6:] != b"9P2000.L" or n != len(data) - 6 or not 256 <= msize <= self.msize:
            raise ProtocolError("unsupported 9P version")
        self.msize = msize
        await self.exchange(
            104, 105,
            struct.pack("<II", 0, 0xFFFFFFFF)
            + _string("host") + _string(name) + struct.pack("<I", 0),
        )

    async def open(self, path: str, flags: int = 0) -> int:
        parts = _parts(path)
        # 9P walks support at most 16 names; our runtime paths are shorter.
        if len(parts) > 16:
            raise ValueError("namespace path has more than 16 components")
        fid = self.next_fid
        self.next_fid += 1
        data = await self.exchange(
            110, 111, struct.pack("<IIH", 0, fid, len(parts))
            + b"".join(_string(p) for p in parts),
        )
        if len(data) < 2:
            raise ProtocolError("short walk response")
        count, = struct.unpack_from("<H", data)
        if count != len(parts) or len(data) != 2 + 13 * count:
            raise FileNotFoundError(path)
        await self.exchange(12, 13, struct.pack("<II", fid, flags))
        return fid

    async def chunk(self, fid: int, offset: int) -> bytes:
        data = await self.exchange(
            116, 117, struct.pack("<IQI", fid, offset, self.msize - 24)
        )
        if len(data) < 4:
            raise ProtocolError("short read response")
        n, = struct.unpack_from("<I", data)
        if n != len(data) - 4:
            raise ProtocolError("invalid read length")
        return data[4:]

    async def read_all(self, fid: int) -> bytes:
        chunks = bytearray()
        while data := await self.chunk(fid, len(chunks)):
            chunks.extend(data)
        return bytes(chunks)

    async def write(self, fid: int, data: bytes, *, atomic=False):
        limit = self.msize - 24
        if atomic and len(data) > limit:
            raise ValueError("control record too large for one 9P write")
        for offset in range(0, len(data), limit):
            part = data[offset:offset + limit]
            reply = await self.exchange(
                118, 119, struct.pack("<IQI", fid, offset, len(part)) + part
            )
            if reply != struct.pack("<I", len(part)):
                raise ProtocolError("short write")

    async def clunk(self, fid: int):
        await self.exchange(120, 121, struct.pack("<I", fid))


class Namespace:
    """Read, write and call files using an independent connection per operation."""

    def __init__(
        self, host: str | None = None, port: int | None = None,
        attach: str = "", *, unix_path: str | None = None,
    ):
        if unix_path is not None:
            if host is not None or port is not None or not unix_path.startswith("/"):
                raise ValueError("expected an absolute Unix socket path only")
        elif not host or port is None or not 1 <= port <= 65535:
            raise ValueError("expected TCP host and port (1–65535)")
        self.host, self.port, self.attach = host, port, attach
        self.unix_path = unix_path

    def for_session(self, session_id: str) -> Namespace:
        return Namespace(self.host, self.port, session_id, unix_path=self.unix_path)

    @asynccontextmanager
    async def _connection(self):
        if self.unix_path is not None:
            reader, writer = await asyncio.open_unix_connection(self.unix_path)
        else:
            reader, writer = await asyncio.open_connection(self.host, self.port)
        try:
            conn = _Connection(reader, writer)
            await conn.attach(self.attach)
            yield conn
        finally:
            writer.close()
            try:
                await writer.wait_closed()
            except OSError:
                pass

    async def read(self, path: str) -> bytes:
        async with self._connection() as conn:
            return await conn.read_all(await conn.open(path))

    async def write(self, path: str, data: bytes):
        async with self._connection() as conn:
            fid = await conn.open(path, 1 | 0o1000)
            await conn.write(fid, data)
            await conn.clunk(fid)

    async def call(self, path: str, record: dict) -> bytes:
        data = json.dumps(record, separators=(",", ":"), ensure_ascii=False).encode() + b"\n"
        async with self._connection() as conn:
            fid = await conn.open(path, 2)
            try:
                await conn.write(fid, data, atomic=True)
            except RemoteError as error:
                # The runtime may expose a human-readable control refusal.
                try:
                    detail = await conn.read_all(fid)
                except (OSError, EOFError):
                    raise error
                if detail:
                    raise RuntimeError(detail.decode(errors="replace").strip()) from error
                raise
            return await conn.read_all(fid)

    async def list(self, path: str) -> list[str]:
        names = []
        async with self._connection() as conn:
            fid = await conn.open(path, 0o200000)
            offset = 0
            while True:
                data = await conn.exchange(
                    40, 41, struct.pack("<IQI", fid, offset, conn.msize - 24)
                )
                if len(data) < 4 or struct.unpack_from("<I", data)[0] != len(data) - 4:
                    raise ProtocolError("invalid directory read")
                if len(data) == 4:
                    return names
                i = 4
                while i < len(data):
                    if len(data) - i < 24:
                        raise ProtocolError("short directory entry")
                    offset, _, n = struct.unpack_from("<QBH", data, i + 13)
                    i += 24
                    if i + n > len(data):
                        raise ProtocolError("short directory name")
                    name = data[i:i+n].decode()
                    i += n
                    if name not in (".", ".."):
                        names.append(name)

    async def stream(self, path: str, offset: int = 0) -> AsyncIterator[bytes]:
        async with self._connection() as conn:
            fid = await conn.open(path)
            while chunk := await conn.chunk(fid, offset):
                offset += len(chunk)
                yield chunk

    async def records(self, path: str, after: int = 0) -> AsyncIterator[dict]:
        pending = bytearray()
        async for chunk in self.stream(path, after):
            pending.extend(chunk)
            while (end := pending.find(b"\n")) >= 0:
                line = bytes(pending[:end])
                del pending[:end+1]
                if line:
                    yield json.loads(line)
        if pending:
            raise ProtocolError("incomplete JSONL record")


class Runtime:
    def __init__(
        self, host: str | None = None, port: int | None = None,
        *, unix_path: str | None = None,
    ):
        self.namespace = Namespace(host, port, unix_path=unix_path)

    @classmethod
    def connect(cls, address: str) -> Runtime:
        """Accept HOST:PORT, tcp://HOST:PORT, or unix:///absolute/socket."""
        if address.startswith("unix://"):
            return cls(unix_path=address.removeprefix("unix://"))
        parsed = urlsplit(address if "://" in address else f"tcp://{address}")
        if (parsed.scheme != "tcp" or parsed.path or parsed.query or parsed.fragment
                or parsed.username is not None or parsed.password is not None
                or parsed.hostname is None or parsed.port is None):
            raise ValueError("expected HOST:PORT, tcp://HOST:PORT, or unix:///absolute/socket")
        return cls(parsed.hostname, parsed.port)

    async def __aenter__(self):
        version = (await self.namespace.read("version")).decode().strip()
        if version != "ansi-namespace-v1":
            raise ProtocolError(f"unsupported ansi namespace: {version}")
        return self

    async def __aexit__(self, *exc):
        pass  # Each operation owns and closes its socket.

    async def status(self) -> dict:
        return json.loads(await self.namespace.read("status"))

    async def agents(self) -> list[dict]:
        return (await self.status())["project"]["agents"]

    async def sessions(self) -> list[dict]:
        return [json.loads(line) for line in
                (await self.namespace.read("sessions/index")).splitlines() if line]

    async def spawn(self, agent: str, *, session_id: str | None = None) -> Session:
        # A local handle; the first send atomically admits the session.
        return Session(self, session_id or str(uuid.uuid4()), agent)

    async def session(self, session_id: str) -> Session:
        return Session(self, session_id)

    async def publish(self, event_type: str, payload: dict, **fields) -> dict:
        return json.loads(await self.namespace.call(
            "journal/publish", {"type": event_type, "payload": payload, **fields}
        ))


class Session:
    def __init__(self, runtime: Runtime, session_id: str, agent: str | None = None):
        self.runtime, self.id, self.agent = runtime, session_id, agent
        root = runtime.namespace
        self.namespace = root.for_session(session_id)

    async def _control(self, record: dict) -> dict:
        return json.loads(await self.namespace.call("sessions/self/ctl", record))

    async def send(
        self, prompt: str, *, input: dict | None = None, key: str | None = None,
    ) -> Turn:
        # A caller retrying an ambiguous network failure must reuse the key.
        record = {"op": "send", "text": prompt, "key": key or str(uuid.uuid4())}
        if input is not None:
            record["input"] = input
        if self.agent is not None:
            record["agent"] = self.agent
        reply = await self._control(record)
        queued = reply["queued"]
        self.agent = None
        return Turn(self, queued["turn"], queued["run_id"])

    async def run(
        self, prompt: str, *, input: dict | None = None, key: str | None = None,
    ) -> str:
        return await (await self.send(prompt, input=input, key=key)).result()

    async def steer(self, prompt: str, *, key: str | None = None) -> dict:
        """Steer an active session; if idle, the runtime queues a new turn."""
        return await self.runtime.publish(
            "sdk.steer", {"text": prompt}, session_id=self.id,
            delivery="steer", idempotency_key=key or str(uuid.uuid4()),
        )

    async def delegate(
        self, objective: str, *, input: dict | None = None, stdin: str | None = None,
        agent: str | None = None, key: str | None = None,
        parent_context: str = "explicit",
    ) -> Session:
        """Admit a child of this session, which needs a turn of its own first.

        The child is told the objective, ``stdin`` and ``input`` and nothing
        else of this session. ``parent_context="brief"`` also sends this
        session's recent turns and commands; the runtime refuses that under a
        session that was itself admitted with explicit context.
        """
        if parent_context not in ("explicit", "brief"):
            raise ValueError('parent_context must be "explicit" or "brief"')
        # A caller retrying an ambiguous network failure must reuse the key.
        record = {"objective": objective, "key": key or str(uuid.uuid4()),
                  "parent_context": parent_context}
        for field, value in (("input", input), ("stdin", stdin), ("agent", agent)):
            if value is not None:
                record[field] = value
        path = (await self.namespace.call("sessions/new", record)).decode().strip()
        return Session(self.runtime, path.removeprefix("/sessions/"))

    async def status(self) -> dict:
        return json.loads(await self.namespace.read("sessions/self/status"))

    async def events(self, after: int = 0) -> AsyncIterator[dict]:
        # Durable events carry a cursor. Transient observations do not.
        async for record in self.namespace.records("sessions/self/events", after):
            yield record

    async def turn(self, number: int) -> Turn:
        turn = Turn(self, number)
        await turn.status()  # Ensure it exists.
        return turn

    async def fork(self, turn: int) -> Session:
        reply = await self._control({"op": "fork", "turn": turn})
        return await self.runtime.session(reply["session"])


class Turn:
    def __init__(self, session: Session, number: int, run_id: str | None = None):
        if not isinstance(number, int) or number < 1:
            raise ValueError("turn number must be positive")
        self.session, self.id, self.run_id = session, number, run_id
        self.path = f"sessions/self/turns/{number}"

    async def status(self) -> str:
        return (await self.session.namespace.read(f"{self.path}/status")).decode().strip()

    async def result(self) -> str:
        data = await self.session.namespace.read(f"{self.path}/answer")
        # An answer may be committed shortly before the queue reaches terminal state.
        while True:
            status = await self.status()
            if status == "completed":
                return data.decode().removesuffix("\n")
            if status in {"failed", "cancelled", "dead_lettered", "unhandled"}:
                raise TurnFailed(f"turn {self.id}: {status}")
            if status not in {"queued", "running"}:
                raise ProtocolError(f"unknown turn status: {status}")
            await asyncio.sleep(0.1)

    async def progress(self) -> AsyncIterator[dict]:
        async for record in self.session.namespace.records(f"{self.path}/progress"):
            yield record

    async def request(self) -> dict:
        """Read the retained event that originally admitted this turn."""
        item = json.loads(await self.session.namespace.read(f"{self.path}/item.json"))
        return json.loads(await self.session.runtime.namespace.read(
            f"journal/events/{item['event_id']}"
        ))

    async def input(self) -> dict | None:
        """Read the original structured input without reconstructing the prompt."""
        return (await self.request())["payload"].get("input")

    async def cancel(self):
        # Recover the reserved run ID of a previously submitted user turn.
        # Never fall back to cancelling an entire session.
        if self.run_id is None:
            event = await self.request()
            self.run_id = event.get("run_id") or event.get("payload", {}).get("run_id")
        if not self.run_id:
            raise ValueError("this turn has no reserved run ID")
        await self.session._control({"op": "cancel", "run": self.run_id,
                                     "cascade": False})


__all__ = ["Runtime", "Session", "Turn", "Namespace", "ProtocolError", "TurnFailed", "RemoteError"]
