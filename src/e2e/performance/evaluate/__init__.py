"""Fixed external fixture scorer; native acceptance is deliberately unavailable.

This input is a harness test format, not A14. A14 and authoritative verification
adapters must land before complete-work, replay or native acceptance can score.
"""

from __future__ import annotations

from dataclasses import dataclass
import hashlib
import json
from pathlib import Path

MAX_TIMESTAMP_NS = 2**63 - 1


@dataclass(frozen=True)
class FixtureScore:
    eligible: bool
    startup_ns: int | None
    reasons: tuple[str, ...]
    input_sha256: str
    evaluator_sha256: str
    scope: str = "startup-fixture"
    native_acceptance: bool = False


def _unique_pairs(pairs):
    result = {}
    for key, value in pairs:
        if key in result:
            raise ValueError("duplicate JSON field")
        result[key] = value
    return result


def evaluate_startup_fixture(path: Path, *, expected_entities: tuple[str, ...],
                             pinned_sha256: str) -> FixtureScore:
    """Require exact Ready cohort on one clock; input flags cannot assert validity.

    The independent campaign owner pins the input digest and expected inventory.
    A fixture score proves only this arithmetic and admission check. It never
    turns a synthetic record or an arbitrary verifier boolean into native proof.
    """
    scorer_hash = hashlib.sha256(Path(__file__).read_bytes()).hexdigest()
    digest = ""
    try:
        with path.open("rb") as stream:
            data = stream.read(1024 * 1024 + 1)
        if len(data) > 1024 * 1024:
            raise ValueError("fixture input exceeds bound")
        digest = hashlib.sha256(data).hexdigest()
        if digest != pinned_sha256:
            raise ValueError("input digest mismatch")
        document = json.loads(data, object_pairs_hook=_unique_pairs)
        if not isinstance(document, dict) or set(document) != {"scope", "clock", "launch_ns", "ready"}:
            raise ValueError("unexpected fixture fields")
        if document["scope"] != "startup-fixture" or document["clock"] != "supervisor-monotonic":
            raise ValueError("fixture scope or clock mismatch")
        launch = document["launch_ns"]
        if type(launch) is not int or not 0 <= launch <= MAX_TIMESTAMP_NS:
            raise ValueError("invalid launch timestamp")
        if not expected_entities or len(set(expected_entities)) != len(expected_entities):
            raise ValueError("invalid expected inventory")
        rows = document["ready"]
        if not isinstance(rows, list) or len(rows) != len(expected_entities):
            raise ValueError("incomplete Ready cohort")
        ready = {}
        for row in rows:
            if not isinstance(row, dict) or set(row) != {"entity", "ready_ns"}:
                raise ValueError("invalid Ready record")
            entity, timestamp = row["entity"], row["ready_ns"]
            if not isinstance(entity, str) or entity in ready:
                raise ValueError("duplicate or invalid entity")
            if type(timestamp) is not int or not launch <= timestamp <= MAX_TIMESTAMP_NS:
                raise ValueError("invalid Ready timestamp")
            ready[entity] = timestamp
        if set(ready) != set(expected_entities):
            raise ValueError("Ready inventory mismatch")
        return FixtureScore(True, max(ready.values()) - launch, (), digest, scorer_hash)
    except (OSError, ValueError, TypeError, RecursionError) as error:
        # Do not echo untrusted fields, model bodies or path contents into reports.
        reason = str(error) if isinstance(error, ValueError) else type(error).__name__
        return FixtureScore(False, None, (reason,), digest, scorer_hash)
