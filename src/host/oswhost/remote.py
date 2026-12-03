"""Remote execution over SSH with a pinned host key, and a scripted fake for tests.

Every SSH call uses the run's own `ssh_config`: dedicated identities, `IdentitiesOnly`, the
pre-generated host key in `known_hosts`, `StrictHostKeyChecking yes`. Secret bytes travel only
on stdin, never in a command line, environment or log.
"""
from __future__ import annotations

import re
import time
import subprocess
from dataclasses import dataclass, field
from pathlib import Path

from .core import Refusal


@dataclass
class Result:
    rc: int
    out: bytes = b""
    err: bytes = b""

    @property
    def text(self) -> str:
        return self.out.decode(errors="replace")


def split_host(target: str):
    """`root@203.0.113.7` -> ("root", "203.0.113.7"). Only root bootstraps a native host."""
    user, sep, addr = target.partition("@")
    if not sep or not user or not re.fullmatch(r"[A-Za-z0-9.:-]+", addr):
        raise Refusal("bad-input", "--host must be user@address")
    if user != "root":
        raise Refusal("bad-input", "--host must name root: registration and sealing run as root "
                      "(RUST_NATIVE_CONTROLLER.md); the controller gets its own nonroot identity")
    return user, addr


def host_key_pinned(known_hosts: Path, addr: str) -> bool:
    out = subprocess.run(["ssh-keygen", "-F", addr, "-f", str(known_hosts)], capture_output=True)
    return out.returncode == 0 and bool(out.stdout.strip())


def write_ssh_config(run) -> Path:
    """Two aliases for one host: root (operator-supplied key) and the run's nonroot controller."""
    c = run.config
    _, addr = split_host(c["host"])
    alias = f"osw-{run.id}"
    text = "\n".join([
        f"# openswarm-host {run.id}: pinned host key, dedicated identities, no agent forwarding",
        f"Host {alias} {alias}-controller",
        f"  HostName {addr}",
        f"  Port {c.get('port', 22)}",
        f"  UserKnownHostsFile {c['known_hosts']}",
        "  GlobalKnownHostsFile /dev/null",
        "  StrictHostKeyChecking yes",
        "  IdentitiesOnly yes",
        "  ForwardAgent no",
        "  ServerAliveInterval 15",
        "  ServerAliveCountMax 4",
        "  ConnectTimeout 15",
        f"Host {alias}",
        "  User root",
        f"  IdentityFile {c['identity']}",
        f"Host {alias}-controller",
        "  User openswarm-controller",
        f"  IdentityFile {run.keys / 'controller_ed25519'}",
        "",
    ])
    path = run.root / "ssh_config"
    path.write_text(text)
    path.chmod(0o600)
    return path


class SSH:
    """SSH to one alias of an ssh_config: a run's (`run`, `user`) or an explicit (`config`, `alias`)."""

    profile_transport = "ssh"

    def __init__(self, run=None, user: str = "root", config: Path = None, alias: str = None):
        if run is not None:
            config = run.root / "ssh_config"
            alias = f"osw-{run.id}" + ("" if user == "root" else "-controller")
        self.config, self.alias = Path(config), alias
        if not self.config.exists():
            raise Refusal("missing-prerequisite", "no ssh_config; run `setup` first")

    def _ssh(self):
        return ["ssh", "-F", str(self.config), "-o", "BatchMode=yes", self.alias]

    def run(self, command: str, stdin: bytes = None, timeout: float = 600, stdin_path: Path = None) -> Result:
        """Run one shell command. Pass secrets with `stdin_path` so they never enter memory logs."""
        try:
            if stdin_path is not None:
                with open(stdin_path, "rb") as source:
                    proc = subprocess.run(self._ssh() + [command], stdin=source,
                                          capture_output=True, timeout=timeout)
            else:
                proc = subprocess.run(self._ssh() + [command], input=stdin or b"",
                                      capture_output=True, timeout=timeout)
        except subprocess.TimeoutExpired:
            return Result(124, b"", f"timed out after {timeout}s".encode())
        return Result(proc.returncode, proc.stdout, proc.stderr[-65536:])

    def push_tree(self, local: Path, remote: str, timeout: float = 3600) -> Result:
        """rsync a directory; ownership becomes the remote user's (root), modes are preserved."""
        rsh = f"ssh -F {self.config} -o BatchMode=yes"
        proc = subprocess.run(["rsync", "-a", "--no-owner", "--no-group", "--delete", "--checksum",
                               "-e", rsh, f"{local}/", f"{self.alias}:{remote}/"],
                              capture_output=True, timeout=timeout)
        return Result(proc.returncode, proc.stdout, proc.stderr[-65536:])

    def pull_tree(self, remote: str, local: Path, timeout: float = 3600) -> Result:
        rsh = f"ssh -F {self.config} -o BatchMode=yes"
        proc = subprocess.run(["rsync", "-a", "--no-owner", "--no-group", "--checksum", "-e", rsh,
                               f"{self.alias}:{remote}/", f"{local}/"], capture_output=True, timeout=timeout)
        return Result(proc.returncode, proc.stdout, proc.stderr[-65536:])

    def fetch(self, remote: str, local: Path, timeout: float = 3600) -> Result:
        return _fetch(self._ssh() + [f"cat -- {quote(remote)}"], local, timeout)


