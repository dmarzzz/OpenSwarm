"""Strict pinned PIT accounting for the root-owned Firecracker lifecycle.

Only the reviewed Linux/x86 Firecracker combination is accepted. The temporary
VM-file duplicate protects the numeric PID write, and is closed before the
handle is returned. Subsequent checks only read the retained helper identity;
teardown uses the existing owned VMM pidfd and cgroup, without a creation lock.
"""
from __future__ import annotations

import copy
from dataclasses import asdict, dataclass
import os
from pathlib import Path
import platform
import threading
import time

from .firecracker import Bootstrap, FirecrackerProvider, SandboxError, SandboxSpec
from .timer_primitives import (
    KernelTask, _creation_lock, _pin_vm_fd, _same, _snapshot, _unique_new,
)


REVIEWED_HOST_KERNEL = "6.8.0-142-generic"
REVIEWED_FIRECRACKER = "99ad0f5cd0514a88aad0e9ae8cfdb3cc3b4ab9d190e1194602406c786b5de7a5"
REVIEWED_JAILER = "65ef226e96f0ceda55ba643f445801ef2cc0ea667ef67cad8ac4f406c9c8434f"
REVIEWED_GUEST_KERNEL = "6e105082d617064296680262ddf53844f292da803165e74e1a4f051940de48ef"


def _helper_group(task: KernelTask) -> str:
    return Path(f"/proc/{task.pid}/cgroup").read_text()


def _place_helper(task: KernelTask, handle: Bootstrap) -> None:
    (handle.plan.cgroup / "cgroup.procs").write_text(str(task.pid))


def _close_pin(fd: int) -> None:
    os.close(fd)


@dataclass(frozen=True)
class TimerOwnership:
    handle: Bootstrap
    task: KernelTask
    cgroup: Path

    def verify(self) -> None:
        expected = "0::/" + str(self.cgroup.relative_to("/sys/fs/cgroup")) + "\n"
        if not _same(self.task) or _helper_group(self.task) != expected:
            raise SandboxError("owned PIT helper identity or cgroup changed")

    def as_dict(self) -> dict:
        return {**asdict(self.task), "cgroup": str(self.cgroup),
                "placement_pin_closed_before_publication": True,
                "scope": "VMM and identified PIT share cgroup quota; physical-host admission independent"}


