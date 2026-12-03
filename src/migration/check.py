"""Import integrity and trusted-process rehearsal checks for the Rust migration.

``verify`` proves ``src/rust/`` is exactly the recorded donor snapshot
(``src/docs/imports/claude.json``, immutable), overlaid by the separately pinned
supplemental manifest (``claude-t12.json``, when present), plus the canonical
adaptations in ``claude-local.json``: files adapted in place, added, removed or
moved, each with its original digest and a reason. Every expected file must
exist with its SHA-256 and mode, a removed or moved original must be gone,
nothing unlisted may be there, and no symlink or path escape is accepted.
``adopt`` records an adaptation. ``rehearsal`` runs the three- and fifty-agent
``process`` journeys of the built binary against the mock gateway: an explicitly
unsandboxed trusted rehearsal of the world, edge, record and replay semantics,
never a security result. Every attempt, failed or not, leaves its command and
output under the evidence directory.

Development tooling, stdlib only, Python 3.9+. No model is invoked.
"""

from __future__ import annotations

import argparse
import hashlib
import json
import os
from pathlib import Path, PurePosixPath
import re
import shutil
import shlex
import signal
import stat
import subprocess
import sys
import time
from typing import Optional


ROOT = Path(__file__).resolve().parents[2]
IMPORT = "src/rust"
MANIFEST = "src/docs/imports/claude.json"
SUPPLEMENT = "src/docs/imports/claude-t12.json"
LOCAL = "src/docs/imports/claude-local.json"
MODES = {"100644", "100755"}
KINDS = {"adapted", "added", "removed", "moved"}
REHEARSAL_LABEL = "UNSANDBOXED TRUSTED REHEARSAL (sandbox.kind = process): semantics only, no isolation claim"
SHUTDOWN_GRACE_S = 20.0


class CheckError(Exception):
    """A refused tree or a failed journey; the message is the reason."""


def sha256_file(path: Path) -> str:
    digest = hashlib.sha256()
    with path.open("rb") as stream:
        for chunk in iter(lambda: stream.read(1 << 20), b""):
            digest.update(chunk)
    return digest.hexdigest()


def git_mode(path: Path) -> str:
    return "100755" if stat.S_IMODE(path.lstat().st_mode) & 0o111 else "100644"


def safe_path(text: object) -> str:
    """A relative POSIX path under src/rust with no escape, or a refusal."""
    if not isinstance(text, str) or not text or "\\" in text or "\0" in text:
        raise CheckError(f"unsafe manifest path: {text!r}")
    parts = PurePosixPath(text).parts
    if text.startswith("/") or any(part in {".", "..", ".git"} for part in parts):
        raise CheckError(f"unsafe manifest path: {text}")
    if not text.startswith(IMPORT + "/") or len(parts) < 3:
        raise CheckError(f"manifest path outside {IMPORT}/: {text}")
    return text


def load_json(path: Path) -> dict:
    if path.is_symlink():
        raise CheckError(f"{path} is a symlink")
    try:
        data = json.loads(path.read_bytes())
    except (OSError, ValueError) as exc:
        raise CheckError(f"{path}: {exc}") from exc
    if not isinstance(data, dict) or data.get("schema") != 1 or not isinstance(data.get("files"), list):
        raise CheckError(f"{path}: not a schema 1 manifest with a files list")
    return data


def digest_entry(label: str, entry: dict, path: str) -> dict:
    if entry.get("mode") not in MODES or not isinstance(entry.get("sha256"), str) or len(entry["sha256"]) != 64:
        raise CheckError(f"{label}: {path} lacks a mode or sha256")
    return {"sha256": entry["sha256"], "mode": entry["mode"]}


def manifest_files(label: str, manifest: dict, expected: dict, origin: str) -> int:
    """Overlay one donor manifest's files (destination, sha256, mode) onto the expected tree."""
    seen = set()
    for entry in manifest["files"]:
        path = safe_path(entry.get("destination"))
        if path in seen:
            raise CheckError(f"{label}: duplicate destination {path}")
        seen.add(path)
        expected[path] = dict(digest_entry(label, entry, path), origin=origin)
    return len(seen)


