"""Black-box journeys for src/migration/check.py: the imported tree is exactly the donor snapshot, the supplemental
manifest and the recorded local adaptations, nothing else."""

from __future__ import annotations

import hashlib
import json
import os
from pathlib import Path
import subprocess
import sys
import time

import pytest


CHECK = Path(__file__).resolve().parents[1] / "src" / "migration" / "check.py"
DONOR = "1" * 40


def entry(root: Path, path: str) -> dict:
    file = root / path
    return {
        "source": path.removeprefix("src/rust/"),
        "destination": path,
        "blob": "0" * 40,
        "mode": "100755" if os.access(file, os.X_OK) else "100644",
        "sha256": hashlib.sha256(file.read_bytes()).hexdigest(),
        "size": file.stat().st_size,
    }


def write_manifest(root: Path, name: str, paths: list[str], commit: str = DONOR) -> Path:
    manifest = root / "src" / "docs" / "imports" / name
    manifest.parent.mkdir(parents=True, exist_ok=True)
    manifest.write_text(json.dumps({
        "schema": 1,
        "repository": "https://example.invalid/donor",
        "commit": commit,
        "tree": "2" * 40,
        "files": [entry(root, path) for path in paths],
    }, indent=2))
    return manifest


@pytest.fixture
def checkout(tmp_path):
    rust = tmp_path / "src" / "rust"
    (rust / "crates" / "engine" / "src").mkdir(parents=True)
    (rust / "scripts").mkdir()
    (rust / "Cargo.toml").write_text("[workspace]\n")
    (rust / "crates" / "engine" / "src" / "lib.rs").write_text("pub fn engine() {}\n")
    (rust / "crates" / "engine" / "src" / "program.rs").write_text("pub fn program() {}\n")
    (rust / "scripts" / "build.sh").write_text("#!/bin/sh\n")
    (rust / "scripts" / "build.sh").chmod(0o755)
    write_manifest(tmp_path, "claude.json", [
        "src/rust/Cargo.toml",
        "src/rust/crates/engine/src/lib.rs",
        "src/rust/crates/engine/src/program.rs",
        "src/rust/scripts/build.sh",
    ])
    return tmp_path


def run(root: Path, *args: str, cwd: Path | None = None) -> subprocess.CompletedProcess:
    return subprocess.run(
        [sys.executable, "-IB", str(CHECK), "--root", str(root), *args],
        cwd=cwd or root,
        text=True,
        capture_output=True,
        timeout=60,
    )


def verify(root: Path) -> subprocess.CompletedProcess:
    return run(root, "verify")


def test_an_exact_snapshot_verifies_with_a_receipt(checkout):
    result = verify(checkout)
    assert result.returncode == 0, result.stderr
    receipt = json.loads(result.stdout)
    assert receipt["ok"] is True and receipt["check"] == "import-integrity"
    assert receipt["donor_commit"] == DONOR and receipt["donor_files"] == 4 and receipt["verified_files"] == 4
    assert receipt["local_sha256"] is None and receipt["supplement_sha256"] is None
    written = run(checkout, "verify", "--receipt", str(checkout / ".runs" / "check.json"))
    assert written.returncode == 0
    assert json.loads((checkout / ".runs" / "check.json").read_text())["manifest_sha256"] == receipt["manifest_sha256"]


@pytest.mark.parametrize(
    ("change", "reason"),
    [
        (lambda r: (r / "src/rust/stray.rs").write_text("x\n"), "unlisted: src/rust/stray.rs"),
        (lambda r: (r / "src/rust/crates/engine/src/lib.rs").write_text("changed\n"), "changed: src/rust/crates"),
        (lambda r: (r / "src/rust/scripts/build.sh").chmod(0o644), "mode: src/rust/scripts/build.sh is 100644"),
        (lambda r: (r / "src/rust/Cargo.toml").unlink(), "missing: src/rust/Cargo.toml"),
        (lambda r: (r / "src/rust/link.rs").symlink_to("Cargo.toml"), "symlink refused: src/rust/link.rs"),
        (lambda r: (r / "src/rust/linkdir").symlink_to("crates"), "symlink refused: src/rust/linkdir"),
        (lambda r: (r / "src/rust/__pycache__").mkdir() or (r / "src/rust/__pycache__/x.pyc").write_bytes(b"\0"),
         "unlisted: src/rust/__pycache__/x.pyc"),
    ],
)
def test_unlisted_changed_missing_and_symlinked_files_are_refused(checkout, change, reason):
    change(checkout)
    result = verify(checkout)
    assert result.returncode == 1
    assert reason in result.stderr, result.stderr


