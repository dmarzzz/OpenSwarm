"""Run trusted development gates and retain receipts tied to exact source bytes.

This is development tooling, not OpenSwarm's security boundary. It never invokes
a model, publishes a release, or configures a host sandbox.

Legacy Python gates run from the repository root. Rust and SDK gates run from
``src/rust/`` with its pinned toolchain; every build, environment, cache and
run output they make lives under ``.build/``, ``.venv-rust-sdk/`` and
``.runs/rust-migration/``, never under ``src/``. The source digest covers
``src/`` recursively, so a gate that writes there fails its own receipt.
"""

from __future__ import annotations

import hashlib
import json
import os
from pathlib import Path
import platform
import re
import shutil
import signal
import subprocess
import sys
import time
import uuid


ROOT = Path(__file__).resolve().parents[2]
RUST = ROOT / "src" / "rust"
BUILD = ROOT / ".build"
SDK_ENV = ROOT / ".venv-rust-sdk"
RUNS = ROOT / ".runs" / "rust-migration"
EVIDENCE = ROOT / ".flows" / "openswarm-evidence"
SCHEMA = 2
# The SDK's interpreter, pinned with its tools at root.
SDK_PYTHON = "3.12.13"
# The RustSec advisory database snapshot `rust-deny` audits against. Bump the
# revision deliberately; the receipt records it.
ADVISORY_DB = {
    "url": "https://github.com/RustSec/advisory-db",
    "revision": "6aed84668c23d7f535077a9fe918bf1fa0f6a5bc",
    "path": str(BUILD / "advisory-db"),
}
# rustfmt runs on the nightly channel named by src/rust/rustfmt-toolchain.toml
# ([toolchain].channel); the compiler and Clippy stay on rust-toolchain.toml's
# 1.94.1. A missing formatter pin fails rust-fmt.
RUSTFMT_TOOLCHAIN_FILE = RUST / "rustfmt-toolchain.toml"
# The approved pinned nanocodex client for rust-pinned-client, by host: nightly
# 30b36413d7734c2b5946a8829a7c472d042807ee, archive sha256
# d51260fe47c2377848ae901b1e9bfceb7e6aa9c944a0e481d32e02eccbd397da. Any other host
# is unsupported until it is separately pinned here.
PINNED_NANOCODEX = {
    ("Linux", "x86_64"): {
        "nightly": "30b36413d7734c2b5946a8829a7c472d042807ee",
        "sha256": "1edec6ab4f91df0f8497190b71bb58e9b706ef4c70318143084afc7ab7527869",
        "archive_sha256": "d51260fe47c2377848ae901b1e9bfceb7e6aa9c944a0e481d32e02eccbd397da",
    },
}
# After SIGTERM on a timed-out step, how long its process group gets before SIGKILL.
STEP_GRACE_S = 15.0
# `smoke-installed` runs root's installed-SDK smoke with the artifacts of
# `build-rust-sdk`. A missing script fails the gate; nothing here replaces it.
INSTALLED_SMOKE_SCRIPT = "src/migration/installed_smoke.py"
SINGLE_FILES = (
    "pyproject.toml",
    "uv.lock",
    "package.json",
    "package-lock.json",
    "PACKAGE.ts",
    "README.md",
)
OPTIONAL_FILES = (".gitignore", "project.yaml", "justfile")
SOURCE_DIRS = ("src", "tests", ".smithers", ".github")
PYTHON = sys.executable or "python3"
GATES = (
    "lint", "test", "cooperbench-operator", "demo", "build",
    "rust-fmt", "rust-clippy", "rust-test", "rust-doctest", "rust-doc", "rust-deny", "typos",
    "sdk-ruff", "sdk-format", "sdk-pyright", "sdk-pytest",
    "build-rust-sdk", "integration-process", "smoke-installed", "migration-check", "docs",
    "sdk-parity-reference", "rust-pinned-client",
)
# The final gates need what routine hosts lack: the pinned lab harness (OPENSWARM_LAB_HARNESS) and the pinned
# nanocodex client binary (OPENSWARM_PINNED_NANOCODEX). The evidence target verifies every other gate; these run
# and verify only when named, on the admission host.
FINAL_GATES = ("sdk-parity-reference", "rust-pinned-client")
ROUTINE_GATES = tuple(gate for gate in GATES if gate not in FINAL_GATES)


def source_digest() -> str:
    paths = [ROOT / name for name in SINGLE_FILES]
    paths.extend(ROOT.glob("*.md"))
    paths.extend(ROOT / name for name in OPTIONAL_FILES if (ROOT / name).is_file())
    # No exclusion: bytecode or any other file a gate writes under these directories changes the digest.
    for directory in SOURCE_DIRS:
        paths.extend(path for path in (ROOT / directory).rglob("*") if path.is_file())
    digest = hashlib.sha256()
    for path in sorted(set(paths)):
        if path.is_symlink() or not path.is_file():
            raise ValueError(f"gate input missing or not a regular file: {path.relative_to(ROOT)}")
        digest.update(str(path.relative_to(ROOT)).encode() + b"\0" + path.read_bytes() + b"\0")
    return digest.hexdigest()


def head() -> str:
    return subprocess.check_output(["git", "rev-parse", "HEAD"], cwd=ROOT, text=True).strip()


def sha256_file(path: Path) -> str:
    digest = hashlib.sha256()
    with path.open("rb") as stream:
        for chunk in iter(lambda: stream.read(1 << 20), b""):
            digest.update(chunk)
    return digest.hexdigest()