def apply_local(local: dict, expected: dict) -> dict:
    """Apply the local inventory: adapted, added, removed and moved files, each with its reason."""
    counts = {kind: 0 for kind in sorted(KINDS)}
    seen = set()
    for entry in local["files"]:
        path = safe_path(entry.get("path"))
        kind = entry.get("kind")
        reason = entry.get("reason")
        if kind not in KINDS:
            raise CheckError(f"{LOCAL}: {path} has kind {kind!r}, not one of {sorted(KINDS)}")
        if not isinstance(reason, str) or not reason.strip():
            raise CheckError(f"{LOCAL}: {path} ({kind}) needs a reason")
        if path in seen:
            raise CheckError(f"{LOCAL}: duplicate path {path}")
        seen.add(path)
        original = expected.get(path)
        if kind == "added":
            if original is not None:
                raise CheckError(f"{LOCAL}: {path} is a donor file; record it as adapted, removed or moved")
            expected[path] = dict(digest_entry(LOCAL, entry, path), origin="added")
            counts[kind] += 1
            continue
        if original is None:
            raise CheckError(f"{LOCAL}: {path} ({kind}) is not a donor file")
        if entry.get("original_sha256") != original["sha256"]:
            raise CheckError(f"{LOCAL}: {path} ({kind}) records original digest {entry.get('original_sha256')}, "
                             f"the donor manifests say {original['sha256']}")
        if kind == "adapted":
            current = digest_entry(LOCAL, entry, path)
            if (current["sha256"], current["mode"]) == (original["sha256"], original["mode"]):
                raise CheckError(f"{LOCAL}: {path} is identical to the donor file; drop the entry")
            expected[path] = dict(current, origin="adapted")
        elif kind == "removed":
            expected[path] = {"origin": "removed", "absent": True}
        else:
            destination = safe_path(entry.get("to"))
            if destination == path:
                raise CheckError(f"{LOCAL}: {path} moved onto itself")
            if destination in expected and not expected[destination].get("absent"):
                raise CheckError(f"{LOCAL}: {path} moved onto an expected file {destination}")
            expected[path] = {"origin": "moved", "absent": True, "to": destination}
            expected[destination] = dict(digest_entry(LOCAL, entry, destination), origin="moved", moved_from=path)
        counts[kind] += 1
    return counts


def walk_import(root: Path) -> set:
    """Every regular file under src/rust as a relative POSIX path; a symlink anywhere refuses the tree."""
    base = root / IMPORT
    if base.is_symlink() or not base.is_dir():
        raise CheckError(f"{IMPORT} is missing or a symlink")
    found = set()
    for directory, names, files in os.walk(base):
        here = Path(directory)
        for name in names:
            if (here / name).is_symlink():
                raise CheckError(f"symlink refused: {(here / name).relative_to(root).as_posix()}")
        for name in files:
            path = here / name
            if path.is_symlink():
                raise CheckError(f"symlink refused: {path.relative_to(root).as_posix()}")
            if not stat.S_ISREG(path.lstat().st_mode):
                raise CheckError(f"not a regular file: {path.relative_to(root).as_posix()}")
            found.add(path.relative_to(root).as_posix())
    return found


