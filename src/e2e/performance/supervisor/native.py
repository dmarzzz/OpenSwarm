"""Bounded native preparation/retention adapter; paid dispatch remains closed.

Reuses oswhost's registered product workflow through remote_factory. The only
owned product invocation is the controller receipt wrapper, whose detached
launcher is unsuitable for a benchmark TTL. A13 host reuse and native budget
readback are not implemented here. No command provisions or destroys a host.
"""

from __future__ import annotations

# The isolated CLI explicitly imports repository-owned host and harness modules.
# ruff: noqa: E402

from dataclasses import asdict, dataclass, fields
import contextlib
import fcntl
import hashlib
import json
import math
import os
from pathlib import Path
import re
import shlex
import sys
import threading
import time

SRC = Path(__file__).resolve().parents[3]
sys.path.insert(0, str(SRC / "host"))
sys.path.insert(0, str(SRC / "e2e"))
from oswhost.core import Run, Refusal as HostRefusal
from oswhost import workflow
from performance.supervisor import Refused, Trial
from performance.supervisor.local import LocalLimits, run_local, _write_private
from performance.supervisor.native_transport import (
    BoundedSSH,
    Limits,
    TarLimits,
    preflight_gzip_tar,
)
from performance.supervisor import native_worker as worker

ROOT = "/root/.openswarm-performance"
CLAIM = ROOT + "/claim"
WORKER = Path(worker.__file__).resolve()
OPERATIONS = ("setup", "prepare", "register", "egress", "controller", "cancel", "export", "close")
RETENTION = ("cancel", "export", "close")


def sha(path):
    digest = hashlib.sha256()
    with path.open("rb") as source:
        for data in iter(lambda: source.read(65536), b""):
            digest.update(data)
    return digest.hexdigest()


def source_digest():
    """Pin local orchestration/verification sources used by the existing workflow."""
    paths = sorted((SRC / "host/oswhost").glob("*.py")) + sorted((SRC / "host/worker").glob("*.py"))
    paths += sorted((SRC / "native").rglob("*"))
    paths += sorted((SRC / "native-lifecycle-diagnostics").glob("*.py"))
    paths += [
        Path(__file__).with_name(name)
        for name in (
            "__init__.py",
            "local.py",
            "guardian.py",
            "native.py",
            "native_worker.py",
            "native_transport.py",
        )
    ]
    digest = hashlib.sha256()
    for path in sorted(set(p for p in paths if p.is_file())):
        digest.update(str(path.relative_to(SRC)).encode() + b"\0" + sha(path).encode() + b"\n")
    return digest.hexdigest()


def finite(value, minimum, maximum, code):
    if type(value) is not int or not minimum <= value <= maximum:
        raise Refused(code)


@dataclass(frozen=True)
class AggregateLimits:
    """Conservative whole-trial reservations, including unknown transfer outcomes.

    Each operation reserves its maximum before launch; unused capacity is not
    refunded. These are payload/storage units, not physical network wire bytes.
    Native admission must supply these from the execution manifest, not defaults.
    """

    commands: int
    stdin_bytes: int
    output_bytes: int
    download_bytes: int
    expanded_bytes: int
    archive_members: int

    def __post_init__(self):
        finite(self.commands, 1, 100000, "invalid native command count")
        for field in fields(self):
            if field.name != "commands":
                finite(getattr(self, field.name), 1, 2**40, "invalid aggregate bound")


