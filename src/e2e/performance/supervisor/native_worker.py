"""One-run Linux deadline owner and bounded command launcher, never an idle fence.

The private root claim is permanent. The worker never reuses a persisted numeric
PID: signals require a newly opened pidfd plus boot, birth and cgroup identity.
The deployment's existing helper owns VM shutdown. No guest PID is signalled.
"""

from __future__ import annotations

import argparse
import contextlib
import fcntl
import hashlib
import json
import math
import os
from pathlib import Path
import pwd
import re
import resource
import select
import selectors
import signal
import stat
import subprocess
import sys
import time

MAX_JSON = 65_536
MAX_DESCRIPTOR = 262_144  # openswarm-proto deployment descriptor bound
MAX_COMMANDS = 256


class Refusal(ValueError):
    """Bounded local control failure; never includes command or provider bytes."""


def now_ns():
    return time.clock_gettime_ns(time.CLOCK_MONOTONIC)


def integer(value, lower, upper):
    if type(value) is not int or not lower <= value <= upper:
        raise Refusal("INVALID_INTEGER")
    return value


def read(path, limit=MAX_JSON):
    fd = os.open(path, os.O_RDONLY | os.O_NOFOLLOW | os.O_NONBLOCK)
    with os.fdopen(fd, "rb") as source:
        if not stat.S_ISREG(os.fstat(source.fileno()).st_mode):
            raise Refusal("NOT_REGULAR")
        data = source.read(limit + 1)
    if len(data) > limit:
        raise Refusal("FILE_BOUND")
    return data


def parse(data, limit=MAX_JSON):
    def number(raw, conversion):
        if len(raw) > 128:
            raise Refusal("JSON_NUMBER_BOUND")
        result = conversion(raw)
        if isinstance(result, float) and not math.isfinite(result):
            raise Refusal("NONFINITE")
        return result

    def unique(pairs):
        result = {}
        for key, value in pairs:
            if key in result:
                raise Refusal("DUPLICATE_KEY")
            result[key] = value
        return result

    if len(data) > limit:
        raise Refusal("JSON_BOUND")
    # Bound structure before json's recursive decoder; delimiters in strings do
    # not contribute. JSON itself still owns escape/grammar validation.
    depth = 0
    quoted = escaped = False
    for byte in data:
        if quoted:
            if escaped:
                escaped = False
            elif byte == 92:
                escaped = True
            elif byte == 34:
                quoted = False
        elif byte == 34:
            quoted = True
        elif byte in (91, 123):
            depth += 1
            if depth > 16:
                raise Refusal("JSON_DEPTH")
        elif byte in (93, 125):
            depth -= 1
    try:
        return json.loads(
            data,
            object_pairs_hook=unique,
            parse_int=lambda raw: number(raw, int),
            parse_float=lambda raw: number(raw, float),
            parse_constant=lambda _: (_ for _ in ()).throw(Refusal("NONFINITE")),
        )
    except (ValueError, UnicodeError, RecursionError) as error:
        raise Refusal("INVALID_JSON") from error


def sync_dir(path):
    fd = os.open(path, os.O_RDONLY | os.O_DIRECTORY | os.O_NOFOLLOW)
    try:
        os.fsync(fd)
    finally:
        os.close(fd)


def save(path, value, *, new=False):
    data = (json.dumps(value, sort_keys=True, allow_nan=False) + "\n").encode()
    if len(data) > MAX_JSON:
        raise Refusal("JSON_BOUND")
    target = path if new else path.with_name(path.name + ".pending")
    fd = os.open(target, os.O_WRONLY | os.O_CREAT | os.O_EXCL | os.O_NOFOLLOW, 0o600)
    with os.fdopen(fd, "wb", buffering=0) as output:
        if output.write(data) != len(data):
            raise OSError("short control write")
        os.fsync(output.fileno())
    if not new:
        os.replace(target, path)
    sync_dir(path.parent)


def boot_id():
    value = read("/proc/sys/kernel/random/boot_id", 64).decode().strip()
    if not re.fullmatch(r"[0-9a-f]{8}(-[0-9a-f]{4}){3}-[0-9a-f]{12}", value):
        raise Refusal("BOOT_ID")
    return value


def process_birth(raw):
    # Linux comm is opaque bytes and can contain spaces, ')' and non-UTF8.
    close = raw.rfind(b")")
    if close < 0:
        raise Refusal("PROC_STAT")
    fields = raw[close + 1 :].split()
    if len(fields) < 20 or not fields[19].isdigit():
        raise Refusal("PROC_STAT")
    return int(fields[19])


def process_cgroup(pid):
    data = read(f"/proc/{pid}/cgroup", 8192).decode("ascii")
    rows = [line[3:] for line in data.splitlines() if line.startswith("0::/")]
    if len(rows) != 1 or ".." in Path(rows[0]).parts:
        raise Refusal("CGROUP_IDENTITY")
    return rows[0]