def save(path: Path, receipt: dict) -> None:
    temporary = path.with_name(f".{path.name}.{uuid.uuid4().hex}.tmp")
    try:
        with temporary.open("x") as stream:
            stream.write(json.dumps(receipt, indent=2, sort_keys=True) + "\n")
            stream.flush()
            os.fsync(stream.fileno())
        temporary.replace(path)
        directory = os.open(path.parent, os.O_RDONLY)
        try:
            os.fsync(directory)
        finally:
            os.close(directory)
    finally:
        temporary.unlink(missing_ok=True)


# --- environments and toolchains ------------------------------------------------


def sdk_env() -> dict:
    """uv, Ruff, pytest and Python write only under .venv-rust-sdk/ and .build/."""
    return {
        "UV_PROJECT_ENVIRONMENT": str(SDK_ENV),
        "UV_CACHE_DIR": str(BUILD / "uv"),
        "RUFF_CACHE_DIR": str(BUILD / "ruff"),
        "PYTHONDONTWRITEBYTECODE": "1",
    }


def rust_env(target_dir: Path = BUILD / "target") -> dict:
    """cargo writes under .build/; the binary resolves this checkout's SDK through OPENSWARM_DEV_ROOT, and tests
    that start a world program use the SDK environment's interpreter (no .venv exists under src/rust)."""
    env = sdk_env()
    env.update({
        "CARGO_TARGET_DIR": str(target_dir),
        "OPENSWARM_DEV_ROOT": str(RUST),
        "OPENSWARM_PYTHON": str(SDK_ENV / "bin" / "python"),
    })
    return env


def ensure_sdk_env(gate: dict, log, deadline: float) -> dict:
    """The SDK environment the Rust tests' world programs run in: synced from the lock, never created under src/."""
    argv = ["uv", "sync", "--locked", "--python", SDK_PYTHON]
    if run_step(argv, RUST, gate["env"], log, deadline - time.time()) != 0:
        raise ValueError("uv sync of the SDK environment failed; the Rust tests need its interpreter")
    return {"sdk_env": str(SDK_ENV)}


def build_dir(commit: str) -> Path:
    return BUILD / "rust" / commit


def rustfmt_channel() -> str:
    """The channel in src/rust/rustfmt-toolchain.toml; without that pin, rust-fmt cannot run."""
    relative = RUSTFMT_TOOLCHAIN_FILE.relative_to(ROOT)
    if RUSTFMT_TOOLCHAIN_FILE.is_symlink() or not RUSTFMT_TOOLCHAIN_FILE.is_file():
        raise ValueError(f"{relative} is missing: the formatter pin ([toolchain].channel) is required")
    section = None
    for line in RUSTFMT_TOOLCHAIN_FILE.read_text().splitlines():
        line = line.split("#", 1)[0].strip()
        if line.startswith("[") and line.endswith("]"):
            section = line[1:-1].strip()
        elif section == "toolchain" and "=" in line:
            key, value = (part.strip() for part in line.split("=", 1))
            if key == "channel" and len(value) >= 2 and value[0] == value[-1] and value[0] in "\"'":
                return value[1:-1]
    raise ValueError(f"{relative} has no [toolchain] channel")


def rust_test_argv() -> list:
    if shutil.which("cargo-nextest"):
        # --retries 0 overrides any nextest profile (the donor ci profile retries once): the first failure stands.
        # --status-level skip lists every #[ignore]d test, so the receipt can count what did not run.
        return ["cargo", "nextest", "run", "--workspace", "--locked", "--retries", "0", "--no-tests=pass",
                "--status-level", "skip"]
    return ["cargo", "test", "--workspace", "--locked"]


def pinned_client_argv() -> list:
    """Only the ignored pinned-client journey; no test found is a failure, not an empty pass."""
    if shutil.which("cargo-nextest"):
        return ["cargo", "nextest", "run", "-p", "openswarm", "--test", "nanocodex_loop", "--locked", "--retries", "0",
                "--run-ignored", "ignored-only", "--no-tests", "fail", "--status-level", "skip"]
    return ["cargo", "test", "-p", "openswarm", "--test", "nanocodex_loop", "--locked", "--", "--ignored"]


def require_pinned_client(gate: dict, log, deadline: float) -> dict:
    """The pinned nanocodex client must be an executable regular file whose sha256 is the approved digest for this
    host; only then does the test see it as NANOCODEX_BIN. An unpinned host or digest fails the gate, never a skip."""
    host = (platform.system(), platform.machine().lower().replace("amd64", "x86_64"))
    approved = PINNED_NANOCODEX.get(host)
    if approved is None:
        raise ValueError(
            f"no pinned nanocodex client is approved for {host[0]} {host[1]}; pin it in PINNED_NANOCODEX before "
            "running rust-pinned-client here (approved: " + ", ".join(" ".join(k) for k in PINNED_NANOCODEX) + ")"
        )
    given = gate["env"].get("OPENSWARM_PINNED_NANOCODEX", "")
    binary = Path(given) if given else None
    if binary is None or binary.is_symlink() or not binary.is_file() or not os.access(binary, os.X_OK):
        raise ValueError(
            "OPENSWARM_PINNED_NANOCODEX must name the pinned nanocodex client binary (an executable regular file); "
            f"got {given!r}. The portable suites leave this journey ignored; this gate refuses to run without it."
        )
    digest = sha256_file(binary)
    if digest != approved["sha256"]:
        raise ValueError(
            f"{binary} has sha256 {digest}, not the approved {approved['sha256']} "
            f"(nanocodex nightly {approved['nightly']}); refusing an unpinned client"
        )
    gate["env"]["NANOCODEX_BIN"] = str(binary)
    log.write(f"pinned client {binary} sha256 {digest} (nightly {approved['nightly']}) -> NANOCODEX_BIN\n".encode())
    return {"pinned_client": dict(approved, path=str(binary), host=" ".join(host))}