@dataclass(frozen=True)
class Plan:
    """Caller-pinned inputs; validation is not native/paid execution admission."""

    run_root: str
    config_sha256: str
    known_hosts_sha256: str
    sources_sha256: str
    manifest_sha256: str
    ssh: str
    ssh_sha256: str
    heartbeat_ms: int
    remote_file_bytes: int
    transport: dict
    tar: dict
    aggregate: dict

    def __post_init__(self):
        for value in (self.run_root, self.ssh):
            if not isinstance(value, str) or not Path(value).is_absolute() or "\0" in value:
                raise Refused("native paths must be absolute")
        for value in (
            self.config_sha256,
            self.known_hosts_sha256,
            self.sources_sha256,
            self.manifest_sha256,
            self.ssh_sha256,
        ):
            if not isinstance(value, str) or not re.fullmatch("[0-9a-f]{64}", value):
                raise Refused("native pin missing")
        finite(self.heartbeat_ms, 1000, 60000, "invalid native heartbeat")
        finite(self.remote_file_bytes, 1024, 8 * 1024**3, "invalid native file ceiling")
        for value, kind in (
            (self.transport, Limits),
            (self.tar, TarLimits),
        ):
            if type(value) is not dict or value.keys() != {field.name for field in fields(kind)}:
                raise Refused("native bounds must be explicit")
            kind(**value)
        if type(self.aggregate) is not dict or self.aggregate.keys() != {"workload", "retention"}:
            raise Refused("separate native workload and retention reservations required")
        for value in self.aggregate.values():
            if type(value) is not dict or value.keys() != {
                field.name for field in fields(AggregateLimits)
            }:
                raise Refused("native aggregate bounds must be explicit")
            AggregateLimits(**value)

    def verify(self):
        worker.parse(worker.read(Path(self.run_root) / "config.json", 4 << 20), 4 << 20)
        run = Run(Path(self.run_root))
        if run.config_digest() != self.config_sha256 or source_digest() != self.sources_sha256:
            raise Refused("native source or run config changed")
        if not run.config.get("kit", {}).get("on_host"):
            raise Refused("native adapter requires a pinned pre-baked kit")
        resolver = run.config.get("spec", {}).get("resolver", {})
        # Preflight precedes the root owner and must never use Run's default SSH.
        # Only the pinned local resolver is supported in this first adapter.
        if resolver.get("host"):
            raise Refused("native adapter requires a pinned local resolver")
        if not run.config.get("simulated"):
            binary = Path(resolver.get("path", ""))
            if (
                not binary.is_absolute()
                or not binary.is_file()
                or sha(binary) != resolver.get("sha256")
            ):
                raise Refused("native local resolver pin missing or changed")
        if run.config.get("faults"):
            raise Refused("fault campaigns require a separate ownership contract")
        if sha(Path(run.config["known_hosts"])) != self.known_hosts_sha256:
            raise Refused("native host key pin changed")
        if not Path(self.ssh).is_file() or sha(Path(self.ssh)) != self.ssh_sha256:
            raise Refused("pinned SSH executable missing or changed")
        return run


class TransferBudget:
    """Cross-phase, append-only maximum reservations; failed writes close admission."""

    def __init__(self, directory, limits):
        self.directory = directory
        self.limits = limits

    def reserve(self, **cost):
        # The native session serializes phase commands; flock additionally closes
        # accidental concurrent phase invocations. Torn rows never authorize work.
        path = self.directory / "transfers.jsonl"
        fd = os.open(path, os.O_RDWR | os.O_CREAT | os.O_APPEND | os.O_NOFOLLOW, 0o600)
        try:
            fcntl.flock(fd, fcntl.LOCK_EX)
            if (self.directory / "transfers.closed").exists():
                raise Refused("native transfer admission closed")
            with os.fdopen(os.dup(fd), "rb") as source:
                data = source.read(262145)
            if len(data) > 262144:
                raise Refused("native transfer ledger bound")
            rows = [worker.parse(line) for line in data.splitlines()]
            if data and not data.endswith(b"\n"):
                raise Refused("native transfer ledger uncertain")
            totals = {key: 0 for key in asdict(self.limits)}
            for number, row in enumerate(rows):
                if row.keys() != totals.keys() | {"seq"} or row["seq"] != number:
                    raise Refused("native transfer ledger invalid")
                for key in totals:
                    finite(row[key], 0, 2**40, "native transfer ledger invalid")
                    totals[key] += row[key]
            row = {key: cost.get(key, 0) for key in totals}
            if set(cost) - set(totals):
                raise Refused("native transfer cost invalid")
            for key, value in row.items():
                finite(value, 0, 2**40, "native transfer cost invalid")
                if totals[key] + value > getattr(self.limits, key):
                    raise Refused("native transfer budget exhausted")
            row["seq"] = len(rows)
            encoded = (json.dumps(row, sort_keys=True) + "\n").encode()
            if os.write(fd, encoded) != len(encoded):
                raise OSError("short native transfer reservation")
            os.fsync(fd)
            worker.sync_dir(self.directory)
        except BaseException:
            # Even fsync-after-write uncertainty cannot be retried as free work.
            with contextlib.suppress(OSError):
                poison = os.open(
                    self.directory / "transfers.closed", os.O_CREAT | os.O_EXCL | os.O_WRONLY, 0o600
                )
                os.close(poison)
            raise
        finally:
            os.close(fd)