def identity(pid):
    """Caller must hold the process's pidfd while comparing or signalling."""
    first = process_birth(read(f"/proc/{pid}/stat", 8192))
    relative = process_cgroup(pid)
    path = Path("/sys/fs/cgroup") / relative.lstrip("/")
    fd = os.open(path, os.O_RDONLY | os.O_DIRECTORY | os.O_NOFOLLOW)
    try:
        observed = os.fstat(fd)
        if first != process_birth(read(f"/proc/{pid}/stat", 8192)) or relative != process_cgroup(
            pid
        ):
            raise Refusal("PROCESS_CHANGED")
        return {
            "boot": boot_id(),
            "pid": pid,
            "start_ticks": first,
            "cgroup": str(path),
            "cgroup_dev": observed.st_dev,
            "cgroup_ino": observed.st_ino,
        }
    finally:
        os.close(fd)


def signal_identity(expected, signum):
    """A reused PID/boot/cgroup refuses; pidfd pins the checked target through send."""
    pid = integer(expected.get("pid"), 1, 2**31 - 1)
    if expected.get("boot") != boot_id():
        raise Refusal("STALE_BOOT")
    try:
        fd = os.pidfd_open(pid)
    except ProcessLookupError:
        return "exited"
    try:
        if select.select([fd], [], [], 0)[0]:
            return "exited"
        try:
            current = identity(pid)
        except FileNotFoundError:
            return "exited"
        if current != expected:
            raise Refusal("STALE_PROCESS")
        try:
            signal.pidfd_send_signal(fd, signum)
        except ProcessLookupError:
            return "exited"
        return "sent"
    finally:
        os.close(fd)


def prerequisites():
    if sys.platform != "linux" or os.geteuid() != 0:
        raise Refusal("ROOT_LINUX_REQUIRED")
    if not hasattr(os, "pidfd_open") or not hasattr(signal, "pidfd_send_signal"):
        raise Refusal("PIDFD_REQUIRED")
    if not Path("/sys/fs/cgroup/cgroup.controllers").is_file():
        raise Refusal("CGROUP_V2_REQUIRED")
    fd = os.pidfd_open(os.getpid())
    try:
        signal.pidfd_send_signal(fd, 0)
    finally:
        os.close(fd)


def private_dir(path):
    found = path.lstat()
    if not stat.S_ISDIR(found.st_mode) or found.st_uid != 0 or found.st_mode & 0o077:
        raise Refusal("PRIVATE_ROOT_DIRECTORY_REQUIRED")


def config_check(config):
    names = {
        "host",
        "lease",
        "trial",
        "run",
        "token",
        "boot",
        "host_key_sha256",
        "config_sha256",
        "manifest_sha256",
        "cleanup_sha256",
        "deadline_ns",
        "retention_ms",
        "heartbeat_ms",
        "output_bytes",
        "download_bytes",
        "file_bytes",
    }
    if type(config) is not dict or config.keys() != names:
        raise Refusal("CONFIG_FIELDS")
    for key in ("host", "lease", "trial"):
        if not isinstance(config[key], str) or not re.fullmatch(
            r"[A-Za-z0-9][A-Za-z0-9._-]{0,95}", config[key]
        ):
            raise Refusal("CONFIG_IDENTITY")
    if not isinstance(config["run"], str) or not re.fullmatch(
        r"[a-z][a-z0-9-]{0,22}[a-z0-9]", config["run"]
    ):
        raise Refusal("CONFIG_RUN")
    for key in ("token", "host_key_sha256", "config_sha256", "manifest_sha256", "cleanup_sha256"):
        if not isinstance(config[key], str) or not re.fullmatch(r"[0-9a-f]{64}", config[key]):
            raise Refusal("CONFIG_DIGEST")
    integer(config["deadline_ns"], 1, 2**63 - 1)
    integer(config["retention_ms"], 100, 86_400_000)
    integer(config["heartbeat_ms"], 100, 60_000)
    integer(config["output_bytes"], 1, 16 * 1024 * 1024)
    integer(config["download_bytes"], 1, 1 << 40)
    integer(config["file_bytes"], 1024, 8 * 1024**3)
    if config["boot"] != boot_id():
        raise Refusal("STALE_BOOT")
    if not 0 < config["deadline_ns"] - now_ns() <= 86_400 * 1_000_000_000:
        raise Refusal("WORKLOAD_TTL_EXPIRED")


@contextlib.contextmanager
def locked(claim):
    private_dir(claim)
    fd = os.open(claim / "lock", os.O_RDWR | os.O_NOFOLLOW)
    try:
        fcntl.flock(fd, fcntl.LOCK_EX)
        yield
    finally:
        os.close(fd)


