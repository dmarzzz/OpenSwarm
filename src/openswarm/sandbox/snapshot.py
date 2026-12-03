"""Pristine warm templates only; each clone re-establishes all admission proof.

No used-agent memory snapshot is accepted. Firecracker 1.17 preserves guest CID
but each VMM gets a different jail, Unix control socket, UID, TAP and root-init
identity. CID is only an address inside that isolated transport, not identity.
"""
from __future__ import annotations

from dataclasses import dataclass
import hashlib
import json
import os
import re
import secrets
import shutil
import time

from .firecracker import Artifact, Bootstrap, FirecrackerProvider, SandboxError, SandboxSpec, _UnixHTTP, _api, _trusted_path


@dataclass(frozen=True)
class WarmSnapshot:
    snapshot_id: str
    template: SandboxSpec
    state: Artifact
    memory: Artifact
    seal: dict
    source_teardown: dict
    create_seconds: float

    def validate_restore(self, spec: SandboxSpec, lease) -> None:
        original = self.template
        if lease is None or spec.snapshot_capable or spec.vm_id == original.vm_id or spec.uid == original.uid or spec.gid == original.gid:
            raise SandboxError("restore requires a new owned network/VM/UID identity")
        for name in ("kernel", "rootfs", "vcpus", "memory_mib", "guest_cid", "io_bytes_per_second",
                     "io_ops_per_second", "network_bytes_per_second", "network_ops_per_second"):
            if getattr(spec, name) != getattr(original, name):
                raise SandboxError("snapshot restore configuration mismatch: " + name)


def _instance_state(handle: Bootstrap, expected: str) -> dict:
    connection = _UnixHTTP(handle.plan.api_socket)
    try:
        connection.request("GET", "/")
        response = connection.getresponse()
        body = response.read(4097)
        if response.status != 200 or len(body) > 4096:
            raise SandboxError("snapshot instance readback failed")
        value = json.loads(body)
        if not isinstance(value, dict) or value.get("state") != expected or value.get("id") != handle.spec.vm_id:
            raise SandboxError("snapshot instance identity/state mismatch")
        return value
    finally:
        connection.close()


def create_template(provider: FirecrackerProvider, handle: Bootstrap) -> WarmSnapshot:
    """Consume an unused exec-runtime VM after actual confinement probes only."""
    if provider._active.get(handle.spec.vm_id) is not handle or not handle.spec.snapshot_capable:
        raise SandboxError("snapshot requires an owned explicitly capable VM")
    runtime = provider.runtime_control(handle)
    with runtime._lock:
        if runtime.proof is None or runtime._episodes or runtime._network_proof is not None or handle.network_owner is None:
            raise SandboxError("template must have no prior episodes or configured network")
        handle.network_owner.verify(handle.network_lease)
        runtime.wipe_scratch()
        seal = runtime._request("TEMPLATE")
        if seal.get("kind") != "template-sealed" or any(seal.get(k) is not True for k in
                ("cohort_empty", "no_workload_started", "vmgenid_bound")):
            raise SandboxError("pristine template evidence missing")
        if shutil.disk_usage(handle.plan.jail).free < handle.spec.memory_mib * 1024**2 * 2:
            raise SandboxError("insufficient bounded snapshot disk headroom")
        started = time.monotonic()
        _api(handle.plan.api_socket, "/vm", {"state": "Paused"}, method="PATCH")
        handle.paused_template_receipt = seal
        seal["vmm_paused"] = _instance_state(handle, "Paused")
        # The directory is accessible only inside this VM's owned jail. Files
        # must not preexist because Firecracker truncates them unconditionally.
        paths = [handle.plan.jail / name for name in ("template.state", "template.memory")]
        if any(path.exists() or path.is_symlink() for path in paths):
            raise SandboxError("snapshot output collision")
        _api(handle.plan.api_socket, "/snapshot/create", {
            "snapshot_type": "Full", "snapshot_path": "/template.state",
            "mem_file_path": "/template.memory", "sync_snapshot_files": True})
        # Stop the source before trusting, hashing, or restoring its output.
        teardown = provider.stop(handle)
        artifacts = []
        for index, path in enumerate(paths):
            info = path.lstat()
            maximum = 16 * 1024**2 if index == 0 else handle.spec.memory_mib * 1024**2
            if not path.is_file() or path.is_symlink() or info.st_nlink != 1 or not 0 < info.st_size <= maximum:
                raise SandboxError("invalid snapshot output type/size")
            os.chown(path, 0, 0)
            path.chmod(0o400)
            # Move to a root-owned ancestor: jail directories belong to the old
            # VMM UID. A stopped source is proven, but artifact ancestry still
            # must satisfy the same immutable input rules as kernel/rootfs.
            destination = provider.jail_base / ("snapshot-" + secrets.token_hex(12))
            destination.mkdir(mode=0o700)
            _trusted_path(destination, directory=True)
            retained = destination / path.name
            path.rename(retained)
            with retained.open("rb") as stream:
                digest = hashlib.file_digest(stream, "sha256").hexdigest()
            artifact = Artifact(retained, digest)
            artifact.verify()
            artifacts.append(artifact)
        snapshot = WarmSnapshot(secrets.token_hex(16), handle.spec, artifacts[0], artifacts[1], seal,
                                teardown, time.monotonic() - started)
        provider._snapshots[snapshot.snapshot_id] = snapshot
        return snapshot


