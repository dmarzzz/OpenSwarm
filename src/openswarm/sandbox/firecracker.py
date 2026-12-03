"""Jailed Firecracker bootstrap with observed host checks, never trust assertions.

Booting a pinned init alone does not release agents. The separate runtime control
requires observed final-profile confinement, executable compatibility and network
canaries before admitting a bounded workload. There is no host-process fallback.
"""

from __future__ import annotations

import hashlib
import http.client
import copy
import json
import math
import os
import platform
import re
import secrets
import shutil
import signal
import socket
import stat
import subprocess
import time
from dataclasses import asdict, dataclass, field
from pathlib import Path
from typing import Any


class SandboxError(RuntimeError):
    """A sandbox invariant failed; the caller must not fall back to host execution."""


@dataclass(frozen=True)
class Check:
    name: str
    ok: bool
    detail: str


@dataclass(frozen=True)
class HostReport:
    platform: str
    architecture: str
    checks: tuple[Check, ...]

    @property
    def ready(self) -> bool:
        return all(check.ok for check in self.checks)

    def as_dict(self) -> dict[str, Any]:
        from .host_assessment import assess_production_host
        return {**asdict(self), "ready": self.ready, "scope": "host-bootstrap-only",
                "production_host": assess_production_host()}


def _absolute(path: Path) -> Path:
    path = Path(path)
    if not path.is_absolute() or ".." in path.parts or "\x00" in str(path):
        raise SandboxError("paths must be absolute, without traversal or NUL")
    return path


def _trusted_path(path: Path, *, directory: bool = False) -> None:
    """Reject symlinks and unprivileged mutation of every path component."""
    path = _absolute(path)
    for component in [*reversed(path.parents), path]:
        info = component.lstat()
        if stat.S_ISLNK(info.st_mode):
            raise SandboxError(f"symlink forbidden in trusted path: {component}")
        if info.st_uid != 0 or info.st_mode & 0o022:
            raise SandboxError(f"trusted path must be root-owned and not writable by group/others: {component}")
        if component != path or directory:
            if not stat.S_ISDIR(info.st_mode):
                raise SandboxError(f"expected trusted directory: {component}")


def _read(path: str) -> str:
    return Path(path).read_text().strip()


def doctor(*, firecracker_path: Path | None = None, jailer_path: Path | None = None) -> HostReport:
    """Read this host. A JSON file or a caller-supplied bool is never attestation."""
    system, architecture = platform.system(), platform.machine()
    checks = [Check("linux", system == "Linux", system),
              Check("architecture", architecture in {"x86_64", "aarch64"}, architecture)]
    if system != "Linux":
        checks.append(Check("kvm", False, "Firecracker requires Linux /dev/kvm; use a Linux worker"))
        return HostReport(system, architecture, tuple(checks))
    try:
        import fcntl
        fd = os.open("/dev/kvm", os.O_RDWR | os.O_CLOEXEC | os.O_NOFOLLOW)
        try:
            api = fcntl.ioctl(fd, 0xAE00, 0)  # KVM_GET_API_VERSION, no VM is created.
        finally:
            os.close(fd)
        checks.append(Check("kvm", api == 12, f"KVM API {api}"))
    except (OSError, ValueError) as error:
        checks.append(Check("kvm", False, str(error)))
    checks.append(Check("jailer-privilege", os.geteuid() == 0, f"effective uid {os.geteuid()}"))
    try:
        controllers = set(_read("/sys/fs/cgroup/cgroup.controllers").split())
        needed = {"cpu", "memory", "pids"}
        checks.append(Check("cgroup-v2", needed <= controllers, "controllers=" + ",".join(sorted(controllers))))
    except OSError as error:
        checks.append(Check("cgroup-v2", False, str(error)))
    for binary, configured in (("firecracker", firecracker_path), ("jailer", jailer_path)):
        path = str(configured) if configured is not None else shutil.which(binary)
        try:
            if path is None:
                raise SandboxError(f"{binary} not found on PATH")
            _trusted_path(Path(path))
            checks.append(Check(binary, True, path))
        except (OSError, SandboxError) as error:
            checks.append(Check(binary, False, str(error)))
    # No host changes. These are upstream production host recommendations.
    for name, path, allowed in (
        ("smt-disabled", "/sys/devices/system/cpu/smt/active", {"0"}),
        ("ksm-disabled", "/sys/kernel/mm/ksm/run", {"0"}),
    ):
        try:
            value = _read(path)
            checks.append(Check(name, value in allowed, value))
        except FileNotFoundError:
            # Neither sysfs facility exists on every architecture/kernel.
            checks.append(Check(name, True, "facility absent in running kernel"))
        except OSError as error:
            checks.append(Check(name, False, str(error)))
    try:
        swaps = _read("/proc/swaps").splitlines()
        checks.append(Check("swap-disabled", len(swaps) == 1, f"{max(0, len(swaps) - 1)} swap devices"))
    except OSError as error:
        checks.append(Check("swap-disabled", False, str(error)))
    return HostReport(system, architecture, tuple(checks))


