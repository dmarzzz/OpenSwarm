"""Extract each agent's sealed patch from a native (Firecracker) CooperBench export.

    python3 -I submissions_native.py EXPORT_DIR OUTPUT_DIR

EXPORT_DIR is `runs/<run>/export` as `openswarm run --on TARGET` leaves it. The patch bytes
are reconstructed with the same binding as the development extractor (`submissions.reconstruct`:
every patch event bound to its engine input and to an authenticated edge request), read from
the Witness's records in the export tree. Instead of a fresh local replay, which a guest record
refuses outside its deployment, this accepts the run host's own verdict: `acceptance.json`
(export acceptance passed, world replay match) and the Witness's `world-verdict.json` digests over the exact
events, inputs and final state read here.
"""

from __future__ import annotations

import hashlib
import json
import sys
from pathlib import Path

from submissions import decode_lines, reconstruct


def sha(data: bytes) -> str:
    return "sha256:" + hashlib.sha256(data).hexdigest()


def extract(export: Path, output: Path) -> dict:
    if output.exists():
        raise ValueError("output already exists; retain each attempt separately")
    acceptance = json.loads((export / "acceptance.json").read_text())
    if acceptance.get("export_acceptance_passed") is not True or acceptance.get("world_replay_match") is not True:
        raise ValueError("the export did not pass acceptance with a matching world replay")
    roots = [p.parent for p in (export / "tree").glob("var/lib/openswarm/*/witness")]
    if len(roots) != 1:
        raise ValueError("expected exactly one run in the export tree")
    root = roots[0]
    data = {n: (root / "witness" / n).read_bytes() for n in ("events.jsonl", "inputs.jsonl", "final.json")}
    verdict = json.loads((root / "witness" / "world-verdict.json").read_text())
    if verdict.get("match") is not True:
        raise ValueError("the Witness verdict is not a match")
    for name, key in (("events.jsonl", "events_sha256"), ("inputs.jsonl", "inputs_sha256"), ("final.json", "final_sha256")):
        if verdict.get(key) != sha(data[name]):
            raise ValueError(f"{name} differs from the Witness verdict")
    final = json.loads(data["final.json"])
    if final.get("task") != "cooperbench":
        raise ValueError("not a CooperBench record")
    agents = sorted(final["task_final"]["submissions"], key=lambda a: int(a.split("-")[1]))
    accesses = decode_lines((root / "edge" / "access.jsonl").read_bytes())
    submissions = reconstruct(decode_lines(data["events.jsonl"]), decode_lines(data["inputs.jsonl"]), accesses, agents)
    output.mkdir(parents=True)
    receipt = {"schema": "cooperbench-native-submissions/1", "run": root.name, "acceptance": {k: acceptance[k] for k in ("export_acceptance_passed", "world_replay_match", "actions", "ledger_calls")},
               "witness_verdict": {k: verdict[k] for k in ("events_sha256", "inputs_sha256", "final_sha256")},
               "submissions": {}}
    for agent, row in submissions.items():
        if row["status"] == "submitted":
            patch = row.pop("patch")
            expected = {k: row[k] for k in ("status", "chunks", "bytes", "sha256")}
            if final["task_final"]["submissions"][agent] != expected:
                raise ValueError("reconstructed patch differs from the sealed final state")
            (output / f"{agent}.patch").write_bytes(patch)
        receipt["submissions"][agent] = row
    (output / "receipt.json").write_text(json.dumps(receipt, indent=1, sort_keys=True) + "\n")
    return receipt


if __name__ == "__main__":
    print(json.dumps(extract(Path(sys.argv[1]), Path(sys.argv[2]))["submissions"], indent=1))