def _fetch(argv: list, local: Path, timeout: float) -> Result:
    """Copy a remote file's bytes into a new local file. A timeout is exit 124, like `run`; a failed or timed-out
    copy removes its own partial file, so a later rotation never keeps it as if it were a whole archive."""
    try:
        with open(local, "xb") as sink:
            proc = subprocess.run(argv, stdout=sink, stderr=subprocess.PIPE, timeout=timeout)
    except subprocess.TimeoutExpired:
        Path(local).unlink(missing_ok=True)
        return Result(124, b"", f"timed out after {timeout}s".encode())
    if proc.returncode != 0:
        Path(local).unlink(missing_ok=True)
    return Result(proc.returncode, b"", proc.stderr[-65536:])


def quote(value: str) -> str:
    if re.fullmatch(r"[A-Za-z0-9_./=:@%+-]+", value):
        return value
    return "'" + value.replace("'", "'\\''") + "'"


@dataclass
class Call:
    user: str
    command: str
    stdin_bytes: int
    stdin_path: str = None


CONTROLLER_USER = "openswarm-controller"


class Local:
    """The host is this machine (`--host local`): commands run here, as root or, for the controller, as its nonroot
    user through `runuser`; files are copied. Same contract as `SSH`; no SSH, host key or controller key needed."""

    profile_transport = "local"

    def __init__(self, user: str = "root"):
        self.user = user

    def _argv(self, command: str) -> list:
        if self.user == "root":
            return ["bash", "-c", command]
        return ["runuser", "-u", CONTROLLER_USER, "--", "bash", "-c", command]

    def run(self, command: str, stdin: bytes = None, timeout: float = 600, stdin_path: Path = None) -> Result:
        try:
            if stdin_path is not None:
                with open(stdin_path, "rb") as source:
                    proc = subprocess.run(self._argv(command), stdin=source, capture_output=True, timeout=timeout)
            else:
                proc = subprocess.run(self._argv(command), input=stdin or b"", capture_output=True, timeout=timeout)
        except subprocess.TimeoutExpired:
            return Result(124, b"", f"timed out after {timeout}s".encode())
        return Result(proc.returncode, proc.stdout, proc.stderr[-65536:])

    def push_tree(self, local: Path, remote: str, timeout: float = 3600) -> Result:
        return self.run(f"mkdir -p {quote(remote)} && cp -a {quote(str(local))}/. {quote(remote)}/", timeout=timeout)

    def pull_tree(self, remote: str, local: Path, timeout: float = 3600) -> Result:
        Path(local).mkdir(parents=True, exist_ok=True)
        return self.run(f"cp -a {quote(remote)}/. {quote(str(local))}/", timeout=timeout)

    def fetch(self, remote: str, local: Path, timeout: float = 3600) -> Result:
        return _fetch(self._argv(f"cat -- {quote(remote)}"), local, timeout)


class Retrying:
    """A remote whose SSH transport failures (exit 255: a dropped connection or a banner timeout, common from a
    controller on a changing network) are retried a few times. Only for idempotent or resumable commands; any
    other exit is the command's own answer and is returned as is."""

    def __init__(self, remote, sleep, attempts: int = 4, pause: float = 15, until: float | None = None,
                 wall=time.time):
        self.remote, self.sleep, self.attempts, self.pause = remote, sleep, attempts, pause
        self.until, self.wall = until, wall  # no retry once the wall clock passes `until` (a lease's cut)

    def run(self, cmd, **kw):
        for attempt in range(1, self.attempts + 1):
            if self.until is not None:
                # each attempt's own timeout ends near the cut (at least 30 s), so a retry cannot overshoot it by a
                # whole timeout
                kw["timeout"] = max(30.0, min(float(kw.get("timeout", 600)), self.until - self.wall()))
            result = self.remote.run(cmd, **kw)
            if result.rc != 255 or attempt == self.attempts or (self.until is not None and self.wall() > self.until):
                return result
            self.sleep(self.pause)

    def __getattr__(self, name):
        return getattr(self.remote, name)