# Provider journeys that need KVM or Apple Virtualization: ignored on an ordinary host, they count as not run.
NATIVE_JOURNEYS = ("openswarm-sandbox::apple", "openswarm-sandbox::docker", "openswarm-sandbox::firecracker")
COUNTED = ("rust-test", "rust-doctest", "sdk-pytest", "cooperbench-operator", "sdk-parity-reference", "integration-process",
           "rust-pinned-client")


def counts(name: str, text: str) -> dict:
    """Passed, failed, skipped (prerequisite absent), ignored (Rust #[ignore]) and native-not-run, from the log."""
    result = {"passed": None, "failed": None, "skipped": None, "ignored": None, "native_not_run": None}
    note = r"(?: \([^)]*\))?"  # nextest annotates counts, e.g. "223 passed (1 slow)"
    nextest = re.findall(
        r"Summary \[[^\]]*\] (\d+)(?:/\d+)? tests? run: (\d+) passed" + note
        + r"(?:, (\d+) failed" + note + r")?(?:, (\d+) skipped" + note + r")?",
        text,
    )
    if name in ("rust-test", "rust-pinned-client") and nextest:
        # nextest reports #[ignore]d tests as skipped and lists each one (--status-level skip).
        _, passed, failed, skipped = nextest[-1]
        listed = [line for line in text.splitlines() if re.match(r"\s*SKIP\b", line)]
        native = [line for line in listed if any(journey in line for journey in NATIVE_JOURNEYS)]
        result.update(passed=int(passed), failed=int(failed or 0), skipped=0,
                      ignored=int(skipped or 0) - len(native), native_not_run=len(native))
    elif name in ("rust-test", "rust-doctest", "rust-pinned-client"):
        lines = re.findall(r"test result: \w+\. (\d+) passed; (\d+) failed; (\d+) ignored", text)
        if lines:
            ignored = [line for line in text.splitlines() if line.startswith("test ") and line.endswith("ignored")]
            native = [line for line in ignored if any(j.split("::")[1] in line for j in NATIVE_JOURNEYS)]
            total_ignored = sum(int(i) for _, _, i in lines)
            native_count = len(native) if name == "rust-test" else 0
            result.update(passed=sum(int(p) for p, _, _ in lines), failed=sum(int(f) for _, f, _ in lines),
                          skipped=0, ignored=total_ignored - native_count, native_not_run=native_count)
    elif name in ("sdk-pytest", "cooperbench-operator", "sdk-parity-reference"):
        summaries = [line for line in text.splitlines() if re.search(r"\d+ (passed|failed|error)s?\b.* in \d", line)]
        tail = summaries[-1] if summaries else ""
        found = {key: int(value) for value, key in re.findall(r"(\d+) (passed|failed|skipped|error)", tail)}
        if found:
            result.update(passed=found.get("passed", 0), failed=found.get("failed", 0) + found.get("error", 0),
                          skipped=found.get("skipped", 0), ignored=0, native_not_run=0)
    elif name == "integration-process":
        asserted = re.findall(r"(\d+) journeys, (\d+) assertions", text)
        failed = len(re.findall(r"^migration check failed", text, re.M))
        if asserted:
            result.update(passed=int(asserted[-1][1]), failed=failed, skipped=0, ignored=0, native_not_run=0)
        elif failed:
            result.update(passed=0, failed=failed, skipped=0, ignored=0, native_not_run=0)
    return result


def built_artifact(commit: str, key: str) -> Path:
    """The artifact path build-rust-sdk recorded in build.json, so launches use exactly the validated files; before
    that gate ran, the expected location (the launch then fails at the build-record check)."""
    record = build_dir(commit) / "build.json"
    if record.is_file() and not record.is_symlink():
        try:
            return Path(json.loads(record.read_text())["artifacts"][key]["path"])
        except (KeyError, TypeError, ValueError):
            pass
    defaults = {
        "openswarm": build_dir(commit) / "target" / "release" / "openswarm",
        "swarm": build_dir(commit) / "target" / "release" / "swarm",
        "wheel": build_dir(commit) / "dist" / "openswarm-not-built.whl",
        "sdist": build_dir(commit) / "dist" / "openswarm-not-built.tar.gz",
    }
    return defaults[key]


# --- gates ------------------------------------------------------------------


