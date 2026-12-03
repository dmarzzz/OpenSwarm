"""The observer client against a stand-in server speaking SPEC §3.9."""

from __future__ import annotations

import json
import threading
from collections.abc import Iterator
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer

import pytest
from openswarm.observer import Observer, ObserverError

EVENTS = [{"n": i, "seq": i, "t": i * 10, "actor": "arena", "kind": "task.post", "data": {"i": i}} for i in range(1, 6)]


class Handler(BaseHTTPRequestHandler):
    def log_message(self, format: str, *args: object) -> None:
        pass

    def send(self, body: bytes, ctype: str = "application/json", code: int = 200) -> None:
        self.send_response(code)
        self.send_header("content-type", ctype)
        self.send_header("content-length", str(len(body)))
        self.end_headers()
        self.wfile.write(body)

    def do_GET(self) -> None:
        if self.path == "/health":
            self.send(b'{"ok":true}')
        elif self.path == "/state":
            self.send(json.dumps({"state": "open", "standings": {"agent-1": 3}}).encode())
        elif self.path.startswith("/events?since="):
            since = int(self.path.split("=", 1)[1])
            self.send("".join(json.dumps(e) + "\n" for e in EVENTS if e["n"] > since).encode(), "application/x-ndjson")
        elif self.path == "/events/stream":
            body = "".join(f"id: {e['n']}\ndata: {json.dumps(e)}\n\n" for e in EVENTS[:3]) + ": keep-alive\n\n"
            self.send(body.encode(), "text/event-stream")
        elif self.path == "/final":
            self.send(b'{"state":"closed","scores":{"agent-1":3}}')
        else:
            self.send(b'{"error":"not found"}', code=404)


@pytest.fixture
def obs() -> Iterator[Observer]:
    server = ThreadingHTTPServer(("127.0.0.1", 0), Handler)
    thread = threading.Thread(target=server.serve_forever, daemon=True)
    thread.start()
    try:
        yield Observer(f"http://127.0.0.1:{server.server_address[1]}/")
    finally:
        server.shutdown()
        server.server_close()


def test_reads(obs: Observer):
    assert obs.health() == {"ok": True}
    assert obs.state() == {"state": "open", "standings": {"agent-1": 3}}
    assert obs.events() == EVENTS
    assert [e["n"] for e in obs.events(since=3)] == [4, 5]
    assert obs.final() == {"state": "closed", "scores": {"agent-1": 3}}


def test_stream(obs: Observer):
    assert list(obs.stream(timeout=5)) == EVENTS[:3]


def test_errors_are_observer_errors(obs: Observer):
    with pytest.raises(ObserverError, match="GET /nope: HTTP Error 404"):
        obs._json("/nope")
