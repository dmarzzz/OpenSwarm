#!/usr/bin/env python3
"""Run one agent on one project several times in a row; each attempt starts from scratch with only a two-sentence
note its previous attempt chose to pass on.

    iterate.py TASK FEATURES CHAIN LANE [--rounds 3]

Every round is an ordinary cb.py cell (a one-job `multi ... solo` cell, the form in which the single agent receives
run-time instructions), so it is launched, exported and graded like any other. The note is read from the agent's
recorded final message (the line starting `NOTE TO SELF:`), cut to two sentences and 400 characters, and stored in
the next round's cell.json.
"""
import argparse
import json
import re

import cb

LETTER = {"pallets_click-2068": "c", "pallets_jinja-1621": "j", "samuelcolvin_dirty_equals-43": "d", "dspy-8563": "x", "dspy-8635": "y"}


def note_of(run: str) -> str:
    bodies = cb.P / "runs" / run / "export/tree/var/lib/openswarm" / run / "gateway/bodies.jsonl"
    found = ""
    for line in bodies.read_text().splitlines():
        try:
            body = json.loads(line).get("responseBody")
            body = json.loads(body) if isinstance(body, str) else body
        except ValueError:
            continue
        for item in (body or {}).get("output") or []:
            for part in item.get("content") or [] if isinstance(item, dict) else []:
                match = re.search(r"NOTE TO SELF:\s*(.+)", part.get("text") or "", re.S)
                if match:
                    found = " ".join(match[1].split())
    sentences = re.split(r"(?<=[.!?])\s+", found)
    return " ".join(sentences[:2])[:400]


def main():
    p = argparse.ArgumentParser()
    p.add_argument("task"); p.add_argument("features"); p.add_argument("chain"); p.add_argument("lane"); p.add_argument("--rounds", type=int, default=3)
    a = p.parse_args()
    note = ""
    for k in range(1, a.rounds + 1):
        cell = cb.parse(f"multi {a.task}:{a.features} solo tag=I{k}{a.chain}{LETTER[a.task]} prompt=note0 duration=3600 output_tokens=65536")
        if note:
            cell["note"] = note
        run = cb.run(cell, a.lane)
        if not run:
            print(f"[{a.lane}] round {k}: no run, chain stops", flush=True)
            break
        note = note_of(run)
        print(f"[{a.lane}] round {k} {run} note: {note!r}", flush=True)
    cb.sh([cb.BIN, "down", "--on", "do"], cwd=cb.lane_dir(a.lane))


if __name__ == "__main__":
    main()
