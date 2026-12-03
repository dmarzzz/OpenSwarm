"""Shared pieces of the end-to-end journeys: the release binary, an evidence directory per test under
`$OPENSWARM_EVIDENCE_DIR/e2e/<test>/<stamp>/` (default `<repository>/.runs/rust-migration/evidence/<stamp>/`, never
`output/` in this source tree), and `openswarm run` as a user runs it.

A journey that executes no `openswarm run` proves nothing: on Linux the mandatory process journeys (rehearsal,
preflight, mock gateway) fail when they ran no workload, and a missing prerequisite is reported as a skip, never as a
pass."""

from __future__ import annotations

import json
import os
import platform
import shutil
import signal
import subprocess
import tempfile
import time
from collections.abc import Callable, Iterator
from dataclasses import dataclass
from pathlib import Path

import pytest

ROOT = Path(__file__).resolve().parents[2]
REPOSITORY = ROOT.parents[1]
MANDATORY_ON_LINUX = {"test_rehearsal", "test_preflight_blocks", "test_mock_gateway"}
# Every `openswarm run` a journey started: the workload counter the mandatory journeys are held to.
JOURNEYS: list[Path] = []
_SESSION_STAMP = time.strftime("%Y%m%dT%H%M%SZ", time.gmtime())


def evidence_root() -> Path:
    """`OPENSWARM_EVIDENCE_DIR`, else one stamped directory per session under the repository's `.runs/`."""
    given = os.environ.get("OPENSWARM_EVIDENCE_DIR")
    return Path(given) if given else REPOSITORY / ".runs" / "rust-migration" / "evidence" / _SESSION_STAMP


def apple_ready() -> bool:
    if platform.system() != "Darwin" or shutil.which("container") is None:
        return False
    if int(platform.mac_ver()[0].split(".")[0] or 0) < 26:
        return False
    return subprocess.run(["container", "system", "status"], capture_output=True).returncode == 0


def image_names() -> set[str]:
    out = subprocess.run(["container", "image", "ls", "--format", "json"], capture_output=True, check=True).stdout
    return {i["configuration"]["name"] for i in json.loads(out or b"[]")}


@pytest.fixture(scope="session")
def guest_image() -> Iterator[str]:
    """OPENSWARM_GUEST_IMAGE, or one built here for linux/arm64 and deleted afterwards with any base image pulled."""
    given = os.environ.get("OPENSWARM_GUEST_IMAGE")
    if given:
        yield given
        return
    tag = f"openswarm-guest:e2e-{time.strftime('%Y%m%dt%H%M%S')}"
    before = image_names()
    try:
        subprocess.run(["just", "guest-bins", "aarch64"], cwd=ROOT, check=True)
        subprocess.run(["scripts/build-guest.sh", "aarch64", tag], cwd=ROOT, check=True)
        yield tag
    finally:
        subprocess.run(["container", "image", "delete", tag], capture_output=True)
        pulled = sorted(n for n in image_names() - before if n.startswith("docker.io/library/debian"))
        if pulled:
            subprocess.run(["container", "image", "delete", *pulled], capture_output=True)


def target_dir() -> Path:
    return Path(os.environ.get("CARGO_TARGET_DIR") or ROOT / "target")


@pytest.fixture(scope="session")
def openswarm_bin() -> Path:
    """The release build (`OPENSWARM_BIN`, or `<target>/release/openswarm` with `swarm` beside it)."""
    exe = Path(os.environ.get("OPENSWARM_BIN") or target_dir() / "release" / "openswarm")
    if not exe.is_file() or not (exe.parent / "swarm").is_file():
        pytest.fail(f"{exe} and swarm beside it are missing: run the build-rust-sdk gate or `just e2e` (both build them)")
    return exe


@pytest.fixture
def evidence(request: pytest.FixtureRequest) -> Path:
    """`<evidence root>/e2e/<test>/<stamp>/`: everything a journey observed lands here."""
    name = request.node.name.removeprefix("test_").replace("_", "-")
    out = evidence_root() / "e2e" / name / time.strftime("%Y%m%dT%H%M%S")
    out.mkdir(parents=True)
    return out


@dataclass
class Run:
    """One `openswarm run`: its exit status, what it printed, and the run directory."""

    returncode: int
    stdout: str
    stderr: str
    dir: Path

    def json(self, name: str) -> dict:
        return json.loads((self.dir / name).read_text())

    def jsonl(self, name: str) -> list[dict]:
        p = self.dir / name
        return [json.loads(line) for line in p.read_text().splitlines() if line.strip()] if p.exists() else []

    def facts(self, kind: str) -> list[dict]:
        return [f for f in self.jsonl("facts.jsonl") if f.get("k") == kind]