def verify(root: Path) -> dict:
    manifest_path, supplement_path, local_path = root / MANIFEST, root / SUPPLEMENT, root / LOCAL
    manifest = load_json(manifest_path)
    commit = manifest.get("commit")
    if not isinstance(commit, str) or len(commit) != 40:
        raise CheckError(f"{MANIFEST}: no full donor commit")
    expected: dict = {}
    donor_files = manifest_files(MANIFEST, manifest, expected, "donor")
    supplement = None
    supplement_files = 0
    if supplement_path.exists() or supplement_path.is_symlink():
        supplement = load_json(supplement_path)
        supplement_files = manifest_files(SUPPLEMENT, supplement, expected, "donor-t12")
    local = None
    counts = {kind: 0 for kind in sorted(KINDS)}
    if local_path.exists() or local_path.is_symlink():
        local = load_json(local_path)
        if local.get("donor") != commit:
            raise CheckError(f"{LOCAL}: records adaptations of donor {local.get('donor')}, manifest is {commit}")
        counts = apply_local(local, expected)
    found = walk_import(root)
    present = {path for path, entry in expected.items() if not entry.get("absent")}
    problems = []
    for path in sorted(present - found):
        problems.append(f"missing: {path} ({expected[path]['origin']})")
    for path in sorted(found - present):
        if expected.get(path, {}).get("absent"):
            problems.append(f"present: {path} is recorded as {expected[path]['origin']} but still exists")
        else:
            problems.append(f"unlisted: {path} (record it with check.py adopt, or remove it)")
    for path in sorted(found & present):
        file = root / path
        actual = sha256_file(file)
        if actual != expected[path]["sha256"]:
            problems.append(f"changed: {path} ({expected[path]['origin']} sha256 {expected[path]['sha256'][:12]}…)")
        if git_mode(file) != expected[path]["mode"]:
            problems.append(f"mode: {path} is {git_mode(file)}, recorded {expected[path]['mode']}")
    if problems:
        raise CheckError("import integrity failed:\n  " + "\n  ".join(problems))
    return {
        "schema": 1,
        "check": "import-integrity",
        "donor_repository": manifest.get("repository"),
        "donor_commit": commit,
        "donor_tree": manifest.get("tree"),
        "donor_files": donor_files,
        "manifest_sha256": sha256_file(manifest_path),
        "supplement_commit": supplement.get("commit") if supplement else None,
        "supplement_files": supplement_files,
        "supplement_sha256": sha256_file(supplement_path) if supplement else None,
        "local": counts,
        "local_sha256": sha256_file(local_path) if local is not None else None,
        "verified_files": len(found),
        "checked_unix": time.time(),
        "ok": True,
    }


def donor_expected(root: Path) -> tuple:
    manifest = load_json(root / MANIFEST)
    expected: dict = {}
    manifest_files(MANIFEST, manifest, expected, "donor")
    if (root / SUPPLEMENT).exists():
        manifest_files(SUPPLEMENT, load_json(root / SUPPLEMENT), expected, "donor-t12")
    return manifest["commit"], expected


def relative(root: Path, raw: str) -> str:
    file = Path(raw)
    file = file if file.is_absolute() else Path.cwd() / file
    try:
        return safe_path(file.resolve().relative_to(root.resolve()).as_posix())
    except ValueError as exc:
        raise CheckError(f"{raw} is outside the repository") from exc


def adopt(root: Path, reason: str, paths: list, removed: list, moved: Optional[list]) -> dict:
    """Record adaptations under src/rust in claude-local.json: current bytes, original digest and the reason."""
    if not reason.strip():
        raise CheckError("every adaptation needs --reason")
    commit, donor = donor_expected(root)
    local_path = root / LOCAL
    local = load_json(local_path) if local_path.exists() else {"schema": 1, "donor": commit, "files": []}
    if local.get("donor") != commit:
        raise CheckError(f"{LOCAL} belongs to donor {local.get('donor')}")
    entries = {safe_path(e.get("path")): e for e in local["files"]}

    def current(path: str) -> dict:
        file = root / path
        if file.is_symlink() or not file.is_file():
            raise CheckError(f"{path} is not a regular file")
        return {"sha256": sha256_file(file), "mode": git_mode(file), "size": file.stat().st_size}

    for raw in paths:
        path = relative(root, raw)
        now = current(path)
        if path in donor:
            if (now["sha256"], now["mode"]) == (donor[path]["sha256"], donor[path]["mode"]):
                entries.pop(path, None)
                continue
            entries[path] = dict(path=path, kind="adapted", original_sha256=donor[path]["sha256"], reason=reason, **now)
        else:
            entries[path] = dict(path=path, kind="added", reason=reason, **now)
    for raw in removed:
        path = safe_path(raw)
        if path not in donor:
            raise CheckError(f"{path} is not a donor file; an added file is simply deleted")
        if (root / path).exists():
            raise CheckError(f"{path} still exists; delete it before recording its removal")
        entries[path] = {"path": path, "kind": "removed", "original_sha256": donor[path]["sha256"], "reason": reason}
    if moved:
        source, destination = safe_path(moved[0]), relative(root, moved[1])
        if source not in donor:
            raise CheckError(f"{source} is not a donor file")
        if (root / source).exists():
            raise CheckError(f"{source} still exists; move it before recording the move")
        entries[source] = dict(path=source, kind="moved", to=destination, original_sha256=donor[source]["sha256"],
                               reason=reason, **current(destination))
    local["files"] = [entries[path] for path in sorted(entries)]
    local_path.parent.mkdir(parents=True, exist_ok=True)
    local_path.write_text(json.dumps(local, indent=2, sort_keys=True) + "\n")
    return local


