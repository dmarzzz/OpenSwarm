#!/usr/bin/env python3
"""Record one bounded native progress observation using the production probe."""

import argparse
import json
from pathlib import Path
import sys
import time

ROOT = Path(__file__).resolve().parents[4]


def main():
    sys.path.insert(0, str(ROOT / "src/host"))
    from oswhost.cli import open_run
    from oswhost.deploy import PROGRESS, clean_summary

    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("base", type=Path)
    parser.add_argument("run_id")
    args = parser.parse_args()
    base = args.base.resolve()
    if not base.is_relative_to(ROOT / ".runs"):
        raise ValueError("evidence must belong to this checkout")
    run = open_run(base / "host", args.run_id)
    started = time.time()
    result = run.remote("root").run(
        f"python3 -I - {run.id} 90 - - - 12", stdin=PROGRESS.encode(), timeout=30)
    record = {"at": started, "returncode": result.rc}
    if result.rc == 0:
        record["progress"] = clean_summary(json.loads(result.text.strip().splitlines()[-1]))
    path = base / "trials" / run.id / f"progress-{time.time_ns()}.json"
    with path.open("x") as output:
        json.dump(record, output, indent=2)
        output.write("\n")
    print(json.dumps(record))


if __name__ == "__main__":
    main()