# A locked launch's own exit codes, each refused as 125 with its reason (the controller is never relaunched).
LAUNCH_BUSY, LAUNCH_NO_LOCK, LAUNCH_RECOVERED = 75, 76, 77
LAUNCH_REFUSED = {
    LAUNCH_BUSY: "not started: the start lock stayed held for 30 s and no controller pid is alive",
    LAUNCH_NO_LOCK: "not started: the start lock could not be opened (no evidence directory, or not a regular file)",
    LAUNCH_RECOVERED: "not started: the run was recovered (controller-run.rc.recovered exists)",
}


def locked_launch(command: str, rc_path: str, log_path: str) -> str:
    """The POSIX shell (dash and bash) that starts the run's controller under its start lock, `<rc>.lock`.

    1. The evidence directory and a regular, readable, unlinked lock file must exist; otherwise LAUNCH_NO_LOCK.
       They are checked before `exec 9<` because dash exits 2 on a failed `exec` redirection, before `|| exit`
       runs; only a file changed between the check and the `exec` still exits 2. (`command exec` would avoid that,
       but bash 3.2 then spins at exit.)
    2. `flock -w 30` on fd 9. Busy or not, a resend after a dropped SSH session must never start a second
       controller: an existing exit code, or a `.started` pid that is alive, exits 0 without launching, and the
       caller polls the same run. The pid must be digits only, so `-1` or `0` cannot make a launch skip. Only
       then a busy lock is LAUNCH_BUSY, and `<rc>.recovered` (written by `recover`
       under the lock) is LAUNCH_RECOVERED.
    3. The wrapper (`sh -c`) inherits fd 9 and holds the lock until it has written the exit code; the command runs
       in a subshell that closes fd 9 first (`exec 9<&-`), so a child the controller leaves behind never keeps the
       lock. Not a redirection on a brace group: bash 3.2 saves the descriptor it closes there as fd 10, and a child
       inherits that copy and the lock with it."""
    if "'" in command:
        raise ValueError("detached commands are single-quoted on the host")
    lock, started = f"{rc_path}.lock", f"{rc_path}.started"
    directory = rc_path.rsplit("/", 1)[0] or "/"
    return (f"[ -d {directory} ] || exit {LAUNCH_NO_LOCK}; "
            f"if [ -e {lock} ] || [ -L {lock} ]; then "
            f"{{ [ -f {lock} ] && [ ! -L {lock} ]; }} || exit {LAUNCH_NO_LOCK}; "
            f"else : >> {lock} || exit {LAUNCH_NO_LOCK}; fi; "
            f"[ -r {lock} ] || exit {LAUNCH_NO_LOCK}; exec 9< {lock} || exit {LAUNCH_NO_LOCK}; "
            f"flock -w 30 9; got=$?; "
            f"if [ -e {rc_path} ]; then exit 0; fi; "
            f"if [ -f {started} ] && [ ! -L {started} ]; then p=$(head -c 32 {started}); "
            f"case $p in ''|*[!0-9]*) ;; *) if kill -0 \"$p\" 2>/dev/null; then exit 0; fi ;; esac; fi; "
            f"[ $got -eq 0 ] || exit {LAUNCH_BUSY}; "
            f"if [ -e {rc_path}.recovered ]; then exit {LAUNCH_RECOVERED}; fi; "
            f"rm -f {rc_path} {started}; setsid nohup sh -c '(exec 9<&-; {command}) > {log_path} 2>&1; "
            f"echo $? > {rc_path}.tmp; mv {rc_path}.tmp {rc_path}' < /dev/null > /dev/null 2>&1 & "
            f"echo $! > {started}")


