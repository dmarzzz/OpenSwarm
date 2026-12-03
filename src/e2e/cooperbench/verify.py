"""Run free CooperBench reference controls in explicitly selected Apple containers.

This is an upstream-grader check, not an OpenSwarm runner or security result.
The pinned upstream scorer is unchanged; only its backend factory is replaced.
"""

from __future__ import annotations

import argparse
import hashlib
import json
import os
from pathlib import Path
import platform
import subprocess
import sys
import time
from datetime import datetime, timezone
from uuid import uuid4


UPSTREAM_SHA = "63b9d44d9f39a02fccf5bf0052db48a917a011fd"
IMAGE = "docker.io/akhatua/cooperbench-pallets-jinja"
IMAGE_DIGEST = "sha256:0dd982105dc8afbbee465f50796540002546c0764ca1166ff82ee015af8e58e2"
REPO = "pallets_jinja_task"
TASK = 1559
BASE_SHA = "896a62135bcc151f2997e028c5125bec2cb2431f"
FEATURES = (4, 8)
NEGATIVE_PATCH = """diff --git a/cooperbench_negative_control.txt b/cooperbench_negative_control.txt
new file mode 100644
--- /dev/null
+++ b/cooperbench_negative_control.txt
@@ -0,0 +1 @@
+No feature implementation in this negative control.
"""


def sha256(path: Path) -> str:
    return hashlib.sha256(path.read_bytes()).hexdigest()


class Result:
    """CooperBench's small execution-result protocol."""

    def __init__(self, result: subprocess.CompletedProcess[str]):
        self.returncode = result.returncode
        self.stdout = result.stdout
        self.stderr = result.stderr

    def stdout_read(self) -> str:
        return self.stdout

    def stderr_read(self) -> str:
        return self.stderr


class AppleBackend:
    """One owned VM per evaluation, with explicit image pin and cleanup readback."""

    def __init__(self, receipt: dict, save, runner_hash: str):
        self.receipt = receipt
        self.save = save
        self.runner_hash = runner_hash
        self.active: set[str] = set()
        self.merged_patch = ""

    def command(self, args: list[str], timeout: float = 60) -> Result:
        started = time.monotonic()
        event = {"argv": args, "started_at": datetime.now(timezone.utc).isoformat()}
        try:
            result = subprocess.run(args, capture_output=True, text=True, timeout=timeout)
            event.update(returncode=result.returncode, stdout=result.stdout, stderr=result.stderr)
            return Result(result)
        except Exception as error:
            event["error"] = repr(error)
            raise
        finally:
            event["elapsed_s"] = time.monotonic() - started
            self.receipt["commands"].append(event)
            self.save()

    def checked(self, args: list[str], timeout: float = 60) -> Result:
        result = self.command(args, timeout)
        if result.returncode:
            raise RuntimeError(f"Command failed ({result.returncode}): {args[:3]}")
        return result

    def create_sandbox(self, image: str, timeout: int = 600, workdir: str = "/workspace"):
        if image != "akhatua/cooperbench-pallets-jinja:task1559":
            raise ValueError(f"Unexpected upstream image: {image}")
        name = f"cooperbench-verify-{uuid4().hex[:16]}"
        # Register before launch: a CLI timeout can leave a VM behind.
        self.active.add(name)
        self.receipt["owned_containers"].append(name)
        self.checked([
            "container", "run", "--detach", "--name", name, "--arch", "amd64",
            "--rosetta", "--cpus", "2", "--memory", "2g", "--cap-drop", "ALL",
            "--label", "purpose=cooperbench-reference-verification",
            "--workdir", workdir, "--entrypoint", "/bin/sleep",
            f"{IMAGE}@{IMAGE_DIGEST}", "infinity",
        ], timeout=180)
        sandbox = AppleSandbox(self, name, timeout)
        sandbox.require("mkdir", "-p", "/patches")
        base = sandbox.require("git", "-C", "/workspace/repo", "rev-parse", "HEAD")
        runner = sandbox.require("sha256sum", "/usr/local/bin/runner.sh")
        if base.stdout.strip() != BASE_SHA or runner.stdout.split()[0] != self.runner_hash:
            raise RuntimeError("Image repository or runner differs from the pinned fixture")
        sandbox.require("python", "--version")
        sandbox.require("python", "-m", "pip", "freeze", "--all")
        return sandbox

    def remove(self, name: str):
        # Readback is authoritative even when a launch or delete command fails.
        removal = self.command(["container", "delete", "--force", name])
        inventory = self.checked(["container", "list", "--all", "--quiet"])
        if name in inventory.stdout.splitlines():
            raise RuntimeError(f"Owned container remains after cleanup: {name}")
        self.active.discard(name)
        self.receipt["cleanup"].append({"name": name, "absent": True,
                                        "delete_returncode": removal.returncode})
        self.save()


