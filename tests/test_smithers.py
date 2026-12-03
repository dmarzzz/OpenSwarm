"""Black-box journeys for local build receipts, independent of the build cache.

Only the external commands (uv, cargo, typos) are replaced by one fake; the receipt
runner, the import check and every child process are real. The fake records the
working directory and environment it was given, so the journeys prove where the
Rust and SDK gates run and where they are told to write.
"""

from __future__ import annotations

import hashlib
import json
import importlib.util
import os
from pathlib import Path
import platform
import shutil
import signal
import subprocess
import sys
import time
from unittest.mock import Mock

import pytest


ROOT = Path(__file__).resolve().parents[1]
RUNNER = ROOT / "src" / "smithers" / "gate.py"
CHECK = ROOT / "src" / "migration" / "check.py"
LEGACY = ("lint", "test", "demo", "build")
# Gates the fake external commands can satisfy; build-rust-sdk and the journeys need real binaries.
FAKEABLE = LEGACY + (
    "rust-fmt", "rust-clippy", "rust-test", "rust-doctest", "rust-doc", "typos",
    "sdk-ruff", "sdk-format", "sdk-pyright", "sdk-pytest", "cooperbench-operator", "migration-check",
)
FAKE = f"""#!{sys.executable}
import json, os, pathlib, subprocess, sys, time
argv = sys.argv[1:]
if os.environ.get('TEST_GATE_RECORD'):
    keys = ('CARGO_TARGET_DIR', 'OPENSWARM_DEV_ROOT', 'UV_PROJECT_ENVIRONMENT', 'UV_CACHE_DIR', 'RUFF_CACHE_DIR',
            'PYTHONDONTWRITEBYTECODE', 'OPENSWARM_EVIDENCE_DIR', 'RUSTDOCFLAGS', 'OPENSWARM_REQUIRE_LAB',
            'OPENSWARM_LAB_HARNESS', 'OPENSWARM_PYTHON')
    record = {{'bin': pathlib.Path(sys.argv[0]).name, 'argv': argv, 'cwd': os.getcwd(),
              'env': {{k: os.environ.get(k) for k in keys}}}}
    with open(os.environ['TEST_GATE_RECORD'], 'a') as f:
        f.write(json.dumps(record) + '\\n')
if os.environ.get('TEST_GATE_MUTATE'):
    pathlib.Path('README.md').write_text('changed during gate\\n')
if os.environ.get('TEST_GATE_STRAY'):
    stray = pathlib.Path(os.environ['TEST_GATE_STRAY'])
    stray.parent.mkdir(parents=True, exist_ok=True)
    stray.write_text('build output in the source tree\\n')
if os.environ.get('TEST_GATE_FAKE_DB') and argv[:1] == ['deny'] and 'fetch' in argv:
    clone = pathlib.Path(os.environ['TEST_GATE_FAKE_DB'])
    clone.mkdir(parents=True, exist_ok=True)
    subprocess.run(['git', 'init', '-q', str(clone)], check=True)
    subprocess.run(['git', '-C', str(clone), '-c', 'user.name=T', '-c', 'user.email=t@example.invalid',
                    'commit', '-q', '--allow-empty', '-m', 'not the pinned revision'], check=True)
if os.environ.get('TEST_GATE_WAIT'):
    time.sleep(60)
if 'nextest' in argv:
    print('        SKIP [         ] openswarm-sandbox::apple four_apple_sandboxes_play_and_end_clean')
    print('        SKIP [         ] openswarm-record::replay some_ignored_unit_test')
    print('     Summary [   1.000s] 10 tests run: 10 passed, 2 skipped')
elif argv[:2] == ['test', '--locked'] or argv[:1] == ['test']:
    print('test result: ok. 3 passed; 0 failed; 1 ignored; 0 measured; 0 filtered out; finished in 0.01s')
elif 'pytest' in argv:
    print(os.environ.get('TEST_GATE_PYTEST_SUMMARY', '29 passed, 3 skipped in 0.50s'))
print('fixture external command completed')
sys.exit(int(os.environ.get('TEST_GATE_EXIT', '0')))
"""


def manifest_for(root: Path, paths: list[str]) -> None:
    files = []
    for path in paths:
        file = root / path
        files.append({
            "source": path.removeprefix("src/rust/"),
            "destination": path,
            "blob": "0" * 40,
            "mode": "100755" if os.access(file, os.X_OK) else "100644",
            "sha256": hashlib.sha256(file.read_bytes()).hexdigest(),
            "size": file.stat().st_size,
        })
    manifest = root / "src" / "docs" / "imports" / "claude.json"
    manifest.parent.mkdir(parents=True, exist_ok=True)
    manifest.write_text(json.dumps({
        "schema": 1,
        "repository": "https://example.invalid/donor",
        "commit": "1" * 40,
        "tree": "2" * 40,
        "files": files,
    }, indent=2))