def detached(remote, command: str, rc_path: str, log_path: str, sleep, deadline_s: float,
             restart_if_dead: bool, poll_s: float = 30, clock=time.monotonic, *,
             profile_start: bool = False, lock: bool = False, wall_deadline: float | None = None,
             wall=time.time, before_launch=None) -> Result:
    """Run `command` on the host so that it outlives this SSH session (`setsid nohup`), then poll its exit code
    with short calls. A long step held in one SSH session dies with the session; this one survives a dropped
    controller connection. On a rerun: a command still running is polled, not started again; one that died
    without an exit code is restarted only if `restart_if_dead` (a resumable build), else refused. `command` must
    not contain a single quote. Returns the command's exit code and the tail of its log.

    `lock` (the run's controller): `locked_launch` takes `<rc>.lock` before it starts, and its wrapper holds the lock
    until the command's exit code is written. `recover` takes the same lock around its ownership check and stop,
    so a controller cannot start between them, nor after a recovery stopped the run's units.

    `profile_start` requires a label-aware transport: only the initial state query and launch receive
    fixed execute labels. Polls and log retrieval never consume diagnostic capacity. The default
    transport API and retry/launch behavior are unchanged.

    `wall_deadline` (unix seconds, a leased host's controller cut): also give up with 124 once `wall()` passes it.
    `deadline_s` runs on `clock`, the monotonic clock, which stops while a Mac sleeps; a lease's TTL does not, so
    every poll reads the wall clock too. `before_launch`, when given, is called only when this call is about to
    start the command (state `new`), never when it polls one already running: it may refuse the launch."""
    if "'" in command:
        raise ValueError("detached commands are single-quoted on the host")

    def bound() -> dict:
        # with a wall deadline every SSH call ends near it (at least 30 s, at most the 600 s default), so a stalled
        # poll cannot return long after the cut. A timeout ends only the local SSH client: the detached command on
        # the host keeps running, and the cut path kills it
        if wall_deadline is None:
            return {}
        return {"timeout": max(30.0, min(600.0, wall_deadline - wall()))}
    state = remote.run(f"if [ -e {rc_path} ]; then echo done; elif [ -e {rc_path}.started ] && "
                       f"p=$(cat {rc_path}.started) && case $p in ''|*[!0-9]*) false;; esac && "
                       f"kill -0 \"$p\" 2>/dev/null; then echo running; "
                       f"elif [ -e {rc_path}.started ]; then echo dead; else echo new; fi",
                       **({"operation": "execute.detached-state"} if profile_start else {}), **bound()).text.strip()
    if state == "dead" and not restart_if_dead:
        return Result(125, b"", b"the detached command died without an exit code; not restarting it")
    if state != "running" and not (state == "done" and not restart_if_dead):
        if before_launch is not None:
            before_launch()
        if lock:
            launch = locked_launch(command, rc_path, log_path)
        else:
            launch = (f"rm -f {rc_path} {rc_path}.started; setsid nohup sh -c '{command} > {log_path} 2>&1; "
                      f"echo $? > {rc_path}.tmp; mv {rc_path}.tmp {rc_path}' < /dev/null > /dev/null 2>&1 & "
                      f"echo $! > {rc_path}.started")
        started = remote.run(launch, **({"operation": "execute.detached-start"} if profile_start else {}), **bound())
        if started.rc in LAUNCH_REFUSED:
            return Result(125, b"", LAUNCH_REFUSED[started.rc].encode())
        if started.rc != 0:
            return started
    end = clock() + deadline_s
    while True:
        rc = remote.run(f"cat {rc_path} 2>/dev/null", **bound())
        if rc.rc == 0 and rc.text.strip().lstrip("-").isdigit():
            code = int(rc.text.strip())
            break
        if clock() > end:
            return Result(124, b"", f"no exit code after {deadline_s}s".encode())
        if wall_deadline is not None and wall() > wall_deadline:
            return Result(124, b"", f"no exit code by the lease's cut ({wall_deadline:.0f})".encode())
        sleep(poll_s)
    tail = remote.run(f"tail -c 65536 {log_path}", **bound())
    return Result(code, tail.out, tail.err)


@dataclass
class FakeWorker:
    """Scripted worker shared by every FakeRemote of one run.

    `handlers` is a list of (regex, response) where response is a Result or a callable taking
    (command, stdin bytes) and returning one. The first match wins; unmatched commands succeed
    with empty output. `files` maps remote paths to bytes for `fetch`.
    """
    handlers: list = field(default_factory=list)
    calls: list = field(default_factory=list)
    files: dict = field(default_factory=dict)
    received: dict = field(default_factory=dict)
    trees: dict = field(default_factory=dict)

    def respond(self, command, data):
        for pattern, response in self.handlers:
            if re.search(pattern, command):
                return response(command, data) if callable(response) else response
        return Result(0)


class FakeRemote:
    profile_transport = "simulated"

    def __init__(self, worker: FakeWorker, user: str = "root"):
        self.worker, self.user = worker, user

    def run(self, command, stdin=None, timeout=600, stdin_path=None):
        data = Path(stdin_path).read_bytes() if stdin_path else (stdin or b"")
        self.worker.calls.append(Call(self.user, command, len(data), str(stdin_path) if stdin_path else None))
        target = re.search(r"cat > (\S+)", command)
        if target and data:
            self.worker.received[target.group(1)] = data
        return self.worker.respond(command, data)

    def push_tree(self, local, remote, timeout=3600):
        self.worker.calls.append(Call(self.user, f"rsync {local} -> {remote}", 0))
        return self.worker.respond(f"rsync {remote}", b"")

    def pull_tree(self, remote, local, timeout=3600):
        self.worker.calls.append(Call(self.user, f"rsync {remote} -> {local}", 0))
        source = self.worker.trees.get(remote)
        if source is None:
            return Result(1, b"", b"no such tree")
        import shutil
        shutil.copytree(source, local)
        return Result(0)

    def fetch(self, remote, local, timeout=3600):
        self.worker.calls.append(Call(self.user, f"fetch {remote}", 0))
        if remote not in self.worker.files:
            return Result(1, b"", b"no such file")
        with open(local, "xb") as sink:
            sink.write(self.worker.files[remote])
        return Result(0)
