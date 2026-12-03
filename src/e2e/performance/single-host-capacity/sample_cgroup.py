"""Read a single owned helper's resource counters for at most three minutes.

Executed on the Linux host. Diagnostics only; no limit or runtime mutation.
"""

import json
from pathlib import Path
import re
import sys
import time

run_id = sys.argv[1]
if not re.fullmatch(r"cap[a-z0-9]+", run_id):
    raise ValueError("owned capacity run id required")
base = (Path("/sys/fs/cgroup/openswarm.slice") / f"openswarm-{run_id}.slice"
        / f"openswarm-{run_id}-helper.slice" / f"openswarm-{run_id}-helper.service")
seen = False
for _ in range(90):
    row = {"at": time.time(), "present": base.is_dir()}
    if row["present"]:
        seen = True
        for name in ("memory.current", "memory.peak", "memory.max", "memory.events",
                     "pids.current", "pids.events", "cpu.stat"):
            try:
                row[name] = (base / name).read_text().strip()
            except OSError as error:
                row[name] = {"error": type(error).__name__}
    print(json.dumps(row), flush=True)
    if seen and not row["present"]:
        break
    time.sleep(2)