@pytest.fixture
def gate_checkout(tmp_path):
    """Only uv, cargo and typos are replaced: the receipt runner, the import check and child processes are real."""
    runner = tmp_path / "src" / "smithers" / "gate.py"
    runner.parent.mkdir(parents=True)
    shutil.copyfile(RUNNER, runner)
    check = tmp_path / "src" / "migration" / "check.py"
    check.parent.mkdir(parents=True)
    shutil.copyfile(CHECK, check)
    for name in (
        "pyproject.toml",
        "uv.lock",
        "package.json",
        "package-lock.json",
        "PACKAGE.ts",
        "README.md",
    ):
        (tmp_path / name).write_text("fixture\n")
    rust = tmp_path / "src" / "rust"
    (rust / "examples").mkdir(parents=True)
    (rust / "deny.toml").write_text("[advisories]\nversion = 2\n")
    (rust / "Cargo.toml").write_text("[workspace]\n")
    (rust / "rustfmt-toolchain.toml").write_text('[toolchain]\nchannel = "nightly-2026-04-16"\n')
    (rust / "examples" / "rehearsal-50.toml").write_text('name = "rehearsal-50"\n')
    manifest_for(tmp_path, ["src/rust/deny.toml", "src/rust/Cargo.toml", "src/rust/examples/rehearsal-50.toml",
                            "src/rust/rustfmt-toolchain.toml"])
    bins = tmp_path / "bin"
    bins.mkdir()
    for name in ("uv", "cargo", "typos"):
        fake = bins / name
        fake.write_text(FAKE)
        fake.chmod(0o755)
    subprocess.run(["git", "init", "-q", str(tmp_path)], check=True)
    subprocess.run(
        [
            "git",
            "-c",
            "user.name=Test",
            "-c",
            "user.email=test@example.invalid",
            "commit",
            "--allow-empty",
            "-qm",
            "fixture",
        ],
        cwd=tmp_path,
        check=True,
    )
    environment = {**os.environ, "PATH": f"{bins}{os.pathsep}{os.environ['PATH']}"}
    environment.pop("OPENSWARM_LAB_HARNESS", None)
    return tmp_path, runner, environment


def invoke(checkout, *args, **extra_env):
    root, runner, environment = checkout
    return subprocess.run(
        [sys.executable, str(runner), *args],
        cwd=root,
        env={**environment, **extra_env},
        text=True,
        capture_output=True,
        timeout=30,
    )


def complete(checkout, gates=FAKEABLE):
    for gate in gates:
        result = invoke(checkout, gate)
        assert result.returncode == 0, result.stdout + result.stderr
    result = invoke(checkout, "verify", *gates)
    assert result.returncode == 0, result.stdout + result.stderr
    return checkout[0] / ".flows" / "openswarm-evidence"


def receipt(evidence: Path, gate: str) -> dict:
    return json.loads((evidence / f"{gate}.json").read_text())


def test_receipts_reject_changed_logs_and_allow_a_fresh_run(gate_checkout):
    evidence = complete(gate_checkout)
    forged = receipt(evidence, "test")
    (evidence / forged["log"]).write_text("forged passing test output\n")
    result = invoke(gate_checkout, "verify", *FAKEABLE)
    assert result.returncode == 1
    assert "log digest differs" in result.stderr
    assert not (evidence / "verified.json").exists()
    complete(gate_checkout)
    assert len(list((evidence / "test").glob("*/receipt.json"))) == 2


def test_source_changes_invalidate_success_and_changes_during_gate_fail(gate_checkout):
    evidence = complete(gate_checkout)
    (gate_checkout[0] / "README.md").write_text("new source\n")
    stale = invoke(gate_checkout, "verify", *FAKEABLE)
    assert stale.returncode == 1
    assert "failed or stale" in stale.stderr
    changed = invoke(gate_checkout, "lint", TEST_GATE_MUTATE="1")
    assert changed.returncode == 1
    assert "source changed during the gate" in changed.stderr
    lint = receipt(evidence, "lint")
    assert lint["source_sha256"] != lint["source_after_sha256"]
    assert not (evidence / "verified.json").exists()


def test_failed_retry_cannot_reuse_previous_success(gate_checkout):
    evidence = complete(gate_checkout)
    failed = invoke(gate_checkout, "test", TEST_GATE_EXIT="9")
    assert failed.returncode == 9
    assert not (evidence / "verified.json").exists()
    assert invoke(gate_checkout, "verify", *FAKEABLE).returncode == 1
    assert receipt(evidence, "test")["exit_code"] == 9


@pytest.mark.parametrize("path", [".github/workflows/ci.yml", "src/docs/legacy/PROTOCOLS.md", "justfile"])
def test_ci_and_docs_invalidate_receipts_but_run_outputs_do_not(gate_checkout, path):
    complete(gate_checkout)
    root = gate_checkout[0]
    for generated in (
        root / ".runs" / "example" / "arena-inputs.jsonl",
        root / ".build" / "target" / "debug" / "openswarm",
        root / ".venv-rust-sdk" / "bin" / "python",
    ):
        generated.parent.mkdir(parents=True)
        generated.write_text("output\n")
    assert invoke(gate_checkout, "verify", *FAKEABLE).returncode == 0
    source = root / path
    source.parent.mkdir(parents=True, exist_ok=True)
    source.write_text("changed source\n")
    result = invoke(gate_checkout, "verify", *FAKEABLE)
    assert result.returncode == 1
    assert "failed or stale" in result.stderr