def load(claim, token):
    config = parse(read(claim / "config.json"))
    if token != config["token"] or config["boot"] != boot_id():
        raise Refusal("OWNER_MISMATCH")
    # A partial revoke write still revokes; it is never interpreted as authority
    # to resume. An uncertain state replace also closes admission.
    config["_revoked"] = (claim / "revoked.json").exists() or (
        claim / "state.json.pending"
    ).exists()
    return config, parse(read(claim / "state.json"))


def enter_retention(claim, state, config, failure):
    if state["mode"] == "workload":
        state["mode"] = "retention"
        state["retention_deadline_ns"] = now_ns() + config["retention_ms"] * 1_000_000
    if state["failure"] is None and failure is not None:
        state["failure"] = failure
    save(claim / "state.json", state)


def owner_alive(claim):
    owner = parse(read(claim / "owner.json"))
    if signal_identity(owner, 0) != "sent":
        raise Refusal("OWNER_LOST")


def gate(config, state, retention=False):
    now = now_ns()
    if retention:
        if state["mode"] != "retention" or now >= state["retention_deadline_ns"]:
            raise Refusal("RETENTION_CLOSED")
        return state["retention_deadline_ns"]
    if config.get("_revoked") or state["mode"] != "workload" or state["failure"] is not None:
        raise Refusal("WORKLOAD_CLOSED")
    if now >= config["deadline_ns"]:
        raise Refusal("WORKLOAD_TTL_EXPIRED")
    if now >= state["heartbeat_ns"] + config["heartbeat_ms"] * 1_000_000:
        raise Refusal("SUPERVISOR_LOST")
    return config["deadline_ns"]


def claim_host(claim, config):
    prerequisites()
    config_check(config)
    private_dir(claim.parent)
    claim.mkdir(mode=0o700)  # Global host claim is never removed, including unknown launch.
    sync_dir(claim.parent)
    save(claim / "config.json", config, new=True)
    (claim / "lock").touch(mode=0o600, exist_ok=False)
    save(
        claim / "state.json",
        {
            "mode": "workload",
            "failure": None,
            "heartbeat_ns": now_ns(),
            "retention_deadline_ns": None,
            "commands": 0,
        },
        new=True,
    )
    (claim / "commands").mkdir(mode=0o700)
    sync_dir(claim)


def heartbeat(claim, token):
    with locked(claim):
        config, state = load(claim, token)
        gate(config, state)
        state["heartbeat_ns"] = now_ns()
        save(claim / "state.json", state)


def sealed_config(path, limit=MAX_JSON):
    """Read one immutable registered root config without a pathname substitution."""
    fd = os.open(path, os.O_RDONLY | os.O_NOFOLLOW | os.O_NONBLOCK)
    try:
        before = os.fstat(fd)
        if (
            not stat.S_ISREG(before.st_mode)
            or before.st_uid != 0
            or stat.S_IMODE(before.st_mode) != 0o444
        ):
            raise Refusal("CONFIG_NOT_SEALED")
        with os.fdopen(os.dup(fd), "rb") as source:
            data = source.read(limit + 1)
        after = os.fstat(fd)
        current = path.lstat()

        def facts(info):
            return (
                info.st_dev,
                info.st_ino,
                info.st_size,
                info.st_mtime_ns,
                info.st_ctime_ns,
                info.st_mode,
                info.st_uid,
                info.st_gid,
            )

        if (
            facts(before) != facts(after)
            or (before.st_dev, before.st_ino) != (current.st_dev, current.st_ino)
            or len(data) > limit
        ):
            raise Refusal("CONFIG_CHANGED")
        return data
    finally:
        os.close(fd)


def bind_descriptor(claim, token, digest):
    """Registration binds once before controller admission, never by unit label alone."""
    with locked(claim):
        config, state = load(claim, token)
        gate(config, state)
        path = Path(f"/etc/openswarm/deployments/{config['run']}/deployment.json")
        data = sealed_config(path, MAX_DESCRIPTOR)
        if hashlib.sha256(data).hexdigest() != digest:
            raise Refusal("DESCRIPTOR_MISMATCH")
        descriptor = parse(data, MAX_DESCRIPTOR)
        if descriptor["run_id"] != config["run"]:
            raise Refusal("DESCRIPTOR_RUN")
        uid = integer(descriptor["roles"]["coordinator"]["uid"], 1, 2**31 - 1)
        gid = integer(descriptor["roles"]["coordinator"]["gid"], 1, 2**31 - 1)
        gateway = path.with_name("gateway.json")
        gateway_digest = hashlib.sha256(sealed_config(gateway)).hexdigest()
        unit = f"openswarm-{config['run']}-helper.service"
        probe_argv = ["/usr/bin/systemctl", "show", unit, "-p", "MainPID", "-p", "InvocationID"]
        code, output = capture(
            probe_argv, min(config["deadline_ns"], now_ns() + 5_000_000_000), 4096
        )
        if code != 0:
            raise Refusal("HELPER_READBACK")
        props = dict(line.split("=", 1) for line in output.decode().splitlines() if "=" in line)
        if not re.fullmatch(r"[0-9a-f]{32}", props.get("InvocationID", "")):
            raise Refusal("HELPER_INVOCATION")
        pid = int(props["MainPID"])
        fd = os.pidfd_open(pid)
        try:
            helper = identity(pid)
            if f"/{unit}" != helper["cgroup"][-len(unit) - 1 :]:
                raise Refusal("HELPER_CGROUP")
            code, after = capture(
                probe_argv, min(config["deadline_ns"], now_ns() + 5_000_000_000), 4096
            )
            if code != 0 or output != after or helper != identity(pid):
                raise Refusal("HELPER_CHANGED")
            if (
                hashlib.sha256(sealed_config(path, MAX_DESCRIPTOR)).hexdigest() != digest
                or hashlib.sha256(sealed_config(gateway)).hexdigest() != gateway_digest
            ):
                raise Refusal("DESCRIPTOR_CHANGED")
            save(
                claim / "deployment.json",
                {
                    "descriptor_sha256": digest,
                    "controller_uid": uid,
                    "controller_gid": gid,
                    "gateway_sha256": gateway_digest,
                    "manifest_sha256": config["manifest_sha256"],
                    "helper": helper,
                    "helper_invocation": props["InvocationID"],
                },
                new=True,
            )
        finally:
            os.close(fd)


