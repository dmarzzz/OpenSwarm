"""Real Linux bootstrap rehearsal with no model calls; not an agent isolation claim.

Usage on the disposable worker:
    PYTHONPATH=/opt/openswarm/source python3 -m openswarm.sandbox.smoke MANIFEST
The receipt is emitted on stdout even if startup/control/cleanup fails.
"""

from __future__ import annotations

import argparse
import hashlib
import json
import platform
import secrets
import time
from pathlib import Path
from typing import Any

from .firecracker import Artifact, FirecrackerProvider, SandboxSpec, doctor


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("manifest", type=Path)
    parser.add_argument("--count", type=int, default=3, choices=range(1, 9))
    parser.add_argument("--confinement", action="store_true", help="Run pinned guest UID canaries; never arbitrary agents")
    args = parser.parse_args()
    manifest = json.loads(args.manifest.read_text())
    artifacts = {name: Artifact(Path(item["path"]), item["sha256"])
                 for name, item in manifest["artifacts"].items()}
    provider = FirecrackerProvider(artifacts["firecracker"], artifacts["jailer"])
    token = secrets.token_hex(5)
    receipt: dict[str, Any] = {
        "schema": "openswarm.bootstrap-receipt.v1",
        "scope": "trusted-confinement-canaries" if args.confinement else "trusted-bootstrap-only",
        "agent_admission": "closed", "model_calls": 0,
        "host": {"kernel": platform.release(), "architecture": platform.machine()},
        "doctor": doctor().as_dict(), "manifest": manifest,
        "provider_sha256": hashlib.sha256(Path(__file__).with_name("firecracker.py").read_bytes()).hexdigest(),
        "guests": [], "teardown": [], "errors": [],
    }
    active = []
    try:
        for index in range(args.count):
            spec = SandboxSpec(f"smoke-{token}-{index}", artifacts["kernel"], artifacts["rootfs"],
                               uid=200000 + index, gid=200000 + index, guest_cid=100 + index,
                               memory_mib=128, host_memory_mib=256)
            start = time.monotonic()
            handle = provider.bootstrap(spec)
            active.append(handle)
            observed = provider.probe_confinement(handle, timeout_s=15) if args.confinement else \
                provider.observe_bootstrap(handle, timeout_s=10)
            receipt["guests"].append({"vm_id": spec.vm_id, "vmm_pid": handle.pid,
                                      "guest_cid": spec.guest_cid, "uid": spec.uid,
                                      "cold_to_control_ms": (time.monotonic() - start) * 1000,
                                      "observed": observed})
        receipt["simultaneous_guest_count"] = len(active)
        # A second challenge to every VM proves earlier guests still answer while
        # their peers are alive. It does not assert anything about agent workloads.
        for handle in active:
            if args.confinement:
                provider._verify_host_process(handle)
            else:
                provider.observe_bootstrap(handle)
    except Exception as error:
        receipt["errors"].append(f"{type(error).__name__}: {error}")
        receipt["errors"].extend(getattr(error, "__notes__", []))
    finally:
        for handle in reversed(active):
            try:
                receipt["teardown"].append(provider.stop(handle))
            except Exception as error:
                receipt["errors"].append(f"teardown {handle.spec.vm_id}: {type(error).__name__}: {error}")
    receipt["ok"] = not receipt["errors"] and len(receipt["guests"]) == args.count
    print(json.dumps(receipt, indent=2, sort_keys=True))
    return 0 if receipt["ok"] else 1


if __name__ == "__main__":
    raise SystemExit(main())