@pytest.mark.skipif(os.name != "posix", reason="process-group cleanup is a POSIX test")
def test_running_or_interrupted_attempt_cannot_reuse_previous_success(gate_checkout):
    evidence = complete(gate_checkout)
    root, runner, environment = gate_checkout
    previous_id = receipt(evidence, "lint")["run_id"]
    process = subprocess.Popen(
        [sys.executable, str(runner), "lint"],
        cwd=root,
        env={**environment, "TEST_GATE_WAIT": "1"},
        stdout=subprocess.DEVNULL,
        stderr=subprocess.DEVNULL,
        start_new_session=True,
    )
    try:
        deadline = time.monotonic() + 5
        while time.monotonic() < deadline:
            pending = receipt(evidence, "lint")
            if pending["run_id"] != previous_id:
                break
            assert process.poll() is None
            time.sleep(0.01)
        else:
            pytest.fail("new attempt did not publish its pending receipt")
        assert pending["exit_code"] is None
        assert not (evidence / "verified.json").exists()
        assert invoke(gate_checkout, "verify", *FAKEABLE).returncode == 1
    finally:
        os.killpg(process.pid, signal.SIGKILL)
        process.wait(timeout=5)
    assert invoke(gate_checkout, "verify", *FAKEABLE).returncode == 1


def test_rust_and_sdk_gates_run_from_src_rust_and_write_outside_it(gate_checkout):
    root = gate_checkout[0]
    record = root / "record.jsonl"
    for gate in ("rust-test", "sdk-pytest", "rust-doc", "lint"):
        assert invoke(gate_checkout, gate, TEST_GATE_RECORD=str(record)).returncode == 0
    calls = [json.loads(line) for line in record.read_text().splitlines()]
    synced, rust_test, sdk_pytest, rust_doc, lint = calls
    assert synced["bin"] == "uv" and synced["argv"] == ["sync", "--locked", "--python", "3.12.13"]
    assert synced["cwd"] == str(root / "src" / "rust")
    assert rust_test["bin"] == "cargo" and rust_test["cwd"] == str(root / "src" / "rust")
    assert rust_test["env"]["OPENSWARM_PYTHON"] == str(root / ".venv-rust-sdk" / "bin" / "python")
    assert rust_test["argv"][:2] == ["nextest", "run"] if shutil.which("cargo-nextest") else ["test", "--workspace"]
    assert "--locked" in rust_test["argv"]
    assert rust_test["env"]["CARGO_TARGET_DIR"] == str(root / ".build" / "target")
    assert rust_test["env"]["OPENSWARM_DEV_ROOT"] == str(root / "src" / "rust")
    assert rust_test["env"]["OPENSWARM_EVIDENCE_DIR"].startswith(str(root / ".runs" / "rust-migration" / "evidence"))
    assert sdk_pytest["bin"] == "uv" and sdk_pytest["cwd"] == str(root / "src" / "rust")
    assert sdk_pytest["argv"][:5] == ["run", "--locked", "--python", "3.12.13", "--all-packages"]
    assert "no:cacheprovider" in sdk_pytest["argv"]
    assert sdk_pytest["env"]["UV_PROJECT_ENVIRONMENT"] == str(root / ".venv-rust-sdk")
    assert sdk_pytest["env"]["UV_CACHE_DIR"] == str(root / ".build" / "uv")
    assert sdk_pytest["env"]["RUFF_CACHE_DIR"] == str(root / ".build" / "ruff")
    assert sdk_pytest["env"]["PYTHONDONTWRITEBYTECODE"] == "1"
    assert rust_doc["argv"] == ["doc", "--locked", "--workspace", "--no-deps"]
    assert rust_doc["env"]["RUSTDOCFLAGS"] == "-D warnings"
    assert lint["cwd"] == str(root) and lint["env"]["CARGO_TARGET_DIR"] is None
    evidence = root / ".flows" / "openswarm-evidence"
    assert receipt(evidence, "rust-test")["cwd"] == "src/rust"
    assert receipt(evidence, "lint")["cwd"] == "."
    assert not (root / "src" / "rust" / "target").exists() and not (root / "src" / "rust" / ".venv").exists()