def plan(name: str, commit: str, run_id: str) -> dict:
    """The exact steps, working directory and environment of one gate at one commit and attempt."""
    uv_run = ["uv", "run", "--locked", "--python", SDK_PYTHON]
    # -I ignores PYTHON* variables, so -B is what keeps bytecode out of src/.
    check = [PYTHON, "-IB", "src/migration/check.py"]
    pytest = uv_run + ["--all-packages", "pytest", "-q", "-ra", "-p", "no:cacheprovider"]
    docs = {"RUSTDOCFLAGS": "-D warnings"}
    revision = build_dir(commit)
    evidence = RUNS / "evidence" / run_id
    gates = {
        "lint": {"steps": [["uv", "run", "--locked", "ruff", "check", "src/openswarm", "tests"]]},
        "test": {"steps": [["uv", "run", "--locked", "pytest"]]},
        "cooperbench-operator": {"steps": [
            ["uv", "run", "--locked", "ruff", "check", "src/e2e/cooperbench"],
            ["uv", "run", "--locked", "pytest", "-c", "/dev/null", "-p", "no:cacheprovider",
             "-q", "src/e2e/cooperbench"],
        ]},
        "demo": {"steps": [["uv", "run", "--locked", "python", "-m", "openswarm.cli", "demo"]]},
        "build": {"steps": [["uv", "build", "--no-sources"]]},
        "rust-fmt": {
            "cwd": RUST,
            "env": rust_env(),
            "steps": None,  # the formatter pin is read only when this gate is selected (see below)
        },
        "rust-clippy": {
            "cwd": RUST,
            "env": rust_env(),
            "steps": [["cargo", "clippy", "--workspace", "--all-targets", "--locked", "--", "-D", "warnings"]],
            "minutes": 45,
        },
        "rust-test": {
            "cwd": RUST,
            "env": dict(rust_env(), OPENSWARM_EVIDENCE_DIR=str(evidence / "rust-test")),
            "prepare": ensure_sdk_env,
            "steps": [rust_test_argv()],
            "minutes": 45,
        },
        "rust-doctest": {
            "cwd": RUST,
            "env": dict(rust_env(), **docs),
            "steps": [["cargo", "test", "--locked", "--doc", "--workspace"]],
            "minutes": 45,
        },
        "rust-doc": {
            "cwd": RUST,
            "env": dict(rust_env(), **docs),
            "steps": [["cargo", "doc", "--locked", "--workspace", "--no-deps"]],
            "minutes": 45,
        },
        "rust-deny": {
            "cwd": RUST,
            "env": rust_env(),
            "prepare": prepare_advisory_db,
            "steps": [
                ["cargo", "deny", "--config", str(BUILD / "deny" / "deny.toml"), "--locked", "check",
                 "licenses", "bans", "sources"],
                ["cargo", "deny", "--config", str(BUILD / "deny" / "deny.toml"), "--locked", "--offline", "check",
                 "advisories"],
            ],
            "minutes": 20,
        },
        "typos": {"cwd": RUST, "env": rust_env(), "steps": [["typos"]]},
        "sdk-ruff": {"cwd": RUST, "env": sdk_env(), "steps": [uv_run + ["ruff", "check", "py"]]},
        "sdk-format": {"cwd": RUST, "env": sdk_env(), "steps": [uv_run + ["ruff", "format", "--check", "py"]]},
        "sdk-pyright": {"cwd": RUST, "env": sdk_env(), "steps": [uv_run + ["pyright"]]},
        "sdk-pytest": {
            # Paths and options come from src/rust/pyproject.toml's [tool.pytest.ini_options] (root-owned).
            "cwd": RUST,
            "env": dict(sdk_env(), OPENSWARM_EVIDENCE_DIR=str(evidence / "sdk-pytest")),
            "steps": [pytest],
        },
        "sdk-parity-reference": {
            # The final parity gate: the same SDK suite against the pinned lab reference, which must be present
            # (OPENSWARM_LAB_HARNESS) and must not be skipped (OPENSWARM_REQUIRE_LAB=1).
            "cwd": RUST,
            "env": dict(
                sdk_env(),
                OPENSWARM_EVIDENCE_DIR=str(evidence / "sdk-parity-reference"),
                OPENSWARM_REQUIRE_LAB="1",
                OPENSWARM_LAB_HARNESS=os.environ.get("OPENSWARM_LAB_HARNESS", ""),
            ),
            "prepare": require_lab_reference,
            "steps": [pytest],
        },
        "build-rust-sdk": {
            "cwd": RUST,
            "env": rust_env(revision / "target"),
            "steps": [
                ["cargo", "build", "--release", "--locked", "-p", "openswarm", "-p", "swarm"],
                ["uv", "build", "--no-sources", "--python", SDK_PYTHON, "--package", "openswarm",
                 "--out-dir", str(revision / "dist")],
            ],
            "finish": record_build,
            "minutes": 45,
        },
        "integration-process": {
            "env": dict(
                rust_env(revision / "target"),
                OPENSWARM_BUILD_JSON=str(revision / "build.json"),
                OPENSWARM_EVIDENCE_DIR=str(evidence / "integration-process"),
            ),
            "prepare": require_build_record,
            "steps": [check + ["rehearsal"]],
            "minutes": 30,
        },
        "smoke-installed": {
            # Root's script makes its own environment; this process must not carry the checkout's SDK root.
            "env": dict(sdk_env(), OPENSWARM_BUILD_JSON=str(revision / "build.json")),
            "unset": ["OPENSWARM_DEV_ROOT"],
            "prepare": require_build_record,
            # Launch exactly the files the validated build record names; the script re-validates them against it.
            "steps": [[
                PYTHON, "-IB", INSTALLED_SMOKE_SCRIPT,
                "--binary", str(built_artifact(commit, "openswarm")),
                "--swarm", str(built_artifact(commit, "swarm")),
                "--wheel", str(built_artifact(commit, "wheel")),
                "--build-json", str(revision / "build.json"),
                "--evidence", str(evidence / "installed-smoke"),
                "--python", SDK_PYTHON,
            ]],
            "minutes": 20,
        },
        "migration-check": {"steps": [check + ["verify"]]},
        # The documentation against itself and the code: links, anchors, every page reachable from the index,
        # commands in prose against the generated CLI reference, spec keys against spec.rs, snippet blocks
        # against their captured files, and the generated llms.txt (src/docs/STYLE.md).
        "docs": {"steps": [["python3", "-I", "src/docs/check.py"], ["python3", "-I", "src/docs/build-llms.py", "--check"], ["python3", "-I", "src/docs/build-examples.py", "--check"]]},
        "rust-pinned-client": {
            # The explicitly #[ignore]d pinned-client journey (bin/openswarm/tests/nanocodex_loop.rs, root-owned):
            # `--local run` against the mock gateway with the binary OPENSWARM_PINNED_NANOCODEX names, whose digest
            # the test checks. Only this gate runs ignored tests; a missing binary or test fails it. No provider call.
            "cwd": RUST,
            "env": dict(
                rust_env(),
                OPENSWARM_EVIDENCE_DIR=str(evidence / "rust-pinned-client"),
                OPENSWARM_PINNED_NANOCODEX=os.environ.get("OPENSWARM_PINNED_NANOCODEX", ""),
            ),
            # Never inherit NANOCODEX_BIN: the test runs exactly the binary this gate hashed and approved.
            "unset": ["NANOCODEX_BIN"],
            "prepare": require_pinned_client,
            "steps": [pinned_client_argv()],
            "minutes": 45,
        },
    }
    if name not in gates:
        raise KeyError(name)
    gate = {"cwd": ROOT, "env": {}, "unset": [], "minutes": 9, "prepare": None, "finish": None}
    gate.update(gates[name])
    if name == "rust-fmt":
        gate["steps"] = [["cargo", f"+{rustfmt_channel()}", "fmt", "--all", "--", "--check"]]
    return gate