class BudgetedRemote:
    """Reserve operation maxima before bounded transfer, including all exports."""

    def __init__(self, transport, budget, tar, download_transport=None):
        self.transport, self.budget, self.tar = transport, budget, tar
        self.download_transport = download_transport or transport

    def reserve(self, **cost):
        if (self.budget.directory / "transfers.closed").exists():
            raise Refused("native transfer admission closed")
        self.budget.reserve(**cost)

    def run(self, command, stdin=None, timeout=600, stdin_path=None):
        limits = self.transport.limits
        # stdin_path may change after stat: reserve the actual enforced ceiling.
        size = limits.stdin_bytes if stdin_path is not None else len(stdin or b"")
        self.reserve(
            commands=1, stdin_bytes=size, output_bytes=limits.stdout_bytes + limits.stderr_bytes
        )
        return self.transport.run(command, stdin=stdin, timeout=timeout, stdin_path=stdin_path)

    def fetch(self, remote, local, timeout=3600):
        self.reserve(
            commands=1,
            download_bytes=self.transport.limits.download_bytes,
            output_bytes=self.transport.limits.stderr_bytes,
            expanded_bytes=self.tar.expanded_bytes,
            archive_members=self.tar.members,
        )
        return self.download_transport.fetch(remote, local, timeout=timeout)

    def push_tree(self, *args, **kwargs):
        raise Refused("pre-baked native kit required")

    def pull_tree(self, *args, **kwargs):
        raise Refused("bounded native export required")


def ssh_builder(run, plan, user="root", ssh_pin=None):
    config = run.root / "ssh_config"
    expected = ssh_pin or sha(config)

    def build(command):
        if (
            sha(config) != expected
            or sha(Path(run.config["known_hosts"])) != plan.known_hosts_sha256
        ):
            raise Refused("SSH configuration changed")
        return [
            plan.ssh,
            "-F",
            str(config),
            "-o",
            "BatchMode=yes",
            "-o",
            "ProxyCommand=none",
            "-o",
            "ProxyJump=none",
            "-o",
            "ControlMaster=no",
            "-o",
            "ControlPath=none",
            "-o",
            "ConnectTimeout=5",
            "-o",
            "ServerAliveInterval=2",
            "-o",
            "ServerAliveCountMax=2",
            f"osw-{run.id}" + ("" if user == "root" else "-controller"),
            command,
        ]

    return build


def ok(result):
    if result.rc != 0:
        raise Refused("native control operation failed; claim retained")
    return result


def control_command(context, operation, *args):
    return shlex.join(
        [
            "/usr/bin/python3",
            "-IB",
            context["worker"],
            operation,
            CLAIM,
            context["token"],
            *map(str, args),
        ]
    )


def transfer_budget(directory, plan, retention):
    lane = "retention" if retention else "workload"
    return TransferBudget(directory / lane, AggregateLimits(**plan.aggregate[lane]))


def raw_transport(run, plan, deadline, directory, ssh_pin=None, user="root", retention=False):
    bounds = dict(plan.transport)
    bounds["stdout_bytes"] = min(bounds["stdout_bytes"], 65536)
    bounds["stderr_bytes"] = min(bounds["stderr_bytes"], 4096)
    transport = BoundedSSH(ssh_builder(run, plan, user, ssh_pin), deadline, Limits(**bounds))
    return BudgetedRemote(
        transport,
        transfer_budget(directory, plan, retention),
        TarLimits(**plan.tar),
    )