def test_rustfmt_runs_on_the_channel_of_rustfmt_toolchain_toml_and_needs_it(gate_checkout):
    root = gate_checkout[0]
    record = root / "record.jsonl"
    assert invoke(gate_checkout, "rust-fmt", TEST_GATE_RECORD=str(record)).returncode == 0
    pinned = json.loads(record.read_text().splitlines()[-1])["argv"]
    assert pinned == ["+nightly-2026-04-16", "fmt", "--all", "--", "--check"]
    toolchain = root / "src" / "rust" / "rustfmt-toolchain.toml"
    toolchain.write_text('[toolchain]\nchannel = "nightly-2026-01-01"  # pinned\ncomponents = ["rustfmt"]\n')
    assert invoke(gate_checkout, "rust-fmt", TEST_GATE_RECORD=str(record)).returncode == 0
    assert json.loads(record.read_text().splitlines()[-1])["argv"][0] == "+nightly-2026-01-01"
    toolchain.write_text("[toolchain]\ncomponents = []\n")
    refused = invoke(gate_checkout, "rust-fmt")
    assert refused.returncode == 1 and "no [toolchain] channel" in refused.stderr
    toolchain.unlink()
    missing = invoke(gate_checkout, "rust-fmt")
    assert missing.returncode == 1 and "rustfmt-toolchain.toml is missing" in missing.stderr


def test_a_gate_that_writes_into_src_rust_fails_its_receipt(gate_checkout):
    root = gate_checkout[0]
    evidence = root / ".flows" / "openswarm-evidence"
    result = invoke(gate_checkout, "rust-clippy", TEST_GATE_STRAY="target/debug/stray")
    assert result.returncode == 1
    assert "under src/rust" in result.stderr
    assert receipt(evidence, "rust-clippy")["exit_code"] == 1
    shutil.rmtree(root / "src" / "rust" / "target")
    venv = invoke(gate_checkout, "sdk-ruff", TEST_GATE_STRAY=".venv/pyvenv.cfg")
    assert venv.returncode == 1 and "under src/rust" in venv.stderr


def test_bytecode_written_under_src_during_a_gate_fails_its_receipt(gate_checkout):
    root = gate_checkout[0]
    (root / "src" / "openswarm").mkdir()
    (root / "src" / "openswarm" / "cli.py").write_text("print('legacy')\n")
    result = invoke(gate_checkout, "lint", TEST_GATE_STRAY="src/openswarm/__pycache__/cli.cpython-312.pyc")
    assert result.returncode == 1
    assert "source changed during the gate" in result.stderr
    shutil.rmtree(root / "src" / "openswarm" / "__pycache__")
    assert invoke(gate_checkout, "lint").returncode == 0


def test_rust_deny_never_fetches_and_fails_without_the_pinned_advisory_database(gate_checkout):
    root = gate_checkout[0]
    evidence = root / ".flows" / "openswarm-evidence"
    record = root / "record.jsonl"
    absent = invoke(gate_checkout, "rust-deny", TEST_GATE_RECORD=str(record))
    assert absent.returncode == 1
    assert "advisory database" in absent.stderr and "--fetch-advisory-db" in absent.stderr
    assert not record.exists(), "the gate must not run cargo (no fetch, no check) without the database"
    assert receipt(evidence, "rust-deny")["exit_code"] == 1
    config = root / ".build" / "deny" / "deny.toml"
    assert 'db-path = "' + str(root / ".build" / "advisory-db") in config.read_text()
    # The explicit fetch step clones (through cargo-deny) and pins; a clone it cannot pin is refused.
    clone = root / ".build" / "advisory-db" / "advisory-db-fixture"
    fetched = invoke(gate_checkout, "--fetch-advisory-db", TEST_GATE_FAKE_DB=str(clone))
    assert fetched.returncode == 1 and "not 6aed84668c23d7f535077a9fe918bf1fa0f6a5bc" in fetched.stderr
    wrong = invoke(gate_checkout, "rust-deny", TEST_GATE_RECORD=str(record))
    assert wrong.returncode == 1
    assert "not the pinned" in wrong.stderr
    assert not record.exists()
    assert receipt(evidence, "rust-deny")["exit_code"] == 1
    assert not (evidence / "verified.json").exists()


def test_receipts_count_passed_failed_skipped_ignored_and_native_not_run(gate_checkout):
    evidence = complete(gate_checkout)
    rust_test = receipt(evidence, "rust-test")["counts"]
    if shutil.which("cargo-nextest"):
        assert rust_test == {"passed": 10, "failed": 0, "skipped": 0, "ignored": 1, "native_not_run": 1}
    else:
        assert rust_test["passed"] == 3 and rust_test["ignored"] == 1
    assert receipt(evidence, "rust-doctest")["counts"]["passed"] == 3
    assert receipt(evidence, "sdk-pytest")["counts"] == {
        "passed": 29, "failed": 0, "skipped": 3, "ignored": 0, "native_not_run": 0,
    }
    assert "counts" not in receipt(evidence, "lint")
    uncounted = invoke(gate_checkout, "sdk-pytest", TEST_GATE_PYTEST_SUMMARY="no summary line")
    assert uncounted.returncode == 1 and "counts no passed tests" in uncounted.stderr
    zero = invoke(gate_checkout, "sdk-pytest", TEST_GATE_PYTEST_SUMMARY="0 passed, 3 skipped in 0.10s")
    assert zero.returncode == 1 and "counts no passed tests" in zero.stderr
    annotated = invoke(gate_checkout, "sdk-pytest", TEST_GATE_PYTEST_SUMMARY="29 passed, 3 skipped in 0.10s")
    assert annotated.returncode == 0


