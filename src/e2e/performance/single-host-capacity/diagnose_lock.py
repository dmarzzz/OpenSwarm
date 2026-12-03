"""Find later native STARTs acquiring the PIT lock ahead of timed-out starters."""

import argparse
import json
from pathlib import Path

parser = argparse.ArgumentParser(description=__doc__)
parser.add_argument("export", type=Path)
parser.add_argument("--output", type=Path, required=True)
args = parser.parse_args()
starts = []
for path in args.export.glob("tree/var/lib/openswarm/*/evidence/timings/start-*.json"):
    row = json.loads(path.read_text())
    row["marks"] = dict(row["stages"])
    starts.append(row)
failures = []
for row in starts:
    if "PIT creation lock" not in str(row.get("failure")):
        continue
    entered = row["marks"].get("start.stage")
    if entered is None:
        failures.append({"handle": row["handle"], "lock_attempt_after_ms": None,
                         "later_arrivals_acquiring_within_10s": None,
                         "reason": "failed START has no internal stage timestamps"})
        continue
    later = [other for other in starts
             if other["marks"].get("start.stage", 0) > entered
             and entered < other["marks"].get("start.lock", 0) < entered + 10000]
    failures.append({"handle": row["handle"], "lock_attempt_after_ms": entered,
                     "later_arrivals_acquiring_within_10s": len(later),
                     "later_handles": sorted(other["handle"] for other in later)})
result = {"starts": len(starts), "lock_failures": failures,
          "scope": "Wall-clock timing diagnostic; start.stage precedes lock acquisition. "
                   "More than seven later arrivals overtaking a waiter exceeds the eight-start cohort."}
with args.output.open("x") as out:
    json.dump(result, out, indent=2)
    out.write("\n")
print(json.dumps({"starts": len(starts), "timed_out_starters": len(failures),
                  "later_arrivals_overtaking": [r["later_arrivals_acquiring_within_10s"]
                                                for r in failures]}))
