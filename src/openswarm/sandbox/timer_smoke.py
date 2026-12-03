"""Falsify the proposed KVM PIT ownership/lifetime argument on a real Linux host.

Diagnostic only: no production admission, guest workload, network or model calls.
Only this process's pinned provider VMs and their proven new helper are mutated.
The installed provider does not import this module or claim timer accounting.
"""
from __future__ import annotations

import argparse
from dataclasses import asdict
import hashlib
import json
import os
from pathlib import Path
import platform
import secrets
import select
import signal
import time

from .firecracker import Artifact, FirecrackerProvider, SandboxError, SandboxSpec


from .timer_primitives import (
    KernelTask as KernelTask, PF_KTHREAD as PF_KTHREAD,
    _kernel_task as _kernel_task, _creation_lock, _pin_vm_fd, _same, _snapshot, _unique_new,
)


def _wait(predicate, seconds=3):
    deadline = time.monotonic() + seconds
    while not predicate():
        if time.monotonic() >= deadline:
            raise SandboxError("timer proof condition did not complete before deadline")
        time.sleep(.01)


def run(manifest_path: Path) -> dict:
    manifest = json.loads(manifest_path.read_text())
    artifacts = {key: Artifact(Path(value["path"]), value["sha256"])
                 for key, value in manifest["artifacts"].items()}
    provider = FirecrackerProvider(artifacts["firecracker"], artifacts["jailer"])
    receipt = {"schema": "openswarm.kvm-pit-lifetime.v1", "scope": __doc__,
               "production_admission": False, "model_calls": 0, "manifest": manifest,
               "kernel": platform.release(), "errors": [], "teardown": [],
               "sources_sha256": {name: hashlib.sha256(Path(__file__).with_name(name).read_bytes()).hexdigest()
                                  for name in ("timer_smoke.py", "firecracker.py")}}
    handles, held_fds = [], []
    token = secrets.token_hex(5)

    def boot(index):
        spec = SandboxSpec(f"timer-{index}-{token}", artifacts["kernel"], artifacts["rootfs"],
                           uid=249010 + index, gid=249010 + index, guest_cid=992 + index,
                           memory_mib=512, host_memory_mib=768)
        handle = provider.bootstrap(spec)
        handles.append(handle)
        fd = _pin_vm_fd(provider, handle)
        held_fds.append(fd)
        return handle, fd

    try:
        with _creation_lock():
            before = _snapshot()
            receipt["baseline_helpers"] = [asdict(task) for task in sorted(before, key=lambda t: t.pid)]
            # Deliberately make discovery ambiguous. Neither candidate is moved.
            first, first_fd = boot(0)
            second, second_fd = boot(1)
            after = _snapshot()
            new = after - before
            receipt["ambiguous_helpers"] = [asdict(task) for task in sorted(new, key=lambda t: t.pid)]
            original_groups = {task.pid: Path(f"/proc/{task.pid}/cgroup").read_text() for task in new}
            try:
                _unique_new(before, after)
            except SandboxError as error:
                receipt["ambiguity_refused"] = str(error)
            else:
                raise SandboxError("two-VM discovery was not refused")
            if len(new) != 2 or any(Path(f"/proc/{pid}/cgroup").read_text() != group
                                    for pid, group in original_groups.items()):
                raise SandboxError("ambiguous helpers changed or unexpected concurrent VM activity")
            for handle, fd in ((first, first_fd), (second, second_fd)):
                os.close(fd)
                held_fds.remove(fd)
                receipt["teardown"].append(provider.emergency_stop(handle))
            _wait(lambda: not any(_same(task) for task in new))

            before = _snapshot()
            handle, fd = boot(2)
            task = _unique_new(before, _snapshot())
            receipt["owned_helper"] = asdict(task)
            receipt["original_cgroup"] = Path(f"/proc/{task.pid}/cgroup").read_text()
            if receipt["original_cgroup"] != "0::/\n" or not _same(task):
                raise SandboxError("new kernel helper has unexpected initial state")
            provider._verify_host_process(handle)
            (handle.plan.cgroup / "cgroup.procs").write_text(str(task.pid))
            expected = "0::/" + str(handle.plan.cgroup.relative_to("/sys/fs/cgroup")) + "\n"
            actual = Path(f"/proc/{task.pid}/cgroup").read_text()
            if not _same(task) or actual != expected:
                raise SandboxError("kernel helper identity or cgroup read-back failed")
            provider._verify_host_process(handle)
            receipt["attached_cgroup"] = actual
            receipt["cgroup_members"] = (handle.plan.cgroup / "cgroup.procs").read_text().split()
            # Hold the exact VM file while terminating its only VMM. The helper
            # must remain pinned, or the proposed PID assignment proof is false.
            poller = select.poll()
            poller.register(handle.pidfd, select.POLLIN)
            signal.pidfd_send_signal(handle.pidfd, signal.SIGKILL)
            _wait(lambda: bool(poller.poll(0)))
            time.sleep(.2)
            receipt["helper_persisted_after_vmm_death_with_fd_held"] = _same(task)
            if not receipt["helper_persisted_after_vmm_death_with_fd_held"]:
                raise SandboxError("VM descriptor did not pin the PIT worker lifetime")
            os.close(fd)
            held_fds.remove(fd)
            _wait(lambda: not _same(task))
            receipt["helper_gone_after_fd_close"] = True
            receipt["teardown"].append(provider.emergency_stop(handle))
            if not before.issubset(_snapshot()):
                raise SandboxError("pre-existing helper disappeared during scoped proof")
    except Exception as error:
        receipt["errors"].append(f"{type(error).__name__}: {error}")
    finally:
        for fd in held_fds:
            os.close(fd)
        for handle in handles:
            if provider._active.get(handle.spec.vm_id) is handle:
                try:
                    receipt["teardown"].append(provider.emergency_stop(handle))
                except Exception as error:
                    receipt["errors"].append("cleanup: " + str(error))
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