def run_step(argv: list, cwd: Path, env: dict, log, timeout: float) -> int:
    """One step in its own session: on timeout its whole process group gets SIGTERM, a bounded grace, then
    SIGKILL, and is reaped; the log already holds whatever it printed, so the receipt keeps partial output.

    Limitation: this owns the step's own process group only. `openswarm run` puts its host services and every
    process-provider runner in process groups of their own, which this kill cannot reach if the CLI dies before
    its graceful shutdown; only the run's recorded stop proofs can show those are gone (check.py teardown_proof,
    the integration-process receipt's `nested_groups`)."""
    where = "." if cwd == ROOT else (cwd.relative_to(ROOT) if cwd.is_relative_to(ROOT) else cwd)
    log.write(f"$ (cd {where} && {' '.join(argv)})\n".encode())
    log.flush()
    process = subprocess.Popen(argv, cwd=cwd, env=env, stdout=log, stderr=subprocess.STDOUT, start_new_session=True)
    failed = True
    try:
        code = process.wait(timeout=max(timeout, 0))
        failed = False
    except subprocess.TimeoutExpired:
        outcome = end_group(process, STEP_GRACE_S)
        log.write(f"step timed out after {timeout:.0f}s; process group {process.pid}: {outcome}\n".encode())
        log.flush()
        raise
    finally:
        # Independent of the leader: on interruption, or after an exit that left group members behind, the
        # whole group is ended. A step whose exit looked clean but left processes is not a pass.
        process.poll()
        if group_alive(process.pid):
            outcome = end_group(process, 0.0)
            log.write(f"step left processes in group {process.pid}: {outcome}\n".encode())
            log.flush()
            if not failed:
                raise ValueError(f"step exited {code} but left processes in its group; {outcome}")
    log.flush()
    return code


def group_alive(pgid: int) -> bool:
    """Whether any member of the process group remains (kill(-pgid, 0) says ESRCH once it is empty)."""
    try:
        os.killpg(pgid, 0)
    except ProcessLookupError:
        return False
    except PermissionError:
        return True
    return True


def end_group(process: subprocess.Popen, grace: float) -> str:
    """SIGTERM the step's process group, wait a bounded time, SIGKILL what remains, reap the parent, then read back
    that no member of the group is left; a surviving member is reported, never assumed gone."""
    pgid = process.pid
    signal_denied = False
    for sig, wait in ((signal.SIGTERM, grace), (signal.SIGKILL, 10.0)):
        process.poll()  # reap the parent if it has exited, so a zombie does not count as a member
        if not group_alive(pgid):
            break
        try:
            os.killpg(pgid, sig)
        except ProcessLookupError:
            break
        except PermissionError:
            # A denied signal cannot establish cleanup. Retain the bounded
            # group-absence check, including when the group is disappearing.
            signal_denied = True
        deadline = time.monotonic() + wait
        while time.monotonic() < deadline:
            process.poll()
            if not group_alive(pgid):
                break
            time.sleep(0.05)
    try:
        process.wait(timeout=10)
    except subprocess.TimeoutExpired:
        return f"parent {pgid} not reaped"
    if group_alive(pgid):
        if signal_denied:
            return f"members of group {pgid} remain; signal permission denied"
        return f"members of group {pgid} survive SIGKILL"
    return f"terminated, no member of group {pgid} remains"


