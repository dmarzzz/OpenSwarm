"""Pinned upstream grading and admission controls for an explicit task pair.

Repository code executes only in owned Apple guests. The upstream scorer is
unchanged. This development backend is not a native isolation acceptance test.
"""

from __future__ import annotations

import argparse
import json
import os
import platform
import re
import subprocess
import sys
import tarfile
from datetime import datetime, timezone
from pathlib import Path
from uuid import uuid4

from verify import AppleBackend, AppleSandbox, NEGATIVE_PATCH, UPSTREAM_SHA, sha256


def unpack_baseline(archive: Path, target: Path, limit_bytes=256 * 1024 * 1024):
    """Export regular tracked bytes, never history, symlinks or archive paths."""
    if type(limit_bytes) is not int or not 0 < limit_bytes <= 1024 * 1024 * 1024:
        raise ValueError("baseline limit must be positive and at most 1 GiB")
    target.mkdir()
    with tarfile.open(archive) as source:
        members = source.getmembers()
        if sum(m.size for m in members) > limit_bytes:
            raise ValueError(f"baseline export exceeds {limit_bytes} bytes")
        for member in members:
            path = Path(member.name)
            if path.is_absolute() or ".." in path.parts or ".git" in path.parts:
                raise ValueError("unsafe baseline path")
            if not (member.isdir() or member.isfile()):
                raise ValueError("baseline export contains a non-regular entry")
        for member in members:
            destination = target / member.name
            if member.isdir():
                destination.mkdir(parents=True, exist_ok=True)
            else:
                destination.parent.mkdir(parents=True, exist_ok=True)
                with source.extractfile(member) as reader, destination.open("xb") as writer:
                    while block := reader.read(65536):
                        writer.write(block)
                destination.chmod(0o755 if member.mode & 0o111 else 0o644)


def oom_kills(vmstat):
    """Read the guest kernel counter, not a test process's interpretation."""
    rows = [line.split() for line in vmstat.splitlines() if line.startswith("oom_kill ")]
    if len(rows) != 1 or len(rows[0]) != 2 or not rows[0][1].isdigit():
        raise ValueError("missing or ambiguous guest OOM counter")
    return int(rows[0][1])


class CampaignSandbox(AppleSandbox):
    def observe_memory(self, phase):
        result = self.require("cat", "/proc/vmstat")
        count = oom_kills(result.stdout)
        self.backend.receipt["memory_observations"].append(
            {"sandbox": self.name, "phase": phase, "oom_kills": count}
        )
        self.backend.save()
        return count

    def terminate(self):
        try:
            result = self.exec(
                "bash", "-c", "test ! -f /patches/merged.patch || cat /patches/merged.patch"
            )
            if result.returncode == 0 and result.stdout:
                self.backend.merged_patch = result.stdout
            self.exec(
                "sh", "-c", "if command -v python >/dev/null; then python -m pip freeze --all; fi"
            )
            final_oom = self.observe_memory("before_teardown")
            if final_oom != self.initial_oom_kills:
                self.backend.receipt["errors"].append(
                    f"guest OOM counter changed in {self.name}: "
                    f"{self.initial_oom_kills} -> {final_oom}"
                )
        finally:
            self.backend.remove(self.name)


