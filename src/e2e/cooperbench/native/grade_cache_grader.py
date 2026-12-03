"""Isolated, recorded HTTP-artifact cache wrapper for future grading jobs.

The shared producer, backend, dataset, image and runner remain unchanged. Each
fresh guest receives its own verified cache bytes before submitted patches.
This process holds an existing global grading slot; it never adds a ninth VM.
"""
import argparse
import contextlib
import hashlib
import json
import re
import shutil
import subprocess
import sys
import time
from pathlib import Path

import cb
import grade_cache_probe

sys.path.insert(0, str(Path(__file__).resolve().parents[1]))
import campaign_grader  # noqa: E402

GUEST_CACHE = "/opt/cooperbench-public-pip-cache"


def digest(path):
    return hashlib.sha256(Path(path).read_bytes()).hexdigest()


def admitted(control):
    if json.loads(control.read_text()).get("admit_new_jobs") is not True or shutil.disk_usage(cb.P).free < 3 * 1024**3:
        return False
    result = subprocess.run(["memory_pressure"], capture_output=True, text=True, check=True)
    match = re.search(r"System-wide memory free percentage:\s*(\d+)%", result.stdout)
    return bool(match and int(match[1]) >= 25)


@contextlib.contextmanager
def guarded_slot(control=None):
    while True:
        if control is None or admitted(control):
            with cb.grade_slot():
                if control is None or admitted(control):
                    yield
                    return
        time.sleep(5)


def validate_seed(path):
    receipt = json.loads(path.read_text())
    if receipt.get("schema") != "cooperbench-wheel-http-cache-probe/1" or receipt.get("passed") is not True:
        raise ValueError("cache compatibility proof did not pass")
    entries = receipt.get("artifacts", [])
    identities = {(entry.get("name"), entry.get("version"), entry.get("filename")) for entry in entries}
    if len(entries) != 4 or identities != set((*grade_cache_probe.WHEELS, grade_cache_probe.BOOTSTRAP_PIP)):
        raise ValueError("cache contains unexpected artifacts")
    bundle = path.parent / "artifact-cache"
    expected = receipt.get("cache_files") or {}
    actual = {}
    for entry in entries:
        for item in grade_cache_probe.cache_body(bundle, entry):
            if any(parent.is_symlink() for parent in (item, *item.parents)):
                raise ValueError("indirect cache path")
            actual[str(item.relative_to(bundle))] = digest(item)
    if not actual or actual != expected:
        raise ValueError("cache manifest differs from verified files")
    return bundle, expected


def main():
    parser = argparse.ArgumentParser(add_help=False)
    parser.add_argument("--cache-receipt", type=Path, required=True)
    parser.add_argument("--reference", type=Path, required=True)
    parser.add_argument("--admission-control", type=Path)
    options, rest = parser.parse_known_args()
    reference = json.loads(options.reference.read_text())
    bundle, files = validate_seed(options.cache_receipt)
    source = Path(campaign_grader.__file__)
    if (reference.get("passed") is not True or reference.get("errors")
            or reference.get("producer_sha256") != digest(source)
            or reference.get("backend_source_sha256") != digest(source.with_name("verify.py"))):
        raise ValueError("reference or shared source pins differ")
    provenance = {
        "schema": "cooperbench-http-artifact-cache/1",
        "wrapper_sha256": digest(__file__), "seed_receipt_sha256": digest(options.cache_receipt),
        "cache_manifest_sha256": hashlib.sha256(json.dumps(files, sort_keys=True).encode()).hexdigest(),
        "reference_receipt": str(options.reference.resolve()), "reference_sha256": digest(options.reference),
        "policy": "artifact-only; current index resolution; disposable guest copy; no guest cache export",
        "files": files, "verified_guests": [], "guest_cache_metadata": [],
    }
    original_backend, original_sandbox = campaign_grader.CampaignBackend, campaign_grader.CampaignSandbox

    class CachedSandbox(original_sandbox):
        def exec(self, *args):
            # Preserve AppleSandbox's existing timeout and command recording.
            return super().exec("env", f"PIP_CACHE_DIR={GUEST_CACHE}", *args)

    class CachedBackend(original_backend):
        def create_sandbox(self, image, timeout=600, workdir="/workspace"):
            self.receipt["cache_acceleration"] = provenance
            self.save()
            sandbox = super().create_sandbox(image, timeout, workdir)
            parents = sorted({str(Path(GUEST_CACHE) / Path(rel).parent) for rel in files})
            sandbox.require("mkdir", "-p", *parents)
            for rel in files:
                # Copy to exact paths so CLI directory-copy semantics cannot
                # silently nest the cache. Guest writes never return to host.
                self.checked(["container", "copy", str(bundle / rel), f"{sandbox.name}:{GUEST_CACHE}/{rel}"])
            checked = sandbox.require("sha256sum", *[f"{GUEST_CACHE}/{rel}" for rel in files])
            observed = {}
            for line in checked.stdout.splitlines():
                sha, filename = line.split(maxsplit=1)
                observed[filename] = sha
            if observed != {f"{GUEST_CACHE}/{rel}": sha for rel, sha in files.items()}:
                raise ValueError("guest cache bytes differ from immutable seed")
            probe = ("import json,sys,pip; from pathlib import Path; "
                     "from pip._vendor.requests.utils import default_headers; "
                     "from pip._vendor.msgpack import loads; "
                     "print(json.dumps({'pip':pip.__version__,"
                     "'accept_encoding':default_headers()['Accept-Encoding'],"
                     "'vary':{p:loads(Path(p).read_bytes()[5:]).get('vary') for p in sys.argv[1:]}}))")
            metadata = sandbox.require("python", "-c", probe,
                                       *[f"{GUEST_CACHE}/{rel}" for rel in files if not rel.endswith(".body")])
            provenance["guest_cache_metadata"].append({"sandbox": sandbox.name, **json.loads(metadata.stdout)})
            provenance["verified_guests"].append(sandbox.name)
            self.save()
            return sandbox

    campaign_grader.CampaignBackend = CachedBackend
    campaign_grader.CampaignSandbox = CachedSandbox
    sys.argv = [str(source), *rest]
    cb.GRADE_SLOTS = 8
    try:
        with guarded_slot(options.admission_control):
            return campaign_grader.main()
    finally:
        campaign_grader.CampaignBackend = original_backend
        campaign_grader.CampaignSandbox = original_sandbox


if __name__ == "__main__":
    raise SystemExit(main())