def test_the_reference_parity_gate_refuses_an_absent_reference_and_skips(gate_checkout, tmp_path):
    root = gate_checkout[0]
    evidence = root / ".flows" / "openswarm-evidence"
    absent = invoke(gate_checkout, "sdk-parity-reference")
    assert absent.returncode == 1 and "OPENSWARM_LAB_HARNESS" in absent.stderr
    harness = tmp_path / "lab-harness"
    (harness / "tasks").mkdir(parents=True)
    record = root / "record.jsonl"
    skipped = invoke(gate_checkout, "sdk-parity-reference", OPENSWARM_LAB_HARNESS=str(harness),
                     TEST_GATE_RECORD=str(record))
    assert skipped.returncode == 1 and "accepts no skips" in skipped.stderr
    call = json.loads(record.read_text().splitlines()[-1])
    assert call["env"]["OPENSWARM_REQUIRE_LAB"] == "1" and call["env"]["OPENSWARM_LAB_HARNESS"] == str(harness)
    passed = invoke(gate_checkout, "sdk-parity-reference", OPENSWARM_LAB_HARNESS=str(harness),
                    TEST_GATE_PYTEST_SUMMARY="32 passed in 0.40s")
    assert passed.returncode == 0, passed.stderr
    final = receipt(evidence, "sdk-parity-reference")
    assert final["counts"]["skipped"] == 0 and final["lab_harness"] == str(harness)
    verified = invoke(gate_checkout, "verify", "sdk-parity-reference", OPENSWARM_LAB_HARNESS=str(harness))
    assert verified.returncode == 0, verified.stderr
    assert json.loads((evidence / "verified.json").read_text())["complete"] is False


APPROVED_NANOCODEX = "1edec6ab4f91df0f8497190b71bb58e9b706ef4c70318143084afc7ab7527869"


def test_the_pinned_client_gate_validates_the_approved_digest_and_never_inherits_a_binary(gate_checkout, tmp_path):
    root = gate_checkout[0]
    evidence = root / ".flows" / "openswarm-evidence"
    record = root / "record.jsonl"
    client = tmp_path / "nanocodex-30b36413"
    client.write_text("#!/bin/sh\nexit 0\n")
    client.chmod(0o755)
    linux_x86 = (platform.system(), platform.machine().lower().replace("amd64", "x86_64")) == ("Linux", "x86_64")
    # An inherited NANOCODEX_BIN is never what the test runs: the gate refuses before any step, so nothing is
    # recorded, and the plan unsets the variable before the validated path is set.
    result = invoke(gate_checkout, "rust-pinned-client", OPENSWARM_PINNED_NANOCODEX=str(client),
                    NANOCODEX_BIN="/elsewhere/nanocodex", TEST_GATE_RECORD=str(record))
    assert result.returncode == 1
    assert not record.exists(), "no step may run before the pin is validated"
    if linux_x86:
        assert hashlib.sha256(client.read_bytes()).hexdigest() in result.stderr
        assert APPROVED_NANOCODEX in result.stderr and "30b36413d7734c2b5946a8829a7c472d042807ee" in result.stderr
        absent = invoke(gate_checkout, "rust-pinned-client")
        assert absent.returncode == 1 and "OPENSWARM_PINNED_NANOCODEX" in absent.stderr
    else:
        assert "no pinned nanocodex client is approved for" in result.stderr
        assert "Linux x86_64" in result.stderr
    assert receipt(evidence, "rust-pinned-client")["exit_code"] == 1
    shown = invoke(gate_checkout, "--show", "rust-pinned-client").stdout
    assert "unset NANOCODEX_BIN" in shown
    assert "--run-ignored ignored-only" in shown and "--no-tests fail" in shown and "nanocodex_loop" in shown
    # The routine suite never runs ignored tests.
    assert invoke(gate_checkout, "rust-test", TEST_GATE_RECORD=str(record)).returncode == 0
    routine = json.loads(record.read_text().splitlines()[-1])["argv"]
    assert "--run-ignored" not in routine and "--ignored" not in routine


def test_the_evidence_target_needs_every_routine_gate(gate_checkout):
    evidence = complete(gate_checkout)
    partial = json.loads((evidence / "verified.json").read_text())
    assert partial["complete"] is False and set(partial["gates"]) == set(FAKEABLE)
    result = invoke(gate_checkout, "verify")
    assert result.returncode == 1
    assert "no receipt for gate rust-deny" in result.stderr
    assert not (evidence / "verified.json").exists()


def test_migration_check_gate_runs_the_import_verifier(gate_checkout):
    root = gate_checkout[0]
    evidence = root / ".flows" / "openswarm-evidence"
    assert invoke(gate_checkout, "migration-check").returncode == 0
    assert '"check": "import-integrity"' in (evidence / receipt(evidence, "migration-check")["log"]).read_text()
    (root / "src" / "rust" / "stray.txt").write_text("unexpected\n")
    result = invoke(gate_checkout, "migration-check")
    assert result.returncode == 1
    assert "unlisted: src/rust/stray.txt" in result.stdout