@pytest.fixture
def run_spec(openswarm_bin: Path, evidence: Path) -> Callable[..., Run]:
    """Run a spec into `<evidence>/runs`, keep the command and its output beside it."""

    def go(spec: Path, *args: str, env: dict[str, str] | None = None, timeout: float = 900) -> Run:
        cmd = [str(openswarm_bin), "run", str(spec), "--runs", str(evidence / "runs"), *args]
        envs = "".join(f"{k}={v}\n" for k, v in (env or {}).items())
        (evidence / "command.txt").write_text(" ".join(cmd) + "\n" + envs)
        JOURNEYS.append(evidence)
        code, out, err, ended = run_group(cmd, timeout, env={**os.environ, **(env or {})}, cwd=evidence)
        (evidence / "stdout.txt").write_text(out)
        (evidence / "stderr.txt").write_text(err)
        assert ended == "exited", f"openswarm run {ended}: {err[-2000:]}"
        lines = out.splitlines()
        assert lines, f"openswarm run printed nothing (exit {code}): {err[-2000:]}"
        run = Run(code, out, err, Path(lines[0]))
        assert run.dir.is_dir() and run.dir.parent == (evidence / "runs").resolve(), lines[0]
        return run

    return go


def group_alive(pgid: int) -> bool:
    """Whether any member of the process group remains (kill(-pgid, 0) says ESRCH once it is empty)."""
    try:
        os.killpg(pgid, 0)
    except ProcessLookupError:
        return False
    except PermissionError:
        return True
    return True


def end_group(proc: subprocess.Popen, grace: float) -> str:
    """SIGTERM the whole process group, poll the group (not the leader) for a bounded time, SIGKILL what remains,
    reap the leader and read back that nothing is left: an `openswarm run` that times out leaves no agent behind."""
    pgid = proc.pid
    signal_denied = False
    for sig, wait in ((signal.SIGTERM, grace), (signal.SIGKILL, 10.0)):
        proc.poll()  # reap an exited leader so a zombie does not count as a member
        if not group_alive(pgid):
            break
        try:
            os.killpg(pgid, sig)
        except ProcessLookupError:
            break
        except PermissionError:
            # Signal denial cannot establish cleanup. Only bounded readback of
            # an absent group permits success; a surviving group still fails.
            signal_denied = True
        deadline = time.monotonic() + wait
        while time.monotonic() < deadline:
            proc.poll()
            if not group_alive(pgid):
                break
            time.sleep(0.05)
    try:
        proc.wait(timeout=10)
    except subprocess.TimeoutExpired:
        return f"leader {pgid} not reaped"
    if group_alive(pgid):
        if signal_denied:
            return f"members of process group {pgid} remain; signal permission denied"
        return f"members of process group {pgid} survive SIGKILL"
    return f"terminated; no member of process group {pgid} remains"


def run_group(cmd: list[str], timeout: float, env: dict[str, str], cwd: Path, grace: float = 20.0):
    """Run a command in its own session, capturing both streams; on timeout end its whole group. Returns
    (exit code, stdout, stderr, "exited" or how the timeout ended).

    Limitation: only the command's own process group is owned here. `openswarm run` starts its host services and
    every process-provider runner in process groups of their own, which this kill cannot reach if the CLI is ended
    before its graceful shutdown; the run's recorded stop proofs (manifest.json `stops`, `hostStops`) are the only
    evidence those are gone (see src/migration/check.py teardown_proof)."""
    with tempfile.TemporaryFile() as out, tempfile.TemporaryFile() as err:
        proc = subprocess.Popen(cmd, env=env, cwd=cwd, stdout=out, stderr=err, start_new_session=True)
        ended = "interrupted"
        try:
            proc.wait(timeout=timeout)
            ended = "exited"
        except subprocess.TimeoutExpired:
            ended = f"exceeded {timeout:.0f}s; " + end_group(proc, grace)
        finally:
            # Independent of the leader: an interruption, or an exit that left agents in the group, ends the whole
            # group; a clean-looking exit with survivors is reported as such, never as "exited".
            proc.poll()
            if group_alive(proc.pid):
                leftover = end_group(proc, 0.0)
                if ended == "exited":
                    ended = f"exited but left processes in its group; {leftover}"
        out.seek(0)
        err.seek(0)
        return proc.returncode, out.read().decode(errors="replace"), err.read().decode(errors="replace"), ended


@pytest.hookimpl(wrapper=True)
def pytest_runtest_call(item: pytest.Item) -> Iterator[None]:
    """A mandatory Linux journey that started no `openswarm run` is a failure, not a pass."""
    before = len(JOURNEYS)
    yield
    if platform.system() == "Linux" and item.name in MANDATORY_ON_LINUX and len(JOURNEYS) == before:
        pytest.fail(f"{item.name} is mandatory on Linux and executed no workload")


def write_summary(evidence: Path, **observed: object) -> None:
    """What the journey observed, next to the run directory."""
    (evidence / "summary.json").write_text(json.dumps(observed, indent=2, default=str) + "\n")