def kill_group(record):
    path = Path(record["cgroup"])
    try:
        fd = os.open(path, os.O_RDONLY | os.O_DIRECTORY | os.O_NOFOLLOW)
    except FileNotFoundError:
        return "absent"
    try:
        found = os.fstat(fd)
        if (found.st_dev, found.st_ino) != (record["cgroup_dev"], record["cgroup_ino"]):
            raise Refusal("STALE_CGROUP")
        target = os.open("cgroup.kill", os.O_WRONLY | os.O_NOFOLLOW, dir_fd=fd)
        try:
            os.write(target, b"1")
        finally:
            os.close(target)
        return "killed"
    finally:
        os.close(fd)


def group_empty(record):
    """Kernel subtree readback, not merely a successful direct-child wait."""
    try:
        fd = os.open(record["cgroup"], os.O_RDONLY | os.O_DIRECTORY | os.O_NOFOLLOW)
    except FileNotFoundError:
        return True
    try:
        found = os.fstat(fd)
        if (found.st_dev, found.st_ino) != (record["cgroup_dev"], record["cgroup_ino"]):
            raise Refusal("STALE_CGROUP")
        source = os.open("cgroup.events", os.O_RDONLY | os.O_NOFOLLOW, dir_fd=fd)
        try:
            rows = os.read(source, 4097)
        finally:
            os.close(source)
        if len(rows) > 4096:
            raise Refusal("CGROUP_READBACK_BOUND")
        values = [line.split()[1:] for line in rows.splitlines() if line.startswith(b"populated ")]
        if values not in ([[b"0"]], [[b"1"]]):
            raise Refusal("CGROUP_READBACK_INVALID")
        return values == [[b"0"]]
    finally:
        os.close(fd)


def stop_wrapper(path):
    """The SSH-launched Python wrapper is owned too, not just its target tree."""
    record = parse(read(path))
    if record["process"]["pid"] == os.getpid():
        return "self-finishing"
    return signal_identity(record["process"], signal.SIGKILL)


def capture(argv, deadline, byte_limit):
    """Bounded output/deadline for fixed product control probes, never payloads.

    The caller's systemd unit owns descendants. Only the direct unreaped child
    is killed here; this function supplies no remote/guest cleanup claim.
    """
    output = bytearray()
    child = subprocess.Popen(
        argv,
        stdin=subprocess.DEVNULL,
        stdout=subprocess.PIPE,
        stderr=subprocess.STDOUT,
        close_fds=True,
    )
    try:
        os.set_blocking(child.stdout.fileno(), False)
        with selectors.DefaultSelector() as selector:
            selector.register(child.stdout, selectors.EVENT_READ)
            while selector.get_map():
                if now_ns() >= deadline:
                    raise Refusal("PROBE_DEADLINE")
                for key, _ in selector.select(min(0.05, max(0, (deadline - now_ns()) / 1e9))):
                    data = os.read(key.fd, min(65_536, byte_limit + 1 - len(output)))
                    if not data:
                        selector.unregister(key.fileobj)
                    else:
                        output.extend(data)
                        if len(output) > byte_limit:
                            raise Refusal("PROBE_OUTPUT_BOUND")
        return child.wait(timeout=max(0.001, (deadline - now_ns()) / 1e9)), bytes(output)
    finally:
        if child.poll() is None:
            child.kill()  # Popen retains the unreaped direct child identity.
        child.wait(timeout=2)
        child.stdout.close()