def install_owner(run, plan, request, deadline):
    raw = raw_transport(run, plan, deadline, Path(request["directory"]))
    worker_bytes = WORKER.read_bytes()
    digest = hashlib.sha256(worker_bytes).hexdigest()
    remote = f"{ROOT}/worker-{digest}.py"
    # Root-only private parent and one permanent host claim. An existing claim is
    # never automatically resumed, removed, or mistaken for a reusable lease.
    command = (
        f"umask 077; mkdir -p {ROOT}; test ! -L {ROOT}; "
        f'test "$(stat -c %u:%a {ROOT})" = 0:700; test ! -e {CLAIM}; '
        f"set -C; cat > {remote}; chmod 0500 {remote}; "
        f"printf '%s  %s\\n' {digest} {remote} | sha256sum -c -"
    )
    ok(raw.run("set -e; " + command, stdin=worker_bytes, timeout=10))
    before = time.monotonic_ns()
    probe = worker.parse(
        ok(raw.run(shlex.join(["/usr/bin/python3", "-IB", remote, "probe"]), timeout=5)).out
    )
    remaining = deadline - before
    if remaining <= 0:
        raise Refused("native setup deadline expired")
    # The host sample precedes all remaining SSH latency, so this bridge never
    # adds that latency to the external deadline. Setup's cap is separate from TTL.
    workload_remaining = request["workload_deadline_posix_ns"] - time.clock_gettime_ns(
        time.CLOCK_MONOTONIC
    )
    if workload_remaining <= 0:
        raise Refused("native workload TTL expired")
    config = {
        **request["binding"],
        "run": run.id,
        "token": request["token"],
        "boot": probe["boot"],
        "host_key_sha256": plan.known_hosts_sha256,
        "config_sha256": plan.config_sha256,
        "manifest_sha256": plan.manifest_sha256,
        "cleanup_sha256": sha(SRC / "host/worker/cleanup_check.py"),
        "deadline_ns": probe["mono_ns"] + workload_remaining,
        "retention_ms": request["retention_ms"],
        "heartbeat_ms": plan.heartbeat_ms,
        "output_bytes": max(plan.transport["stdout_bytes"], plan.transport["stderr_bytes"]),
        "file_bytes": plan.remote_file_bytes,
        "download_bytes": plan.transport["download_bytes"],
    }
    context = {
        "worker": remote,
        "token": request["token"],
        "boot": probe["boot"],
        "ssh_sha256": sha(run.root / "ssh_config"),
    }
    ok(
        raw.run(
            shlex.join(["/usr/bin/python3", "-IB", remote, "claim", CLAIM]),
            stdin=json.dumps(config).encode(),
            timeout=5,
        )
    )
    unit = "openswarm-perf-" + request["token"][:24]
    runtime = math.ceil((workload_remaining + request["retention_ms"] * 1000000) / 1e9) + 10
    watch = shlex.join(["/usr/bin/python3", "-IB", remote, "watch", CLAIM, request["token"]])
    stop = shlex.join(["/usr/bin/python3", "-IB", remote, "final-stop", CLAIM, request["token"]])
    start = (
        shlex.join(
            [
                "/usr/bin/systemd-run",
                "--unit",
                unit,
                "--property=Type=exec",
                "--property=KillMode=control-group",
                "--property=Restart=no",
                f"--property=RuntimeMaxSec={runtime}",
                "--property=TimeoutStopSec=10",
                "--property=StandardOutput=null",
                "--property=StandardError=null",
                "--property=ExecStopPost=" + stop,
            ]
        )
        + " "
        + watch
    )
    ok(raw.run(start, timeout=5))
    # Do not publish a heartbeat target or admit setup until owner identity exists.
    ready_deadline = min(deadline, time.monotonic_ns() + 3_000_000_000)
    while time.monotonic_ns() < ready_deadline:
        status = worker.parse(ok(raw.run(control_command(context, "status"), timeout=1)).out)
        if status.get("owner_live") is True and status.get("state", {}).get("mode") == "workload":
            break
        time.sleep(0.05)
    else:
        raise Refused("native deadline owner did not become ready")
    context["unit"] = unit
    _write_private(Path(request["directory"]) / "host-owner.json", context)
    return context