@pytest.mark.parametrize("destination", ["src/rust/../secret", "/etc/passwd", "src/openswarm/x.py", "src/rust/.git/x"])
def test_manifest_paths_that_escape_the_import_are_refused(checkout, destination):
    manifest = checkout / "src" / "docs" / "imports" / "claude.json"
    data = json.loads(manifest.read_text())
    data["files"][0]["destination"] = destination
    manifest.write_text(json.dumps(data))
    result = verify(checkout)
    assert result.returncode == 1
    assert "unsafe manifest path" in result.stderr or "outside src/rust" in result.stderr, result.stderr


def test_adopt_records_adapted_and_added_files_with_their_reason(checkout):
    (checkout / "src/rust/crates/engine/src/lib.rs").write_text("pub fn engine() { /* canonical */ }\n")
    (checkout / "src/rust/justfile").write_text("default:\n    @just -l\n")
    assert verify(checkout).returncode == 1
    refused = run(checkout, "adopt", "src/rust/justfile")
    assert refused.returncode == 2 and "--reason" in refused.stderr
    recorded = run(checkout, "adopt", "--reason", "W4: evidence env", "src/rust/crates/engine/src/lib.rs",
                   "src/rust/justfile")
    assert recorded.returncode == 0, recorded.stderr
    local = json.loads((checkout / "src/docs/imports/claude-local.json").read_text())
    assert local["donor"] == DONOR
    kinds = {e["path"]: e["kind"] for e in local["files"]}
    assert kinds == {"src/rust/crates/engine/src/lib.rs": "adapted", "src/rust/justfile": "added"}
    adapted = next(e for e in local["files"] if e["kind"] == "adapted")
    assert adapted["reason"] == "W4: evidence env" and len(adapted["original_sha256"]) == 64
    result = verify(checkout)
    assert result.returncode == 0, result.stderr
    receipt = json.loads(result.stdout)
    assert receipt["local"] == {"adapted": 1, "added": 1, "moved": 0, "removed": 0}
    assert receipt["local_sha256"] is not None
    # Editing an adapted file again is a change until it is adopted again.
    (checkout / "src/rust/justfile").write_text("default:\n    @echo edited\n")
    assert "changed: src/rust/justfile (added" in verify(checkout).stderr


def test_local_entries_need_a_kind_a_reason_and_the_original_digest(checkout):
    local = checkout / "src/docs/imports/claude-local.json"
    lib = entry(checkout, "src/rust/crates/engine/src/lib.rs")
    (checkout / "src/rust/crates/engine/src/lib.rs").write_text("changed\n")
    now = entry(checkout, "src/rust/crates/engine/src/lib.rs")
    base = {"path": lib["destination"], "sha256": now["sha256"], "mode": "100644", "original_sha256": lib["sha256"]}
    for broken, reason in (
        (dict(base, kind="adapted"), "needs a reason"),
        (dict(base, kind="patched", reason="x"), "kind 'patched'"),
        (dict(base, kind="adapted", reason="x", original_sha256="f" * 64), "records original digest"),
        (dict(base, kind="adapted", reason="x", sha256=lib["sha256"]), "identical to the donor file"),
        ({"path": "src/rust/new.rs", "kind": "adapted", "reason": "x", "sha256": "a" * 64, "mode": "100644",
          "original_sha256": "b" * 64}, "is not a donor file"),
    ):
        local.write_text(json.dumps({"schema": 1, "donor": DONOR, "files": [broken]}))
        result = verify(checkout)
        assert result.returncode == 1 and reason in result.stderr, (reason, result.stderr)
    local.write_text(json.dumps({"schema": 1, "donor": "9" * 40, "files": []}))
    assert "records adaptations of donor" in verify(checkout).stderr


