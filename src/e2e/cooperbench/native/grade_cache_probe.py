"""Prepare and test an isolated public-wheel HTTP cache; never grade or install.

Only artifact responses are seeded, leaving package-index resolution unchanged.
The bundle is never filled from a guest and must be copied into disposable guest
storage, not mounted writable from the host. Compatibility is tested by asking
the two recorded pip versions to download with an unreachable network proxy.
"""
import argparse
import hashlib
import json
import os
import re
import shutil
import subprocess
import time
import urllib.parse
import urllib.request
from pathlib import Path


WHEELS = (
    ("pip", "26.3", "pip-26.3-py3-none-any.whl"),
    ("botocore", "1.36.26", "botocore-1.36.26-py3-none-any.whl"),
    ("uvloop", "0.21.0", "uvloop-0.21.0-cp311-cp311-manylinux_2_17_x86_64.manylinux2014_x86_64.whl"),
)
BOOTSTRAP_PIP = ("pip", "26.2.1", "pip-26.2.1-py3-none-any.whl")


def artifact(metadata, name, version, filename):
    if metadata.get("info", {}).get("name", "").lower() != name or metadata["info"].get("version") != version:
        raise ValueError("PyPI project/version mismatch")
    rows = [row for row in metadata.get("urls", []) if row.get("filename") == filename]
    if len(rows) != 1:
        raise ValueError("ambiguous or missing wheel")
    row = rows[0]
    url = urllib.parse.urlsplit(row.get("url", ""))
    sha = row.get("digests", {}).get("sha256", "")
    if (url.scheme != "https" or url.netloc != "files.pythonhosted.org" or url.query or url.fragment
            or urllib.parse.unquote(url.path.rsplit("/", 1)[-1]) != filename
            or row.get("packagetype") != "bdist_wheel" or row.get("yanked")
            or not re.fullmatch(r"[a-f0-9]{64}", sha)
            or type(row.get("size")) is not int or not 0 < row["size"] < 32 * 1024**2):
        raise ValueError("untrusted wheel metadata")
    return {"name": name, "version": version, "filename": filename,
            "url": row["url"], "sha256": sha, "size": row["size"]}


def verify_file(path, entry):
    if (path.is_symlink() or not path.is_file() or path.stat().st_size != entry["size"]
            or hashlib.sha256(path.read_bytes()).hexdigest() != entry["sha256"]):
        raise ValueError(f"wheel bytes differ: {entry['filename']}")


def cache_body(cache, entry):
    # This is pip's private HTTP-v2 layout. Cross-version probes below must pass;
    # a future format change fails closed instead of silently claiming a hit.
    key = hashlib.sha224(entry["url"].encode()).hexdigest()
    metadata = cache / "http-v2" / Path(*key[:5]) / key
    body = metadata.with_name(key + ".body")
    verify_file(body, entry)
    if metadata.is_symlink() or not metadata.is_file() or metadata.stat().st_size > 65536:
        raise ValueError("missing or unsafe HTTP cache metadata")
    return metadata, body


def run(command, events, *, env=None):
    started = time.monotonic()
    result = subprocess.run(command, capture_output=True, text=True, timeout=180, env=env)
    events.append({"argv": command, "elapsed_s": time.monotonic() - started,
                   "returncode": result.returncode, "stdout": result.stdout[-6000:],
                   "stderr": result.stderr[-2000:]})
    if result.returncode:
        raise RuntimeError(result.stderr[-1000:])


