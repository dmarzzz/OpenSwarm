"""Trusted image entrypoint: expose only the host-assigned feature, then exec init.

The assignments file is under root-only /etc/openswarm. No agent process runs
until swarm-init drops privileges. This adapter is for the Apple development
profile; native restore/bind needs a separate integration.
"""

import json
import os
import re
from pathlib import Path


def main():
    if os.getuid() != 0 or os.environ.get("OPENSWARM_TRANSPORT", "").startswith("vsock"):
        raise RuntimeError("requires root in an assigned development guest")
    agent = os.environ["OPENSWARM_AGENT"].removeprefix("local/")
    if not re.fullmatch(r"agent-[1-9][0-9]*", agent):
        raise RuntimeError("invalid host agent identity")
    assignments = json.loads(Path("/etc/openswarm/cooperbench-assignments.json").read_text())
    task = assignments[agent]
    target = Path("/opt/cooperbench/task.json")
    target.write_text(json.dumps(task))
    target.chmod(0o444)
    os.execv("/usr/local/bin/swarm-init", ["/usr/local/bin/swarm-init"])


if __name__ == "__main__":
    main()