LEADER_EXITS_CHILD_IGNORES_TERM = """
import os, signal, subprocess, sys, time
child = subprocess.Popen([sys.executable, "-c",
    "import signal, time; signal.signal(signal.SIGTERM, signal.SIG_IGN); time.sleep(300)"])
open(sys.argv[1], "w").write(str(child.pid))
signal.signal(signal.SIGTERM, lambda *_: os._exit(0))  # the leader goes away on TERM; its child stays
time.sleep(300)
"""


def load_gate_module():
    spec = importlib.util.spec_from_file_location("openswarm_gate_under_test", RUNNER)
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
def test_a_timed_out_step_kills_a_child_that_ignores_term_after_its_leader_exits(tmp_path):
    gate = load_gate_module()
    gate.STEP_GRACE_S = 0.5
    pid_file = tmp_path / "child.pid"
    log = (tmp_path / "step.log").open("wb")
    argv = [sys.executable, "-c", LEADER_EXITS_CHILD_IGNORES_TERM, str(pid_file)]
    started = time.monotonic()
    with pytest.raises(subprocess.TimeoutExpired):
        gate.run_step(argv, tmp_path, dict(os.environ), log, timeout=1.0)
    log.close()
    assert time.monotonic() - started < 30
    child = int(pid_file.read_text())
    deadline = time.monotonic() + 5
    while pid_alive(child) and time.monotonic() < deadline:
        time.sleep(0.05)  # a killed child is reaped by init once its leader is gone
    assert not pid_alive(child), "the TERM-ignoring child survived the group kill"
    text = (tmp_path / "step.log").read_text()
    assert "step timed out after 1s" in text and "no member of group" in text


@pytest.mark.skipif(os.name != "posix", reason="process-group cleanup is a POSIX test")
def test_e2e_conftest_run_group_kills_a_child_that_ignores_term_after_its_leader_exits(tmp_path):
    conftest_path = ROOT / "src" / "rust" / "tests" / "e2e" / "conftest.py"
    spec = importlib.util.spec_from_file_location("openswarm_e2e_conftest_under_test", conftest_path)
    conftest = importlib.util.module_from_spec(spec)
    sys.modules[spec.name] = conftest  # dataclasses in the module resolve their annotations through sys.modules
    spec.loader.exec_module(conftest)
    pid_file = tmp_path / "child.pid"
    argv = [sys.executable, "-c", LEADER_EXITS_CHILD_IGNORES_TERM, str(pid_file)]
    code, out, err, ended = conftest.run_group(argv, 1.0, dict(os.environ), tmp_path, grace=0.5)
    assert ended.startswith("exceeded 1s; ") and "no member of process group" in ended, ended
    child = int(pid_file.read_text())
    deadline = time.monotonic() + 5
    while pid_alive(child) and time.monotonic() < deadline:
        time.sleep(0.05)
    assert not pid_alive(child), "the TERM-ignoring child survived"


LEADER_EXITS_ZERO_CHILD_IGNORES_TERM = """
import signal, subprocess, sys
child = subprocess.Popen([sys.executable, "-c",
    "import signal, time; signal.signal(signal.SIGTERM, signal.SIG_IGN); time.sleep(300)"])
open(sys.argv[1], "w").write(str(child.pid))
sys.exit(0)  # a benign-looking exit that leaves a TERM-ignoring child in the group
"""


def wait_gone(pid: int) -> bool:
    deadline = time.monotonic() + 5
    while pid_alive(pid) and time.monotonic() < deadline:
        time.sleep(0.05)
    return not pid_alive(pid)


@pytest.mark.skipif(os.name != "posix", reason="process-group cleanup is a POSIX test")
def test_a_step_that_exits_zero_but_leaves_a_child_is_not_a_pass(tmp_path):
    gate = load_gate_module()
    pid_file = tmp_path / "child.pid"
    log = (tmp_path / "step.log").open("wb")
    argv = [sys.executable, "-c", LEADER_EXITS_ZERO_CHILD_IGNORES_TERM, str(pid_file)]
    with pytest.raises(ValueError, match="left processes in its group"):
        gate.run_step(argv, tmp_path, dict(os.environ), log, timeout=30.0)
    log.close()
    assert wait_gone(int(pid_file.read_text())), "the TERM-ignoring child survived the group cleanup"
    assert "no member of group" in (tmp_path / "step.log").read_text()


@pytest.mark.skipif(os.name != "posix", reason="process-group cleanup is a POSIX test")
def test_e2e_conftest_reports_a_clean_exit_that_left_a_child(tmp_path):
    conftest_path = ROOT / "src" / "rust" / "tests" / "e2e" / "conftest.py"
    spec = importlib.util.spec_from_file_location("openswarm_e2e_conftest_benign", conftest_path)
    conftest = importlib.util.module_from_spec(spec)
    sys.modules[spec.name] = conftest
    spec.loader.exec_module(conftest)
    pid_file = tmp_path / "child.pid"
    argv = [sys.executable, "-c", LEADER_EXITS_ZERO_CHILD_IGNORES_TERM, str(pid_file)]
    code, _, _, ended = conftest.run_group(argv, 30.0, dict(os.environ), tmp_path, grace=0.5)
    assert code == 0 and ended.startswith("exited but left processes"), ended
    assert "no member of process group" in ended
    assert wait_gone(int(pid_file.read_text()))


