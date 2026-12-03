#!/usr/bin/env python3
"""Exercise copied binaries and a non-editable SDK wheel outside the checkout.

This proves installed packaging and a trusted process rehearsal, not isolation.
Build inputs are supplied explicitly and must be exactly the artifacts the
validated build record (``--build-json``) names and digests; this gate never
builds or downloads models. Every child runs in its own process group that
this script ends on timeout, interruption or a leftover after success.
"""
from __future__ import annotations

import argparse
import hashlib
import json
import os
from pathlib import Path
import shutil
import signal
import subprocess
import sys
import time
from typing import Optional

GRACE_S = 20.0


def sha256(path: Path) -> str:
    digest = hashlib.sha256()
    with path.open("rb") as stream:
        for block in iter(lambda: stream.read(1 << 20), b""):
            digest.update(block)
    return digest.hexdigest()


def require(condition: object, message: str) -> None:
    if not condition:
        raise RuntimeError(message)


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
    reap the leader and read back that the group is empty."""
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
            # A denied signal is not cleanup proof. Keep the bounded absence
            # readback: a disappearing group may vanish, a surviving one fails.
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


def run_owned(argv: list, cwd: Path, env: dict, stdout: Path, stderr: Path, timeout: float,
              grace: float = GRACE_S) -> tuple:
    """Run argv as the leader of a new process group. Returns (exit code or None, how it ended): "exited",
    "timed out; …", or "exited but left processes …". Interruption ends the group before propagating."""
    with stdout.open("wb") as out, stderr.open("wb") as err:
        child = subprocess.Popen(argv, cwd=cwd, env=env, stdout=out, stderr=err, start_new_session=True)
        ended = "interrupted"
        try:
            child.wait(timeout=timeout)
            ended = "exited"
        except subprocess.TimeoutExpired:
            ended = f"timed out after {timeout:.0f}s; " + end_group(child, grace)
        finally:
            child.poll()
            if group_alive(child.pid):
                leftover = end_group(child, 0.0)
                if ended == "exited":
                    ended = f"exited but left processes in its group; {leftover}"
    return child.returncode, ended


def validated_inputs(args: argparse.Namespace) -> dict:
    """The build record's artifacts, which the given inputs must be exactly (path and sha256)."""
    record_path = args.build_json.absolute()
    require(record_path.is_file() and not record_path.is_symlink(), "--build-json must be a regular file")
    record = json.loads(record_path.read_text())
    require(isinstance(record, dict) and record.get("schema") == 1 and isinstance(record.get("artifacts"), dict),
            f"{record_path} is not a schema 1 build record")
    inputs = {"build_json": {"path": str(record_path), "sha256": sha256(record_path), "head": record.get("head"),
                             "source_sha256": record.get("source_sha256")}}
    for key, name in (("binary", "openswarm"), ("swarm", "swarm"), ("wheel", "wheel")):
        path = getattr(args, key).absolute()
        require(path.is_file() and not path.is_symlink(), f"{key} must be a regular input")
        recorded = record["artifacts"].get(name) or {}
        require(str(path) == recorded.get("path"),
                f"{key} {path} is not the build record's {name} ({recorded.get('path')})")
        digest = sha256(path)
        require(digest == recorded.get("sha256"), f"{key} differs from the build record's digest")
        inputs[key] = {"path": str(path), "sha256": digest}
    return inputs


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--binary", required=True, type=Path)
    parser.add_argument("--swarm", required=True, type=Path)
    parser.add_argument("--wheel", required=True, type=Path)
    parser.add_argument("--build-json", required=True, type=Path,
                        help="the validated build record naming and digesting the three inputs")
    parser.add_argument("--evidence", required=True, type=Path)
    parser.add_argument("--python", default="3.12.13")
    args = parser.parse_args()
    root = Path(__file__).resolve().parents[2]
    evidence = args.evidence.absolute()
    evidence.mkdir(parents=True, exist_ok=False)
    require(not evidence.is_relative_to(root / "src"), "evidence must be outside src")
    prefix = evidence / "installed"
    prefix.mkdir()
    outside = evidence / "outside-checkout"
    outside.mkdir()
    receipt: dict = {
        "gate": "installed-smoke",
        "profile": "trusted-process-rehearsal",
        "security_acceptance": False,
        "started_ns": time.time_ns(),
        "steps": [],
        "ok": False,
    }
    # Do not inherit provider credentials, Python lookup paths, or checkout overrides.
    env = {
        key: os.environ[key]
        for key in ("PATH", "HOME", "SYSTEMROOT", "TMPDIR", "SSL_CERT_FILE")
        if key in os.environ
    }
    env.update({
        "PYTHONDONTWRITEBYTECODE": "1",
        "PYTHONNOUSERSITE": "1",
        "UV_CACHE_DIR": str(evidence / "uv-cache"),
        "UV_PYTHON_INSTALL_DIR": str(evidence / "python"),
    })

    def run(label: str, argv: list, timeout: int = 180) -> str:
        stdout, stderr = evidence / f"{label}.stdout", evidence / f"{label}.stderr"
        step: dict = {"name": label, "argv": argv, "started_ns": time.time_ns()}
        receipt["steps"].append(step)
        code, ended = run_owned(argv, outside, env, stdout, stderr, timeout)
        step.update({"exit_code": code, "ended": ended, "ended_ns": time.time_ns()})
        require(ended == "exited", f"{label} {ended}; retained logs and run record")
        require(code == 0, f"{label} failed ({code}); see {stderr}")
        require(stdout.stat().st_size <= 1 << 20, f"{label} output exceeds gate limit")
        return stdout.read_text()

    first_error: Optional[str] = None
    try:
        receipt["inputs"] = validated_inputs(args)
        uv = shutil.which("uv")
        require(uv, "uv is required")
        run("venv", [str(uv), "venv", "--python", args.python, str(prefix)])
        python = prefix / "bin/python"
        run("install", [str(uv), "pip", "install", "--python", str(python),
                        "--no-deps", "--offline", str(args.wheel.absolute())])
        for source, name in ((args.binary, "openswarm"), (args.swarm, "swarm")):
            target = prefix / "bin" / name
            shutil.copy2(source, target)
            target.chmod(0o755)
            require(sha256(target) == receipt["inputs"]["binary" if name == "openswarm" else "swarm"]["sha256"],
                    f"copied {name} hash mismatch against the build record")
        env["PATH"] = str(prefix / "bin") + os.pathsep + env.get("PATH", os.defpath)
        package = json.loads(run("sdk-location", [str(python), "-I", "-c",
            "import json, openswarm; from pathlib import Path; "
            "print(json.dumps({'path': str(Path(openswarm.__file__).resolve()), "
            "'version': openswarm.__version__}))"]))
        require(Path(package["path"]).is_relative_to(prefix), "SDK came from outside install prefix")
        receipt["sdk"] = package
        binary = str(prefix / "bin/openswarm")
        receipt["version"] = run("version", [binary, "--version"]).strip()
        spec = outside / "installed.toml"
        spec.write_text('''name = "installed-smoke"
[world]
name = "market"
seed = 7
duration_s = 8
[agents]
count = 3
client = "scripted"
policy = "greedy"
[sandbox]
kind = "process"
reason = "installed packaging test: trusted scripted agents, no isolation"
''')
        output = run("journey", [binary, "run", str(spec), "--runs", str(outside / "runs"),
                                  "--ready-timeout-s", "30", "--endgame-timeout-s", "15"])
        lines = output.splitlines()
        require(lines, "journey did not identify its run")
        record = Path(lines[0]).resolve()
        require(record.parent == (outside / "runs").resolve(), "run escaped its owned output directory")
        receipt["run"] = str(record)

        def load(name: str) -> dict:
            return json.loads((record / name).read_text())

        world, manifest, final = load("world.json"), load("manifest.json"), load("final.json")
        # Release binaries may carry their pinned SDK source as embedded support.
        # Both installed-wheel and carried-source resolution are checkout-free.
        require(world["via"] in {"installed", "carried"}, "world used checkout resolution")
        require(Path(world["argv"][0]).is_relative_to(prefix), "world launcher outside install prefix")
        receipt["world_resolution"] = world["via"]
        require(manifest["outcome"]["ok"] is True, "journey failed")
        require(manifest["sandbox"]["kind"] == "process", "unexpected sandbox profile")
        require(manifest["git"]["source"] == "build", "binary discovered a development checkout")
        require(manifest["stopErrors"] == [], "sandbox cleanup errors")
        require(len(manifest["stops"]) == 3, "missing sandbox stop proofs")
        require(all(n > 0 for n in final["actionsUsed"].values())
                and len(final["actionsUsed"]) == 3, "each installed agent must act")
        facts = [json.loads(line) for line in (record / "facts.jsonl").read_text().splitlines()]
        survivors = [f for f in facts if f.get("k") == "survivors"]
        require(len(survivors) == 3 and all(f["n"] == 0 for f in survivors), "missing/failed cleanup facts")
        require(load("replay.json")["match"] is True, "automatic replay mismatch")
        require(json.loads(run("replay", [binary, "replay", str(record)]))["match"] is True,
                "independent installed replay mismatch")
        receipt["ok"] = True
    except Exception as error:  # noqa: BLE001 - the receipt must record whatever failed first
        first_error = str(error)
        receipt["error"] = first_error
        print(first_error, file=sys.stderr)
    finally:
        receipt["ended_ns"] = time.time_ns()
        (evidence / "receipt.json").write_text(json.dumps(receipt, indent=2) + "\n")
    print(json.dumps({"ok": receipt["ok"], "receipt": str(evidence / "receipt.json")}))
    return 0 if receipt["ok"] else 1


if __name__ == "__main__":
    raise SystemExit(main())
