#!/usr/bin/env python3
"""Result against tokens and minutes: read the workspace snapshots an agent recorded during a run.

    snapshots.py RUN                     extract every snapshot; print one line per snapshot
    snapshots.py RUN --grade K [K ...]   grade those snapshots with the run's own grader (cb.py grade)
    snapshots.py RUN --at TOKENS [...]   grade, for each token count, the snapshot that stands for it
    snapshots.py RUN --table             the lines again, with the score of each graded snapshot

A cell run with keep=, keep_s=, marks= or snapshots=1 (cb.py) makes `guest_client.py` record the
workspace diff every time the agent says it is finished (`finished`), when a token mark is crossed
(`mark`) and at the end (`end`), each with the tokens, seconds, model calls and shell commands at
that moment. The record travels as `share` actions of the world; this tool reads them from the
Witness's `inputs.jsonl`, keeps only actions the world accepted (a `task.shared` event with the same
sequence number), and checks each diff against the digest in its header.

Output, under runs/RUN/snapshots/: `index.json` (every row), `patches/AGENT-K.patch`, and for a
one-agent run one directory per snapshot, `K/`, laid out like a run (cell.json, submissions/) so
`cb.py grade RUN/snapshots/K` grades it exactly as it grades the run's final patch.

The snapshot that stands for a token count is the `mark` at that count when there is one (the
workspace as it stood when the count was crossed), else the last snapshot at or below it.
"""
from __future__ import annotations

import argparse
import base64
import hashlib
import json
import sys
import zlib
from pathlib import Path

HERE = Path(__file__).resolve().parent
MAGIC = "SNAP1 "
CHECK = "CHECK1 "


def lines(path: Path) -> list[dict]:
    return [json.loads(line) for line in path.read_text().splitlines() if line.strip()]


def read(export: Path) -> dict:
    """agent -> snapshot rows (header fields, `t_ms` world clock, `patch` text), in recording order."""
    roots = [p.parent for p in (export / "tree").glob("var/lib/openswarm/*/witness")]
    if len(roots) != 1:
        raise ValueError("expected exactly one run in the export tree")
    witness = roots[0] / "witness"
    accepted = {e["seq"] for e in lines(witness / "events.jsonl") if e.get("kind") == "task.shared"}
    drafts: dict[str, list] = {}
    for row in lines(witness / "inputs.jsonl"):
        body = row.get("body") or {}
        if row.get("k") != "act" or body.get("a") != "share" or row.get("seq") not in accepted:
            continue
        mine = drafts.setdefault(row["agent"], [])
        if body["index"] == 0:
            mine.append({"t_ms": row.get("t"), "chunks": []})
        if mine and body["index"] == len(mine[-1]["chunks"]):
            mine[-1]["chunks"].append(body["text"])
    out: dict[str, list] = {}
    for agent, rows in drafts.items():
        parts: dict[int, dict] = {}
        checks: dict[int, dict] = {}
        for draft in rows:
            if draft["chunks"] and draft["chunks"][0].startswith(CHECK):
                try:  # the in-guest check of snapshot k: task -> passed, total, by_file
                    checks[json.loads(draft["chunks"][0][len(CHECK):])["k"]] = json.loads(
                        zlib.decompress(base64.b64decode("".join(draft["chunks"][1:]))))
                except (ValueError, zlib.error, KeyError):
                    pass
                continue
            if not draft["chunks"] or not draft["chunks"][0].startswith(MAGIC):
                continue  # an ordinary shared draft, not a snapshot
            head = json.loads(draft["chunks"][0][len(MAGIC):])
            entry = parts.setdefault(head["k"], {"head": head, "t_ms": draft["t_ms"], "data": {}})
            entry["data"][head["part"]] = "".join(draft["chunks"][1:])
        done: dict[int, dict] = {}
        for k in sorted(parts):
            head, entry = parts[k]["head"], parts[k]
            row = {key: value for key, value in head.items() if key not in ("part", "parts")}
            row.update(agent=agent, t_ms=entry["t_ms"], complete=False)
            if head.get("same_as") is not None:
                source = done.get(head["same_as"])
                if source and source["complete"]:
                    row.update(patch=source["patch"], complete=True)
            elif sorted(entry["data"]) == list(range(1, head["parts"] + 1)):
                try:
                    patch = zlib.decompress(base64.b64decode("".join(entry["data"][n] for n in sorted(entry["data"]))))
                    row.update(patch=patch.decode(), complete=hashlib.sha256(patch).hexdigest() == head["sha256"]
                               and len(patch) == head["bytes"])
                except (ValueError, zlib.error):
                    pass
            if k in checks or head.get("same_as") in checks:
                row["check"] = checks.get(k) or checks[head["same_as"]]
            done[k] = row
        out[agent] = [done[k] for k in sorted(done)]
    return out