@pytest.mark.skipif(os.name != "posix", reason="process-group cleanup is a POSIX test")
@pytest.mark.parametrize("script", [LEADER_EXITS_CHILD_IGNORES_TERM, LEADER_EXITS_ZERO_CHILD_IGNORES_TERM])
def test_installed_smoke_owns_its_process_groups(tmp_path, script):
    smoke_path = ROOT / "src" / "migration" / "installed_smoke.py"
    spec = importlib.util.spec_from_file_location("openswarm_installed_smoke_under_test", smoke_path)
    smoke = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(smoke)
    pid_file = tmp_path / "child.pid"
    argv = [sys.executable, "-c", script, str(pid_file)]
    timeout = 1.0 if script is LEADER_EXITS_CHILD_IGNORES_TERM else 30.0
    code, ended = smoke.run_owned(argv, tmp_path, dict(os.environ), tmp_path / "out", tmp_path / "err", timeout,
                                  grace=0.5)
    if script is LEADER_EXITS_CHILD_IGNORES_TERM:
        assert ended.startswith("timed out after 1s; ") and "no member of process group" in ended, ended
    else:
        assert code == 0 and ended.startswith("exited but left processes"), ended
    assert wait_gone(int(pid_file.read_text()))


@pytest.mark.parametrize("helper", [
    "src/smithers/gate.py", "src/migration/installed_smoke.py", "src/rust/tests/e2e/conftest.py",
])
@pytest.mark.parametrize("disappears", [False, True])
def test_signal_permission_denial_requires_group_absence(helper, disappears, monkeypatch):
    spec = importlib.util.spec_from_file_location("cleanup_permission_test", ROOT / helper)
    module = importlib.util.module_from_spec(spec)
    monkeypatch.setitem(sys.modules, spec.name, module)
    spec.loader.exec_module(module)
    child = Mock(pid=12345)
    child.wait.return_value = 0
    # No real process receives a signal. Exercise both the disappearing-group
    # race and genuine permission denial with a group that remains present.
    kill = Mock(side_effect=PermissionError("owned fixture signal denied"))
    monkeypatch.setattr(module.os, "killpg", kill)
    alive = Mock(side_effect=[True, False, False] if disappears else None, return_value=True)
    monkeypatch.setattr(module, "group_alive", alive)
    clock = iter([0, 1, 2, 20])
    monkeypatch.setattr(module.time, "monotonic", lambda: next(clock))
    result = module.end_group(child, grace=0)
    child.wait.assert_called_once_with(timeout=10)
    assert all(call.args[0] == child.pid for call in kill.call_args_list)
    if disappears:
        assert result.startswith("terminated") and "no member" in result
    else:
        assert result.endswith("remain; signal permission denied")
        assert "terminated" not in result


def test_installed_smoke_refuses_inputs_that_are_not_the_build_record(tmp_path):
    smoke_path = ROOT / "src" / "migration" / "installed_smoke.py"
    binary, swarm, wheel = tmp_path / "openswarm", tmp_path / "swarm", tmp_path / "openswarm-0-py3-none-any.whl"
    for path in (binary, swarm, wheel):
        path.write_bytes(path.name.encode())
    record = tmp_path / "build.json"

    def smoke(record_body: dict, evidence: str) -> subprocess.CompletedProcess:
        record.write_text(json.dumps(record_body))
        return subprocess.run(
            [sys.executable, "-IB", str(smoke_path), "--binary", str(binary), "--swarm", str(swarm), "--wheel",
             str(wheel), "--build-json", str(record), "--evidence", str(tmp_path / evidence)],
            text=True, capture_output=True, timeout=60,
        )

    digests = {name: hashlib.sha256(path.read_bytes()).hexdigest() for name, path in
               (("openswarm", binary), ("swarm", swarm), ("wheel", wheel))}
    artifacts = {name: {"path": str(path), "sha256": digests[name]} for name, path in
                 (("openswarm", binary), ("swarm", swarm), ("wheel", wheel))}
    elsewhere = smoke({"schema": 1, "artifacts": dict(artifacts, openswarm={"path": "/elsewhere/openswarm",
                                                                             "sha256": digests["openswarm"]})}, "e1")
    assert elsewhere.returncode == 1 and "is not the build record's openswarm" in elsewhere.stderr
    tampered = smoke({"schema": 1, "artifacts": dict(artifacts, swarm={"path": str(swarm), "sha256": "0" * 64})}, "e2")
    assert tampered.returncode == 1 and "swarm differs from the build record's digest" in tampered.stderr
    unversioned = smoke({"schema": 0, "artifacts": artifacts}, "e3")
    assert unversioned.returncode == 1 and "schema 1 build record" in unversioned.stderr
    for evidence in ("e1", "e2", "e3"):
        receipt = json.loads((tmp_path / evidence / "receipt.json").read_text())
        assert receipt["ok"] is False and receipt["steps"] == [], "nothing may run before the inputs are validated"


