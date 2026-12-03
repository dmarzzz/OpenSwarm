"""Native timer candidate matrix; trusted fixtures only, no models or agents."""

from __future__ import annotations

import argparse
from contextlib import contextmanager
from dataclasses import replace
import errno
import hashlib
import json
import os
from pathlib import Path
import secrets
import signal
import socket
import threading
import time

from . import timer_accounting as tc
from .firecracker import Artifact, SandboxError, SandboxSpec
from .network import HostNetwork
from .snapshot import create_template, restore_template
from .timer_smoke import _snapshot


@contextmanager
def override(name, replacement):
    original = getattr(tc, name)
    setattr(tc, name, replacement)
    try:
        yield
    finally:
        setattr(tc, name, original)


def _vm_fds() -> list[int]:
    result = []
    for path in Path("/proc/self/fd").iterdir():
        try:
            if os.readlink(path) == "anon_inode:kvm-vm":
                result.append(int(path.name))
        except FileNotFoundError:
            pass
    return result


def _challenge(handle, operation: str, *, timeout=20) -> dict:
    nonce = secrets.token_hex(32)
    deadline = time.monotonic() + timeout
    while True:
        dispatched = False
        try:
            with socket.socket(socket.AF_UNIX, socket.SOCK_STREAM) as channel:
                channel.settimeout(max(0.01, deadline - time.monotonic()))
                channel.connect(str(handle.plan.jail / "control.vsock"))
                channel.sendall(b"CONNECT 1023\n")
                with channel.makefile("rb") as stream:
                    if not stream.readline(128).startswith(b"OK "):
                        raise SandboxError("PIT fixture control not ready")
                    dispatched = True
                    channel.sendall(f"{operation} {nonce}\n".encode())
                    raw = stream.readline(1025)
            if len(raw) > 1024 or not raw.endswith(b"\n"):
                raise SandboxError("invalid PIT fixture response frame")
            result = json.loads(raw)
            if result != {
                "kind": "pit-" + operation,
                "nonce": nonce,
                "root_pid": 1,
                "root_uid": 0,
                "ok": True,
                "errno": 0,
            }:
                raise SandboxError("PIT fixture failed or returned wrong identity")
            return result
        except (OSError, ValueError, SandboxError):
            if dispatched or time.monotonic() >= deadline:
                raise
            time.sleep(0.02)


def _cpu(handle, task) -> dict:
    fields = Path(f"/proc/{task.pid}/stat").read_text().rsplit(")", 1)[1].split()
    if fields[19] != task.start_time:
        raise SandboxError("timer metric identity changed")
    return {
        "helper_ticks": int(fields[11]) + int(fields[12]),
        "cgroup": {
            k: int(v)
            for k, v in (
                line.split() for line in (handle.plan.cgroup / "cpu.stat").read_text().splitlines()
            )
        },
    }


