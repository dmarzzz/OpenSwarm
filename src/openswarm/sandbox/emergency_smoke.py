"""Pause a real trusted fixture VM, stall its RPC, then prove host-only kill.

No NIC, model request or arbitrary agent admission is used. A successful result
does not assert a graceful guest status: the paused guest cannot provide one.
"""
from __future__ import annotations

import argparse
import hashlib
import json
from pathlib import Path
import secrets
import sys
import threading
import time
import traceback

from .firecracker import Artifact, FirecrackerProvider, SandboxSpec, _api


def run(manifest_path: Path) -> dict:
    manifest = json.loads(manifest_path.read_text())
    artifacts = {key: Artifact(Path(value["path"]), value["sha256"])
                 for key, value in manifest["artifacts"].items()}
    provider = FirecrackerProvider(artifacts["firecracker"], artifacts["jailer"])
    receipt = {"schema": "openswarm.emergency-stop.v1", "scope": __doc__,
               "model_calls": 0, "agent_admission": "closed", "manifest": manifest,
               "sources_sha256": {name: hashlib.sha256(Path(__file__).with_name(name).read_bytes()).hexdigest()
                                  for name in ("emergency_smoke.py", "runtime.py", "firecracker.py")},
               "errors": []}
    handle = worker = None
    rpc_result = {}
    try:
        spec = SandboxSpec("emergency-" + secrets.token_hex(5), artifacts["kernel"], artifacts["rootfs"],
                           uid=249001, gid=249001, guest_cid=990, memory_mib=512, host_memory_mib=768)
        handle = provider.bootstrap(spec)
        runtime = provider.runtime_control(handle)
        receipt["ready"] = runtime.wait_ready()
        receipt["confinement"] = runtime.prepare()
        episode = runtime.run_trusted_recipe("deadline", deadline_s=30, output_limit_bytes=4096)
        receipt["before_pause"] = runtime.poll_episode(episode)
        if receipt["before_pause"]["state"] != "running":
            raise RuntimeError("trusted fixture exited before fault injection")
        _api(handle.plan.api_socket, "/vm", {"state": "Paused"}, method="PATCH")
        entered = threading.Event()

        def blocked_poll():
            try:
                with runtime._lock:
                    entered.set()
                    rpc_result["unexpected_outcome"] = runtime.poll_episode(episode)
            except Exception as error:
                rpc_result["error"] = f"{type(error).__name__}: {error}"

        worker = threading.Thread(target=blocked_poll, daemon=True)
        worker.start()
        if not entered.wait(2):
            raise RuntimeError("control worker did not acquire its runtime lock")
        time.sleep(.2)
        frame = sys._current_frames().get(worker.ident)
        receipt["blocked_rpc_stack"] = [f"{Path(item.filename).name}:{item.name}"
                                        for item in traceback.extract_stack(frame)] if frame else []
        if not worker.is_alive() or not any("readinto" in item for item in receipt["blocked_rpc_stack"]):
            raise RuntimeError("actual guest control was not observed blocked in socket read")
        started = time.monotonic()
        receipt["teardown"] = provider.emergency_stop(handle, timeout_s=3)
        receipt["emergency_seconds"] = time.monotonic() - started
        worker.join(2)
        receipt["rpc_worker_drained"] = not worker.is_alive()
        receipt["rpc_result"] = rpc_result
        receipt["retained_host_proof"] = provider.teardown_proof(handle)
        if not receipt["rpc_worker_drained"] or "error" not in rpc_result or \
                receipt["teardown"]["guest_cohort_proof"] is not False or \
                receipt["teardown"]["guest_receipt"] is not None or receipt["emergency_seconds"] > 3:
            raise RuntimeError("emergency teardown did not prove the required host-only outcome")
    except Exception as error:
        receipt["errors"].append(f"{type(error).__name__}: {error}")
    finally:
        if handle is not None and provider._active.get(handle.spec.vm_id) is handle:
            try:
                receipt["recovery_teardown"] = provider.emergency_stop(handle)
            except Exception as error:
                receipt["errors"].append("recovery teardown: " + str(error))
        if worker is not None:
            worker.join(2)
            if worker.is_alive():
                receipt["errors"].append("guest control worker remains undrained")
    receipt["ok"] = not receipt["errors"]
    return receipt


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("manifest", type=Path)
    args = parser.parse_args()
    receipt = run(args.manifest)
    print(json.dumps(receipt, indent=2, sort_keys=True))
    return 0 if receipt["ok"] else 1


if __name__ == "__main__":
    raise SystemExit(main())