def prepare_advisory_db(gate: dict, log, deadline: float) -> dict:
    """Pin the advisory database: a clone under .build/advisory-db at the recorded revision, or the gate fails."""
    config = BUILD / "deny" / "deny.toml"
    donor = (RUST / "deny.toml").read_text()
    if "[advisories]\n" not in donor:
        raise ValueError("src/rust/deny.toml has no [advisories] section to pin a database to")
    config.parent.mkdir(parents=True, exist_ok=True)
    config.write_text(
        "# Generated by src/smithers/gate.py from src/rust/deny.toml: the pinned advisory database.\n"
        + donor.replace("[advisories]\n", f'[advisories]\ndb-path = "{ADVISORY_DB["path"]}"\n', 1)
    )
    found = advisory_clones()
    if len(found) != 1:
        raise ValueError(
            f"expected one advisory database clone under {ADVISORY_DB['path']}, found {len(found)}: "
            "rust-deny never fetches; run `python3 src/smithers/gate.py --fetch-advisory-db` first"
        )
    clone = found[0]
    revision = ADVISORY_DB["revision"]
    if advisory_revision(clone) != revision:
        raise ValueError(
            f"advisory database is at {advisory_revision(clone) or 'no commit'}, not the pinned {revision}: "
            "run `python3 src/smithers/gate.py --fetch-advisory-db`"
        )
    log.write(f"advisory database {clone} at {revision}\n".encode())
    return {"advisory_db": dict(ADVISORY_DB, clone=str(clone))}


def advisory_clones() -> list:
    root = Path(ADVISORY_DB["path"])
    return [p for p in root.glob("advisory-db-*") if (p / ".git").exists() and not p.is_symlink()]


def advisory_revision(clone: Path) -> str:
    return subprocess.run(["git", "-C", str(clone), "rev-parse", "HEAD"], capture_output=True, text=True).stdout.strip()


def fetch_advisory_db() -> int:
    """The one network step for rust-deny, run explicitly: clone the advisory database through cargo-deny when it is
    absent, then check out the pinned revision. The gate itself only verifies what this left behind."""
    config = BUILD / "deny" / "deny.toml"
    config.parent.mkdir(parents=True, exist_ok=True)
    donor = (RUST / "deny.toml").read_text()
    config.write_text(
        "# Generated by src/smithers/gate.py from src/rust/deny.toml: the pinned advisory database.\n"
        + donor.replace("[advisories]\n", f'[advisories]\ndb-path = "{ADVISORY_DB["path"]}"\n', 1)
    )
    Path(ADVISORY_DB["path"]).mkdir(parents=True, exist_ok=True)
    env = dict(os.environ, **rust_env())
    log = sys.stdout.buffer
    if not advisory_clones():
        argv = ["cargo", "deny", "--config", str(config), "fetch", "db"]
        if run_step(argv, RUST, env, log, 600) != 0:
            raise ValueError("advisory database fetch failed")
    found = advisory_clones()
    if len(found) != 1:
        raise ValueError(f"expected one advisory database clone under {ADVISORY_DB['path']}, found {len(found)}")
    clone, revision = found[0], ADVISORY_DB["revision"]
    git = ["git", "-C", str(clone)]
    if advisory_revision(clone) != revision:
        if subprocess.run(git + ["cat-file", "-e", f"{revision}^{{commit}}"], capture_output=True).returncode != 0:
            run_step(git + ["fetch", "--quiet", "origin", revision], RUST, env, log, 600)
        run_step(git + ["checkout", "--quiet", "--detach", revision], RUST, env, log, 60)
    if advisory_revision(clone) != revision:
        raise ValueError(f"advisory database is at {advisory_revision(clone) or 'no commit'}, not {revision}")
    print(f"advisory database {clone} at {revision}")
    return 0


def require_lab_reference(gate: dict, log, deadline: float) -> dict:
    """The pinned lab reference must be present: an absent reference fails this gate instead of skipping tests."""
    given = gate["env"].get("OPENSWARM_LAB_HARNESS", "")
    harness = Path(given) if given else None
    if harness is None or harness.is_symlink() or not harness.is_dir() or not (harness / "tasks").is_dir():
        raise ValueError(
            "OPENSWARM_LAB_HARNESS must name the pinned lab harness checkout (a directory with tasks/); "
            f"got {given!r}. The portable sdk-pytest gate declares these skips; this gate refuses them."
        )
    log.write(f"lab reference {harness}\n".encode())
    return {"lab_harness": str(harness)}


def require_build_record(gate: dict, log, deadline: float) -> dict:
    """The build record a journey launches from must be this commit's and this source's: schema, head, source
    digest and every artifact digest are checked; a stale or mismatched record fails the gate."""
    record = Path(gate["env"]["OPENSWARM_BUILD_JSON"])
    if record.is_symlink() or not record.is_file():
        raise ValueError(f"no build record at {record}: run the build-rust-sdk gate first")
    data = json.loads(record.read_text())
    commit = head()
    if data.get("schema") != 1 or not isinstance(data.get("artifacts"), dict):
        raise ValueError(f"{record} is not a schema 1 build record")
    if data.get("head") != commit:
        raise ValueError(f"{record} was built at {data.get('head')}, HEAD is {commit}: rebuild")
    if data.get("source_sha256") != gate["source_sha256"]:
        raise ValueError(f"{record} was built from source {data.get('source_sha256')}, not the current tree: rebuild")
    for key in ("openswarm", "swarm", "wheel", "sdist"):
        entry = data["artifacts"].get(key) or {}
        path = Path(str(entry.get("path", "")))
        if not entry or path.is_symlink() or not path.is_file():
            raise ValueError(f"{record}: artifact {key} is missing")
        if sha256_file(path) != entry.get("sha256"):
            raise ValueError(f"{record}: artifact {key} differs from its recorded digest: {path}")
    # What the step launches must be exactly what was validated: every path argument naming an artifact kind
    # equals the record's path for it (a record pointing elsewhere than the planned launch is refused).
    launched = gate["steps"][0]
    for flag, key in (("--binary", "openswarm"), ("--swarm", "swarm"), ("--wheel", "wheel")):
        if flag in launched and launched[launched.index(flag) + 1] != data["artifacts"][key]["path"]:
            raise ValueError(
                f"{record}: {key} is recorded at {data['artifacts'][key]['path']} but the step would launch "
                f"{launched[launched.index(flag) + 1]}; the plan must follow the validated record"
            )
    log.write(f"build record {record} matches HEAD {commit} and the current source digest\n".encode())
    return {"build_record": {"path": str(record), "head": commit, "artifacts": data["artifacts"]}}