def cleanup_readback(config, deadline):
    path = Path("/root/openswarm-host/cleanup_check.py")
    started = now_ns()
    result = {"started_ns": started, "finished_ns": None, "available": False}
    try:
        if now_ns() >= deadline:
            raise Refusal("RETENTION_CLOSED")
        if hashlib.sha256(read(path, 262_144)).hexdigest() != config["cleanup_sha256"]:
            raise Refusal("CLEANUP_SOURCE_CHANGED")
        code, output = capture(
            [sys.executable, "-IB", str(path), "--run-id", config["run"]],
            min(deadline, started + 5_000_000_000),
            32_768,
        )
        value = parse(output)
        if not isinstance(value, dict) or value.get("run_id") != config["run"]:
            raise Refusal("CLEANUP_IDENTITY")
        result.update(
            available=True,
            exit=code,
            readback=value,
            required_service_census_present=set(value.get("services", {}))
            == {"edge", "world", "gateway", "witness", "helper", "collector", "provider"},
        )
    except (OSError, ValueError, subprocess.SubprocessError):
        result["failure"] = "CLEANUP_READBACK_UNAVAILABLE"
    result["finished_ns"] = now_ns()
    return result


def helper_shutdown(claim):
    """Signal only the descriptor-bound incarnation, independently of other records."""
    try:
        bound = parse(read(claim / "deployment.json"))
        return signal_identity(bound["helper"], signal.SIGTERM)
    except (OSError, ValueError, KeyError, TypeError):
        return "identity-unavailable"


def final_stop(claim, token):
    """Best-effort independent fallback; malformed state cannot skip valid owners.

    Config boot/token binding remains mandatory. Each cgroup and process is
    independently identity checked; no failure authorizes label/PID guessing.
    """
    config = parse(read(claim / "config.json"))
    if token != config["token"] or config["boot"] != boot_id():
        raise Refusal("OWNER_MISMATCH")
    cancellation = "recorded"
    try:
        _, state = load(claim, token)
        cancel_owned(claim, token, "OWNER_STOPPED" if state["mode"] == "workload" else None)
    except (OSError, ValueError, KeyError, TypeError, subprocess.SubprocessError):
        cancellation = "unavailable"
    outcomes = []
    for path in sorted((claim / "commands").glob("*/group.json"))[:MAX_COMMANDS]:
        try:
            outcome = kill_group(parse(read(path)))
        except (OSError, ValueError, KeyError, TypeError):
            outcome = "identity-unavailable"
        outcomes.append({"command": path.parent.name, "cgroup": outcome})
    for path in sorted((claim / "commands").glob("*/wrapper.json"))[:MAX_COMMANDS]:
        with contextlib.suppress(OSError, ValueError, KeyError, TypeError):
            stop_wrapper(path)
    helper = helper_shutdown(claim)
    with locked(claim):
        save(
            claim / "final-stop.json",
            {
                "commands": outcomes,
                "cancellation": cancellation,
                "helper_shutdown": helper,
                "native_cleanup": False,
                "archive_idle": False,
                "host_reusable": False,
            },
        )


def write_output(fd, data, deadline):
    """Backpressure or a lost SSH reader cannot block the remote command owner."""
    prior = os.get_blocking(fd)
    os.set_blocking(fd, False)
    try:
        view = memoryview(data)
        while view:
            remaining = (deadline - now_ns()) / 1e9
            if remaining <= 0:
                raise Refusal("COMMAND_OUTPUT_DEADLINE")
            _, writable, _ = select.select([], [fd], [], min(0.05, remaining))
            if writable:
                try:
                    count = os.write(fd, view)
                except BlockingIOError:
                    continue
                view = view[count:]
    finally:
        os.set_blocking(fd, prior)


def cancel_owned(claim, token, failure="CANCELLED"):
    with locked(claim):
        config, state = load(claim, token)
        if not (claim / "revoked.json").exists():
            save(claim / "revoked.json", {"at_ns": now_ns(), "failure": failure}, new=True)
        enter_retention(claim, state, config, failure)
    results = []
    for path in sorted((claim / "commands").glob("*/owner.json"))[:MAX_COMMANDS]:
        try:
            record = parse(read(path))
            if record["retention"]:
                continue
            outcome = signal_identity(
                record["process"], signal.SIGINT if record["controller"] else signal.SIGTERM
            )
        except (OSError, ValueError, KeyError, TypeError):
            outcome = "identity-unavailable"
        results.append({"command": path.parent.name, "signal": outcome})
    # group.json is persisted before the gated child starts. A torn owner row
    # cannot skip that independent ownership proof or remaining helper shutdown.
    for path in sorted((claim / "commands").glob("*/group.json"))[:MAX_COMMANDS]:
        try:
            group = parse(read(path))
            if not group["controller"] and not group["retention"]:
                kill_group(group)
        except (OSError, ValueError, KeyError, TypeError):
            pass
    results.append({"helper_shutdown": helper_shutdown(claim)})
    for path in sorted((claim / "commands").glob("*/wrapper.json"))[:MAX_COMMANDS]:
        try:
            if parse(read(path))["retention"]:
                continue
            outcome = stop_wrapper(path)
        except (OSError, ValueError, KeyError, TypeError):
            outcome = "identity-unavailable"
        results.append({"wrapper": path.parent.name, "signal": outcome})
    # Separate bounded files keep the maximum command census plus a full fresh
    # product readback within each JSON record's limit.
    cleanup = cleanup_readback(config, state["retention_deadline_ns"])
    with locked(claim):
        _, state = load(claim, token)
        save(claim / "cleanup-readback.json", cleanup)
        save(
            claim / "cancellation.json",
            {
                "failure": state["failure"],
                "actions": results,
                "cleanup_readback": "cleanup-readback.json",
                "native_cleanup": False,
                "archive_idle": False,
                "host_reusable": False,
            },
        )


