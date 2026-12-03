#!/usr/bin/env python3
"""Execute a lane while its accepted runs wait for the shared hidden-test grader."""
import argparse
import concurrent.futures

import cb


def campaign(cells, lane):
    original_grade = cb.grade
    queued = {}
    # cb.grade retains the cross-process grading lock. This worker only separates
    # the queue from remote execution; it does not add concurrent grading guests.
    with concurrent.futures.ThreadPoolExecutor(max_workers=1) as pool:
        def grade_run(run_id):
            result = original_grade(run_id)
            print(f"[{lane}] graded {run_id}: {result}", flush=True)
            return result

        def enqueue(run_id):
            if run_id not in queued:
                queued[run_id] = pool.submit(grade_run, run_id)
            return "grading queued"

        cb.grade = enqueue
        try:
            for cell in cells:
                run_id = cb.run(cell, lane)
                # Existing accepted runs are skipped by cb.run before its grade
                # callback. Queue them too so a resumed checkpoint gets graded.
                if run_id:
                    enqueue(run_id)
        finally:
            cb.grade = original_grade
            result = cb.sh([cb.BIN, "down", "--on", "do"], cwd=cb.lane_dir(lane))
            print(f"[{lane}] down exit {result.returncode}: {result.stdout} {result.stderr}", flush=True)
        failures = []
        for run_id, future in queued.items():
            try:
                future.result()
            except Exception as error:
                failures.append(f"{run_id}: {error!r}")
        if result.returncode or failures:
            raise RuntimeError(f"teardown exit {result.returncode}; grading errors: {failures}")


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("file", type=cb.Path)
    parser.add_argument("--lane", required=True)
    args = parser.parse_args()
    cells = [cb.parse(line) for line in args.file.read_text().splitlines()
             if line.strip() and not line.startswith("#")]
    cells.sort(key=lambda cell: -(1 if cell["arm"] == "solo" else len(cell["features"])))
    campaign(cells, args.lane)


if __name__ == "__main__":
    main()