# --- trusted-process rehearsal -------------------------------------------------


def evidence_root() -> Path:
    given = os.environ.get("OPENSWARM_EVIDENCE_DIR")
    stamp = time.strftime("%Y%m%dT%H%M%SZ", time.gmtime())
    return Path(given) if given else ROOT / ".runs" / "rust-migration" / "evidence" / stamp


def source_digest(root: Path) -> str:
    """The gate runner's source digest (src/smithers/gate.py, loaded by path), so a build record is compared
    against exactly what the receipts hash."""
    import importlib.util

    runner = root / "src" / "smithers" / "gate.py"
    if runner.is_symlink() or not runner.is_file():
        raise CheckError(f"{runner} is missing; the build record cannot be checked against the source digest")
    spec = importlib.util.spec_from_file_location("openswarm_gate", runner)
    module = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(module)
    if Path(module.ROOT).resolve() != root.resolve():
        raise CheckError(f"{runner} belongs to {module.ROOT}, not {root}")
    return module.source_digest()


def built_artifacts(root: Path) -> dict:
    """The build record build-rust-sdk wrote, checked against this commit, this source and the artifact bytes:
    a missing, stale (other HEAD or source digest) or tampered record is a failure."""
    given = os.environ.get("OPENSWARM_BUILD_JSON")
    commit = subprocess.check_output(["git", "rev-parse", "HEAD"], cwd=root, text=True).strip()
    record = Path(given) if given else root / ".build" / "rust" / commit / "build.json"
    if record.is_symlink() or not record.is_file():
        raise CheckError(f"no build record at {record}: run the build-rust-sdk gate first")
    try:
        data = json.loads(record.read_text())
    except ValueError as exc:
        raise CheckError(f"{record}: {exc}") from exc
    if not isinstance(data, dict) or data.get("schema") != 1 or not isinstance(data.get("artifacts"), dict):
        raise CheckError(f"{record} is not a schema 1 build record")
    if data.get("head") != commit:
        raise CheckError(f"{record} was built at {data.get('head')}, HEAD is {commit}: rebuild")
    digest = source_digest(root)
    if data.get("source_sha256") != digest:
        raise CheckError(f"{record} was built from source {data.get('source_sha256')}, not the current tree: rebuild")
    artifacts = data["artifacts"]
    for key in ("openswarm", "swarm", "wheel", "sdist"):
        entry = artifacts.get(key) or {}
        path = Path(str(entry.get("path", "")))
        if not entry or path.is_symlink() or not path.is_file():
            raise CheckError(f"built {key} missing: {path}")
        if sha256_file(path) != entry.get("sha256"):
            raise CheckError(f"built {key} differs from its recorded digest: {path}")
    return artifacts


def mock_spec(agents: int, seconds: int, swarm: Path) -> str:
    curl = shutil.which("curl")
    if not curl:
        raise CheckError("the mock-gateway rehearsal needs curl on PATH")
    # The rehearsal client must use the built swarm tool: it observes the world
    # and writes the episode marker. A raw curl bypasses that client contract.
    client = ["/bin/sh", "-c", (
        f"{shlex.quote(curl)} -fsS --max-time 20 -X POST '{{base_url}}/responses' "
        "-H 'content-type: application/json' -d '{\"model\":\"mock\",\"input\":\"go\"}' && "
        f"{shlex.quote(str(swarm))} view"
    )]
    return (
        f'name = "rehearsal-{agents}-mock"\n'
        f'[world]\nname = "market"\nseed = 2\nduration_s = {seconds}\n'
        f'[agents]\ncount = {agents}\nclient = "command"\nepisodes = 1\nepisode_timeout_s = 30\n'
        f'command = {json.dumps(client)}\n'
        '[sandbox]\nkind = "process"\n'
        'reason = "unsandboxed trusted rehearsal: curl as the client against the mock gateway"\n'
        '[gateway]\nmode = "mock"\n'
    )


def group_alive(pgid: int) -> bool:
    """Whether any member of the process group remains (kill(-pgid, 0) says ESRCH once it is empty)."""
    try:
        os.killpg(pgid, 0)
    except ProcessLookupError:
        return False
    except PermissionError:
        return True
    return True