def test_removed_and_moved_donor_files_are_explicit_tombstones(checkout):
    program = checkout / "src/rust/crates/engine/src/program.rs"
    moved_to = checkout / "src/rust/crates/transport/src/program.rs"
    moved_to.parent.mkdir(parents=True)
    program.rename(moved_to)
    assert "missing: src/rust/crates/engine/src/program.rs" in verify(checkout).stderr
    early = run(checkout, "adopt", "--reason", "transport extraction", "--moved",
                "src/rust/crates/engine/src/lib.rs", "src/rust/crates/transport/src/program.rs")
    assert early.returncode == 1 and "still exists" in early.stderr
    moved = run(checkout, "adopt", "--reason", "transport extraction", "--moved",
                "src/rust/crates/engine/src/program.rs", "src/rust/crates/transport/src/program.rs")
    assert moved.returncode == 0, moved.stderr
    result = verify(checkout)
    assert result.returncode == 0, result.stderr
    assert json.loads(result.stdout)["local"]["moved"] == 1
    # The original reappearing is refused; so is the new path changing.
    program.write_text("back\n")
    assert "present: src/rust/crates/engine/src/program.rs is recorded as moved" in verify(checkout).stderr
    program.unlink()
    moved_to.write_text("edited\n")
    assert "changed: src/rust/crates/transport/src/program.rs (moved" in verify(checkout).stderr
    moved_to.write_text("pub fn program() {}\n")
    (checkout / "src/rust/Cargo.toml").unlink()
    removed = run(checkout, "adopt", "--reason", "workspace manifest now at the root", "--removed",
                  "src/rust/Cargo.toml")
    assert removed.returncode == 0, removed.stderr
    result = verify(checkout)
    assert result.returncode == 0, result.stderr
    local = json.loads(result.stdout)["local"]
    assert local == {"adapted": 0, "added": 0, "moved": 1, "removed": 1}
    tombstones = {e["path"]: e for e in json.loads((checkout / "src/docs/imports/claude-local.json").read_text())["files"]}
    assert tombstones["src/rust/Cargo.toml"]["kind"] == "removed"
    assert len(tombstones["src/rust/Cargo.toml"]["original_sha256"]) == 64
    assert tombstones["src/rust/crates/engine/src/program.rs"]["to"] == "src/rust/crates/transport/src/program.rs"


def test_the_supplemental_manifest_overlays_before_local_adaptations(checkout):
    t12 = checkout / "src/rust/crates/engine/src/hostile.rs"
    t12.write_text("pub fn hostile() {}\n")
    (checkout / "src/rust/crates/engine/src/lib.rs").write_text("pub fn engine() { /* t12 */ }\n")
    assert verify(checkout).returncode == 1
    supplement = write_manifest(checkout, "claude-t12.json", [
        "src/rust/crates/engine/src/hostile.rs", "src/rust/crates/engine/src/lib.rs",
    ], commit="3" * 40)
    result = verify(checkout)
    assert result.returncode == 0, result.stderr
    receipt = json.loads(result.stdout)
    assert receipt["supplement_commit"] == "3" * 40 and receipt["supplement_files"] == 2
    assert receipt["supplement_sha256"] == hashlib.sha256(supplement.read_bytes()).hexdigest()
    assert receipt["local"]["adapted"] == 0
    # A local adaptation of a T12 file records the T12 digest as its original.
    (checkout / "src/rust/crates/engine/src/lib.rs").write_text("pub fn engine() { /* canonical */ }\n")
    assert run(checkout, "adopt", "--reason", "canonical", "src/rust/crates/engine/src/lib.rs").returncode == 0
    local = json.loads((checkout / "src/docs/imports/claude-local.json").read_text())["files"][0]
    assert local["original_sha256"] == hashlib.sha256(b"pub fn engine() { /* t12 */ }\n").hexdigest()
    assert verify(checkout).returncode == 0


LEADER_EXITS_CHILD_IGNORES_TERM = """
import os, signal, subprocess, sys, time
child = subprocess.Popen([sys.executable, "-c",
    "import signal, time; signal.signal(signal.SIGTERM, signal.SIG_IGN); time.sleep(300)"])
open(sys.argv[1], "w").write(str(child.pid))
signal.signal(signal.SIGTERM, lambda *_: os._exit(0))
time.sleep(300)
"""