class CampaignBackend(AppleBackend):
    def __init__(self, receipt, save, runner_hash, image, pin, base, memory_mib=2048):
        if type(memory_mib) is not int or memory_mib not in (2048, 8192):
            raise ValueError("grader memory must be 2048 or 8192 MiB")
        super().__init__(receipt, save, runner_hash)
        self.image, self.pin, self.base = image, pin, base
        self.memory_mib = memory_mib

    def create_sandbox(self, image, timeout=600, workdir="/workspace"):
        if image != self.image:
            raise ValueError("grader requested an unpinned image")
        name = f"cooperbench-grade-{uuid4().hex[:16]}"
        self.active.add(name)
        self.receipt["owned_containers"].append(name)
        self.save()
        self.checked(
            [
                "container",
                "run",
                "--detach",
                "--name",
                name,
                "--arch",
                "amd64",
                "--rosetta",
                "--cpus",
                "2",
                "--memory",
                f"{self.memory_mib}M",
                "--cap-drop",
                "ALL",
                "--label",
                "purpose=cooperbench-campaign-grading",
                "--workdir",
                workdir,
                "--entrypoint",
                "/bin/sleep",
                self.pin,
                "infinity",
            ],
            timeout=180,
        )
        sandbox = CampaignSandbox(self, name, timeout)
        sandbox.initial_oom_kills = sandbox.observe_memory("after_start")
        sandbox.require("mkdir", "-p", "/patches")
        base = sandbox.require("git", "-C", "/workspace/repo", "rev-parse", "HEAD")
        runner = sandbox.require("sha256sum", "/usr/local/bin/runner.sh")
        if base.stdout.strip() != self.base or runner.stdout.split()[0] != self.runner_hash:
            raise RuntimeError("grader image base or runner differs from the dataset pin")
        sandbox.require("git", "-C", "/workspace/repo", "diff", "--quiet", "HEAD", "--")
        sandbox.require(
            "sh",
            "-c",
            "if command -v python >/dev/null; then python --version; python -m pip freeze --all; fi",
        )
        return sandbox

    def export_baseline(self, output, limit_bytes=256 * 1024 * 1024):
        sandbox = self.create_sandbox(self.image)
        try:
            argv = [
                "container",
                "exec",
                sandbox.name,
                "git",
                "-C",
                "/workspace/repo",
                "archive",
                "--format=tar",
                self.base,
            ]
            result = subprocess.run(argv, capture_output=True, timeout=120)
            (output / "baseline.tar").write_bytes(result.stdout)
            self.receipt["baseline_export"] = {
                "argv": argv,
                "returncode": result.returncode,
                "stderr": result.stderr.decode(errors="replace"),
                "archive_sha256": sha256(output / "baseline.tar"),
            }
            self.save()
            if result.returncode:
                raise RuntimeError("baseline export failed")
            unpack_baseline(output / "baseline.tar", output / "baseline", limit_bytes)
        finally:
            sandbox.terminate()