def terminate(proc: subprocess.Popen, grace: float = SHUTDOWN_GRACE_S) -> str:
    """SIGTERM the run's whole process group so it can tear its agents down, poll the group (not the leader) for a
    bounded time, SIGKILL whatever remains, reap the leader, and read back that the group is empty."""
    pgid = proc.pid
    for sig, wait in ((signal.SIGTERM, grace), (signal.SIGKILL, 10.0)):
        proc.poll()  # reap an exited leader so a zombie does not count as a member
        if not group_alive(pgid):
            break
        try:
            os.killpg(pgid, sig)
        except ProcessLookupError:
            break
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
        return f"members of process group {pgid} survive SIGKILL"
    return f"terminated; no member of process group {pgid} remains"


def finish_group(proc: subprocess.Popen) -> Optional[str]:
    """After the leader has exited or been interrupted: if any member of its process group remains, end the group
    and describe what was found; None when nothing was left behind."""
    proc.poll()
    if not group_alive(proc.pid):
        return None
    return f"left processes in process group {proc.pid}: {terminate(proc, grace=0.0)}"


class Journey:
    """One `openswarm run` and what it recorded, with a count of the assertions it passed. Its command, stdout and
    stderr are on disk from the moment it starts, so a failed or timed-out attempt keeps its evidence."""

    def __init__(self, name: str, evidence: Path, binary: Path, swarm: Path) -> None:
        self.name = name
        self.dir = evidence / name
        self.dir.mkdir(parents=True)
        self.binary = binary
        self.swarm = swarm
        self.asserted = 0
        self.run: Optional[Path] = None
        self.returncode: Optional[int] = None
        self.ended = "not started"
        self.failure: Optional[str] = None

    def check(self, condition: bool, why: str) -> None:
        if not condition:
            raise CheckError(f"{self.name}: {why}")
        self.asserted += 1

    def start(self, spec: Path, timeout: float = 900) -> None:
        argv = [str(self.binary), "run", str(spec), "--runs", str(self.dir / "runs")]
        env = dict(os.environ, OPENSWARM_SWARM_BIN=str(self.swarm))
        (self.dir / "command.txt").write_text(" ".join(argv) + f"\ntimeout_s={timeout:.0f}\n")
        print(f"{self.name}: {' '.join(argv)}", flush=True)
        with (self.dir / "stdout.txt").open("wb") as out, (self.dir / "stderr.txt").open("wb") as err:
            proc = subprocess.Popen(argv, cwd=self.dir, env=env, stdout=out, stderr=err, start_new_session=True)
            try:
                proc.wait(timeout=timeout)
                self.ended = "exited"
            except subprocess.TimeoutExpired:
                self.ended = f"exceeded {timeout:.0f}s; " + terminate(proc)
            finally:
                # Independent of the leader: an interruption, or an exit that left agents in the run's process
                # group, ends the whole group; a clean-looking exit with survivors is reported, never passed.
                leftover = finish_group(proc)
                if leftover and self.ended == "exited":
                    self.ended = f"exited but {leftover}"
        self.returncode = proc.returncode
        stdout = (self.dir / "stdout.txt").read_text(errors="replace")
        stderr = (self.dir / "stderr.txt").read_text(errors="replace")
        self.check(self.ended == "exited", f"openswarm run {self.ended}: {stderr[-2000:]}")
        lines = stdout.splitlines()
        self.check(bool(lines), f"openswarm run printed nothing (exit {proc.returncode}): {stderr[-2000:]}")
        self.run = Path(lines[0])
        self.check(self.run.is_dir() and self.run.parent == (self.dir / "runs").resolve(), f"run dir: {lines[0]}")
        self.check(proc.returncode == 0, f"exit {proc.returncode}: {stdout}{stderr[-3000:]}")

    def json(self, name: str) -> dict:
        assert self.run is not None
        return json.loads((self.run / name).read_text())

    def jsonl(self, name: str) -> list:
        assert self.run is not None
        path = self.run / name
        if not path.exists():
            return []
        return [json.loads(line) for line in path.read_text().splitlines() if line.strip()]

    def common(self, agents: int) -> dict:
        """What every rehearsal must show: a matching replay, every agent accounted for, nothing surviving."""
        replay = self.json("replay.json")
        manifest = self.json("manifest.json")
        survivors = {f["agent"]: f["n"] for f in self.jsonl("facts.jsonl") if f.get("k") == "survivors"}
        self.check(replay.get("match") is True, f"replay did not match: {replay}")
        self.check(manifest["outcome"].get("ok") is True, f"outcome: {manifest['outcome']}")
        self.check(manifest["sandbox"].get("kind") == "process", f"sandbox: {manifest['sandbox']}")
        self.check(len(survivors) == agents and sum(survivors.values()) == 0, f"survivors: {survivors}")
        self.check("**Replay:** match" in (self.run / "report.md").read_text(), "report lacks the replay line")
        for name in ("spec.toml", "config.json", "inputs.jsonl", "events.jsonl", "access.jsonl", "world.json"):
            self.check((self.run / name).is_file(), f"{name} missing from the record")
        world = self.json("world.json")
        if os.environ.get("OPENSWARM_DEV_ROOT"):
            self.check(world.get("via") == "dev", f"world.json via {world.get('via')!r}, expected dev under a dev root")
        return {"replay": replay, "outcome": manifest["outcome"], "survivors": sum(survivors.values()),
                "world_via": world.get("via")}

    def summary(self, **observed: object) -> dict:
        return dict(observed, asserted=self.asserted, run=str(self.run), exit=self.returncode, ended=self.ended,
                    failure=self.failure, command=str(self.dir / "command.txt"), stdout=str(self.dir / "stdout.txt"),
                    stderr=str(self.dir / "stderr.txt"))


