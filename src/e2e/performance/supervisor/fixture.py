"""Retain one real local command-tree exercise without releasing its host claim."""

import argparse
import json
import os
from pathlib import Path
import sys
import time

sys.path.insert(0, str(Path(__file__).resolve().parents[2]))
from performance.supervisor import Binding, Budget, Trial
from performance.supervisor.local import LocalLimits, run_local


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--out", required=True, type=Path)
    parser.add_argument("--case", choices=("ok", "fail", "timeout", "both"), default="ok")
    args = parser.parse_args()
    root = args.out.resolve()
    root.mkdir(parents=True, mode=0o700)
    budget = Budget(1, 10, 2 if args.case == "timeout" else 8, 8, 8, 5)
    trial = Trial(root, Binding("local-fixture-host", "fixture-lease", "fixture-trial"), budget)
    trial.advance("setup")
    try:
        result = run_local(
            trial, [sys.executable, str(Path(__file__).with_name("fixture_child.py")),
                    str(root / "pids"), "2", "blocked" if args.case == "timeout" else args.case],
            cwd=root, trusted=True,
            limits=LocalLimits(stdout_bytes=2048, stderr_bytes=3072, cleanup_s=2),
        )
        identities = [int(line.split()[1]) for line in (root / "pids").read_text().splitlines()]
        remaining = identities
        until = time.monotonic() + 2
        while remaining and time.monotonic() < until:
            remaining = []
            for pid in identities:
                try:
                    os.kill(pid, 0)
                    remaining.append(pid)
                except ProcessLookupError:
                    pass
            if remaining:
                time.sleep(0.02)
        summary = {"case": args.case, "scope": "trusted_local_fixture",
                   "native_acceptance": False, "processes": len(identities),
                   "remaining_fixture_pids": remaining, "result": result,
                   "host_claim_retained": trial.claim.exists()}
        (root / "fixture-report.json").write_text(json.dumps(summary, indent=2) + "\n")
        print(json.dumps(summary, sort_keys=True))
        if len(identities) != 3 or remaining or not result["group_empty"]:
            raise SystemExit("local fixture cleanup incomplete")
    finally:
        trial.close()


if __name__ == "__main__":
    main()