def test_smoke_installed_launches_exactly_the_recorded_artifacts(gate_checkout):
    root = gate_checkout[0]
    commit = subprocess.check_output(["git", "rev-parse", "HEAD"], cwd=root, text=True).strip()
    build = root / ".build" / "rust" / commit
    (build / "elsewhere").mkdir(parents=True)
    artifacts = {}
    for key in ("openswarm", "swarm", "wheel", "sdist"):
        path = build / "elsewhere" / key
        path.write_text(key)
        artifacts[key] = {"path": str(path), "sha256": hashlib.sha256(key.encode()).hexdigest(), "size": len(key)}
    (build / "build.json").write_text(json.dumps({"schema": 1, "head": commit, "source_sha256": "unchecked here",
                                                  "artifacts": artifacts}))
    shown = invoke(gate_checkout, "--show", "smoke-installed").stdout
    assert f"--binary {build / 'elsewhere' / 'openswarm'}" in shown
    assert f"--swarm {build / 'elsewhere' / 'swarm'}" in shown and f"--wheel {build / 'elsewhere' / 'wheel'}" in shown
    assert f"--build-json {build / 'build.json'}" in shown
    # A record whose source digest is not this tree's is refused before the script launches.
    stale = invoke(gate_checkout, "smoke-installed")
    assert stale.returncode == 1 and "not the current tree" in stale.stderr


def test_integration_receipt_says_nested_groups_not_proven_without_the_runs_own_proof(gate_checkout):
    root = gate_checkout[0]
    evidence = root / ".flows" / "openswarm-evidence"
    # Without a build record the gate refuses before any launch; its receipt still carries the field.
    result = invoke(gate_checkout, "integration-process")
    assert result.returncode == 1 and "build-rust-sdk" in result.stderr
    assert receipt(evidence, "integration-process")["nested_groups"] == "not proven"
    assert "nested_groups" not in receipt(evidence, "integration-process").get("counts", {})


def test_counts_accept_nextest_annotations():
    gate = load_gate_module()
    text = (
        "$ (cd src/rust && cargo nextest run --workspace)\n"
        "        SKIP [         ] openswarm-sandbox::apple four_apple_sandboxes_play_and_end_clean\n"
        "        SKIP [         ] openswarm-edge::edge load_50_agents_x_200_requests\n"
        "     Summary [  12.345s] 223 tests run: 223 passed (1 slow), 2 skipped\n"
    )
    assert gate.counts("rust-test", text) == {
        "passed": 223, "failed": 0, "skipped": 0, "ignored": 1, "native_not_run": 1,
    }
    failed = "     Summary [   5.947s] 75/223 tests run: 74 passed (2 slow), 1 failed, 0 skipped\n"
    assert gate.counts("rust-test", failed)["failed"] == 1


@pytest.mark.skipif(not (ROOT / "node_modules" / "@smthrs" / "build-cli").is_dir(), reason="needs npm ci")
def test_npm_check_plans_the_evidence_target_and_check_final_the_final_gates():
    scripts = json.loads((ROOT / "package.json").read_text())["scripts"]
    assert "ci //:evidence --no-cache --jobs 1" in scripts["check"]
    assert "//:sdk-parity-reference //:rust-pinned-client" in scripts["check:final"]
    plan = subprocess.run(["npm", "run", "--silent", "check:plan"], cwd=ROOT, text=True, capture_output=True,
                          timeout=300)
    assert plan.returncode == 0, plan.stdout + plan.stderr
    roots = plan.stdout.split("roots[", 1)[1].split("\n", 1)[0]
    assert '"//:evidence"' in roots
    assert "sdk-parity-reference" not in roots and "rust-pinned-client" not in roots
    edges = plan.stdout.split("edges[", 1)[1]
    assert '"//:rust-test","//:evidence"' in edges and '"//:migration-check","//:evidence"' in edges
    assert "sdk-parity-reference" not in edges and "rust-pinned-client" not in edges


def test_root_justfile_wraps_every_gate():
    gates = subprocess.run([sys.executable, str(RUNNER), "--list"], text=True, capture_output=True, check=True)
    recipes = {line.split(":", 1)[0] for line in (ROOT / "justfile").read_text().splitlines()
               if line and not line[0].isspace() and ":" in line and not line.startswith("#")}
    missing = [gate for gate in gates.stdout.split() if gate not in recipes]
    assert not missing, missing
    shown = subprocess.run([sys.executable, str(RUNNER), "--show", "rust-test"], text=True, capture_output=True,
                           cwd=ROOT, check=True).stdout
    assert "export CARGO_TARGET_DIR=" in shown and "cd " in shown