def record_build(gate: dict, log, deadline: float) -> dict:
    """Digest the release binaries and the SDK wheel; write build.json beside them for the later gates."""
    revision = Path(gate["env"]["CARGO_TARGET_DIR"]).parent
    release = revision / "target" / "release"
    wheels = sorted((revision / "dist").glob("openswarm-*.whl"))
    sdists = sorted((revision / "dist").glob("openswarm-*.tar.gz"))
    if len(wheels) != 1 or len(sdists) != 1:
        raise ValueError(f"expected one SDK wheel and one sdist under {revision / 'dist'}")
    artifacts = {}
    for key, path in (("openswarm", release / "openswarm"), ("swarm", release / "swarm"),
                      ("wheel", wheels[0]), ("sdist", sdists[0])):
        if path.is_symlink() or not path.is_file():
            raise ValueError(f"build output missing: {key}")
        artifacts[key] = {"path": str(path), "sha256": sha256_file(path), "size": path.stat().st_size}
    record = {"schema": 1, "head": revision.name, "source_sha256": gate["source_sha256"], "artifacts": artifacts}
    save(revision / "build.json", record)
    log.write((json.dumps(record, indent=2, sort_keys=True) + "\n").encode())
    return {"artifacts": artifacts, "build_json": str(revision / "build.json")}


def run_gate(name: str) -> int:
    (EVIDENCE / "verified.json").unlink(missing_ok=True)
    commit = head()
    run_id = f"{time.strftime('%Y%m%dT%H%M%SZ', time.gmtime())}-{uuid.uuid4().hex[:8]}"
    gate = plan(name, commit, run_id)
    before = source_digest()
    gate["source_sha256"] = before
    started = time.time()
    deadline = started + gate["minutes"] * 60
    directory = EVIDENCE / name / run_id
    directory.mkdir(parents=True)
    log = directory / "output.log"
    environment = os.environ.copy()
    for key in gate["unset"]:
        environment.pop(key, None)
    environment["PYTHONDONTWRITEBYTECODE"] = "1"
    environment.update(gate["env"])
    declared = gate["env"]
    gate["env"] = environment
    steps = gate["steps"]
    error = None
    extra = {}
    pending = {
        "schema": SCHEMA,
        "gate": name,
        "run_id": run_id,
        "argv": steps[0],
        "steps": steps,
        "cwd": str(gate["cwd"].relative_to(ROOT)) if gate["cwd"] != ROOT else ".",
        "env": declared,
        "head": commit,
        "source_sha256": before,
        "source_after_sha256": None,
        "started_unix": started,
        "finished_unix": None,
        "exit_code": None,
        "log": str(log.relative_to(EVIDENCE)),
        "log_sha256": None,
        "error": "running or interrupted; completion is unproven",
    }
    save(directory / "receipt.json", pending)
    save(EVIDENCE / f"{name}.json", pending)
    print(f"OpenSwarm gate {name}: {' && '.join(' '.join(step) for step in steps)}", flush=True)
    code = 0
    with log.open("wb") as stream:
        try:
            if gate["prepare"]:
                extra.update(gate["prepare"](gate, stream, deadline))
            for step in steps:
                code = run_step(step, gate["cwd"], environment, stream, deadline - time.time())
                if code != 0:
                    break
            if code == 0 and gate["finish"]:
                extra.update(gate["finish"](gate, stream, deadline))
        except (subprocess.TimeoutExpired, OSError, ValueError) as exc:
            error, code = str(exc), 1
        stream.flush()
        os.fsync(stream.fileno())
    try:
        after = source_digest()
    except ValueError as exc:
        after, error, code = None, f"source tree unreadable after the gate ({exc}); the attempt is refused", 1
    if after is not None and before != after:
        error, code = "source changed during the gate; run again against a stable tree", 1
    strays = [p for p in ("target", ".venv", ".pytest_cache", ".ruff_cache", "output") if (RUST / p).exists()]
    if strays:
        error, code = f"a gate wrote {', '.join(strays)} under src/rust; outputs belong under .build/ or .runs/", 1
    log_bytes = log.read_bytes()
    text = log_bytes.decode(errors="replace")
    sys.stdout.write(text)
    receipt = dict(pending)
    receipt.update(
        {
            "source_after_sha256": after,
            "finished_unix": time.time(),
            "exit_code": code,
            "log_sha256": hashlib.sha256(log_bytes).hexdigest(),
            "error": error,
        }
    )
    if name == "integration-process":
        # Teardown of the CLI's nested process groups is proven only by the run's own record; absent that line,
        # or while host service groups are not recorded, the receipt says so.
        found = re.findall(r"nested groups: ([^(\n]+)", text)
        receipt["nested_groups"] = found[-1].strip() if found and code == 0 else "not proven"
    if name in COUNTED:
        receipt["counts"] = counts(name, text)
        if code == 0 and not receipt["counts"]["passed"]:
            error, code = "the gate passed but its log counts no passed tests; refusing uncounted evidence", 1
        if code == 0 and name in FINAL_GATES and receipt["counts"]["skipped"]:
            error, code = f"{receipt['counts']['skipped']} tests skipped: the reference gate accepts no skips", 1
        receipt.update({"exit_code": code, "error": error})
    receipt.update(extra)
    save(directory / "receipt.json", receipt)
    save(EVIDENCE / f"{name}.json", receipt)
    print(f"Receipt: {directory / 'receipt.json'}", flush=True)
    if error:
        print(error, file=sys.stderr)
    return code