def remote_factory(run, plan, context, deadline, directory, retention):
    budget = transfer_budget(directory, plan, retention)
    tar = TarLimits(**plan.tar)
    raw = ssh_builder(run, plan, ssh_pin=context["ssh_sha256"])
    lane = "retention" if retention else "workload"

    def build(command, download=False):
        remaining = max(1, min(86400000, (deadline - time.monotonic_ns()) // 1000000))
        return raw(
            control_command(context, "exec", remaining, "download" if download else lane, command)
        )

    def factory(_run, user):
        if user != "root":
            raise Refused("controller SSH is only used by the fixed identity probe")
        transport = BoundedSSH(
            build,
            deadline,
            Limits(**plan.transport),
            fetch_check=lambda path, end: preflight_gzip_tar(path, end, tar),
        )
        download = BoundedSSH(
            lambda command: build(command, download=True),
            deadline,
            Limits(**plan.transport),
            fetch_check=lambda path, end: preflight_gzip_tar(path, end, tar),
        )
        return BudgetedRemote(transport, budget, tar, download_transport=download)

    return factory


def controller_receipt(run, plan, context, deadline, directory):
    """Same registered CLI/outcome; activation is closed by phase_child below."""
    evidence = f"/var/lib/openswarm/{run.id}/controller/evidence"
    nonroot = raw_transport(
        run, plan, deadline, directory, context["ssh_sha256"], user="controller"
    )
    check = ok(
        nonroot.run(
            f"EVIDENCE={evidence} sh /var/lib/openswarm/{run.id}/controller/test_nonroot_ssh.sh {run.id}"
        )
    )
    (run.root / "nonroot-ssh.log").write_bytes(check.out + check.err)
    deployment = f"/etc/openswarm/deployments/{run.id}"
    command = f"exec {workflow.kit_remote(run)}/artifacts/openswarm run --deployment {deployment}/deployment.json {deployment}/spec.toml --evidence {evidence}"
    raw = raw_transport(run, plan, deadline, directory, context["ssh_sha256"])
    remaining = max(1, (deadline - time.monotonic_ns()) // 1000000)
    result = ok(
        raw.run(
            control_command(context, "exec", remaining, "controller", command),
            timeout=remaining / 1000,
        )
    )
    (run.root / "controller.log").write_bytes(result.out + result.err)
    remote = run.remote("root")
    found = ok(remote.run(f"ls -1 {evidence}/{run.id}/*/controller.json | tail -1")).text.strip()
    if not re.fullmatch(
        re.escape(evidence + "/" + run.id + "/") + r"[A-Za-z0-9._-]+/controller.json", found
    ):
        raise Refused("native controller receipt path invalid")
    outcome = worker.parse(ok(remote.run("cat -- " + shlex.quote(found))).out)
    if outcome.get("outcome") != "completed":
        raise Refused("native controller did not complete")
    return {
        "controller_exit": result.rc,
        "controller_json": found,
        "outcome": "completed",
        "authoritative_phase_cut": False,
        "native_acceptance": False,
    }


def phase_child(path):
    request = worker.parse(worker.read(path))
    plan = Plan(**request["plan"])
    run = plan.verify()
    operation = request["operation"]
    if operation not in OPERATIONS:
        raise Refused("unknown native phase")
    remaining = request["deadline_posix_ns"] - time.clock_gettime_ns(time.CLOCK_MONOTONIC)
    if remaining <= 0:
        raise Refused("native phase deadline expired")
    deadline = time.monotonic_ns() + remaining
    directory = Path(request["directory"])
    if operation == "setup":
        workflow.step(run, "preflight")
        context = install_owner(run, plan, request, deadline)
    else:
        context = worker.parse(worker.read(directory / "host-owner.json"))
    run.remote_factory = remote_factory(
        run, plan, context, deadline, directory, operation in RETENTION
    )
    if operation == "setup":
        for name in ("connect", "probe", "admit", "transfer"):
            workflow.step(run, name)
    elif operation == "register":
        receipt = workflow.step(run, "register")
        raw = raw_transport(run, plan, deadline, directory, context["ssh_sha256"])
        ok(
            raw.run(
                control_command(context, "bind", receipt["data"]["descriptor_sha256"]), timeout=10
            )
        )
    elif operation == "controller":
        # Unit 2 must verify effective gateway caps/reserve the complete model
        # allocation and required H gates before connecting this invocation.
        raise Refused("NATIVE_BUDGET_READBACK_AND_PHASE_GATES_PENDING")
    elif operation == "cancel":
        raw = raw_transport(run, plan, deadline, directory, context["ssh_sha256"], retention=True)
        ok(
            raw.run(
                control_command(context, "cancel" if request["failed"] else "retain"), timeout=10
            )
        )
        result = ok(raw.run(control_command(context, "status"), timeout=5))
        _write_private(directory / "retention-status.json", worker.parse(result.out))
    elif operation == "export":
        # Direct step also retains partial registration/failed-controller evidence.
        # It cannot turn absent execution into an accepted native run.
        workflow.step(run, "export")
    else:
        workflow.step(run, operation)


class Session:
    """Eight bounded outer operations; no provisioning, paid dispatch or release.

    Use with a fresh frozen oswhost.Run. Heartbeats stop on parent loss/failure;
    the root systemd-owned watcher revokes new commands independently. Unknown
    registration retains the claim; a pre-start ownership hook is still needed.
    """

    def __init__(self, trial: Trial, plan: Plan):
        if trial._execution_digest != "sha256:" + plan.manifest_sha256:
            raise Refused("native session needs the bound execution manifest")
        plan.verify()
        self.trial, self.plan = trial, plan
        self.directory = trial.directory / "native"
        self.directory.mkdir(mode=0o700)
        for lane in ("workload", "retention"):
            (self.directory / lane).mkdir(mode=0o700)
        self.token = os.urandom(32).hex()
        self.stop = threading.Event()
        self.thread = None
        self.attempted = set()
        self.completed = set()
        trial.bind_native(json.dumps(asdict(plan), sort_keys=True).encode())

    def _heartbeat(self):
        while not self.stop.wait(self.plan.heartbeat_ms / 3000):
            if self.trial.phase == "retention":
                return
            path = self.directory / "host-owner.json"
            if not path.exists():
                continue
            try:
                context = worker.parse(worker.read(path))
                run = self.plan.verify()
                raw = raw_transport(
                    run,
                    self.plan,
                    time.monotonic_ns() + 2_000_000_000,
                    self.directory,
                    context["ssh_sha256"],
                )
                ok(raw.run(control_command(context, "heartbeat"), timeout=2))
            except BaseException:
                with contextlib.suppress(Exception):
                    self.trial.fail("NATIVE_HEARTBEAT_FAILURE")
                return

    def __enter__(self):
        self.thread = threading.Thread(target=self._heartbeat, daemon=True)
        self.thread.start()
        return self

    def __exit__(self, *_):
        self.stop.set()
        if self.thread:
            self.thread.join(timeout=3)
        # A claim outlives this Python object and any local thread.

    def phase(self, operation):
        if operation not in OPERATIONS or operation in self.attempted:
            raise Refused("native phase cannot be retried")
        if operation not in RETENTION:
            index = OPERATIONS.index(operation)
            if index and OPERATIONS[index - 1] not in self.completed:
                raise Refused("native prior phase has not completed")
        if operation == "setup":
            self.trial.advance("setup")
        elif operation == "controller":
            self.trial.begin_controller_envelope()
        elif operation in RETENTION and self.trial.phase != "retention":
            if self.trial.phase == "controller":
                self.trial.advance("retention")
            else:
                self.trial.fail("NATIVE_WORKLOAD_NOT_COMPLETED")
        self.trial.check_deadline()
        if operation in RETENTION:
            self.stop.set()
            end = self.trial._phase_start_ns + int(self.trial.budget.retention_s * 1e9)
        elif operation == "controller":
            end = self.trial._start_ns + int(self.trial.budget.ttl_s * 1e9)
        else:
            end = min(
                self.trial._start_ns + int(self.trial.budget.ttl_s * 1e9),
                self.trial._phase_start_ns + int(self.trial.budget.setup_s * 1e9),
            )
        host = time.clock_gettime_ns(time.CLOCK_MONOTONIC)
        local = time.monotonic_ns()
        request = {
            "plan": asdict(self.plan),
            "directory": str(self.directory),
            "operation": operation,
            "failed": self.trial.first_failure is not None,
            "token": self.token,
            "binding": asdict(self.trial.binding),
            "deadline_posix_ns": host + end - local,
            "workload_deadline_posix_ns": host
            + self.trial._start_ns
            + int(self.trial.budget.ttl_s * 1e9)
            - local,
            "retention_ms": int(self.trial.budget.retention_s * 1000),
        }
        path = self.directory / (operation + ".json")
        _write_private(path, request)
        self.attempted.add(operation)
        result = run_local(
            self.trial,
            [sys.executable, "-IB", str(Path(__file__).resolve()), str(path)],
            cwd=self.directory,
            trusted=True,
            retention=operation in RETENTION,
            limits=LocalLimits(stdout_bytes=65536, stderr_bytes=65536),
        )
        if result["failure"] is None:
            self.completed.add(operation)
        return result


if __name__ == "__main__":
    try:
        if len(sys.argv) != 2:
            raise Refused("native phase request required")
        phase_child(Path(sys.argv[1]))
    except (OSError, ValueError, RuntimeError, KeyError, HostRefusal):
        print("native adapter: operation failed; evidence and claim retained", file=sys.stderr)
        raise SystemExit(125)