def prepare(output, python, reuse_cache=None):
    output.mkdir(parents=True, exist_ok=False)
    events, entries = [], []
    report = {"schema": "cooperbench-wheel-http-cache-probe/1", "scope": "host download only; no grading",
              "producer_sha256": hashlib.sha256(Path(__file__).read_bytes()).hexdigest(),
              "events": events, "artifacts": entries, "passed": False}
    try:
        run([python, "-m", "pip", "--version"], events)
        report["seed_pip_version"] = events[-1]["stdout"].strip()
        for name, version, filename in (*WHEELS, BOOTSTRAP_PIP):
            with urllib.request.urlopen(f"https://pypi.org/pypi/{name}/{version}/json", timeout=30) as stream:
                data = stream.read(2 * 1024**2 + 1)
            if len(data) > 2 * 1024**2:
                raise ValueError("oversized PyPI metadata")
            entries.append(artifact(json.loads(data), name, version, filename))
        cache, downloads = output / "seed-cache", output / "downloads"
        if reuse_cache:
            # Only verified artifact pairs from an earlier owned preparation are
            # eligible. No index metadata or arbitrary shared cache is imported.
            report["reused_artifacts"] = []
            for entry in entries:
                try:
                    files = cache_body(reuse_cache, entry)
                except ValueError:
                    continue
                for source in files:
                    destination = cache / source.relative_to(reuse_cache)
                    destination.parent.mkdir(parents=True, exist_ok=True)
                    shutil.copyfile(source, destination)
                report["reused_artifacts"].append(entry["filename"])
        options = ["--isolated", "--disable-pip-version-check", "--cache-dir", str(cache), "download",
                   "--no-deps", "--only-binary=:all:", "--platform", "manylinux2014_x86_64",
                   "--python-version", "311", "--implementation", "cp", "--abi", "cp311"]
        urls = [entry["url"] + "#sha256=" + entry["sha256"] for entry in entries]
        # pip refuses two versions of the same project in one resolution, even
        # with --no-deps, so prepare its old tool version separately.
        for requested in (urls[:3], urls[3:]):
            run([python, "-m", "pip", *options, "--dest", str(downloads), *requested], events)
        bundle = output / "artifact-cache"
        manifest = {}
        for entry in entries:
            verify_file(downloads / entry["filename"], entry)
            for source in cache_body(cache, entry):
                destination = bundle / source.relative_to(cache)
                destination.parent.mkdir(parents=True, exist_ok=True)
                shutil.copyfile(source, destination)
                destination.chmod(0o444)
                manifest[str(destination.relative_to(bundle))] = hashlib.sha256(destination.read_bytes()).hexdigest()
        report["cache_files"] = manifest
        # Execute only official, hash-verified pip tooling from its wheel. No
        # downloaded dependency is installed, imported, built, or executed.
        program = "import runpy,sys; sys.path.insert(0,sys.argv.pop(1)); runpy.run_module('pip',run_name='__main__')"
        for version in ("26.2.1", "26.3"):
            trial = output / f"trial-{version}"
            shutil.copytree(bundle, trial)
            env = {k: v for k, v in os.environ.items() if "proxy" not in k.lower() and not k.startswith("PIP_")}
            env["PIP_CONFIG_FILE"] = os.devnull
            wheel = downloads / f"pip-{version}-py3-none-any.whl"
            probe_options = list(options)
            probe_options[probe_options.index(str(cache))] = str(trial)
            run([python, "-I", "-c", program, str(wheel), *probe_options,
                 "--proxy", "http://127.0.0.1:9", "--retries", "0", "--timeout", "1",
                 "--dest", str(output / f"hit-{version}"), *urls[:3]], events, env=env)
            for entry in entries[:3]:
                verify_file(output / f"hit-{version}" / entry["filename"], entry)
        report["passed"] = True
        return report
    finally:
        (output / "receipt.json").write_text(json.dumps(report, indent=2) + "\n")


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--output", type=Path, required=True)
    parser.add_argument("--python", default="/opt/homebrew/bin/python3.12")
    parser.add_argument("--reuse-cache", type=Path)
    args = parser.parse_args()
    result = prepare(args.output.resolve(), args.python, args.reuse_cache)
    print(json.dumps({"passed": result["passed"], "output": str(args.output),
                      "seconds": [round(event["elapsed_s"], 3) for event in result["events"]]}))