def watch(claim, token):
    prerequisites()
    save(claim / "owner.json", identity(os.getpid()), new=True)
    while True:
        with locked(claim):
            config, state = load(claim, token)
            now = now_ns()
            expired = now >= config["deadline_ns"]
            lost = now >= state["heartbeat_ns"] + config["heartbeat_ms"] * 1_000_000
            mode = state["mode"]
            done = mode == "retention" and now >= state["retention_deadline_ns"]
        if done:
            final_stop(claim, token)
            return
        if mode == "workload" and (expired or lost):
            cancel_owned(claim, token, "WORKLOAD_TTL_EXPIRED" if expired else "SUPERVISOR_LOST")
        for path in sorted((claim / "commands").glob("*/wrapper.json"))[:MAX_COMMANDS]:
            if (path.parent / "deadline-cancelled.json").exists():
                continue
            try:
                command = parse(read(path))
                # A finished receipt alone does not prove its Python wrapper
                # exited. Conversely, an exited wrapper can leave children.
                if signal_identity(command["process"], 0) == "exited" and group_empty(
                    parse(read(path.parent / "group.json"))
                ):
                    continue
                if now_ns() < command["deadline_ns"]:
                    continue
                if not command["retention"]:
                    cancel_owned(claim, token, command["deadline_code"])
                with contextlib.suppress(OSError, ValueError):
                    kill_group(parse(read(path.parent / "group.json")))
                outcome = stop_wrapper(path)
                save(path.parent / "deadline-cancelled.json", {"wrapper": outcome}, new=True)
            except (OSError, ValueError, KeyError):
                # Partial records never authorize a numeric PID signal. An
                # unknown owner leaves the claim quarantined for fresh readback.
                pass
        time.sleep(0.05)


def child(claim, token, directory, control, controller, deadline, command):
    """No workload exec before the parent persisted birth/cgroup identity and grants G."""
    fd = os.open(directory / "cgroup.procs", os.O_WRONLY)
    try:
        os.write(fd, str(os.getpid()).encode())
    finally:
        os.close(fd)
    if os.read(control, 1) != b"G":
        os._exit(125)
    os.close(control)
    with locked(claim):
        config, state = load(claim, token)
        gate(config, state, retention=(directory.name.startswith("retention-")))
        owner_alive(claim)
        if controller:
            bound = parse(read(claim / "deployment.json"))
            path = Path(f"/etc/openswarm/deployments/{config['run']}/deployment.json")
            if (
                hashlib.sha256(sealed_config(path, MAX_DESCRIPTOR)).hexdigest()
                != bound["descriptor_sha256"]
                or hashlib.sha256(sealed_config(path.with_name("gateway.json"))).hexdigest()
                != bound["gateway_sha256"]
            ):
                raise Refusal("DESCRIPTOR_CHANGED")
            account = pwd.getpwuid(bound["controller_uid"])
            if account.pw_gid != bound["controller_gid"]:
                raise Refusal("CONTROLLER_IDENTITY_CHANGED")
            os.initgroups(account.pw_name, account.pw_gid)
            os.setgid(account.pw_gid)
            os.setuid(account.pw_uid)
    if now_ns() >= deadline:
        raise Refusal("COMMAND_DEADLINE")
    os.execve("/bin/sh", ["sh", "-c", command], {"PATH": os.defpath, "LC_ALL": "C"})