def load_check_module():
    import importlib.util

    spec = importlib.util.spec_from_file_location("openswarm_check_under_test", CHECK)
    module = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(module)
    return module


def pid_alive(pid: int) -> bool:
    try:
        os.kill(pid, 0)
    except ProcessLookupError:
        return False
    return True


@pytest.mark.skipif(os.name != "posix", reason="process-group cleanup is a POSIX test")
def test_terminate_ends_a_child_that_ignores_term_after_its_leader_exits(tmp_path):
    check = load_check_module()
    pid_file = tmp_path / "child.pid"
    proc = subprocess.Popen([sys.executable, "-c", LEADER_EXITS_CHILD_IGNORES_TERM, str(pid_file)],
                            start_new_session=True)
    deadline = time.monotonic() + 10
    while not pid_file.exists() and time.monotonic() < deadline:
        time.sleep(0.05)
    outcome = check.terminate(proc, grace=0.5)
    assert "no member of process group" in outcome, outcome
    child = int(pid_file.read_text())
    deadline = time.monotonic() + 5
    while pid_alive(child) and time.monotonic() < deadline:
        time.sleep(0.05)
    assert not pid_alive(child), "the TERM-ignoring child survived"
    assert proc.returncode is not None


LEADER_EXITS_ZERO_CHILD_IGNORES_TERM = """
import signal, subprocess, sys
child = subprocess.Popen([sys.executable, "-c",
    "import signal, time; signal.signal(signal.SIGTERM, signal.SIG_IGN); time.sleep(300)"])
open(sys.argv[1], "w").write(str(child.pid))
sys.exit(0)
"""


@pytest.mark.skipif(os.name != "posix", reason="process-group cleanup is a POSIX test")
def test_finish_group_ends_a_child_left_behind_by_a_clean_exit(tmp_path):
    check = load_check_module()
    pid_file = tmp_path / "child.pid"
    proc = subprocess.Popen([sys.executable, "-c", LEADER_EXITS_ZERO_CHILD_IGNORES_TERM, str(pid_file)],
                            start_new_session=True)
    proc.wait(timeout=30)
    assert proc.returncode == 0
    leftover = check.finish_group(proc)
    assert leftover and leftover.startswith("left processes in process group") and "no member" in leftover
    child = int(pid_file.read_text())
    deadline = time.monotonic() + 5
    while pid_alive(child) and time.monotonic() < deadline:
        time.sleep(0.05)
    assert not pid_alive(child)
    clean = subprocess.Popen([sys.executable, "-c", "pass"], start_new_session=True)
    clean.wait(timeout=30)
    assert check.finish_group(clean) is None


