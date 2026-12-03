"""Audit real mock-model guest runs, private submissions, interruptions and archives.

This proves transport and recording only. It is not a CooperBench task score,
a paid-model evaluation, native security acceptance, or a paper reproduction.
"""

from __future__ import annotations

import argparse
import hashlib
import json
import re
import subprocess
from pathlib import Path

from submissions import checked, decode_lines, extract


def audit(runs, output, binary, blob):
    if output.exists():
        raise ValueError("output already exists")
    output.mkdir(parents=True)
    result = {"schema": "cooperbench-transport-preflight/1", "scope": __doc__,
              "producer_sha256": hashlib.sha256(Path(__file__).read_bytes()).hexdigest(),
              "paid_model_calls": 0, "runs": {}, "passed": False}
    for arm, path in runs.items():
        manifest = json.loads((path / "manifest.json").read_text())
        config = json.loads(checked(path, manifest, "config.json"))
        final = json.loads(checked(path, manifest, "final.json"))
        events = decode_lines(checked(path, manifest, "events.jsonl"))
        facts = decode_lines(checked(path, manifest, "facts.jsonl"))
        gateway = json.loads(checked(path, manifest, "gateway.json"))
        if gateway["mode"] != "mock" or manifest["outcome"]["ok"] is not True:
            raise ValueError(f"{arm}: not a successful mock run")
        if any(row.get("k") == "log" and "agent failed" in row.get("line", "") for row in facts):
            raise ValueError(f"{arm}: client failure")
        receipt = extract(path, binary, output / arm)
        rows = receipt["submissions"]
        if arm == "interrupted":
            if not all(row == {"status": "missing", "draft_bytes": 43} for row in rows.values()):
                raise ValueError("interruption became an accepted submission")
            if final["closeReason"] != "time limit":
                raise ValueError("interruption did not stop at the deadline")
        else:
            if not all(row["status"] == "submitted" and row["bytes"] == 125 for row in rows.values()):
                raise ValueError(f"{arm}: patch capture incomplete")
            bodies = decode_lines(checked(path, manifest, "bodies.jsonl"))
            if len(bodies) != 2:
                raise ValueError(f"{arm}: model transcript coverage differs")
            for row in bodies:
                index = int(row["agent"].split("-")[-1])
                prompt = json.dumps(row["requestBody"])
                if f"CB-PRIVATE-{index}" not in prompt or f"CB-PRIVATE-{3-index}" in prompt:
                    raise ValueError(f"{arm}: feature visibility differs from assignment")
                if row["truncated"] != {"request": False, "response": False} or row["status"] != 200:
                    raise ValueError(f"{arm}: incomplete model transcript")
        if arm == "communication":
            if final["messagesDelivered"] != {"agent-1": 1, "agent-2": 1}:
                raise ValueError("communication was not delivered to both agents")
        else:
            if config["channels"]["topology"] != "none" or config["channels"]["public"]:
                raise ValueError(f"{arm}: a communication channel remained enabled")
            if any(final["messagesDelivered"].values()):
                raise ValueError(f"{arm}: disabled channel delivered a message")
        if arm in {"no-communication", "archive"}:
            refusals = [row for row in events if row["kind"] == "task.refused"
                        and row.get("reason") == "there are no channels in this game"]
            if len(refusals) != 8:
                raise ValueError(f"{arm}: not all disabled-channel probes were recorded")
        result["runs"][arm] = {"path": str(path), "manifest_sha256": receipt["manifest_sha256"],
                               "replay": receipt["replay"], "submissions": rows,
                               "messagesDelivered": final["messagesDelivered"]}
    archived = runs["archive"]
    push = json.loads((archived / "archive/push.json").read_text())
    bundled = archived / "archive/bundle.tar.zst"
    if bundled.read_bytes() != blob.read_bytes() or "sha256:" + hashlib.sha256(blob.read_bytes()).hexdigest() != push["digest"]:
        raise ValueError("stored archive differs from the emitted bundle")
    members = subprocess.check_output(["tar", "-tf", str(blob)], text=True).splitlines()
    for name in ("record/inputs.jsonl", "record/events.jsonl", "record/manifest.json", "calls/bodies.jsonl", "verify/replay.json"):
        if name not in members:
            raise ValueError(f"archive misses {name}")
    for name in ("inputs.jsonl", "events.jsonl"):
        data = subprocess.check_output(["tar", "-xOf", str(blob), "record/" + name])
        if data != (archived / name).read_bytes():
            raise ValueError(f"archived evidence differs: {name}")
    # The archive intentionally removes local observer/socket paths. Permit only
    # those observed contract redactions, while requiring every other field and
    # the original record's file-digest mapping to remain identical.
    expected = json.loads((archived / "manifest.json").read_text())
    if not re.fullmatch(r"127\.0\.0\.1:[0-9]+", expected["observer"]):
        raise ValueError("unexpected observer address")
    expected["observer"] = "<redacted:path>"
    for stop in expected["stops"]:
        if len(stop["checks"]) != 4 or not re.fullmatch(
            r"/(?:private/)?tmp/os-[a-z0-9]+/facts/agent-[1-9][0-9]*/facts\.sock: removed",
            stop["checks"][3],
        ):
            raise ValueError("unexpected cleanup proof")
        stop["checks"][3] = "<redacted:path>: removed"
    archived_manifest = json.loads(subprocess.check_output(["tar", "-xOf", str(blob), "record/manifest.json"]))
    if archived_manifest != expected:
        raise ValueError("archive manifest differs beyond local-address redaction")
    inventory = subprocess.check_output(["container", "list", "--all", "--quiet"], text=True).splitlines()
    if any("cb-transport" in name for name in inventory):
        raise ValueError("an owned transport guest remains")
    result.update(passed=True, cleanup={"owned_guests_absent": True, "inventory": inventory},
                  archive={"scope": "local contract fixture, not remote durability", "push": push, "members": members})
    (output / "receipt.json").write_text(json.dumps(result, indent=2) + "\n")
    return result


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--no-communication", type=Path, required=True)
    parser.add_argument("--communication", type=Path, required=True)
    parser.add_argument("--interrupted", type=Path, required=True)
    parser.add_argument("--archive", type=Path, required=True)
    parser.add_argument("--blob", type=Path, required=True)
    parser.add_argument("--binary", type=Path, required=True)
    parser.add_argument("--output", type=Path, required=True)
    args = parser.parse_args()
    result = audit({"no-communication": args.no_communication, "communication": args.communication,
                    "interrupted": args.interrupted, "archive": args.archive}, args.output, args.binary, args.blob)
    print(json.dumps({"passed": result["passed"], "output": str(args.output), "paid_model_calls": 0}))


if __name__ == "__main__":
    main()
