"""Preserve a final coordination report and its hash-checked text inputs."""

import argparse
from datetime import datetime, timezone
import hashlib
import json
from pathlib import Path
import re


def package(report, output):
    raw = report.read_bytes()
    text = raw.decode("utf-8")
    if "Working draft ·" in text or "All declared c12 cells have a unique checked result." not in text:
        raise ValueError("A complete final report is required")
    references = re.findall(r"^- `(.+)`: SHA-256 `([0-9a-f]{64})`\.$", text, re.MULTILINE)
    if not references:
        raise ValueError("Report has no input provenance")
    inputs = []
    for name, expected in references:
        data = Path(name).read_bytes()
        if hashlib.sha256(data).hexdigest() != expected:
            raise ValueError(f"Report input changed: {name}")
        inputs.append({"path": name, "sha256": expected, "text": data.decode("utf-8")})
    result = {
        "schema": "openswarm.coordination-evidence/1",
        "createdAt": datetime.now(timezone.utc).isoformat(),
        "scope": "Final report and reviewed inputs; not raw model captures or a fresh independent replay",
        "report": {"path": str(report), "sha256": hashlib.sha256(raw).hexdigest(), "text": text},
        "inputs": inputs,
    }
    output.parent.mkdir(parents=True, exist_ok=True)
    with output.open("x") as handle:
        json.dump(result, handle, indent=2)
        handle.write("\n")
    print(json.dumps({"path": str(output), "inputs": len(inputs), "bytes": output.stat().st_size}))


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--report", type=Path, required=True)
    parser.add_argument("--output", type=Path, required=True)
    args = parser.parse_args()
    package(args.report.resolve(), args.output.resolve())