def standing_for(rows: list[dict], tokens: int) -> dict | None:
    """The snapshot that stands for a token count (see the module text)."""
    usable = [r for r in rows if r["complete"]]
    for row in usable:
        if row["reason"] == "mark" and row.get("mark") == tokens:
            return row
    below = [r for r in usable if r["tokens"] <= tokens]
    return below[-1] if below else None


def extract(run_dir: Path) -> dict:
    """Write runs/RUN/snapshots/ and return the index."""
    out = run_dir / "snapshots"
    found = read(run_dir / "export")
    try:  # a failed run has no acceptance record; its snapshots are still evidence, marked not accepted
        acceptance = json.loads((run_dir / "export/acceptance.json").read_text())
    except OSError:
        acceptance = {}
    cell = json.loads((run_dir / "cell.json").read_text())
    (out / "patches").mkdir(parents=True, exist_ok=True)
    index = {"schema": "cooperbench-native-snapshots/1", "run": run_dir.name,
             "accepted": acceptance.get("export_acceptance_passed") is True and acceptance.get("world_replay_match") is True,
             "agents": {}}
    for agent, rows in sorted(found.items()):
        index["agents"][agent] = []
        for row in rows:
            patch = row.pop("patch", None)
            if row["complete"]:
                (out / "patches" / f"{agent}-{row['k']}.patch").write_text(patch)
                if len(found) == 1 and cell.get("agents", 1) == 1:
                    point = out / str(row["k"])
                    (point / "submissions").mkdir(parents=True, exist_ok=True)
                    (point / "submissions" / f"{agent}.patch").write_text(patch)
                    (point / "cell.json").write_text(json.dumps({**cell, "snapshot": row, "of_run": run_dir.name}, indent=1) + "\n")
            index["agents"][agent].append(row)
    (out / "index.json").write_text(json.dumps(index, indent=1) + "\n")
    return index


def main() -> None:
    p = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    p.add_argument("run")
    p.add_argument("--grade", nargs="+", type=int, default=[])
    p.add_argument("--at", nargs="+", type=int, default=[])
    p.add_argument("--table", action="store_true")
    a = p.parse_args()
    sys.path.insert(0, str(HERE))
    import cb
    run_dir = cb.P / "runs" / a.run
    index = extract(run_dir)
    if not index["accepted"]:
        print("warning: the export did not pass acceptance with a matching replay", file=sys.stderr)
    grade = list(a.grade)
    for agent, rows in index["agents"].items():
        for tokens in a.at:
            row = standing_for(rows, tokens)
            print(json.dumps({"at": tokens, "agent": agent, "k": row and row["k"], "tokens": row and row["tokens"]}))
            if row and row["k"] not in grade:
                grade.append(row["k"])
    for k in grade:
        print(k, cb.grade(f"{a.run}/snapshots/{k}"), flush=True)
    for agent, rows in index["agents"].items():
        for row in rows:
            line = {key: row.get(key) for key in ("agent", "k", "reason", "mark", "tokens", "seconds", "calls", "commands", "stops", "bytes", "same_as", "complete")}
            line["minutes"] = round(row["seconds"] / 60, 1)
            if row.get("check"):
                line["check"] = {name: f"{c['passed']}/{c['total']}" for name, c in row["check"].items()}
            point = run_dir / "snapshots" / str(row["k"])
            if (a.table or grade) and (point / "cell.json").exists():
                got = cb.summary(f"{a.run}/snapshots/{row['k']}")
                if got.get("graded"):
                    line.update({k: got[k] for k in ("features_passed", "tests_passed", "tests_total") if k in got})
            print(json.dumps(line))


if __name__ == "__main__":
    main()