def test_rehearsal_writes_a_summary_even_when_the_binary_misbehaves(checkout, tmp_path):
    """A build record that passes validation but whose binary prints garbage: the failure is in summary.json."""
    subprocess.run(["git", "init", "-q", str(checkout)], check=True)
    subprocess.run(["git", "-c", "user.name=T", "-c", "user.email=t@example.invalid", "commit", "-q",
                    "--allow-empty", "-m", "fixture"], cwd=checkout, check=True)
    gate = checkout / "src" / "smithers" / "gate.py"
    gate.parent.mkdir(parents=True)
    gate.write_bytes((CHECK.parents[1] / "smithers" / "gate.py").read_bytes())
    for name in ("pyproject.toml", "uv.lock", "package.json", "package-lock.json", "PACKAGE.ts", "README.md"):
        (checkout / name).write_text("fixture\n")
    head = subprocess.check_output(["git", "rev-parse", "HEAD"], cwd=checkout, text=True).strip()
    build = checkout / ".build" / "rust" / head
    (build / "target" / "release").mkdir(parents=True)
    (build / "dist").mkdir()
    fake = build / "target" / "release" / "openswarm"
    fake.write_text("#!/bin/sh\necho not-a-run-directory\nexit 0\n")
    fake.chmod(0o755)
    (build / "target" / "release" / "swarm").write_text("#!/bin/sh\nexit 0\n")
    (build / "dist" / "openswarm-0.1.0-py3-none-any.whl").write_bytes(b"wheel")
    (build / "dist" / "openswarm-0.1.0.tar.gz").write_bytes(b"sdist")
    (checkout / "src" / "rust" / "examples").mkdir()
    (checkout / "src" / "rust" / "examples" / "rehearsal-50.toml").write_text("name = 'rehearsal-50'\n")
    check = load_check_module()
    artifacts = {}
    for key, path in (("openswarm", fake), ("swarm", build / "target" / "release" / "swarm"),
                      ("wheel", build / "dist" / "openswarm-0.1.0-py3-none-any.whl"),
                      ("sdist", build / "dist" / "openswarm-0.1.0.tar.gz")):
        artifacts[key] = {"path": str(path), "sha256": check.sha256_file(path), "size": path.stat().st_size}
    digest = check.source_digest(checkout)
    record = build / "build.json"
    record.write_text(json.dumps({"schema": 1, "head": head, "source_sha256": digest, "artifacts": artifacts}))
    env = {**os.environ, "OPENSWARM_EVIDENCE_DIR": str(tmp_path / "evidence"), "OPENSWARM_BUILD_JSON": str(record)}
    env.pop("OPENSWARM_DEV_ROOT", None)
    result = subprocess.run([sys.executable, "-IB", str(CHECK), "--root", str(checkout), "rehearsal"],
                            cwd=checkout, text=True, capture_output=True, timeout=120, env=env)
    assert result.returncode == 1, result.stdout + result.stderr
    summary = json.loads((tmp_path / "evidence" / "summary.json").read_text())
    assert summary["ok"] is False and "run dir" in summary["failure"]
    journey = summary["journeys"]["process-3-mock-gateway"]
    assert journey["failure"] == summary["failure"] and journey["exit"] == 0
    assert Path(journey["stdout"]).read_text().startswith("not-a-run-directory")
    assert Path(journey["command"]).is_file() and Path(journey["stderr"]).is_file()
    # A stale record (another HEAD, another source) is refused before anything launches.
    record.write_text(json.dumps({"schema": 1, "head": "0" * 40, "source_sha256": digest, "artifacts": artifacts}))
    stale = subprocess.run([sys.executable, "-IB", str(CHECK), "--root", str(checkout), "rehearsal"],
                           cwd=checkout, text=True, capture_output=True, timeout=60, env=env)
    assert stale.returncode == 1 and "was built at 000000" in stale.stderr
    record.write_text(json.dumps({"schema": 1, "head": head, "source_sha256": "f" * 64, "artifacts": artifacts}))
    moved = subprocess.run([sys.executable, "-IB", str(CHECK), "--root", str(checkout), "rehearsal"],
                           cwd=checkout, text=True, capture_output=True, timeout=60, env=env)
    assert moved.returncode == 1 and "not the current tree" in moved.stderr
    record.write_text(json.dumps({"schema": 0, "artifacts": artifacts}))
    unversioned = subprocess.run([sys.executable, "-IB", str(CHECK), "--root", str(checkout), "rehearsal"],
                                 cwd=checkout, text=True, capture_output=True, timeout=60, env=env)
    assert unversioned.returncode == 1 and "schema 1 build record" in unversioned.stderr


def test_rehearsal_refuses_to_run_without_a_build_record(checkout, tmp_path):
    subprocess.run(["git", "init", "-q", str(checkout)], check=True)
    subprocess.run(["git", "-c", "user.name=T", "-c", "user.email=t@example.invalid", "commit", "-q",
                    "--allow-empty", "-m", "fixture"], cwd=checkout, check=True)
    result = subprocess.run(
        [sys.executable, "-IB", str(CHECK), "--root", str(checkout), "rehearsal"],
        cwd=checkout, text=True, capture_output=True, timeout=60,
        env={**os.environ, "OPENSWARM_EVIDENCE_DIR": str(tmp_path / "evidence")},
    )
    assert result.returncode == 1
    assert "no build record" in result.stderr and "build-rust-sdk" in result.stderr
    assert not (tmp_path / "evidence").exists()