def verify(names: tuple = ROUTINE_GATES) -> int:
    """Verify every routine gate's receipt (the evidence target), or only the named ones for a partial summary."""
    (EVIDENCE / "verified.json").unlink(missing_ok=True)
    expected = source_digest()
    commit = head()
    receipts = {}
    for name in names:
        path = EVIDENCE / f"{name}.json"
        if not path.is_file():
            raise ValueError(f"no receipt for gate {name}; run npm run check")
        receipt = json.loads(path.read_text())
        gate = plan(name, commit, str(receipt.get("run_id", "")))
        if (
            receipt["schema"] != SCHEMA
            or receipt["gate"] != name
            or receipt["steps"] != gate["steps"]
            or receipt["env"] != gate["env"]
        ):
            raise ValueError(f"invalid gate receipt: {name}")
        if (
            receipt["exit_code"] != 0
            or receipt["head"] != commit
            or receipt["source_sha256"] != expected
            or receipt["source_after_sha256"] != expected
        ):
            raise ValueError(f"gate {name} is failed or stale; run npm run check")
        log = EVIDENCE / receipt["log"]
        if (
            not log.resolve().is_relative_to(EVIDENCE.resolve())
            or log.is_symlink()
            or not log.is_file()
        ):
            raise ValueError(f"invalid log path: {name}")
        if hashlib.sha256(log.read_bytes()).hexdigest() != receipt["log_sha256"]:
            raise ValueError(f"gate log digest differs: {name}")
        receipts[name] = receipt["run_id"]
    summary = {
        "schema": SCHEMA,
        "head": commit,
        "source_sha256": expected,
        "verified_unix": time.time(),
        "complete": set(names) >= set(ROUTINE_GATES),
        "gates": receipts,
    }
    save(EVIDENCE / "verified.json", summary)
    print(json.dumps(summary, indent=2, sort_keys=True))
    return 0


def execute(name: str) -> int:
    """Run a gate's steps directly, output streaming, no receipt: what `just <gate>` does while iterating."""
    gate = plan(name, head(), f"local-{time.strftime('%Y%m%dT%H%M%SZ', time.gmtime())}")
    environment = os.environ.copy()
    for key in gate["unset"]:
        environment.pop(key, None)
    environment["PYTHONDONTWRITEBYTECODE"] = "1"
    environment.update(gate["env"])
    gate["env"] = environment
    gate["source_sha256"] = source_digest()
    deadline = time.time() + gate["minutes"] * 60
    stream = sys.stdout.buffer
    if gate["prepare"]:
        gate["prepare"](gate, stream, deadline)
    for step in gate["steps"]:
        code = run_step(step, gate["cwd"], environment, stream, deadline - time.time())
        if code != 0:
            return code
    if gate["finish"]:
        gate["finish"](gate, stream, deadline)
    return 0


def show(name: str) -> int:
    """Print a gate's working directory, environment and steps as a shell snippet (what `just <gate>` runs)."""
    gate = plan(name, head(), "<run-id>")
    print(f"cd {gate['cwd']}")
    for key in gate["unset"]:
        print(f"unset {key}")
    for key, value in sorted(gate["env"].items()):
        print(f"export {key}={value}")
    for step in gate["steps"]:
        print(" ".join(step))
    return 0


if __name__ == "__main__":
    try:
        args = sys.argv[1:]
        if args == ["--list"]:
            print("\n".join(GATES))
            raise SystemExit(0)
        if args == ["--fetch-advisory-db"]:
            raise SystemExit(fetch_advisory_db())
        if len(args) == 2 and args[0] == "--show" and args[1] in GATES:
            raise SystemExit(show(args[1]))
        if len(args) == 2 and args[0] == "--exec" and args[1] in GATES:
            raise SystemExit(execute(args[1]))
        if args and args[0] == "verify":
            unknown = [gate for gate in args[1:] if gate not in GATES]
            if unknown:
                raise ValueError(f"unknown gates: {' '.join(unknown)}")
            raise SystemExit(verify(tuple(args[1:]) or ROUTINE_GATES))
        name = args[0] if len(args) == 1 else ""
        if name not in GATES:
            raise ValueError(
                "usage: python3 src/smithers/gate.py <gate>|verify [gate...]|--list|--show <gate>|--exec <gate>"
                "|--fetch-advisory-db; gates: " + " ".join(GATES)
            )
        raise SystemExit(run_gate(name))
    except (ValueError, KeyError, OSError, json.JSONDecodeError) as exc:
        print(f"OpenSwarm gate refused: {exc}", file=sys.stderr)
        raise SystemExit(1) from exc
