"""Real FC device configuration/drift proof using a trusted boot-only fixture.

No agent runs, no host egress fence is applied, and no throughput claim is made.
The NIC is attached to an owned default-deny TAP but the fixture never configures
its network. A separate executable workload proof is required for measured rates.
"""
import argparse
import hashlib
import json
from pathlib import Path
import secrets

from .device_limits import rate_limiter, verify_device_limits
from .firecracker import Artifact, FirecrackerProvider, SandboxSpec, SandboxError, _api
from .host_assessment import assess_production_host
from .network import HostNetwork


def run(manifest_path):
    manifest = json.loads(manifest_path.read_text())
    artifacts = {k: Artifact(Path(v["path"]), v["sha256"]) for k, v in manifest["artifacts"].items()}
    provider = FirecrackerProvider(artifacts["firecracker"], artifacts["jailer"])
    network = HostNetwork()
    handle = lease = None
    receipt = {"scope": "trusted boot-only device configuration and drift detection",
               "manifest": manifest, "errors": [], "external_model_calls": 0,
               "production_host": assess_production_host(), "drift_denied": [],
               "sources_sha256": {p.name: hashlib.sha256(p.read_bytes()).hexdigest()
                                    for p in Path(__file__).parent.glob("*.py")}}
    try:
        spec = SandboxSpec("limits-" + secrets.token_hex(5), artifacts["kernel"], artifacts["rootfs"],
                           240000, 240000, 450, memory_mib=128, host_memory_mib=256)
        lease = network.provision(spec.vm_id, spec.uid, 290, 18785)
        handle = provider.bootstrap(spec, network_owner=network, network_lease=lease)
        receipt["guest_control"] = provider.observe_bootstrap(handle)
        receipt["limits"] = verify_device_limits(provider, handle)
        for endpoint, identity, field, expected in (
            ("/drives/rootfs", {"drive_id": "rootfs"}, "rate_limiter",
             rate_limiter(spec.io_bytes_per_second, spec.io_ops_per_second)),
            ("/network-interfaces/eth0", {"iface_id": "eth0"}, "tx_rate_limiter",
             rate_limiter(spec.network_bytes_per_second, spec.network_ops_per_second))):
            changed = {**expected, "bandwidth": {**expected["bandwidth"], "size": expected["bandwidth"]["size"] * 2}}
            try:
                _api(handle.plan.api_socket, endpoint, {**identity, field: changed}, method="PATCH")
                try:
                    verify_device_limits(provider, handle)
                except SandboxError:
                    receipt["drift_denied"].append(field)
                else:
                    raise RuntimeError("modified device rate was accepted")
            finally:
                _api(handle.plan.api_socket, endpoint, {**identity, field: expected}, method="PATCH")
        receipt["restored_limits"] = verify_device_limits(provider, handle)
    except Exception as error:
        receipt["errors"].append(type(error).__name__ + ": " + str(error))
        receipt["failed_bootstrap_cleanup"] = getattr(error, "sandbox_cleanup", None)
    finally:
        if handle is not None:
            try:
                receipt["teardown"] = provider.stop(handle)
            except Exception as error:
                receipt["errors"].append("teardown: " + str(error))
        if lease is not None and network._leases.get(lease.tap_name) is lease:
            try:
                receipt["network_release"] = network.release(lease)
            except Exception as error:
                receipt["errors"].append("network release: " + str(error))
    receipt["ok"] = not receipt["errors"] and len(receipt["drift_denied"]) == 2
    return receipt


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("manifest", type=Path)
    receipt = run(parser.parse_args().manifest)
    print(json.dumps(receipt, indent=2))
    raise SystemExit(0 if receipt["ok"] else 1)
