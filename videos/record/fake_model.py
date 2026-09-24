"""A scripted stand-in for a model: an OpenAI-compatible chat-completions
endpoint that answers each request with the next reply of a script.

Only the model is scripted. ansi, its runtime, and every shell command the
replies ask for run for real, so what a recording shows is what ansi does.

A reply is {"bash": "<command>"} for a tool call, or {"answer": "<text>"}
for a final answer, which streams a few words at a time. "think" is how
long the model takes before replying, in seconds.
"""

import json
import sys
import threading
import time
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer


class Script:
    def __init__(self, replies):
        self.replies = list(replies)
        self.lock = threading.Lock()
        self.served = 0
        self.requests = []

    def next(self, request):
        with self.lock:
            self.requests.append(request)
            if self.served >= len(self.replies):
                raise RuntimeError(f"the script has only {len(self.replies)} replies")
            reply = self.replies[self.served]
            self.served += 1
            return self.served, reply


def chunk(delta, finish=None):
    return {"id": "scripted", "choices": [{"index": 0, "delta": delta, "finish_reason": finish}]}


def events(number, reply):
    if "bash" in reply:
        arguments = json.dumps({"command": reply["bash"]})
        call = {"index": 0, "id": f"call_{number}", "type": "function",
                "function": {"name": "bash", "arguments": arguments}}
        yield chunk({"role": "assistant", "tool_calls": [call]}, "tool_calls"), 0
        return
    words = reply["answer"].split(" ")
    pace = reply.get("pace", 0.04)
    for index, word in enumerate(words):
        text = word if index == 0 else " " + word
        yield chunk({"role": "assistant", "content": text}), pace
    yield chunk({}, "stop"), 0


def serve(replies, port=0):
    """Starts the server on a thread; returns (script, endpoint URL, server)."""
    script = Script(replies)

    class Handler(BaseHTTPRequestHandler):
        def log_message(self, *args):
            pass

        def do_POST(self):
            body = self.rfile.read(int(self.headers.get("Content-Length", 0)))
            number, reply = script.next(json.loads(body or b"{}"))
            time.sleep(reply.get("think", 0.6))
            self.send_response(200)
            self.send_header("Content-Type", "text/event-stream")
            self.end_headers()
            for event, pause in events(number, reply):
                self.wfile.write(f"data: {json.dumps(event)}\n\n".encode())
                self.wfile.flush()
                time.sleep(pause)
            self.wfile.write(b"data: [DONE]\n\n")
            self.wfile.flush()

    server = ThreadingHTTPServer(("127.0.0.1", port), Handler)
    threading.Thread(target=server.serve_forever, daemon=True).start()
    endpoint = f"http://127.0.0.1:{server.server_address[1]}/v1/chat/completions"
    return script, endpoint, server


if __name__ == "__main__":
    replies = json.load(open(sys.argv[1]))
    _script, endpoint, server = serve(replies, int(sys.argv[2]) if len(sys.argv) > 2 else 0)
    print(endpoint, flush=True)
    threading.Event().wait()