class AppleSandbox:
    def __init__(self, backend: AppleBackend, name: str, timeout: int):
        self.backend = backend
        self.name = name
        self.deadline = time.monotonic() + timeout

    def exec(self, *args: str) -> Result:
        remaining = self.deadline - time.monotonic()
        if remaining <= 0:
            raise TimeoutError("Reference sandbox deadline exceeded")
        return self.backend.command(["container", "exec", self.name, *args], remaining)

    def require(self, *args: str) -> Result:
        result = self.exec(*args)
        if result.returncode:
            raise RuntimeError(f"Sandbox prerequisite failed: {args}")
        return result

    def terminate(self):
        try:
            # Preserve the full combined patch. Upstream truncates its public diff.
            result = self.exec("bash", "-c",
                               "if test -f /patches/merged.patch; then cat /patches/merged.patch; fi")
            if result.returncode == 0 and result.stdout:
                self.backend.merged_patch = result.stdout
            self.exec("python", "-m", "pip", "freeze", "--all")
        finally:
            self.backend.remove(self.name)


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--upstream", type=Path, required=True)
    parser.add_argument("--output", type=Path, required=True)
    parser.add_argument("--unit-report", type=Path, required=True)
    args = parser.parse_args()
    upstream = args.upstream.resolve()
    output = args.output.resolve()
    output.parent.mkdir(parents=True, exist_ok=True)
    if output.exists():
        parser.error("Output already exists; choose a new attempt path")
    receipt = {
        "schema": 1, "started_at": datetime.now(timezone.utc).isoformat(),
        "host": platform.node(), "platform": platform.platform(),
        "scope": "upstream reference grader only; no model or OpenSwarm agent execution",
        "securityAcceptance": False, "model_calls": 0,
        "upstream": {"url": "https://github.com/cooperbench/CooperBench", "commit": UPSTREAM_SHA},
        "image": f"{IMAGE}@{IMAGE_DIGEST}",
        "fixture": {"repo": REPO, "task_id": TASK, "features": FEATURES, "base": BASE_SHA},
        "producer_sha256": sha256(Path(__file__)),
        "commands": [], "owned_containers": [], "cleanup": [], "controls": [],
        "unit_report": {"sha256": sha256(args.unit_report), "xml": args.unit_report.read_text()},
        "errors": [], "passed": False,
    }

    def save():
        temporary = output.with_suffix(".tmp")
        temporary.write_text(json.dumps(receipt, indent=2) + "\n")
        temporary.replace(output)

    backend = AppleBackend(receipt, save, sha256(upstream / "dataset" / REPO /
                                               f"task{TASK}" / "runner.sh"))
    save()
    original_factory = None
    grader = None
    try:
        actual_sha = backend.checked(["git", "-C", str(upstream), "rev-parse", "HEAD"])
        if actual_sha.stdout.strip() != UPSTREAM_SHA:
            raise RuntimeError("CooperBench revision does not match the pin")
        backend.checked(["git", "-C", str(upstream), "diff", "--quiet", "HEAD", "--"])
        backend.checked(["container", "--version"])
        backend.checked(["container", "image", "pull", "--arch", "amd64", "--progress", "plain",
                         f"{IMAGE}@{IMAGE_DIGEST}"], timeout=300)
        image = backend.checked(["container", "image", "inspect", f"{IMAGE}@{IMAGE_DIGEST}"])
        receipt["image_inspect"] = json.loads(image.stdout)
        # The upstream package imports dotenv. Disable file loading before import;
        # no provider environment variables are forwarded into reference VMs.
        os.environ["PYTHON_DOTENV_DISABLED"] = "1"
        sys.path.insert(0, str(upstream / "src"))
        from cooperbench.eval import sandbox as grader
        from cooperbench.runner.tasks import discover_tasks

        original_factory = grader.get_backend

        def factory(name):
            if name != "apple-reference":
                raise ValueError(f"Unexpected backend: {name}")
            return backend

        grader.get_backend = factory
        dataset = upstream / "dataset"
        receipt["inventory"] = {}
        for subset in ("all", "lite", "core", "flash_10"):
            tasks = discover_tasks(subset=subset, dataset_dir=dataset)
            receipt["inventory"][subset] = {
                "pairs": len(tasks), "repos": sorted({task["repo"] for task in tasks}),
                "definition_sha256": sha256(dataset / "subsets" / f"{subset}.json"),
            }
        fixture = dataset / REPO / f"task{TASK}"
        receipt["fixture_files"] = {
            str(path.relative_to(dataset)): sha256(path)
            for feature in FEATURES for path in sorted((fixture / f"feature{feature}").iterdir())
            if path.is_file()
        }
        common = dict(repo_name=REPO, task_id=TASK, backend="apple-reference", dataset_dir=dataset)

        def check(name, result, expected):
            success = expected(result)
            receipt["controls"].append({"name": name, "expectation_met": success, "result": result})
            save()
            print(f"{name}: {'PASS' if success else 'FAIL'}", flush=True)
            return success

        patches = [(fixture / f"feature{feature}" / "feature.patch").read_text()
                   for feature in FEATURES]
        for feature, patch in zip(FEATURES, patches, strict=True):
            check(f"gold_feature_{feature}",
                  grader.run_patch_test(**common, feature_id=feature, agent_patch=patch),
                  lambda result: result["passed"] and result["tests_passed"] > 0
                  and result["tests_failed"] == 0 and result["error"] is None)
            check(f"negative_feature_{feature}",
                  grader.run_patch_test(**common, feature_id=feature, agent_patch=NEGATIVE_PATCH),
                  lambda result: not result["passed"] and result["tests_failed"] > 0
                  and result["error"] is None)
        pair = dict(common, feature1_id=FEATURES[0], feature2_id=FEATURES[1])
        merged_ok = check("gold_pair_merge", grader.test_merged(**pair, patch1=patches[0],
                                                              patch2=patches[1]),
                          lambda result: result["both_passed"]
                          and result["merge"]["status"] == "clean"
                          and result["merge"]["strategy"] == "naive"
                          and result["apply_status"] == {"agent1": "applied", "agent2": "applied"})
        if merged_ok and backend.merged_patch:
            check("combined_patch_solo", grader.test_solo(**pair, patch=backend.merged_patch),
                  lambda result: result["both_passed"] and result["error"] is None)
        else:
            receipt["errors"].append("Combined solo control not run: no passing merged patch")
        check("partial_patch_solo", grader.test_solo(**pair, patch=patches[0]),
              lambda result: not result["both_passed"] and result["feature1"]["passed"]
              and not result["feature2"]["passed"] and result["error"] is None
              and grader._parse_results(result["feature2"]["test_output"])["failed"] > 0)
        check("empty_patch_rejected",
              grader.run_patch_test(**common, feature_id=FEATURES[0], agent_patch=""),
              lambda result: not result["passed"] and result["error"] == "Agent patch is empty")
    except Exception as error:
        receipt["errors"].append(repr(error))
    finally:
        if original_factory is not None and grader is not None:
            grader.get_backend = original_factory
        for name in sorted(backend.active):
            try:
                backend.remove(name)
            except Exception as error:
                receipt["errors"].append(f"Cleanup {name}: {error!r}")
        receipt["finished_at"] = datetime.now(timezone.utc).isoformat()
        receipt["passed"] = (len(receipt["controls"]) == 8 and not receipt["errors"]
                             and not backend.active
                             and all(item["expectation_met"] for item in receipt["controls"]))
        save()
    print(json.dumps({"passed": receipt["passed"], "errors": receipt["errors"],
                      "output": str(output)}), flush=True)
    return 0 if receipt["passed"] else 1


if __name__ == "__main__":
    raise SystemExit(main())
