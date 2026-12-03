"""Bounded verification of complete, host-owned world recordings.

No guest file or self-reported score is used. Missing evidence is a failure.
The pure input reducer lives in :mod:`openswarm.worlds.replay`.
"""
from __future__ import annotations

import argparse
import json
import math
import os
from pathlib import Path
import stat
from typing import Any

from .worlds.engine import dumps
from .worlds.replay import ReplayError, replay

MAX_EVIDENCE_BYTES = 64 * 1024 * 1024
MAX_JSON_DEPTH = 64


def _object(pairs):
    result = {}
    for key, value in pairs:
        if key in result:
            raise ReplayError("duplicate JSON object key")
        result[key] = value
    return result


def _constant(value):
    raise ReplayError(f"non-finite JSON value: {value}")


def _float(value):
    number = float(value)
    if not math.isfinite(number):
        raise ReplayError("JSON number is outside the finite float range")
    return number


def _validate_json(value, *, max_nodes=1_000_000, max_text_chars=MAX_EVIDENCE_BYTES):
    """Reject deep, non-finite, or non-JSON data before it reaches a journal.

    The same check covers parsed transport data and ordinary Python API calls.
    A depth limit also rejects cyclic lists/dictionaries without recursion.
    """
    pending = [(value, 0)]
    visited = 0
    text_chars = 0
    while pending:
        item, depth = pending.pop()
        visited += 1
        if visited > max_nodes:
            raise ReplayError("JSON structure exceeds the node limit")
        if depth > MAX_JSON_DEPTH:
            raise ReplayError(f"JSON nesting exceeds {MAX_JSON_DEPTH} levels")
        kind = type(item)
        if kind is dict:
            if visited + len(pending) + len(item) > max_nodes:
                raise ReplayError("JSON structure exceeds the node limit")
            if any(type(key) is not str for key in item):
                raise ReplayError("JSON object keys must be strings")
            text_chars += sum(len(key) for key in item)
            pending.extend((child, depth + 1) for child in item.values())
        elif kind is list:
            if visited + len(pending) + len(item) > max_nodes:
                raise ReplayError("JSON structure exceeds the node limit")
            pending.extend((child, depth + 1) for child in item)
        elif kind is float:
            if not math.isfinite(item):
                raise ReplayError("JSON numbers must be finite")
        elif kind is str:
            text_chars += len(item)
        elif kind not in (type(None), bool, int):
            raise ReplayError("value is not a JSON type")
        if text_chars > max_text_chars:
            raise ReplayError("JSON text exceeds the character limit")


def _decode(text: str):
    try:
        value = json.loads(text, object_pairs_hook=_object, parse_constant=_constant,
                           parse_float=_float)
    except RecursionError as exc:
        raise ReplayError(f"JSON nesting exceeds {MAX_JSON_DEPTH} levels") from exc
    _validate_json(value)
    return value


def _read(path: Path) -> str:
    # O_NONBLOCK prevents a malicious FIFO from hanging before fstat. fstat
    # validates the opened descriptor, not an earlier path-level check.
    flags = os.O_RDONLY | os.O_NONBLOCK | getattr(os, "O_NOFOLLOW", 0)
    try:
        fd = os.open(path, flags)
        with os.fdopen(fd, "rb") as stream:
            if not stat.S_ISREG(os.fstat(stream.fileno()).st_mode):
                raise ReplayError(f"{path.name} is not a regular evidence file")
            raw = stream.read(MAX_EVIDENCE_BYTES + 1)
            if len(raw) > MAX_EVIDENCE_BYTES:
                raise ReplayError(f"{path.name} exceeds the evidence byte cap")
            return raw.decode("utf-8")
    except OSError as exc:
        raise ReplayError(f"cannot read required evidence file {path.name}") from exc


def _lines(path: Path) -> list[dict]:
    return [_decode(line) for line in _read(path).splitlines() if line.strip()]


def load(run_dir: str | Path):
    """Read required config and input log with bounded regular-file reads."""
    root = Path(run_dir)
    return _decode(_read(root / "arena-config.json")), _lines(root / "arena-inputs.jsonl")


def check(run_dir: str | Path, *, legacy: bool = False) -> dict[str, Any]:
    """Verify a completed run; return replayed scores and mismatch evidence.

    ``legacy`` is only for unchanged predecessor fixtures: their final snapshot
    precedes late refused actions and includes nondeterministic service metrics.
    All events are still compared exactly. New recordings compare every final
    field, after ingress has been stopped and all accepted inputs drained.
    """
    output: dict[str, Any] = {
        "ok": False, "inputs": 0, "events": 0, "recordedEvents": None,
        "eventMismatches": 0, "scoreMismatches": 0, "firstMismatch": None,
    }
    try:
        root = Path(run_dir)
        config, inputs = load(root)
        recorded_events = _lines(root / "arena-events.jsonl")
        recorded_final = _decode(_read(root / "arena-final.json"))
        engine, events = replay(config, inputs)
        final = json.loads(dumps(engine.final()))
        output.update(inputs=len(inputs), events=len(events), recordedEvents=len(recorded_events),
                      scores=final["scores"], final=final)
        if engine.state != "closed":
            raise ReplayError("input log does not establish a completed game")
        for index in range(max(len(recorded_events), len(events))):
            recorded = recorded_events[index] if index < len(recorded_events) else None
            rebuilt = events[index] if index < len(events) else None
            if dumps(recorded) != dumps(rebuilt):
                output["eventMismatches"] += 1
                if output["firstMismatch"] is None:
                    output["firstMismatch"] = {"index": index, "recorded": recorded, "replayed": rebuilt}
        if not isinstance(recorded_final, dict):
            raise ReplayError("final evidence must be an object")
        recorded_scores = recorded_final.get("scores")
        if not isinstance(recorded_scores, dict):
            raise ReplayError("final evidence must contain scores")
        output["scoreMismatches"] = sum(
            recorded_scores.get(agent) != final["scores"].get(agent)
            for agent in recorded_scores.keys() | final["scores"].keys()
        )
        expected_final = final
        if legacy:
            if not {"scores", "state", "task_final"}.issubset(recorded_final):
                raise ReplayError("legacy final evidence lacks required fields")
            omitted = {"service", "actionsRefused", "inputs", "events"}
            recorded_final = {key: value for key, value in recorded_final.items() if key not in omitted}
            expected_final = {key: value for key, value in final.items() if key in recorded_final}
        output["finalMismatch"] = dumps(recorded_final) != dumps(expected_final)
        output["ok"] = not (output["eventMismatches"] or output["scoreMismatches"] or output["finalMismatch"])
    except (ReplayError, ValueError, TypeError, KeyError, UnicodeError) as exc:
        output["error"] = str(exc)
    return output


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("run_dir", type=Path)
    args = parser.parse_args()
    result = check(args.run_dir)
    print(json.dumps(result, sort_keys=True))
    return 0 if result["ok"] else 1


if __name__ == "__main__":
    raise SystemExit(main())