class TimerAccountingProvider(FirecrackerProvider):
    """Reviewed provider, with the same synchronous handle ownership API.

    A caller owns a handle only after bootstrap returns. Cancellation of an
    asynchronous wrapper must drain that accepted call before teardown, as in
    the runner's existing shield/drain contract. Private provisional handles
    may only be cleaned by their launch thread. No other thread can close the
    placement pin or kill that VM while a numeric helper write is in progress.
    """

    def __init__(self, *args, **kwargs):
        super().__init__(*args, **kwargs)
        self._timer_owners: dict[str, TimerOwnership] = {}
        self._timer_pending: dict[str, int] = {}
        self._timer_baselines: dict[str, set[KernelTask]] = {}
        self._timer_discovered: dict[str, KernelTask] = {}
        self._timer_failures: dict[str, tuple[Bootstrap, dict]] = {}
        self._timer_launch_failures: dict[str, dict] = {}
        # Publish through this store only after the entire base teardown and
        # its final timer hook return; concurrent observers see no partial proof.
        self._timer_teardowns: dict[str, tuple[Bootstrap, dict]] = {}

    def _reviewed(self, spec: SandboxSpec) -> None:
        if platform.release() != REVIEWED_HOST_KERNEL or \
                self.firecracker.sha256 != REVIEWED_FIRECRACKER or \
                self.jailer.sha256 != REVIEWED_JAILER or \
                spec.kernel.sha256 != REVIEWED_GUEST_KERNEL:
            raise SandboxError("timer accounting requires the reviewed host kernel and pinned binaries")

    def accounting_policy(self) -> dict:
        """Describe strict eligibility; individual handles still need readback."""
        return {"provider": "reviewed-pit-accounting-v1", "host_kernel_release": REVIEWED_HOST_KERNEL,
                "firecracker_sha256": REVIEWED_FIRECRACKER, "jailer_sha256": REVIEWED_JAILER,
                "guest_kernel_sha256": REVIEWED_GUEST_KERNEL,
                "scope": "VMM and identified PIT share cgroup quota; physical-host admission independent",
                "all_guest_induced_host_cpu_bounded": False}

    def bootstrap(self, spec: SandboxSpec, timeout_s: float = 10.0, **kwargs) -> Bootstrap:
        self._reviewed(spec)
        started = time.monotonic()
        with _creation_lock():
            if (spec.vm_id in self._active or spec.vm_id in self._timer_pending
                    or spec.vm_id in self._timer_owners or spec.vm_id in self._timer_launch_failures
                    or spec.vm_id in self._timer_teardowns):
                raise SandboxError("timer launch identity already owned")
            self._timer_pending[spec.vm_id] = threading.get_ident()
            handle = None
            duplicate = None
            try:
                before = _snapshot()
                self._timer_baselines[spec.vm_id] = before
                # Both cold start and pristine restore pass through this path.
                handle = super().bootstrap(spec, timeout_s, **kwargs)
                duplicate = _pin_vm_fd(self, handle)
                task = _unique_new(before, _snapshot())
                self._timer_discovered[spec.vm_id] = task
                if not _same(task) or _helper_group(task) != "0::/\n":
                    raise SandboxError("new PIT helper is not the expected root-cgroup kernel task")
                super()._verify_host_process(handle)
                ownership = TimerOwnership(handle, task, handle.plan.cgroup)
                _place_helper(task, handle)
                ownership.verify()
                super()._verify_host_process(handle)
                # Linux close releases the descriptor even on late errors;
                # never retry a numeric FD that another thread could reuse.
                closing, duplicate = duplicate, None
                _close_pin(closing)
                # No returned handle contains or retains the VM-file duplicate.
                ownership.verify()
                self._timer_owners[spec.vm_id] = ownership
                handle.timings["timer_accounted_bootstrap_seconds"] = time.monotonic() - started
                return handle
            except BaseException as original:
                if duplicate is not None:
                    closing, duplicate = duplicate, None
                    try:
                        _close_pin(closing)
                    except OSError as error:
                        original.add_note("PIT placement-pin close failed: " + str(error))
                self._timer_owners.pop(spec.vm_id, None)
                if handle is not None and self._active.get(spec.vm_id) is handle:
                    try:
                        original.sandbox_cleanup = super().emergency_stop(handle)
                    except BaseException as error:
                        # Existing callers retain their host fence when an
                        # unpublished launch carries this exact marker.
                        original.add_note("Cleanup not fully proven: timer launch: " + str(error))
                failure = self._timer_failures.get(spec.vm_id)
                # Host readback can fail before the timer hook runs. Retain an
                # exact recoverable handle without pretending its death is known.
                active = self._active.get(spec.vm_id)
                if failure is None and active is not None:
                    task = self._timer_discovered.get(spec.vm_id)
                    failure = (active, {"host_teardown": None,
                        "identified_helper": asdict(task) if task is not None else None,
                        "helper_gone": None, "complete": False,
                        "verification_error": "HostCleanupIncomplete"})
                    self._timer_failures[spec.vm_id] = failure
                    original.add_note("Cleanup not fully proven: retained unpublished timer handle")
                if failure is not None:
                    original.sandbox_cleanup = copy.deepcopy(failure[1])
                elif spec.vm_id in self._timer_baselines and spec.vm_id not in self._timer_teardowns:
                    # The jailer can fail before a Bootstrap exists. We cannot
                    # infer any new helper's owner or claim helper disappearance.
                    evidence = {"host_teardown": None, "identified_helper": None,
                                "helper_gone": None, "complete": False}
                    try:
                        remaining = _snapshot() - self._timer_baselines[spec.vm_id]
                        evidence["new_helpers_remaining"] = [asdict(item) for item in
                            sorted(remaining, key=lambda item: (item.pid, item.start_time))]
                        if remaining:
                            raise SandboxError("new PIT helper remains without a published handle")
                    except BaseException as error:
                        evidence["verification_error"] = type(error).__name__
                        self._timer_launch_failures[spec.vm_id] = evidence
                        original.sandbox_cleanup = copy.deepcopy(evidence)
                        original.add_note("Cleanup not fully proven: timer discovery after failed launch: " + str(error))
                raise
            finally:
                self._timer_pending.pop(spec.vm_id, None)
                # Failed cleanup retains its baseline/task until operator recovery.
                if ((spec.vm_id not in self._active and spec.vm_id not in self._timer_launch_failures)
                        or spec.vm_id in self._timer_owners):
                    self._timer_baselines.pop(spec.vm_id, None)
                    self._timer_discovered.pop(spec.vm_id, None)

    def _verify_host_process(self, handle: Bootstrap, *, require_seccomp: bool = True) -> None:
        super()._verify_host_process(handle, require_seccomp=require_seccomp)
        ownership = self._timer_owners.get(handle.spec.vm_id)
        if ownership is not None and ownership.handle is handle:
            ownership.verify()
        elif self._timer_pending.get(handle.spec.vm_id) != threading.get_ident():
            raise SandboxError("no published PIT ownership for this exact handle")

    def timer_evidence(self, handle: Bootstrap) -> dict:
        ownership = self._timer_owners.get(handle.spec.vm_id)
        if ownership is None or ownership.handle is not handle or self._active.get(handle.spec.vm_id) is not handle:
            raise SandboxError("unknown or unpublished timer handle")
        ownership.verify()
        return ownership.as_dict()

    def timer_failure_evidence(self, handle: Bootstrap) -> dict | None:
        failure = self._timer_failures.get(handle.spec.vm_id)
        if failure is not None and failure[0] is handle:
            return copy.deepcopy(failure[1])
        return None

    def launch_failure_evidence(self, vm_id: str) -> dict | None:
        """Retained uncertainty when failure preceded any owned Bootstrap."""
        return copy.deepcopy(self._timer_launch_failures.get(vm_id))

    def teardown_proof(self, handle: Bootstrap) -> dict | None:
        previous = self._timer_teardowns.get(handle.spec.vm_id)
        if previous is not None and previous[0] is handle:
            return copy.deepcopy(previous[1])
        ownership = self._timer_owners.get(handle.spec.vm_id)
        provisional = self._teardowns.get(handle.spec.vm_id)
        failure = self._timer_failures.get(handle.spec.vm_id)
        if (self._active.get(handle.spec.vm_id) is handle
                or (ownership is not None and ownership.handle is handle)
                or (provisional is not None and provisional[0] is handle)
                or (failure is not None and failure[0] is handle)):
            return None
        raise SandboxError("unknown timer teardown handle")

    def _verify_final_teardown(self, handle: Bootstrap) -> dict:
        ownership = self._timer_owners.get(handle.spec.vm_id)
        task = ownership.task if ownership is not None and ownership.handle is handle else (
            self._timer_discovered.get(handle.spec.vm_id))
        evidence = {"host_teardown": {"vm_id": handle.spec.vm_id,
                    "vmm_gone": True, "cgroup_empty": True},
                    "identified_helper": asdict(task) if task is not None else None,
                    "helper_gone": None, "complete": False}
        try:
            if task is not None:
                evidence["helper_gone"] = not _same(task)
                if not evidence["helper_gone"]:
                    raise SandboxError("PIT helper still present after VMM teardown")
            if ownership is None:
                before = self._timer_baselines.get(handle.spec.vm_id)
                if before is None:
                    raise SandboxError("missing failed-launch timer baseline")
                remaining = _snapshot() - before
                evidence["new_helpers_remaining"] = [asdict(item) for item in
                    sorted(remaining, key=lambda item: (item.pid, item.start_time))]
                if remaining:
                    raise SandboxError("new PIT helper remains after failed launch; ownership uncertain")
        except BaseException as error:
            evidence["verification_error"] = type(error).__name__
            self._timer_failures[handle.spec.vm_id] = (handle, copy.deepcopy(evidence))
            raise
        timer = ownership.as_dict() if ownership is not None else {
            "identified_helper": evidence["identified_helper"], "no_new_helpers": True,
            "scope": "failed unpublished launch; no agent admission"}
        return {"kernel_timer": {**timer, "helper_gone": True}, "complete": True}

    def _teardown(self, handle: Bootstrap, *, timeout_s: float, emergency: bool) -> dict:
        ownership = self._timer_owners.get(handle.spec.vm_id)
        if ownership is None or ownership.handle is not handle:
            # Only the launching thread may touch a private provisional handle.
            # After a failed close/readback, an exact retained handle with no
            # placement pin may be recovered by the operator through this API.
            failure = self._timer_failures.get(handle.spec.vm_id)
            recovering = (failure is not None and failure[0] is handle
                          and handle.spec.vm_id not in self._timer_pending)
            if ownership is not None or (not recovering
                    and self._timer_pending.get(handle.spec.vm_id) != threading.get_ident()):
                raise SandboxError("unknown or unpublished timer teardown handle")
        # No creation/guest lock, and no duplicate remains to delay VM death.
        result = super()._teardown(handle, timeout_s=timeout_s, emergency=emergency)
        self._timer_teardowns[handle.spec.vm_id] = (handle, copy.deepcopy(result))
        self._timer_owners.pop(handle.spec.vm_id, None)
        self._timer_baselines.pop(handle.spec.vm_id, None)
        self._timer_discovered.pop(handle.spec.vm_id, None)
        return result
