#!/usr/bin/env python3
"""Zero-dependency Python reference adapter for ansi (adapter-v0).

Polls ANSI_INBOX_DIR for incoming text/markdown files and emits
`inbox.message.received` events; handles outbound `inbox.reply.write`
deliveries by writing reply files into ANSI_INBOX_OUTBOX_DIR.
"""

from __future__ import annotations

import json
import os
import pathlib
import sys
import threading
import time

MANIFEST = {
    "id": "inbox",
    "protocol_versions": [0],
    "http": False,
    "events": {
        "inbox.message.received": {
            "type": "object",
            "required": ["file", "body"],
            "properties": {
                "file": {"type": "string"},
                "body": {"type": "string"},
            },
            "additionalProperties": False,
        },
        "inbox.reply.write": {
            "type": "object",
            "required": ["file", "body"],
            "properties": {
                "file": {"type": "string"},
                "body": {"type": "string"},
            },
            "additionalProperties": False,
        },
    },
    "operations": [
        {
            "name": "inbox.reply.write",
            "semantics": "idempotent_with_key",
        }
    ],
    "settings": ["ANSI_INBOX_DIR", "ANSI_INBOX_OUTBOX_DIR"],
}

_write_lock = threading.Lock()


def send(frame: dict) -> None:
    line = json.dumps(frame, separators=(",", ":")) + "\n"
    with _write_lock:
        sys.stdout.write(line)
        sys.stdout.flush()


def poll_inbox(stop: threading.Event) -> None:
    inbox_env = os.environ.get("ANSI_INBOX_DIR")
    if not inbox_env:
        return
    inbox = pathlib.Path(inbox_env)
    processed = inbox / ".processed"
    req_seq = 0
    while not stop.is_set():
        if inbox.is_dir():
            for path in sorted(inbox.iterdir()):
                if not path.is_file() or path.name.startswith("."):
                    continue
                if path.suffix not in (".txt", ".md"):
                    continue
                try:
                    body = path.read_text(encoding="utf-8")
                    processed.mkdir(exist_ok=True)
                    path.rename(processed / path.name)
                except OSError as exc:
                    sys.stderr.write(f"inbox-py: cannot read {path}: {exc}\n")
                    continue
                req_seq += 1
                send(
                    {
                        "op": "publish",
                        "req": f"inbox-{req_seq}",
                        "event_type": "inbox.message.received",
                        "idempotency_key": f"inbox:{path.name}",
                        "payload": {"file": path.name, "body": body},
                    }
                )
        stop.wait(0.05)


def handle_deliver(frame: dict) -> None:
    effect_key = frame["effect_key"]
    operation = frame.get("operation")
    if operation != "inbox.reply.write":
        send(
            {
                "op": "result",
                "effect_key": effect_key,
                "status": "failed",
                "error": f"unsupported operation {operation!r}",
            }
        )
        return
    outbox_env = os.environ.get("ANSI_INBOX_OUTBOX_DIR")
    if not outbox_env:
        send(
            {
                "op": "result",
                "effect_key": effect_key,
                "status": "failed",
                "error": "ANSI_INBOX_OUTBOX_DIR is not set",
            }
        )
        return
    payload = frame.get("payload") or {}
    filename = pathlib.Path(str(payload.get("file", "reply.txt"))).name
    body = str(payload.get("body", ""))
    outbox = pathlib.Path(outbox_env)
    outbox.mkdir(parents=True, exist_ok=True)
    target = outbox / filename
    target.write_text(body, encoding="utf-8")
    send(
        {
            "op": "result",
            "effect_key": effect_key,
            "status": "completed",
            "result": {"written": str(target)},
        }
    )


def main() -> int:
    if "--describe" in sys.argv[1:]:
        sys.stdout.write(json.dumps(MANIFEST) + "\n")
        sys.stdout.flush()
        return 0

    stop = threading.Event()
    poller = threading.Thread(target=poll_inbox, args=(stop,), daemon=True)
    poller.start()

    try:
        for raw in sys.stdin:
            line = raw.strip()
            if not line:
                continue
            frame = json.loads(line)
            op = frame.get("op")
            if op == "deliver":
                handle_deliver(frame)
            elif op == "shutdown":
                break
            elif op in ("ack", "error"):
                if op == "error":
                    sys.stderr.write(f"inbox-py: host rejected publish: {frame}\n")
    finally:
        stop.set()
        poller.join(timeout=1.0)
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
