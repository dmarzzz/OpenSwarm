"""Pure reconstruction of a deterministic world from ordered input records."""
from __future__ import annotations

from typing import Iterable

from .engine import Engine, dumps


class ReplayError(ValueError):
    """Recorded evidence is incomplete, unsafe to read, or inconsistent."""


def replay(config: dict, inputs: Iterable[dict], *, finish: bool = True):
    """Return a fresh engine and its events after ordered input application.

    The predecessor records time-limit closure as a timer rather than an input.
    ``finish=True`` reproduces that closure; replicas use ``finish=False``.
    Sequence gaps, duplicate inputs, unknown kinds and backwards time fail.
    """
    events: list[dict] = []
    emitted_inputs: list[dict] = []
    engine = Engine(config, on_input=emitted_inputs.append, on_event=events.append)
    last_t = 0
    for expected_seq, record in enumerate(inputs, 1):
        if not isinstance(record, dict):
            raise ReplayError(f"input {expected_seq} must be an object")
        if type(record.get("seq")) is not int or record["seq"] != expected_seq:
            raise ReplayError(f"input {expected_seq} has a sequence gap or duplicate")
        timestamp = record.get("t")
        if type(timestamp) is not int or timestamp < last_t:
            raise ReplayError(f"input {expected_seq} has invalid or backwards time")
        last_t = timestamp
        kind = record.get("k")
        if kind == "open":
            engine.open(timestamp)
        elif kind == "act":
            engine.act(timestamp, record.get("agent"), record.get("body"))
        elif kind == "tick":
            engine.tick(timestamp)
        elif kind == "close":
            engine.close(timestamp, record.get("why") or "closed")
        else:
            raise ReplayError(f"input {expected_seq} has unknown kind")
        if len(emitted_inputs) != expected_seq or dumps(emitted_inputs[-1]) != dumps(record):
            raise ReplayError(f"input {expected_seq} does not match the applied input")
    if finish and engine.state == "open" and engine.opened is not None:
        engine.advance(engine.opened + engine.duration_ms)
    return engine, events
