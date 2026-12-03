"""Prepare replay-verified objects for the lab's v3 evidence intake.

This offline adapter never creates a lab run, chooses a run ID, assigns a
scientific verdict, or sends data. The lab run owner retains those authorities.
"""
from __future__ import annotations

import argparse
import hashlib
import json
from pathlib import Path

from openswarm import __version__
from openswarm.evidence import RunEvidence
from openswarm.journal import encode
from openswarm.recorder import FILES
from openswarm.replay import MAX_EVIDENCE_BYTES, _decode, _read
from openswarm.worlds.engine import dumps
from openswarm.worlds.replay import replay

UPSTREAM = "1e29369b4a48934dd6d9d6c537dbccfbc2944ff2"


def recording_snapshot(source):
    """Check one bounded snapshot, including the exact copied acknowledgement."""
    raw, used = {}, 0
    for name in (*FILES, "recorder.json"):
        value = _read(Path(source) / name).encode("utf-8")
        used += len(value)
        if used > MAX_EVIDENCE_BYTES or name == "recorder.json" and len(value) > 8192:
            raise ValueError("lab evidence exceeds its aggregate or acknowledgement bound")
        raw[name] = value
    ack = _decode(raw["recorder.json"])
    config = _decode(raw["arena-config.json"])
    inputs = [_decode(line) for line in raw["arena-inputs.jsonl"].splitlines() if line.strip()]
    recorded = [_decode(line) for line in raw["arena-events.jsonl"].splitlines() if line.strip()]
    final = _decode(raw["arena-final.json"])
    engine, events = replay(config, inputs)
    if engine.state != "closed" or dumps(events) != dumps(recorded) or dumps(engine.final()) != dumps(final):
        raise ValueError("lab evidence requires an exactly replayed, closed world")
    expected = {"schema": "openswarm.recorder.v1", "ok": True,
                "files": {name: {"sha256": hashlib.sha256(raw[name]).hexdigest(), "bytes": len(raw[name])}
                          for name in FILES}, "inputs": len(inputs), "events": len(events)}
    if ack != expected:
        raise ValueError("lab evidence differs from its recorder acknowledgement")
    return raw, final, expected


def export(source: Path, destination: Path):
    raw, final, ack = recording_snapshot(source)
    summary = {"schema": "openswarm.lab-summary.v1", "exporter_version": __version__,
               "verification": "exact-world-replay-and-recorder-acknowledgement",
               "inputs": ack["inputs"], "events": ack["events"], "scores": final["scores"],
               "world": final["task"], "game_seconds": final["gameSeconds"],
               "actions_used": final["actionsUsed"],
               "model_spend": None, "infrastructure_spend": None,
               "limitations": ["World evidence does not certify sandbox isolation or model usage.",
                               "The lab owner creates the run and computes its declared measures and verdict."]}
    raw["summary.json"] = encode(summary)
    evidence_request = {"entries": [{"path": "openswarm/" + name,
        "sha256": hashlib.sha256(value).hexdigest(), "bytes": len(value),
        "type": "application/x-ndjson" if name.endswith(".jsonl") else "application/json",
        "required": True} for name, value in raw.items()]}
    manifest = {"streams": [], "objects": [
        {key: entry[key] for key in ("path", "sha256", "required")} for entry in evidence_request["entries"]]}
    # This is a complete object set for this adapter, not the lab attempt's full
    # manifest. Its owner must merge existing streams/objects and close the run.
    target = RunEvidence(destination)
    try:
        seen = set()
        for value in raw.values():
            digest = hashlib.sha256(value).hexdigest()
            if digest not in seen:
                target.blob(digest, value)
                seen.add(digest)
        target.document("evidence-request.json", evidence_request)
        target.document("manifest-fragment.json", manifest)
        result = {"ok": True, "schema": "openswarm.lab-export.v1", "upstream_commit": UPSTREAM,
                  "scope": "offline evidence objects; no lab run or scientific verdict created",
                  "objects": len(raw), "bytes": sum(map(len, raw.values())),
                  "source": ack["files"], "destination": str(destination.absolute())}
        target.document("export.json", result)
        return result
    finally:
        target.close()


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("recording", type=Path)
    parser.add_argument("destination", type=Path)
    args = parser.parse_args()
    print(json.dumps(export(args.recording, args.destination), indent=2))


if __name__ == "__main__":
    main()