def execute(
    claim, token, command, timeout_ms, *, controller=False, retention=False, download=False
):
    """Execute one bounded root-owned command; gate is durable before child exec.

    Linux cgroup control is mandatory. This is trusted host orchestration, not a
    sandbox for hostile root shell commands. Inputs are not retained or logged.
    """
    prerequisites()
    if not isinstance(command, str) or not 1 <= len(command.encode()) <= 8192 or "\0" in command:
        raise Refusal("COMMAND_BOUND")
    integer(timeout_ms, 1, 86_400_000)
    process = group = evidence = None
    reader = writer = -1
    failure = None
    totals = {"stdout": 0, "stderr": 0}
    reserved = False
    try:
        with locked(claim):
            config, state = load(claim, token)
            owner_alive(claim)
            deadline = min(gate(config, state, retention), now_ns() + timeout_ms * 1_000_000)
            deadline_code = (
                "RETENTION_CLOSED"
                if retention and deadline == state["retention_deadline_ns"]
                else "WORKLOAD_TTL_EXPIRED"
                if not retention and deadline == config["deadline_ns"]
                else "COMMAND_DEADLINE"
            )
            if (controller and retention) or (download and not retention):
                raise Refusal("CONTROLLER_AFTER_WORKLOAD")
            number = state["commands"] + 1
            if number > MAX_COMMANDS:
                raise Refusal("COMMAND_COUNT")
            state["commands"] = number
            reserved = True  # Unknown fsync outcome must also revoke new workload.
            save(claim / "state.json", state)
            evidence = claim / "commands" / f"{number:03d}"
            evidence.mkdir(mode=0o700)
            fd = os.pidfd_open(os.getpid())
            try:
                save(
                    evidence / "wrapper.json",
                    {
                        "process": identity(os.getpid()),
                        "retention": retention,
                        "deadline_ns": deadline,
                        "deadline_code": deadline_code,
                    },
                    new=True,
                )
            finally:
                os.close(fd)
            prefix = "retention" if retention else "workload"
            parent = Path("/sys/fs/cgroup")
            if controller:
                bound = parse(read(claim / "deployment.json"))
                parent /= f"user.slice/user-{bound['controller_uid']}.slice"
                if (claim / "controller-started.json").exists():
                    raise Refusal("CONTROLLER_ALREADY_ATTEMPTED")
                save(claim / "controller-started.json", {"number": number}, new=True)
            group = parent / f"{prefix}-{config['token'][:16]}-{number}"
            group.mkdir()  # Missing delegation refuses; no process-group fallback.
            found = group.stat()
            save(
                evidence / "group.json",
                {
                    "cgroup": str(group),
                    "cgroup_dev": found.st_dev,
                    "cgroup_ino": found.st_ino,
                    "controller": controller,
                    "retention": retention,
                },
                new=True,
            )
            sync_dir(evidence.parent)
        reader, writer = os.pipe()
        process = subprocess.Popen(
            [
                sys.executable,
                "-IB",
                str(Path(__file__).resolve()),
                "child",
                str(claim),
                token,
                str(group),
                str(reader),
                str(int(controller)),
                str(deadline),
                command,
            ],
            stdin=sys.stdin.buffer,
            stdout=subprocess.PIPE,
            stderr=subprocess.PIPE,
            pass_fds=(reader,),
            close_fds=True,
            start_new_session=True,
        )
        os.close(reader)
        reader = -1
        while process.poll() is None and now_ns() < deadline:
            if process_cgroup(process.pid) == "/" + str(group.relative_to("/sys/fs/cgroup")):
                break
            time.sleep(0.005)
        else:
            raise Refusal("CHILD_GATE_UNAVAILABLE")
        fd = os.pidfd_open(process.pid)
        try:
            owner = identity(process.pid)
            save(
                evidence / "owner.json",
                {
                    "process": owner,
                    "controller": controller,
                    "retention": retention,
                    "command_sha256": hashlib.sha256(command.encode()).hexdigest(),
                    "deadline_ns": deadline,
                },
                new=True,
            )
            if now_ns() >= deadline:
                raise Refusal(deadline_code)
            owner_alive(claim)
            os.write(writer, b"G")
        finally:
            os.close(fd)
        os.close(writer)
        writer = -1
        with selectors.DefaultSelector() as selector:
            for stream, pipe in (("stdout", process.stdout), ("stderr", process.stderr)):
                os.set_blocking(pipe.fileno(), False)
                selector.register(pipe, selectors.EVENT_READ, stream)
            while selector.get_map():
                if now_ns() >= deadline:
                    raise Refusal(deadline_code)
                with locked(claim):
                    current_config, current_state = load(claim, token)
                    owner_alive(claim)
                    gate(current_config, current_state, retention)
                for key, _ in selector.select(0.05):
                    data = os.read(key.fd, 65_536)
                    if not data:
                        selector.unregister(key.fileobj)
                        continue
                    stream = key.data
                    totals[stream] += len(data)
                    limit = (
                        config["download_bytes"]
                        if download and stream == "stdout"
                        else config["output_bytes"]
                    )
                    if totals[stream] > limit:
                        raise Refusal("COMMAND_OUTPUT_BOUND")
                    destination = sys.stdout.buffer if stream == "stdout" else sys.stderr.buffer
                    write_output(destination.fileno(), data, deadline)
        code = process.wait(timeout=max(0.001, (deadline - now_ns()) / 1e9))
        if not group_empty(parse(read(evidence / "group.json"))):
            raise Refusal("COMMAND_DESCENDANTS_REMAIN")
        save(
            evidence / "result.json",
            {"exit": code, "failure": None, "streams": totals, "group_empty": True},
            new=True,
        )
        return code
    except BaseException as error:
        # Persist/cleanup operations are independent attempts. None may replace
        # the original error or prevent a later cancellation attempt.
        failure = str(error) if isinstance(error, Refusal) else "COMMAND_INTERRUPTED"
        if not re.fullmatch(r"[A-Z][A-Z0-9_]{0,95}", failure):
            failure = "COMMAND_INTERRUPTED"
        if reserved and not retention:
            with contextlib.suppress(OSError, ValueError, KeyError, subprocess.SubprocessError):
                cancel_owned(claim, token, failure)
        if evidence is not None:
            with contextlib.suppress(OSError, ValueError, KeyError):
                kill_group(parse(read(evidence / "group.json")))
        empty = False
        cleanup_deadline = now_ns() + 2_000_000_000
        while evidence is not None and now_ns() < cleanup_deadline:
            try:
                empty = group_empty(parse(read(evidence / "group.json")))
            except (OSError, ValueError, KeyError):
                break
            if empty:
                break
            time.sleep(0.01)
        if process is not None:
            with contextlib.suppress(subprocess.SubprocessError):
                process.wait(timeout=2)
        if evidence is not None:
            with contextlib.suppress(OSError, ValueError):
                save(
                    evidence / "result.json",
                    {"exit": None, "failure": failure, "streams": totals, "group_empty": empty},
                    new=True,
                )
        raise
    finally:
        for fd in (reader, writer):
            if fd >= 0:
                os.close(fd)
        if process is not None:
            process.stdout.close()
            process.stderr.close()
        if group is not None:
            # A populated cgroup cannot be removed. Failure retains its identity.
            with contextlib.suppress(OSError):
                group.rmdir()


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument(
        "operation",
        choices=(
            "probe",
            "claim",
            "watch",
            "heartbeat",
            "bind",
            "cancel",
            "retain",
            "final-stop",
            "status",
            "exec",
            "child",
        ),
    )
    parser.add_argument("args", nargs="*")
    ns = parser.parse_args()
    expected = {
        "probe": 0,
        "claim": 1,
        "watch": 2,
        "heartbeat": 2,
        "bind": 3,
        "cancel": 2,
        "retain": 2,
        "final-stop": 2,
        "status": 2,
        "exec": 5,
        "child": 7,
    }
    if len(ns.args) != expected[ns.operation]:
        raise Refusal("ARGUMENT_COUNT")
    if ns.operation == "probe":
        prerequisites()
        print(json.dumps({"boot": boot_id(), "mono_ns": now_ns()}))
        return 0
    claim = Path(ns.args[0])
    if ns.operation == "claim":
        claim_host(claim, parse(sys.stdin.buffer.read(MAX_JSON + 1)))
        return 0
    token = ns.args[1]
    if ns.operation == "watch":
        watch(claim, token)
    elif ns.operation == "heartbeat":
        heartbeat(claim, token)
    elif ns.operation == "bind":
        bind_descriptor(claim, token, ns.args[2])
    elif ns.operation == "cancel":
        cancel_owned(claim, token)
    elif ns.operation == "retain":
        cancel_owned(claim, token, None)
    elif ns.operation == "final-stop":
        final_stop(claim, token)
    elif ns.operation == "status":
        config, state = load(claim, token)
        live = False
        try:
            owner_alive(claim)
            live = True
        except (OSError, ValueError):
            pass
        print(
            json.dumps(
                {
                    "binding": {
                        key: config[key] for key in ("host", "lease", "trial", "run", "boot")
                    },
                    "state": state,
                    "owner_live": live,
                }
            )
        )
    elif ns.operation == "exec":
        if ns.args[3] not in ("workload", "controller", "retention", "download"):
            raise Refusal("COMMAND_LANE")
        return execute(
            claim,
            token,
            ns.args[4],
            int(ns.args[2]),
            controller=ns.args[3] == "controller",
            retention=ns.args[3] in ("retention", "download"),
            download=ns.args[3] == "download",
        )
    elif ns.operation == "child":
        # Per-file writes cannot exceed the campaign's retained-file ceiling.
        config, _ = load(claim, token)
        resource.setrlimit(resource.RLIMIT_FSIZE, (config["file_bytes"], config["file_bytes"]))
        child(
            claim,
            token,
            Path(ns.args[2]),
            int(ns.args[3]),
            ns.args[4] == "1",
            integer(int(ns.args[5]), 1, 2**63 - 1),
            ns.args[6],
        )
    return 0


if __name__ == "__main__":
    try:
        raise SystemExit(main())
    except (OSError, ValueError, KeyError, subprocess.SubprocessError):
        print("native-worker: control operation failed; claim retained", file=sys.stderr)
        raise SystemExit(125)