NESTED_GROUPS_UNPROVEN = "not proven"


def teardown_proof(journey: Journey, root: Path) -> dict:
    """Interrupt a real `openswarm run` mid-run and read back, from the run's own record, that nothing it started
    survives. `openswarm run` puts its host services (world, edge, gateway) and every process-provider runner in
    process groups of their own, so the outer group kill of this driver cannot reach them if the CLI dies before its
    graceful shutdown: only the CLI's recorded stop proofs (`manifest.json` `stops`: provider process groups read
    back empty; `hostStops`: services reaped) are evidence. Host service process groups are not recorded by the run,
    so their emptiness cannot be read back yet: the verdict stays "not proven" until the run records them."""
    spec = journey.dir / "spec.toml"
    spec.write_text(
        'name = "rehearsal-3-interrupted"\n[world]\nname = "market"\nseed = 5\nduration_s = 120\n'
        '[agents]\ncount = 3\nclient = "scripted"\npolicy = "greedy"\n'
        '[sandbox]\nkind = "process"\nreason = "unsandboxed trusted rehearsal: interruption teardown proof"\n'
    )
    argv = [str(journey.binary), "run", str(spec), "--runs", str(journey.dir / "runs")]
    env = dict(os.environ, OPENSWARM_SWARM_BIN=str(journey.swarm))
    (journey.dir / "command.txt").write_text(" ".join(argv) + "\ninterrupt=SIGINT to the CLI once the world is open\n")
    print(f"{journey.name}: {' '.join(argv)}", flush=True)
    result: dict = {"nested_groups": NESTED_GROUPS_UNPROVEN, "interrupted": None, "cli_exit_s": None,
                    "provider_groups": {}, "host_stops": None, "reason": None}
    with (journey.dir / "stdout.txt").open("wb") as out, (journey.dir / "stderr.txt").open("wb") as err:
        proc = subprocess.Popen(argv, cwd=journey.dir, env=env, stdout=out, stderr=err, start_new_session=True)
        try:
            run_dir: Optional[Path] = None
            runs = journey.dir / "runs"
            deadline = time.monotonic() + 90
            while time.monotonic() < deadline and proc.poll() is None:
                # The CLI prints its run directory only on exit (stdout is a file here): find it under --runs.
                if run_dir is None and runs.is_dir():
                    found = [p for p in runs.iterdir() if p.is_dir()]
                    if len(found) == 1:
                        run_dir = found[0].resolve()
                if run_dir is not None and (run_dir / "inputs.jsonl").exists():
                    if any('"k":"open"' in line.replace(" ", "") for line in
                           (run_dir / "inputs.jsonl").read_text(errors="replace").splitlines()):
                        break
                time.sleep(0.2)
            else:
                journey.check(False, "the world never opened before the interruption deadline (or the CLI exited)")
            journey.run = run_dir
            journey.check(run_dir is not None and run_dir.parent == (journey.dir / "runs").resolve(), "run dir")
            t0 = time.monotonic()
            proc.send_signal(signal.SIGINT)  # the operator interrupts the CLI only: nested groups are its job
            result["interrupted"] = "SIGINT to the CLI leader after the world opened"
            try:
                proc.wait(timeout=120)
                journey.ended = "exited"
                result["cli_exit_s"] = round(time.monotonic() - t0, 2)
            except subprocess.TimeoutExpired:
                journey.ended = "no exit within 120s of SIGINT; " + terminate(proc)
                result["reason"] = "the CLI did not finish its own shutdown; the outer kill cannot reach nested groups"
                journey.check(False, journey.ended)
        finally:
            leftover = finish_group(proc)
            if leftover and journey.ended == "exited":
                journey.ended = f"exited but {leftover}"
    journey.returncode = proc.returncode
    journey.check(journey.ended == "exited", f"openswarm run {journey.ended}")
    manifest = journey.json("manifest.json")
    outcome = manifest["outcome"]
    journey.check(outcome.get("why") == "interrupted by the operator" and outcome.get("opened") is True,
                  f"the run did not record the interruption: {outcome}")
    journey.check(manifest.get("stopErrors") == [], f"stop errors: {manifest.get('stopErrors')}")
    stops = manifest.get("stops") or []
    journey.check(len(stops) == 3, f"{len(stops)} stop proofs for 3 agents")
    for stop in stops:
        groups = [int(m) for check in stop["checks"] for m in re.findall(r"process group (\d+): empty", check)]
        journey.check(len(groups) == 1, f"{stop['sandbox']}: no process-group proof in {stop['checks']}")
        alive = group_alive(groups[0])
        result["provider_groups"][stop["sandbox"]] = {"pgid": groups[0], "read_back": "alive" if alive else "empty"}
        journey.check(not alive, f"{stop['sandbox']}: recorded process group {groups[0]} still has members")
    host_stops = manifest.get("hostStops") or []
    result["host_stops"] = host_stops
    journey.check(len(host_stops) >= 2 and all("stopped" in s or "killed" in s for s in host_stops),
                  f"host services not recorded as reaped: {host_stops}")
    result["reason"] = ("provider process groups read back empty from the recorded stop proofs; host service "
                        "process groups are not recorded by the run, so their emptiness cannot be read back")
    print(f"{journey.name}: nested groups: {result['nested_groups']} ({result['reason']})", flush=True)
    return result