@dataclass(frozen=True)
class Artifact:
    path: Path
    sha256: str

    def __post_init__(self) -> None:
        object.__setattr__(self, "path", _absolute(Path(self.path)))
        if not re.fullmatch(r"[0-9a-f]{64}", self.sha256):
            raise SandboxError("artifact requires a lowercase SHA-256 digest")

    def verify(self) -> None:
        _trusted_path(self.path)
        fd = os.open(self.path, os.O_RDONLY | os.O_CLOEXEC | os.O_NOFOLLOW | os.O_NONBLOCK)
        try:
            info = os.fstat(fd)
            if not stat.S_ISREG(info.st_mode) or not 0 < info.st_size <= 32 * 1024**3:
                raise SandboxError(f"artifact must be a nonempty regular file <=32 GiB: {self.path}")
            if info.st_uid != 0 or info.st_mode & 0o022:
                raise SandboxError("artifact ownership changed during validation")
            digest = hashlib.sha256()
            while data := os.read(fd, 1024 * 1024):
                digest.update(data)
            if digest.hexdigest() != self.sha256:
                raise SandboxError(f"artifact digest mismatch: {self.path}")
        finally:
            os.close(fd)


@dataclass(frozen=True)
class SandboxSpec:
    vm_id: str
    kernel: Artifact
    rootfs: Artifact
    uid: int
    gid: int
    guest_cid: int
    vcpus: int = 1
    memory_mib: int = 256
    host_memory_mib: int = 384
    pids_max: int = 64
    snapshot_capable: bool = False
    io_bytes_per_second: int = 64 * 1024**2
    io_ops_per_second: int = 4096
    network_bytes_per_second: int = 1024**2
    network_ops_per_second: int = 1000

    def __post_init__(self) -> None:
        if not isinstance(self.vm_id, str) or not re.fullmatch(r"[a-z][a-z0-9-]{0,47}", self.vm_id):
            raise SandboxError("vm_id must be 1-48 lowercase letters/digits/hyphens, starting with a letter")
        for name, minimum, maximum in (
            ("uid", 100000, 2**31 - 1), ("gid", 100000, 2**31 - 1),
            ("guest_cid", 3, 2**32 - 2), ("vcpus", 1, 32),
            ("memory_mib", 128, 65536), ("host_memory_mib", 192, 98304),
            ("pids_max", 16, 4096),
            ("io_bytes_per_second", 65536, 1024**3), ("io_ops_per_second", 100, 100000),
            ("network_bytes_per_second", 65536, 1024**3), ("network_ops_per_second", 100, 100000),
        ):
            value = getattr(self, name)
            if type(value) is not int or not minimum <= value <= maximum:
                raise SandboxError(f"{name} must be an integer between {minimum} and {maximum}")
        if type(self.snapshot_capable) is not bool or (self.snapshot_capable and self.memory_mib > 1024):
            raise SandboxError("snapshot templates require at most 1024 MiB and an explicit boolean")
        if self.host_memory_mib < self.memory_mib + 64:
            raise SandboxError("host memory cap needs at least 64 MiB above guest allocation")


@dataclass(frozen=True)
class LaunchPlan:
    command: tuple[str, ...]
    jail: Path
    api_socket: Path
    cgroup: Path
    api_requests: tuple[tuple[str, dict[str, Any]], ...]


class _UnixHTTP(http.client.HTTPConnection):
    def __init__(self, path: Path, timeout: float = 5.0):
        super().__init__("localhost", timeout=timeout)
        self.path = path

    def connect(self) -> None:
        self.sock = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
        self.sock.settimeout(self.timeout)
        self.sock.connect(str(self.path))


def _api(path: Path, endpoint: str, payload: dict[str, Any], *, method: str = "PUT") -> None:
    connection = _UnixHTTP(path)
    try:
        if method not in {"PUT", "PATCH"}:
            raise SandboxError("unsupported Firecracker mutation")
        connection.request(method, endpoint, json.dumps(payload), {"Content-Type": "application/json"})
        response = connection.getresponse()
        body = response.read(65537)
        if len(body) > 65536 or response.status != 204:
            raise SandboxError(f"Firecracker {endpoint}: HTTP {response.status}, {body[:1024]!r}")
    finally:
        connection.close()