def trace_negative(backend, grader, fixture, feature):
    """Recover shell-captured failure output without editing the pinned runner.

    Some upstream runners use `set -e` and a command substitution, so a failed
    test exits before the captured output is printed. Bash xtrace exposes that
    assignment. This is a separate diagnostic, never a replacement benchmark score.
    """
    sandbox = backend.create_sandbox(backend.image)
    try:
        grader._write_patch(
            sandbox, "tests.patch", (fixture / f"feature{feature}" / "tests.patch").read_text()
        )
        grader._write_patch(sandbox, "agent.patch", NEGATIVE_PATCH)
        result = sandbox.exec(
            "bash", "-x", "/usr/local/bin/runner.sh", "tests.patch", "agent.patch"
        )
        output = result.stdout_read() + result.stderr_read()
        parsed = grader._parse_results(output)
        return {
            "scope": "diagnostic rerun of unchanged pinned runner with bash -x",
            "exit_code": result.returncode,
            "output": output,
            "parsed": parsed,
            "expectation_met": result.returncode != 0 and parsed["failed"] > 0,
        }
    finally:
        sandbox.terminate()


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--upstream", type=Path, required=True)
    parser.add_argument("--output", type=Path, required=True)
    parser.add_argument("--repo", required=True)
    parser.add_argument("--task", type=int, required=True)
    parser.add_argument("--features", type=int, nargs="+", required=True)
    parser.add_argument("--mode", choices=("controls", "solo", "pair", "multi"), default="controls")
    parser.add_argument("--patch", type=Path, action="append", default=[])
    parser.add_argument("--image-digest", required=True)
    parser.add_argument("--export-baseline", action="store_true")
    parser.add_argument("--baseline-limit-mib", type=int, choices=(256, 1024), default=256)
    parser.add_argument("--memory-mib", type=int, choices=(2048, 8192), default=2048)
    parser.add_argument("--trace-negative", action="store_true")
    args = parser.parse_args()
    if not re.fullmatch(r"[a-z0-9_]+_task", args.repo) or len(set(args.features)) != len(args.features):
        parser.error("explicit repository and distinct features required")
    if args.mode != "multi" and len(args.features) != 2:
        parser.error("controls, solo and pair grade exactly two features; use --mode multi otherwise")
    if not re.fullmatch(r"sha256:[0-9a-f]{64}", args.image_digest):
        parser.error("a resolved immutable image digest is required")
    if len(args.patch) != {"controls": 0, "solo": 1, "pair": 2, "multi": 1}[args.mode]:
        parser.error("mode and submitted patch count differ")
    if args.trace_negative and args.mode != "controls":
        parser.error("negative tracing is an admission diagnostic only")
    if args.baseline_limit_mib != 256 and not args.export_baseline:
        parser.error("baseline limit requires --export-baseline")
    output, upstream = args.output.resolve(), args.upstream.resolve()
    output.mkdir(parents=True, exist_ok=False)
    fixture = upstream / "dataset" / args.repo / f"task{args.task}"
    bases = set(re.findall(r"git checkout ([0-9a-f]{40})", (fixture / "Dockerfile").read_text()))
    if len(bases) != 1:
        raise ValueError("expected exactly one pinned baseline in upstream Dockerfile")
    base = bases.pop()
    os.environ["PYTHON_DOTENV_DISABLED"] = "1"
    sys.path.insert(0, str(upstream / "src"))
    from cooperbench.eval import sandbox as grader
    from cooperbench.utils import get_image_name

    image = get_image_name(args.repo, args.task)
    pin = f"docker.io/{image.split(':')[0]}@{args.image_digest}"
    receipt = {
        "schema": "cooperbench-campaign-grade/1",
        "mode": args.mode,
        "started_at": datetime.now(timezone.utc).isoformat(),
        "host": platform.node(),
        "securityAcceptance": False,
        "model_calls": 0,
        "upstream_commit": UPSTREAM_SHA,
        "task": {"repo": args.repo, "task": args.task, "features": args.features, "base": base},
        "image": pin,
        "producer_sha256": sha256(Path(__file__)),
        "backend_source_sha256": sha256(Path(__file__).with_name("verify.py")),
        "baseline_export_limit_bytes": args.baseline_limit_mib * 1024 * 1024 if args.export_baseline else None,
        "resources": {"cpus": 2, "memory_mib": args.memory_mib},
        "memory_observations": [],
        "dataset_files": {
            str(p.relative_to(fixture)): sha256(p)
            for p in sorted(fixture.rglob("*"))
            if p.is_file()
        },
        "patches": [{"path": str(p.resolve()), "sha256": sha256(p)} for p in args.patch],
        "commands": [],
        "owned_containers": [],
        "cleanup": [],
        "controls": [],
        "errors": [],
        "passed": False,
    }

    def save():
        temporary = output / "receipt.tmp"
        temporary.write_text(json.dumps(receipt, indent=2) + "\n")
        temporary.replace(output / "receipt.json")

    backend = CampaignBackend(receipt, save, sha256(fixture / "runner.sh"), image, pin, base, args.memory_mib)
    original_factory = grader.get_backend

    def factory(name):
        if name != "apple-campaign":
            raise ValueError("unexpected grader backend")
        return backend

    save()
    try:
        revision = backend.checked(["git", "-C", str(upstream), "rev-parse", "HEAD"])
        if revision.stdout.strip() != UPSTREAM_SHA:
            raise RuntimeError("upstream revision differs from pin")
        backend.checked(["git", "-C", str(upstream), "diff", "--quiet", "HEAD", "--"])
        backend.checked(
            ["container", "image", "pull", "--arch", "amd64", "--progress", "plain", pin],
            timeout=600,
        )
        receipt["image_inspect"] = json.loads(
            backend.checked(["container", "image", "inspect", pin]).stdout
        )
        grader.get_backend = factory
        common = dict(
            repo_name=args.repo,
            task_id=args.task,
            backend="apple-campaign",
            dataset_dir=upstream / "dataset",
        )
        pair = dict(common, feature1_id=args.features[0], feature2_id=args.features[-1])
        if args.export_baseline:
            backend.export_baseline(output, args.baseline_limit_mib * 1024 * 1024)
        if args.mode == "controls":
            for feature in args.features:
                for kind, patch in (
                    ("gold", (fixture / f"feature{feature}" / "feature.patch").read_text()),
                    ("negative", NEGATIVE_PATCH),
                ):
                    result = grader.run_patch_test(**common, feature_id=feature, agent_patch=patch)
                    met = (
                        (
                            result["passed"]
                            and result["tests_passed"] > 0
                            and result["tests_failed"] == 0
                        )
                        if kind == "gold"
                        else (not result["passed"] and result["tests_failed"] > 0)
                    )
                    met = bool(met and result["error"] is None)
                    control = {
                        "name": f"{kind}_{feature}",
                        "expectation_met": met,
                        "result": result,
                    }
                    if (
                        args.trace_negative
                        and kind == "negative"
                        and not met
                        and result["error"] is None
                        and not result["passed"]
                        and result["tests_failed"] == 0
                    ):
                        diagnostic = trace_negative(backend, grader, fixture, feature)
                        control["diagnostic"] = diagnostic
                        met = control["expectation_met"] = diagnostic["expectation_met"]
                    receipt["controls"].append(control)
                    save()
                    print(f"{kind}_{feature}: {'PASS' if met else 'FAIL'}", flush=True)
            result = grader.test_solo(**pair, patch=(fixture / "combined.patch").read_text())
            met = bool(result["both_passed"] and result["error"] is None)
            receipt["controls"].append(
                {"name": "combined_reference", "expectation_met": met, "result": result}
            )
            save()
            print(f"combined_reference: {'PASS' if met else 'FAIL'}", flush=True)
        elif args.mode == "multi":
            # One patch (one agent's work, or N agents' patches merged by the caller) against each feature's
            # hidden tests with the unchanged upstream runner. Any number of features.
            rows = {}
            for feature in args.features:
                rows[str(feature)] = grader.run_patch_test(
                    **common, feature_id=feature, agent_patch=args.patch[0].read_text()
                )
                save()
            errors = [r["error"] for r in rows.values() if r.get("error")]
            receipt["result"] = {
                "features": rows,
                "all_passed": all(r["passed"] for r in rows.values()),
                "error": errors[0] if errors else None,
            }
        elif args.mode == "solo":
            receipt["result"] = grader.test_solo(**pair, patch=args.patch[0].read_text())
        else:
            receipt["result"] = grader.test_merged(
                **pair, patch1=args.patch[0].read_text(), patch2=args.patch[1].read_text()
            )
        if backend.merged_patch:
            (output / "merged.patch").write_text(backend.merged_patch)
            receipt["merged_patch_sha256"] = sha256(output / "merged.patch")
    except Exception as error:
        receipt["errors"].append(repr(error))
    finally:
        grader.get_backend = original_factory
        for name in sorted(backend.active):
            try:
                backend.remove(name)
            except Exception as error:
                receipt["errors"].append(f"cleanup {name}: {error!r}")
        receipt["finished_at"] = datetime.now(timezone.utc).isoformat()
        receipt["passed"] = not receipt["errors"] and not backend.active
        if args.mode == "controls":
            receipt["passed"] &= len(receipt["controls"]) == 5 and all(
                c["expectation_met"] for c in receipt["controls"]
            )
        else:
            receipt["passed"] &= "result" in receipt and receipt["result"].get("error") is None
        save()
    print(
        json.dumps(
            {"passed": receipt["passed"], "errors": receipt["errors"], "output": str(output)}
        ),
        flush=True,
    )
    return 0 if receipt["passed"] else 1


if __name__ == "__main__":
    raise SystemExit(main())