def rehearsal(root: Path) -> int:
    artifacts = built_artifacts(root)
    binary, swarm = Path(artifacts["openswarm"]["path"]), Path(artifacts["swarm"]["path"])
    evidence = evidence_root()
    evidence.mkdir(parents=True, exist_ok=True)
    print(REHEARSAL_LABEL, flush=True)
    summary: dict = {"schema": 1, "label": REHEARSAL_LABEL, "binary": artifacts["openswarm"],
                     "swarm": artifacts["swarm"], "journeys": {}, "nested_groups": NESTED_GROUPS_UNPROVEN,
                     "ok": False}
    journeys: list = []
    failure: Optional[str] = None
    try:
        three = Journey("process-3-mock-gateway", evidence, binary, swarm)
        journeys.append(three)
        summary["journeys"][three.name] = three.summary()
        spec = three.dir / "spec.toml"
        spec.write_text(mock_spec(3, 20, swarm))
        three.start(spec, timeout=300)
        observed = three.common(3)
        agents = {f"local/agent-{i}" for i in range(1, 4)}
        spend = [s for s in three.jsonl("spend.jsonl") if s.get("route") == "/v1/responses"]
        access = [a for a in three.jsonl("access.jsonl")
                  if a.get("path") == "/v1/responses" and a.get("status") == 200]
        three.check({s["agent"] for s in spend} == agents, f"mock spend not booked for every agent: {spend}")
        three.check(all(s["basis"] == "mock" and s["status"] == 200 and "usd" not in s and "nusd" not in s for s in spend),
                    f"spend: {spend}")
        three.check({a["agent"] for a in access} == agents, f"not every agent reached the gateway: {access}")
        observed_world = {a["agent"] for a in three.jsonl("access.jsonl")
                          if a.get("path") == "/world/view" and a.get("status") == 200}
        three.check(observed_world == agents, f"not every client observed the world: {observed_world}")
        summary["journeys"][three.name] = three.summary(spend=len(spend), **observed)

        fifty = Journey("process-50-scripted", evidence, binary, swarm)
        journeys.append(fifty)
        summary["journeys"][fifty.name] = fifty.summary()
        spec = fifty.dir / "spec.toml"
        shutil.copyfile(root / IMPORT / "examples" / "rehearsal-50.toml", spec)
        fifty.start(spec, timeout=600)
        observed = fifty.common(50)
        fin = fifty.json("final.json")
        acted = sorted(a for a, n in fin["actionsUsed"].items() if n > 0)
        fifty.check(len(acted) == 50, f"{len(acted)} of 50 agents acted")
        fifty.check(observed["replay"].get("events", 0) > 100, f"too few events replayed: {observed['replay']}")
        summary["journeys"][fifty.name] = fifty.summary(acted=len(acted), close=fin.get("closeReason"), **observed)

        interrupted = Journey("process-3-interrupted", evidence, binary, swarm)
        journeys.append(interrupted)
        summary["journeys"][interrupted.name] = interrupted.summary()
        verdict = teardown_proof(interrupted, root)
        summary["nested_groups"] = verdict["nested_groups"]
        summary["journeys"][interrupted.name] = interrupted.summary(**verdict)

        asserted = sum(j.asserted for j in journeys)
        if not journeys or asserted == 0:
            raise CheckError("the rehearsal executed no assertions; that is not evidence")
        summary["ok"] = True
    except Exception as exc:  # noqa: BLE001 - any failure must still leave summary.json behind
        failure = str(exc) if isinstance(exc, CheckError) else f"{type(exc).__name__}: {exc}"
        if journeys:
            journeys[-1].failure = failure
            summary["journeys"][journeys[-1].name] = journeys[-1].summary()
    summary["asserted"] = sum(j.asserted for j in journeys)
    summary["failure"] = failure
    (evidence / "summary.json").write_text(json.dumps(summary, indent=2, sort_keys=True, default=str) + "\n")
    print(json.dumps(summary, indent=2, sort_keys=True, default=str))
    if failure:
        raise CheckError(f"{failure}\n  evidence: {evidence / 'summary.json'}")
    print(f"{REHEARSAL_LABEL}: {len(journeys)} journeys, {summary['asserted']} assertions, evidence {evidence}")
    return 0