def restore_template(provider: FirecrackerProvider, snapshot: WarmSnapshot, spec: SandboxSpec, *,
                     network_owner, network_lease, host_egress) -> tuple[Bootstrap, dict]:
    if type(snapshot) is not WarmSnapshot or provider._snapshots.get(snapshot.snapshot_id) is not snapshot:
        raise SandboxError("unowned or copied snapshot handle")
    snapshot.validate_restore(spec, network_lease)
    if len(provider._active) >= 8:
        raise SandboxError("warm restore concurrency limit reached")
    if shutil.disk_usage(provider.jail_base).free < spec.rootfs.path.stat().st_size + snapshot.memory.path.stat().st_size + 64 * 1024**2:
        raise SandboxError("insufficient restore disk headroom")
    started = time.monotonic()
    handle = provider.bootstrap(spec, network_owner=network_owner, network_lease=network_lease,
                                host_egress=host_egress, _restore=snapshot)
    try:
        running = _instance_state(handle, "Running")
        runtime = provider.runtime_control(handle)
        # Fresh entropy never enters receipts, argv, environment or guest files.
        seconds, nanos = divmod(time.time_ns(), 1000000000)
        rebind_started = time.monotonic()
        proof = runtime._request("REBIND", secrets.token_hex(32), network_lease.guest_mac, str(seconds), str(nanos))
        if proof.get("kind") != "restore-rebound" or any(proof.get(k) is not True for k in
                ("vmgenid_notification", "explicit_reseed", "cohort_empty")) or \
                not re.fullmatch(r"[0-9a-f]{64}", proof.get("random_sample", "")) or \
                not re.fullmatch(r"[0-9a-f-]{36}", proof.get("boot_id", "")) or \
                type(proof.get("realtime_seconds")) is not int or abs(proof["realtime_seconds"] - seconds) > 1:
            raise SandboxError("restored guest identity/reseed proof incomplete")
        handle.timings["restore_rebind_seconds"] = time.monotonic() - rebind_started
        handle.timings["restore_total_seconds"] = time.monotonic() - started
        return handle, {"identity": proof, "vmm_running": running, "restore_seconds": time.monotonic() - started,
                        "inherited_device_cid": spec.guest_cid, "admission": "closed pending fresh complete probes"}
    except BaseException as error:
        try:
            provider.stop(handle)
        except Exception as cleanup:
            error.add_note("Restore cleanup failed: " + str(cleanup))
        raise