def run(manifest_path: Path, stress_manifest_path: Path) -> dict:
    manifest = json.loads(manifest_path.read_text())
    stress = json.loads(stress_manifest_path.read_text())
    artifacts = {
        k: Artifact(Path(v["path"]), v["sha256"]) for k, v in manifest["artifacts"].items()
    }
    provider = tc.TimerAccountingProvider(artifacts["firecracker"], artifacts["jailer"])
    network = HostNetwork()
    token = secrets.token_hex(5)
    base = SandboxSpec(
        "timer-matrix-" + token,
        artifacts["kernel"],
        artifacts["rootfs"],
        uid=249020,
        gid=249020,
        guest_cid=995,
        memory_mib=512,
        host_memory_mib=768,
    )
    result = {
        "schema": "openswarm.timer-candidate-matrix.v1",
        "production_admission": False,
        "manifest": manifest,
        "stress_manifest": stress,
        "cases": [],
        "errors": [],
        "model_calls": 0,
        "helper_baseline": [t.pid for t in _snapshot()],
        "sources_sha256": {
            p.name: hashlib.sha256(p.read_bytes()).hexdigest()
            for p in [*Path(__file__).parent.glob("timer*"), Path(__file__).with_name("firecracker.py")]
            if p.is_file()
        },
    }
    owned = []
    leases = []
    created_ids = []
    initial_helpers = _snapshot()

    def spec(index, **kw):
        value = replace(
            base,
            vm_id=f"timer-m{index}-{token}",
            uid=249020 + index,
            gid=249020 + index,
            guest_cid=995 + index,
            **kw,
        )
        created_ids.append(value.vm_id)
        return value

    def boot(value, **kw):
        handle = provider.bootstrap(value, **kw)
        owned.append(handle)
        assert _vm_fds() == [], "placement duplicate escaped bootstrap"
        return handle

    def stop(handle):
        proof = provider.emergency_stop(handle)
        owned.remove(handle)
        assert proof["kernel_timer"]["helper_gone"] is True
        return proof

    try:
        # Acquire failures operate on real jailed VMMs. The precise failure is
        # injected; their OS cleanup and lack of leaked descriptors are observed.
        for index, stage in enumerate(
            (
                "duplicate-denied",
                "vmm-dies-before-duplicate",
                "placement-denied",
                "cancel-after-placement",
                "final-close-error",
            ),
            1,
        ):
            before = _snapshot()
            value = spec(index)
            if stage.startswith("duplicate") or stage.startswith("vmm-dies"):
                original = tc._pin_vm_fd

                def fault(p, h):
                    if stage == "duplicate-denied":
                        raise PermissionError(errno.EPERM, "injected descriptor denial")
                    signal.pidfd_send_signal(h.pidfd, signal.SIGKILL)
                    time.sleep(0.05)
                    return original(p, h)

                patch_name = "_pin_vm_fd"
            elif stage in ("placement-denied", "cancel-after-placement"):
                original = tc._place_helper

                def fault(t, h):
                    if stage == "placement-denied":
                        raise PermissionError(errno.EACCES, "injected cgroup denial")
                    original(t, h)
                    raise KeyboardInterrupt("injected launch cancellation")

                patch_name = "_place_helper"
            else:
                original = tc._close_pin

                def fault(fd):
                    original(fd)
                    raise OSError(errno.EINTR, "injected late Linux close error")

                patch_name = "_close_pin"
            try:
                with override(patch_name, fault):
                    boot(value)
            except BaseException as error:
                if not isinstance(error, (OSError, SandboxError, KeyboardInterrupt)):
                    raise
                case = {
                    "case": stage,
                    "injected_failure": True,
                    "refused": type(error).__name__ + ": " + str(error),
                }
            else:
                raise SandboxError("fault did not refuse publication: " + stage)
            deadline = time.monotonic() + 5
            while _snapshot() != before and time.monotonic() < deadline:
                time.sleep(0.02)
            assert _snapshot() == before and _vm_fds() == [] and not provider._active
            case.update(no_new_helper=True, no_vm_file_duplicate=True, no_active_handle=True)
            result["cases"].append(case)

        handle = boot(spec(10))
        guest_lock = provider.runtime_control(handle)._lock
        locked, release = threading.Event(), threading.Event()

        def block_locks():
            with tc._creation_lock(), guest_lock:
                locked.set()
                release.wait(10)

        thread = threading.Thread(target=block_locks)
        thread.start()
        assert locked.wait(5)
        started = time.monotonic()
        try:
            proof = stop(handle)
            elapsed = time.monotonic() - started
            assert elapsed < 5
        finally:
            release.set()
            thread.join(timeout=5)
        assert not thread.is_alive()
        result["cases"].append(
            {
                "case": "emergency-with-creation-and-guest-locks-held",
                "seconds": elapsed,
                "teardown": proof,
            }
        )

        # A real empty VMM cgroup is not permission to publish a weaker proof
        # or remove the TAP when the final timer readback cannot be completed.
        value = spec(30)
        lease = network.provision(value.vm_id, value.uid, 262, 18785)
        leases.append(lease)
        handle = boot(value, network_owner=network, network_lease=lease)

        def denied_readback(_):
            raise PermissionError("injected final helper readback denial")

        with override("_same", denied_readback):
            try:
                provider.emergency_stop(handle)
            except PermissionError:
                pass
            else:
                raise SandboxError("final readback fault did not withhold success")
        assert provider.teardown_proof(handle) is None and handle.pidfd is not None
        assert provider._active.get(value.vm_id) is handle and handle.network_owner is network
        os.fstat(handle.pidfd)
        network.verify(lease)
        incomplete = provider.timer_failure_evidence(handle)
        assert incomplete["complete"] is False and incomplete["host_teardown"]["vmm_gone"]
        proof = stop(handle)
        leases.remove(lease)
        result["cases"].append({"case": "final-readback-denied-retains-network-and-ownership",
            "incomplete": incomplete, "network_retained_before_recovery": True, "teardown": proof})

        value = spec(31)
        lease = network.provision(value.vm_id, value.uid, 263, 18785)
        leases.append(lease)
        handle = boot(value, network_owner=network, network_lease=lease)
        entered, release = threading.Event(), threading.Event()
        original_same = tc._same
        outcome, thread_errors = [], []

        def delayed_readback(task):
            entered.set()
            if not release.wait(10):
                raise SandboxError("timer publication observer deadline exceeded")
            return original_same(task)

        def teardown_thread():
            try:
                outcome.append(provider.emergency_stop(handle))
            except BaseException as error:
                thread_errors.append(type(error).__name__ + ": " + str(error))

        with override("_same", delayed_readback):
            thread = threading.Thread(target=teardown_thread)
            thread.start()
            try:
                assert entered.wait(5)
                assert provider.teardown_proof(handle) is None and value.vm_id not in provider._teardowns
                assert provider._active.get(value.vm_id) is handle
                network.verify(lease)
                os.fstat(handle.pidfd)
            finally:
                release.set()
                thread.join(10)
        assert not thread.is_alive() and not thread_errors and outcome[0]["complete"]
        owned.remove(handle)
        leases.remove(lease)
        result["cases"].append({"case": "concurrent-observer-no-partial-publication",
            "network_retained_during_hook": True, "teardown": outcome[0]})

        value = spec(32)
        lease = network.provision(value.vm_id, value.uid, 264, 18785)
        leases.append(lease)
        placement_failed = False
        original_snapshot = tc._snapshot

        def denied_placement(task, provisional):
            nonlocal placement_failed
            placement_failed = True
            raise PermissionError("injected unpublished helper placement denial")

        def denied_cleanup_scan():
            if placement_failed:
                raise PermissionError("injected unpublished cleanup discovery denial")
            return original_snapshot()

        with override("_place_helper", denied_placement), override("_snapshot", denied_cleanup_scan):
            try:
                boot(value, network_owner=network, network_lease=lease)
            except PermissionError as error:
                assert any("Cleanup not fully proven" in note for note in getattr(error, "__notes__", []))
                incomplete = error.sandbox_cleanup
                handle = provider._active[value.vm_id]
                owned.append(handle)
            else:
                raise SandboxError("unpublished failure did not refuse admission")
        assert provider.teardown_proof(handle) is None and not incomplete["complete"]
        network.verify(lease)
        proof = stop(handle)
        leases.remove(lease)
        result["cases"].append({"case": "unpublished-cleanup-readback-retains-fence-marker",
            "incomplete": incomplete, "network_retained_before_recovery": True, "teardown": proof})

        # NIC exists only to satisfy the pristine snapshot identity contract.
        # It is never configured in either guest, and no episode is admitted.
        template_spec = spec(11, snapshot_capable=True)
        lease = network.provision(template_spec.vm_id, template_spec.uid, 260, 18785)
        leases.append(lease)
        template = boot(template_spec, network_owner=network, network_lease=lease)
        runtime = provider.runtime_control(template)
        runtime.wait_ready()
        runtime.prepare()
        cold = provider.timer_evidence(template)
        snapshot = create_template(provider, template)
        owned.remove(template)
        leases.remove(lease)
        clone_spec = replace(
            template_spec,
            vm_id="timer-restored-" + token,
            uid=249050,
            gid=249050,
            snapshot_capable=False,
        )
        created_ids.append(clone_spec.vm_id)
        lease = network.provision(clone_spec.vm_id, clone_spec.uid, 261, 18785)
        leases.append(lease)
        clone, restored = restore_template(
            provider,
            snapshot,
            clone_spec,
            network_owner=network,
            network_lease=lease,
            host_egress=None,
        )
        owned.append(clone)
        assert _vm_fds() == []
        timer = provider.timer_evidence(clone)
        assert timer["pid"] != cold["pid"]
        proof = stop(clone)
        leases.remove(lease)
        result["cases"].append(
            {
                "case": "pristine-restore",
                "template_timer": cold,
                "restored_timer": timer,
                "rebind": restored,
                "teardown": proof,
            }
        )

        root = stress["artifacts"]["rootfs"]
        stress_spec = spec(20, rootfs=Artifact(Path(root["path"]), root["sha256"]))
        handle = boot(stress_spec)
        ready = _challenge(handle, "READY")
        task = provider._timer_owners[handle.spec.vm_id].task
        before = _cpu(handle, task)
        started = time.monotonic()
        challenge = _challenge(handle, "STRESS")
        elapsed = time.monotonic() - started
        after = _cpu(handle, task)
        tick_delta = after["helper_ticks"] - before["helper_ticks"]
        throttle_delta = after["cgroup"]["nr_throttled"] - before["cgroup"]["nr_throttled"]
        load = {
            "case": "bounded-guest-root-PIT-pressure",
            "root_ready": ready,
            "root_result": challenge,
            "elapsed_seconds": elapsed,
            "before": before,
            "after": after,
            "helper_cpu_ticks": tick_delta,
            "nr_throttled_delta": throttle_delta,
            "host_min_timer_period_us": Path("/sys/module/kvm/parameters/min_timer_period_us")
            .read_text()
            .strip(),
            "scope": "observed PIT helper and VMM cgroup accounting; not all host interrupt overhead",
        }
        result["cases"].append(load)
        assert 8 <= elapsed <= 20 and tick_delta > 0 and throttle_delta > 0
        load["teardown"] = stop(handle)
    except BaseException as error:
        result["errors"].append(type(error).__name__ + ": " + str(error))
    finally:
        for handle in owned:
            if provider._active.get(handle.spec.vm_id) is handle:
                try:
                    provider.emergency_stop(handle)
                except BaseException as error:
                    result["errors"].append("cleanup: " + str(error))
        for lease in leases:
            try:
                if lease.vm_id in provider._active:
                    raise SandboxError("network retained for incompletely stopped VM: " + lease.vm_id)
                network.release(lease)
            except BaseException as error:
                result["errors"].append("network cleanup: " + str(error))
        result["active_handles_remaining"] = list(provider._active)
        result["vm_descriptors_remaining"] = _vm_fds()
        result["new_helpers_remaining"] = [t.pid for t in _snapshot() - initial_helpers]
        result["retained_ids"] = created_ids
    result["ok"] = (
        not result["errors"]
        and not result["active_handles_remaining"]
        and not result["vm_descriptors_remaining"]
        and not result["new_helpers_remaining"]
    )
    return result


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("manifest", type=Path)
    parser.add_argument("stress_manifest", type=Path)
    args = parser.parse_args()
    result = run(args.manifest, args.stress_manifest)
    print(json.dumps(result, indent=2, sort_keys=True))
    return 0 if result["ok"] else 1


if __name__ == "__main__":
    raise SystemExit(main())