def main(argv: list) -> int:
    parser = argparse.ArgumentParser(description=__doc__.split("\n\n")[0])
    parser.add_argument("--root", type=Path, default=ROOT, help="repository root (tests use a fixture)")
    commands = parser.add_subparsers(dest="command", required=True)
    verify_cmd = commands.add_parser("verify", help="prove src/rust is the recorded snapshot plus listed adaptations")
    verify_cmd.add_argument("--receipt", type=Path, help="also write the receipt here")
    adopt_cmd = commands.add_parser("adopt", help="record adapted, added, removed or moved files in claude-local.json")
    adopt_cmd.add_argument("paths", nargs="*", help="files adapted in place or added (current bytes)")
    adopt_cmd.add_argument("--reason", required=True)
    adopt_cmd.add_argument("--removed", nargs="*", default=[], metavar="DONOR_PATH")
    adopt_cmd.add_argument("--moved", nargs=2, metavar=("DONOR_PATH", "NEW_PATH"))
    commands.add_parser("rehearsal", help="the 3- and 50-agent trusted process journeys of the built binary")
    args = parser.parse_args(argv)
    root = args.root.resolve()
    try:
        if args.command == "verify":
            receipt = verify(root)
            text = json.dumps(receipt, indent=2, sort_keys=True) + "\n"
            sys.stdout.write(text)
            if args.receipt:
                args.receipt.parent.mkdir(parents=True, exist_ok=True)
                args.receipt.write_text(text)
            return 0
        if args.command == "adopt":
            if not (args.paths or args.removed or args.moved):
                raise CheckError("nothing to record: give paths, --removed or --moved")
            local = adopt(root, args.reason, args.paths, args.removed, args.moved)
            print(f"{LOCAL}: {len(local['files'])} adaptations recorded")
            return 0
        return rehearsal(root)
    except CheckError as exc:
        print(f"migration check failed: {exc}", file=sys.stderr)
        return 1


if __name__ == "__main__":
    raise SystemExit(main(sys.argv[1:]))