@dataclass
class Bootstrap:
    """Host-owned handle; never deserialize this from an untrusted guest."""
    spec: SandboxSpec
    plan: LaunchPlan
    pid: int
    start_time: str
    state: str = "bootstrapped-agent-admission-closed"
    pidfd: int | None = field(default=None, repr=False)
    launcher: subprocess.Popen[bytes] | None = field(default=None, repr=False)
    runtime: Any = field(default=None, repr=False)
    network_owner: Any = field(default=None, repr=False)
    network_lease: Any = field(default=None, repr=False)
    host_egress: Any = field(default=None, repr=False)
    guest_protocol: bool = False
    paused_template_receipt: dict[str, Any] | None = field(default=None, repr=False)
    confinement_proof: dict[str, Any] | None = field(default=None, repr=False)
    timings: dict[str, float] = field(default_factory=dict)
    device_limits: dict[str, Any] | None = field(default=None, repr=False)


def _process_start_time(pid: int) -> str:
    # comm can contain spaces and parentheses; fields begin after the LAST ')'.
    return _read(f"/proc/{pid}/stat").rsplit(")", 1)[1].split()[19]


class FirecrackerProvider:
    """Linux-only, pinned artifacts, jailer required, no NIC during bootstrap.

    plan() is pure and cannot establish confinement. bootstrap() performs real
    privileged operations. It does not start an agent or assert guest readiness.
    """

    def __init__(self, firecracker: Artifact, jailer: Artifact,
                 jail_base: Path = Path("/srv/openswarm")):
        self.firecracker, self.jailer = firecracker, jailer
        self.jail_base = _absolute(Path(jail_base))
        if not re.fullmatch(r"[a-zA-Z0-9_.-]+", firecracker.path.name):
            raise SandboxError("unsafe Firecracker executable basename")
        self._active: dict[str, Bootstrap] = {}
        self._snapshots: dict[str, Any] = {}
        self._teardowns: dict[str, tuple[Bootstrap, dict[str, Any]]] = {}

    def _stage_readonly(self, artifact: Artifact, destination: Path) -> None:
        """Root-owned digest cache; guest/VMM never owns a shared input inode."""
        cache = self.jail_base / "cache"
        cache.mkdir(mode=0o700, exist_ok=True)
        _trusted_path(cache, directory=True)
        if stat.S_IMODE(cache.stat().st_mode) != 0o700:
            raise SandboxError("artifact cache directory must have mode0700")
        cached = cache / artifact.sha256
        if not cached.exists():
            temporary = cache / ("incoming-" + secrets.token_hex(16))
            source_fd = os.open(artifact.path, os.O_RDONLY | os.O_NOFOLLOW)
            target_fd = None
            try:
                target_fd = os.open(temporary, os.O_WRONLY | os.O_CREAT | os.O_EXCL | os.O_NOFOLLOW, 0o400)
                digest = hashlib.sha256()
                while data := os.read(source_fd, 1024 * 1024):
                    digest.update(data)
                    pending = memoryview(data)
                    while pending:
                        written = os.write(target_fd, pending)
                        if written <= 0:
                            raise SandboxError("artifact cache short write")
                        pending = pending[written:]
                if digest.hexdigest() != artifact.sha256:
                    raise SandboxError("artifact changed while staging immutable cache")
                os.fchmod(target_fd, 0o444)
                os.fsync(target_fd)
                try:
                    # link provides atomic creation without overwriting an entry
                    # published by another trusted provider process.
                    os.link(temporary, cached, follow_symlinks=False)
                except FileExistsError:
                    pass
            finally:
                os.close(source_fd)
                if target_fd is not None:
                    os.close(target_fd)
                temporary.unlink(missing_ok=True)
            directory_fd = os.open(cache, os.O_RDONLY | os.O_DIRECTORY | os.O_NOFOLLOW)
            try:
                os.fsync(directory_fd)
            finally:
                os.close(directory_fd)
        Artifact(cached, artifact.sha256).verify()
        cached_stat = cached.lstat()
        if cached_stat.st_uid != 0 or stat.S_IMODE(cached_stat.st_mode) != 0o444:
            raise SandboxError("cached artifact must be owned by root with mode0444")
        os.link(cached, destination, follow_symlinks=False)
        staged_stat = destination.lstat()
        if (staged_stat.st_dev, staged_stat.st_ino) != (cached_stat.st_dev, cached_stat.st_ino):
            raise SandboxError("staged artifact inode differs from verified cache")

    def plan(self, spec: SandboxSpec) -> LaunchPlan:
        jail = self.jail_base / self.firecracker.path.name / spec.vm_id / "root"
        api_socket = jail / "api.sock"
        if len(os.fsencode(api_socket)) > 103:
            raise SandboxError("jail path too long for a Unix socket")
        limits = {
            "cpu.max": f"{spec.vcpus * 100000} 100000",
            "memory.max": str(spec.host_memory_mib * 1024**2),
            "memory.swap.max": "0", "memory.oom.group": "1",
            "pids.max": str(spec.pids_max),
        }
        command = [str(self.jailer.path), "--id", spec.vm_id,
                   "--exec-file", str(self.firecracker.path),
                   "--uid", str(spec.uid), "--gid", str(spec.gid),
                   "--chroot-base-dir", str(self.jail_base),
                   "--cgroup-version", "2", "--parent-cgroup", "openswarm",
                   "--new-pid-ns", "--resource-limit", "no-file=256",
                   "--resource-limit", f"fsize={spec.memory_mib * 1024**2 if spec.snapshot_capable else 16777216}"]
        for key, value in limits.items():
            command.extend(("--cgroup", f"{key}={value}"))
        command.extend(("--", "--api-sock", "/api.sock"))
        from .device_limits import rate_limiter
        requests: tuple[tuple[str, dict[str, Any]], ...] = (
            ("/machine-config", {"vcpu_count": spec.vcpus, "mem_size_mib": spec.memory_mib, "smt": False}),
            ("/boot-source", {"kernel_image_path": "/kernel", "boot_args":
                "reboot=k panic=1 pci=off 8250.nr_uarts=0 root=/dev/vda ro "
                "rootfstype=ext4 init=/sbin/swarm-init cgroup_no_v1=all random.trust_cpu=on"}),
            ("/drives/rootfs", {"drive_id": "rootfs", "path_on_host": "/rootfs.ext4",
                                "is_root_device": True, "is_read_only": True,
                                "rate_limiter": rate_limiter(spec.io_bytes_per_second, spec.io_ops_per_second)}),
            ("/vsock", {"guest_cid": spec.guest_cid, "uds_path": "/control.vsock"}),
        )
        return LaunchPlan(tuple(command), jail, api_socket,
                          Path("/sys/fs/cgroup/openswarm") / spec.vm_id, requests)

    def bootstrap(self, spec: SandboxSpec, timeout_s: float = 10.0, *,
                  network_owner=None, network_lease=None, host_egress=None, _restore=None) -> Bootstrap:
        """Boot only the pinned trusted init; arbitrary agent admission is blocked."""
        started = time.monotonic()
        timings = {}
        if _restore is not None:
            if self._snapshots.get(_restore.snapshot_id) is not _restore:
                raise SandboxError("unknown snapshot handle")
            _restore.validate_restore(spec, network_lease)
        if not 0 < timeout_s <= 60:
            raise SandboxError("bootstrap timeout must be between 0 and 60 seconds")
        if network_owner is not None or network_lease is not None:
            from .network import HostNetwork
            if type(network_owner) is not HostNetwork or network_lease is None:
                raise SandboxError("NIC requires an owned verified network lease")
            network_owner.verify(network_lease)
            if network_lease.vm_id != spec.vm_id or network_lease.uid != spec.uid:
                raise SandboxError("network lease does not match VM identity")
        report = doctor(firecracker_path=self.firecracker.path, jailer_path=self.jailer.path)
        if not report.ready:
            raise SandboxError("host preflight failed: " + "; ".join(c.name + ": " + c.detail for c in report.checks if not c.ok))
        for artifact in (self.firecracker, self.jailer, spec.kernel, spec.rootfs):
            artifact.verify()
        timings["preflight_and_hash_seconds"] = time.monotonic() - started
        stage_started = time.monotonic()
        plan = self.plan(spec)
        if spec.vm_id in self._active or plan.jail.parent.exists() or plan.cgroup.exists():
            raise SandboxError("sandbox ID already exists; explicit operator recovery required")
        for handle in self._active.values():
            if handle.spec.uid == spec.uid or (_restore is None and handle.spec.guest_cid == spec.guest_cid):
                raise SandboxError("active sandbox UID and vsock CID must be unique")
        # Find the existing root-owned ancestor before creating managed directories.
        ancestor = self.jail_base
        while not ancestor.exists():
            ancestor = ancestor.parent
        _trusted_path(ancestor, directory=True)
        self.jail_base.mkdir(mode=0o700, parents=True, exist_ok=True)
        _trusted_path(self.jail_base, directory=True)
        plan.jail.mkdir(mode=0o700, parents=True)
        for artifact, name in ((spec.kernel, "kernel"), (spec.rootfs, "rootfs.ext4")):
            self._stage_readonly(artifact, plan.jail / name)
        if _restore is not None:
            for artifact, name in ((_restore.state, "snapshot.state"), (_restore.memory, "snapshot.memory")):
                artifact.verify()
                destination = plan.jail / name
                shutil.copyfile(artifact.path, destination, follow_symlinks=False)
                destination.chmod(0o444)  # root owned, immutable to the VMM UID
                Artifact(destination, artifact.sha256).verify()
        timings["input_stage_seconds"] = time.monotonic() - stage_started
        child: subprocess.Popen[bytes] | None = None
        handle: Bootstrap | None = None
        try:
            launch_started = time.monotonic()
            child = subprocess.Popen(plan.command, stdin=subprocess.DEVNULL, stdout=subprocess.DEVNULL,
                                     stderr=subprocess.DEVNULL, env={}, cwd="/", start_new_session=True)
            deadline = time.monotonic() + timeout_s
            pidfile = plan.jail / f"{self.firecracker.path.name}.pid"
            while not (pidfile.exists() and plan.api_socket.exists()):
                if time.monotonic() >= deadline or child.poll() not in (None, 0):
                    raise SandboxError("jailer did not provide a PID and API socket before deadline")
                time.sleep(0.02)
            pid = int(pidfile.read_text().strip())
            handle = Bootstrap(spec, plan, pid, _process_start_time(pid))
            self._active[spec.vm_id] = handle
            handle.launcher = child
            handle.network_owner, handle.network_lease, handle.host_egress = network_owner, network_lease, host_egress
            # A pidfd lets failure cleanup kill this exact process even if a
            # failed jailer did not place it in its assigned cgroup.
            pidfd = os.pidfd_open(pid)
            try:
                if _process_start_time(pid) != handle.start_time:
                    raise SandboxError("VMM identity changed before pidfd acquisition")
            except BaseException:
                os.close(pidfd)
                raise
            handle.pidfd = pidfd
            # Firecracker's preboot API prepares the VM before applying the VMM
            # thread filter. Only a trusted, pinned init can boot in this stage.
            self._verify_host_process(handle, require_seccomp=False)
            timings["jailer_launch_and_verify_seconds"] = time.monotonic() - launch_started
            api_started = time.monotonic()
            if _restore is None:
                for endpoint, payload in plan.api_requests:
                    _api(plan.api_socket, endpoint, payload)
                if network_owner is not None:
                    from .device_limits import rate_limiter
                    network_owner.verify(network_lease)
                    _api(plan.api_socket, "/network-interfaces/eth0", {
                        "iface_id": "eth0", "guest_mac": network_lease.guest_mac,
                        "host_dev_name": network_lease.tap_name,
                        "rx_rate_limiter": rate_limiter(spec.network_bytes_per_second, spec.network_ops_per_second),
                        "tx_rate_limiter": rate_limiter(spec.network_bytes_per_second, spec.network_ops_per_second)})
                _api(plan.api_socket, "/actions", {"action_type": "InstanceStart"})
            else:
                network_owner.verify(network_lease)
                _api(plan.api_socket, "/snapshot/load", {
                    "snapshot_path": "/snapshot.state",
                    "mem_backend": {"backend_type": "File", "backend_path": "/snapshot.memory"},
                    "network_overrides": [{"iface_id": "eth0", "host_dev_name": network_lease.tap_name}],
                    "vsock_override": {"uds_path": "/control.vsock"},
                    "resume_vm": True})
            timings["restore_api_seconds" if _restore is not None else "configure_and_start_api_seconds"] = time.monotonic() - api_started
            verify_started = time.monotonic()
            while True:
                try:
                    self._verify_host_process(handle)
                    break
                except SandboxError:
                    if time.monotonic() >= deadline:
                        raise
                    time.sleep(0.01)
            timings["post_start_host_verify_seconds"] = time.monotonic() - verify_started
            timings["bootstrap_total_seconds"] = time.monotonic() - started
            handle.timings = timings
            return handle
        except BaseException as original:
            cleanup_errors = []
            if handle is not None:
                try:
                    original.sandbox_cleanup = self.stop(handle)
                except BaseException as error:
                    cleanup_errors.append(str(error))
            else:
                # cgroup.kill targets only the fresh ID reserved above, not an inferred PID.
                try:
                    if (plan.cgroup / "cgroup.kill").exists():
                        (plan.cgroup / "cgroup.kill").write_text("1")
                except OSError as error:
                    cleanup_errors.append(str(error))
                # Retain the jail for explicit recovery; never erase uncertain evidence.
            # Always reap the known launcher, even if cgroup validation failed.
            try:
                if child is not None:
                    if child.poll() is None:
                        child.kill()
                    child.wait(timeout=5)
            except (OSError, subprocess.TimeoutExpired) as error:
                cleanup_errors.append(str(error))
            if cleanup_errors:
                original.add_note("Cleanup not fully proven; operator recovery required: " + "; ".join(cleanup_errors))
            raise

    def _verify_host_process(self, handle: Bootstrap, *, require_seccomp: bool = True) -> None:
        spec, plan, pid = handle.spec, handle.plan, handle.pid
        if _process_start_time(pid) != handle.start_time:
            raise SandboxError("VMM process identity changed")
        fields = dict(line.split(":", 1) for line in _read(f"/proc/{pid}/status").splitlines() if ":" in line)
        if fields.get("Uid", "").split() != [str(spec.uid)] * 4:
            raise SandboxError("VMM uid does not match assigned unprivileged uid")
        if fields.get("Gid", "").split() != [str(spec.gid)] * 4:
            raise SandboxError("VMM gid does not match assigned unprivileged gid")
        if int(fields.get("CapEff", "1"), 16) != 0:
            raise SandboxError("VMM capability read-back failed")
        if require_seccomp:
            for thread in Path(f"/proc/{pid}/task").iterdir():
                status = dict(line.split(":", 1) for line in (thread / "status").read_text().splitlines() if ":" in line)
                if status.get("Seccomp", "").strip() != "2":
                    raise SandboxError("VMM thread seccomp read-back failed")
        # pivot_root's procfs link text is relative to another mount namespace;
        # filesystem identity is the host-observable binding to the assigned jail.
        if not os.path.samefile(f"/proc/{pid}/root", plan.jail):
            raise SandboxError("VMM chroot read-back failed")
        for namespace in ("pid", "mnt"):
            if os.readlink(f"/proc/{pid}/ns/{namespace}") == os.readlink(f"/proc/self/ns/{namespace}"):
                raise SandboxError(f"VMM {namespace} namespace was not isolated")
        expected = {"memory.max": str(spec.host_memory_mib * 1024**2), "memory.swap.max": "0",
                    "memory.oom.group": "1", "pids.max": str(spec.pids_max),
                    "cpu.max": f"{spec.vcpus * 100000} 100000"}
        for name, value in expected.items():
            if (plan.cgroup / name).read_text().strip() != value:
                raise SandboxError(f"VMM cgroup {name} read-back failed")
        if str(pid) not in (plan.cgroup / "cgroup.procs").read_text().split():
            raise SandboxError("VMM does not belong to assigned cgroup")
        if require_seccomp:
            from .device_limits import verify_device_limits
            handle.device_limits = verify_device_limits(self, handle)

    def runtime_control(self, handle: Bootstrap):
        if self._active.get(handle.spec.vm_id) is not handle:
            raise SandboxError("unknown runtime handle")
        if handle.runtime is None:
            from .runtime import GuestRuntime
            handle.runtime = GuestRuntime(self, handle)
        return handle.runtime

    def start_agent(self, handle: Bootstrap, **_: Any) -> None:
        raise SandboxError("agent admission closed: use GuestRuntime with complete observed admission gates and owned host policies")

    def _guest_request(self, handle: Bootstrap, operation: str, timeout_s: float) -> dict[str, Any]:
        """Bounded request to pinned PID 1; never a guest-agent output stream."""
        if self._active.get(handle.spec.vm_id) is not handle:
            raise SandboxError("unknown sandbox handle")
        if operation not in {"PROBE", "STOP"} or not 0 < timeout_s <= 60:
            raise SandboxError("invalid trusted guest operation or deadline")
        self._verify_host_process(handle, require_seccomp=operation != "STOP")
        nonce = secrets.token_hex(32)
        deadline = time.monotonic() + timeout_s
        while True:
            channel = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
            stream = None
            command_sent = False
            try:
                channel.settimeout(max(0.01, deadline - time.monotonic()))
                channel.connect(str(handle.plan.jail / "control.vsock"))
                channel.sendall(b"CONNECT 1023\n")
                stream = channel.makefile("rb")
                if not re.fullmatch(rb"OK [0-9]+\n", stream.readline(128)):
                    raise SandboxError("trusted guest control not listening")
                command_sent = True
                channel.sendall(f"V1 {operation} {nonce} {handle.spec.vm_id}\n".encode("ascii"))
                data = stream.readline(16385)
                if len(data) > 16384 or not data.endswith(b"\n"):
                    raise SandboxError("unbounded or incomplete trusted guest frame")
                reply = json.loads(data)
                if not isinstance(reply, dict) or reply.get("protocol") != "openswarm.control.v1" or \
                   reply.get("nonce") != nonce or reply.get("vm_id") != handle.spec.vm_id or \
                   any(type(reply.get(key)) is not int or reply[key] != value
                       for key, value in (("root_pid", 1), ("root_uid", 0))):
                    raise SandboxError("trusted guest response identity mismatch")
                return reply
            except (OSError, ValueError, SandboxError) as error:
                # A dispatched command is never retried: its outcome is unknown.
                if command_sent or time.monotonic() >= deadline:
                    raise SandboxError(f"trusted guest {operation} failed: {error}") from error
                time.sleep(min(0.05, max(0, deadline - time.monotonic())))
            finally:
                if stream is not None:
                    stream.close()
                channel.close()

    def probe_confinement(self, handle: Bootstrap, timeout_s: float = 10.0) -> dict[str, Any]:
        """Run only the pinned C canaries as UID 1000; arbitrary admission stays closed."""
        if self._active.get(handle.spec.vm_id) is not handle or handle.guest_protocol:
            raise SandboxError("unknown handle or guest probe already attempted")
        handle.guest_protocol = True  # Even a lost reply requires cohort cleanup.
        reply = self._guest_request(handle, "PROBE", timeout_s)
        integers = {"agent_uid": 1000, "canary_bits": 2047, "required_bits": 2047,
                    "memory_max": 67108864, "pids_max": 16}
        if reply.get("kind") != "confined-probe" or reply.get("ok") is not True or \
           reply.get("proc_status_verified") is not True or reply.get("profile") != "probe-allowlist-v1" or \
           any(type(reply.get(key)) is not int or reply[key] != value for key, value in integers.items()) or \
           type(reply.get("agent_pid")) is not int or reply["agent_pid"] < 2 or \
           type(reply.get("forked")) is not int or not 1 <= reply["forked"] <= 15:
            raise SandboxError(f"guest confinement probe failed: {reply}")
        handle.confinement_proof = reply
        handle.state = "confined-trusted-probe-agent-admission-closed"
        return {**reply, "scope": "trusted-canaries-only", "agent_admission": "closed"}

    def observe_bootstrap(self, handle: Bootstrap, timeout_s: float = 5.0) -> dict[str, Any]:
        """Challenge the pinned bootstrap init. This is never agent admission."""
        if self._active.get(handle.spec.vm_id) is not handle:
            raise SandboxError("unknown sandbox handle")
        if not 0 < timeout_s <= 60:
            raise SandboxError("control timeout must be between 0 and 60 seconds")
        self._verify_host_process(handle)
        nonce = secrets.token_hex(32)
        deadline = time.monotonic() + timeout_s
        while True:
            try:
                with socket.socket(socket.AF_UNIX, socket.SOCK_STREAM) as channel:
                    channel.settimeout(max(0.01, deadline - time.monotonic()))
                    channel.connect(str(handle.plan.jail / "control.vsock"))
                    channel.sendall(b"CONNECT 1023\n")
                    stream = channel.makefile("rb")
                    try:
                        connected = stream.readline(128)
                        if not re.fullmatch(rb"OK [0-9]+\n", connected):
                            raise SandboxError("vsock control port refused bootstrap connection")
                        channel.sendall(nonce.encode("ascii") + b"\n")
                        data = stream.readline(4097)
                    finally:
                        stream.close()
                if len(data) > 4096 or not data.endswith(b"\n"):
                    raise SandboxError("unbounded or incomplete root-init control frame")
                reply = json.loads(data)
                if not isinstance(reply, dict) or reply.get("nonce") != nonce or \
                   reply.get("kind") != "bootstrap-only" or \
                   any(type(reply.get(key)) is not int or reply[key] != value
                       for key, value in (("pid", 1), ("uid", 0), ("agents_started", 0))):
                    raise SandboxError("unexpected trusted bootstrap identity response")
                return {**reply, "vm_id": handle.spec.vm_id, "agent_admission": "closed"}
            except (OSError, ValueError, SandboxError) as error:
                if time.monotonic() >= deadline:
                    raise SandboxError(f"bootstrap control did not become ready: {error}") from error
                time.sleep(min(0.05, max(0, deadline - time.monotonic())))

    def stop(self, handle: Bootstrap, timeout_s: float = 5.0) -> dict[str, Any]:
        """Ask PID1 for bounded graceful proof, then independently kill the VMM."""
        return self._teardown(handle, timeout_s=timeout_s, emergency=False)

    def emergency_stop(self, handle: Bootstrap, timeout_s: float = 5.0) -> dict[str, Any]:
        """Kill the owned host cohort without guest RPC, locks or old receipts.

        This proves host death only. A missing current guest-cohort receipt is
        explicitly unknown even when an earlier preflight proved an empty one.
        """
        return self._teardown(handle, timeout_s=timeout_s, emergency=True)

    def teardown_proof(self, handle: Bootstrap) -> dict[str, Any] | None:
        """Return this provider's successful proof for an exact retained handle."""
        previous = self._teardowns.get(handle.spec.vm_id)
        if previous is not None and previous[0] is handle:
            return copy.deepcopy(previous[1])
        if self._active.get(handle.spec.vm_id) is handle:
            return None
        raise SandboxError("unknown teardown handle")

    def _verify_final_teardown(self, handle: Bootstrap) -> dict[str, Any]:
        """Verify provider-owned auxiliaries before releasing/caching success.

        Called only after exact VMM death and empty cgroup readback. An error
        must leave the handle, pidfd and owned network available for recovery.
        Implementations must not wait for creation or guest-control locks.
        """
        return {}

    def _teardown(self, handle: Bootstrap, *, timeout_s: float, emergency: bool) -> dict[str, Any]:
        if self._active.get(handle.spec.vm_id) is not handle:
            raise SandboxError("unknown or already stopped sandbox handle")
        if type(timeout_s) not in {int, float} or not math.isfinite(timeout_s) or not 0 < timeout_s <= 60:
            raise SandboxError("teardown timeout must be between 0 and 60 seconds")
        deadline = time.monotonic() + timeout_s
        guest_timeout = min(1.0, timeout_s / 2)
        errors = []
        guest_receipt = None if emergency else handle.paused_template_receipt
        if not emergency and handle.runtime is not None and guest_receipt is None:
            try:
                guest_receipt = handle.runtime.stop(timeout_s=guest_timeout)
            except Exception as error:
                errors.append(f"guest control failed: {type(error).__name__}: {error}")
        elif not emergency and handle.guest_protocol and guest_receipt is None:
            try:
                guest_receipt = self._guest_request(handle, "STOP", guest_timeout)
                if guest_receipt.get("kind") != "cohort-stopped" or guest_receipt.get("ok") is not True or \
                   guest_receipt.get("cgroup_empty") is not True or \
                   type(guest_receipt.get("reaped")) is not int or guest_receipt["reaped"] < 0:
                    raise SandboxError("trusted PID 1 did not prove empty guest cohort")
            except Exception as error:
                errors.append(f"guest control failed: {type(error).__name__}: {error}")
        # These cleanup steps are independent: a missing/misconfigured cgroup
        # must not skip killing the exact VMM or reaping its known launcher.
        try:
            (handle.plan.cgroup / "cgroup.kill").write_text("1")
        except OSError as error:
            errors.append(f"cgroup kill failed: {error}")
        try:
            if handle.pidfd is not None:
                signal.pidfd_send_signal(handle.pidfd, signal.SIGKILL)
        except ProcessLookupError:
            pass
        except OSError as error:
            errors.append(f"VMM pidfd kill failed: {error}")
        try:
            if handle.launcher is not None:
                if handle.launcher.poll() is None:
                    handle.launcher.kill()
                handle.launcher.wait(timeout=max(0.01, deadline - time.monotonic()))
        except (OSError, subprocess.TimeoutExpired) as error:
            errors.append(f"launcher reap failed: {error}")
        host_proven = False
        network_receipt = None
        while True:
            try:
                members = (handle.plan.cgroup / "cgroup.procs").read_text().split()
                events = dict(line.split() for line in (handle.plan.cgroup / "cgroup.events").read_text().splitlines())
            except OSError as error:
                errors.append(f"cgroup read-back failed: {error}")
                break
            try:
                gone = _process_start_time(handle.pid) != handle.start_time
            except FileNotFoundError:
                gone = True
            if not members and events.get("populated") == "0" and gone:
                host_proven = True
                break
            if time.monotonic() >= deadline:
                errors.append("VMM cgroup or process still present after deadline")
                break
            time.sleep(0.02)
        # A strict provider may own kernel work outside the ordinary VMM task
        # list. Never publish the weaker proof or release networking first.
        final_receipt = self._verify_final_teardown(handle) if host_proven else {}
        if host_proven and handle.network_owner is not None:
            try:
                network_receipt = handle.network_owner.release(handle.network_lease)
                handle.network_owner = None
                handle.network_lease = None
            except SandboxError as error:
                errors.append("network release failed: " + str(error))
        if errors:
            raise SandboxError("teardown not proven: " + "; ".join(errors))
        if handle.pidfd is not None:
            os.close(handle.pidfd)
            handle.pidfd = None
        handle.state = "stopped-host-processes-proven"
        del self._active[handle.spec.vm_id]
        # Guest data is not read. Root-only jail and cgroup stay for explicit operator cleanup.
        receipt = {"vm_id": handle.spec.vm_id, "cgroup_empty": True,
                "vmm_gone": True, "guest_cohort_proof": guest_receipt is not None,
                "guest_receipt": guest_receipt, "network_release": network_receipt,
                "mode": "emergency-host-only" if emergency else "graceful-then-host",
                "jail_retained": str(handle.plan.jail)}
        receipt.update(final_receipt)
        self._teardowns[handle.spec.vm_id] = (handle, copy.deepcopy(receipt))
        return receipt
