"""A tiny client for the world server's observer API (SPEC §3.9). Standard library only. Read-only.

obs = Observer("http://127.0.0.1:7600")
obs.health(); obs.state(); obs.events(since=0); obs.final()
for event in obs.stream(): ...          # server-sent events, one dict per event
"""

from __future__ import annotations

import json
import urllib.parse
import urllib.request
from collections.abc import Iterator
from typing import Any

MAX_BODY = 64 * 1024 * 1024


class ObserverError(Exception):
    pass


class Observer:
    def __init__(self, base_url: str, timeout: float = 10.0) -> None:
        self.base = base_url.rstrip("/")
        self.timeout = timeout

    def _get(self, path: str, timeout: float | None = None) -> Any:
        try:
            return urllib.request.urlopen(self.base + path, timeout=self.timeout if timeout is None else timeout)
        except OSError as exc:  # URLError and HTTPError are OSErrors
            raise ObserverError(f"GET {path}: {exc}") from exc

    def _json(self, path: str) -> Any:
        with self._get(path) as r:
            return json.loads(r.read(MAX_BODY))

    def health(self) -> Any:
        return self._json("/health")

    def state(self) -> dict[str, Any]:
        """The engine summary and the standings."""
        return self._json("/state")

    def events(self, since: int = 0) -> list[dict[str, Any]]:
        """Every event after `since` (an event number `n`), oldest first."""
        with self._get("/events?" + urllib.parse.urlencode({"since": int(since)})) as r:
            body = r.read(MAX_BODY).decode()
        return [json.loads(line) for line in body.splitlines() if line.strip()]

    def stream(self, timeout: float | None = None) -> Iterator[dict[str, Any]]:
        """Events as they happen (server-sent events). Ends when the server closes the stream."""
        with self._get("/events/stream", timeout=timeout) as r:
            data: list[str] = []
            for raw in r:
                line = raw.decode().rstrip("\r\n")
                if line.startswith("data:"):
                    data.append(line[5:].removeprefix(" "))
                elif not line and data:
                    yield json.loads("\n".join(data))
                    data = []

    def final(self) -> dict[str, Any]:
        """The final state (the run's final.json) once the world has closed."""
        return self._json("/final")
