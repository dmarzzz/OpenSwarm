"""Trim a recorded run into the collector's golden fixture.

    python3 -I trim.py <run-dir> <out-dir> [keep-seconds]   (0 keeps everything)

Keeps the first 60 s (from manifest.json's startedAtMs) of every JSONL record, by each file's own
time: atMs (facts, probes, services, timings once stamped), t (inputs, stats, calls), at_ms (access),
at_ms + ms (spend), the open input's t plus t (events). timings.jsonl without atMs keeps every line
but runner-exit. The small JSON documents are copied whole. logs/, edge.json and report.md are
left out. Home directories are rewritten to /home/operator so no local path is checked in.
"""

import json
import os
import shutil
import sys

KEEP_S = 60
DOCS = ["config.json", "gateway.json", "world.json", "spec.toml", "final.json", "manifest.json", "replay.json", "plan.json"]
JSONL = ["services", "facts", "timings", "probes", "inputs", "events", "calls", "spend", "access", "stats"]


def scrub(text):
    home = os.path.expanduser("~")
    return text.replace(home, "/home/operator")


def main(run, out, keep_s=KEEP_S):
    os.makedirs(out, exist_ok=True)
    manifest = json.load(open(os.path.join(run, "manifest.json")))
    cutoff = manifest["startedAtMs"] + keep_s * 1000 if keep_s else float("inf")
    open_t = None
    for line in open(os.path.join(run, "inputs.jsonl")):
        v = json.loads(line)
        if v.get("k") == "open":
            open_t = v["t"]
            break
    for name in DOCS:
        p = os.path.join(run, name)
        if os.path.exists(p):
            open(os.path.join(out, name), "w").write(scrub(open(p).read()))
    for f in JSONL:
        p = os.path.join(run, f + ".jsonl")
        if not os.path.exists(p):
            continue
        kept = []
        for line in open(p):
            v = json.loads(line)
            if f in ("facts", "probes", "services") or (f == "timings" and "atMs" in v):
                t = v.get("atMs")
            elif f == "timings":
                t = None if v.get("phase") == "runner-exit" and keep_s else 0
            elif f in ("inputs", "stats", "calls"):
                t = v.get("t", v.get("at_ms"))
            elif f == "access":
                t = v["at_ms"]
            elif f == "spend":
                t = v["at_ms"] + v.get("ms", 0)
            else:
                t = open_t + v["t"]
            if t is not None and t <= cutoff:
                kept.append(scrub(line))
        open(os.path.join(out, f + ".jsonl"), "w").write("".join(kept))


if __name__ == "__main__":
    main(sys.argv[1], sys.argv[2], int(sys.argv[3]) if len(sys.argv) > 3 else KEEP_S)
