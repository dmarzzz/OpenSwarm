"""A scripted worker and fixture kit: they exercise workflow contracts, never a real host.

Nothing here boots a VM or proves isolation. The simulated worker answers each remote command
the workflow sends with the shape the real tool prints. Export serves a configurable archive;
by default a tree that verify_native.py rejects, so a simulated run never claims acceptance.
"""
from __future__ import annotations

import hashlib
import io
import json
import tarfile
import time
from pathlib import Path

from .core import read_json
from .remote import FakeWorker, Result
from .workflow import SRC, parse_spec

GUEST = {"cpus": 1, "memory_mib": 1024}
ARTIFACTS = ("openswarm", "kernel", "firecracker", "jailer", "guest-image", "world-image", "ip",
             "witness", "lifecycle-helper", "nanocodex")


def make_fixture_kit(directory: Path) -> str:
    """Write a kit-shaped directory with placeholder bytes; returns its digest."""
    directory = Path(directory)
    (directory / "artifacts").mkdir(parents=True)
    pins = {}
    for name in ARTIFACTS:
        data = f"fixture {name}\n".encode()
        path = directory / "artifacts" / name
        path.write_bytes(data)
        executable = name not in ("kernel", "guest-image", "world-image")
        path.chmod(0o555 if executable else 0o444)
        pins[name] = {"sha256": hashlib.sha256(data).hexdigest(), "bytes": len(data),
                      "executable": executable}
    roles = {r: {"user": f"openswarm-{u}", "uid": 2001 + i, "group": f"openswarm-{u}", "gid": 2001 + i}
             for i, (r, u) in enumerate([("coordinator", "controller"), ("edge", "edge"), ("world", "world"),
                                         ("gateway", "gateway"), ("witness", "witness"),
                                         ("observer", "observer")])}
    profile = parse_spec((SRC / "native" / "registration.example.toml").read_text())
    profile.update(run_id="kit", roles=roles)
    manifest = {"schema": "openswarm.native-kit.v1", "declared_source_revision": "0" * 40,
                "registration_template": profile,
                "artifacts": pins}
    data = json.dumps(manifest, indent=2).encode()
    (directory / "kit.json").write_bytes(data)
    return hashlib.sha256(data).hexdigest()


def fixture_plans(probe_utc: str, agents: int) -> dict:
    return {"schema": "openswarm.native-fixture-plans.v1", "observed_utc": probe_utc,
            "plans": [{"name": f"{agents}-agents-2-worlds",
                       "manifest": {"agents": agents, "live_world_guests": 1, "replay_world_guests": 1},
                       "admission": {"fixture": True, "agents": agents}}],
            "unavailable_plans": []}


def fixture_resolved_plan(text: str) -> dict:
    """Explicit fixture settings only; never a parser/defaults authority for real runs."""
    spec = parse_spec(text)
    return {"schema": "openswarm.resolved-plan/1", "profile": "native", "spec": spec,
            "agents": [], "effective_params": spec["world"].get("params", {}),
            "required_vms": spec["agents"]["count"] + 2}


def default_archive(run_id: str) -> bytes:
    buffer = io.BytesIO()
    with tarfile.open(fileobj=buffer, mode="w:gz") as tar:
        data = b'{"outcome": "completed", "simulated": true}\n'
        info = tarfile.TarInfo(f"var/lib/openswarm/{run_id}/controller/evidence/{run_id}/1/controller.json")
        info.size = len(data)
        tar.addfile(info, io.BytesIO(data))
    return buffer.getvalue()


def simulated_worker(run, archive: bytes = None, overrides: list = None) -> FakeWorker:
    kit = read_json(Path(run.config["kit"]["path"]) / "kit.json", 1 << 20)
    digest = run.config["kit"]["digest"]
    sums = "\n".join([f"{digest}  kit.json"] + [f"{p['sha256']}  artifacts/{n}"
                                                 for n, p in sorted(kit["artifacts"].items())]) + "\n"
    archive = archive if archive is not None else default_archive(run.id)
    archive_sha = hashlib.sha256(archive).hexdigest()
    work = f"/root/openswarm-host/{run.id}"
    evidence = f"/var/lib/openswarm/{run.id}/controller/evidence/{run.id}/1/controller.json"
    probe_utc = time.strftime("%Y-%m-%dT%H:%M:%S+00:00", time.gmtime(run.clock()))
    host = {"schema": "openswarm.host.host-check.v1", "ok": True, "failed": [], "kernel": "6.8.0-sim",
            "hostname": f"osw-{run.id}", "checks": {}}

    def j(value):
        return Result(0, (json.dumps(value) + "\n").encode())

    handlers = list(overrides or []) + [
        (r"host_check\.py", j(host)),
        (r"probe\.py", j({"schema": "openswarm.native-host-probe.v1", "observed_utc": probe_utc,
                          "guest_parent_exists": True})),
        (r"cloud-init", Result(0)),
        (r"^uname", Result(0, b"Linux 6.8.0-sim x86_64\n")),
        (r"sha256sum kit\.json", Result(0, sums.encode())),
        (r"sha256sum \S+/planner/openswarm$",
         Result(0, f"{kit['artifacts']['openswarm']['sha256']}  openswarm\n".encode())),
        (r"native kit plan ", j(fixture_plans(probe_utc, run.config["spec"]["summary"]["agents"]))),
        (r"native kit verify", j({"verified": True, "kit_digest": digest, "artifacts": len(kit["artifacts"])})),
        (r"test -e \S+/prepared/prepared\.json$", Result(1)),
        (r"native kit prepare", j({"schema": "openswarm.native-kit-preparation.v1", "prepared": True,
                                   "kit_digest": digest, "registered": False, "started": False,
                                   "native_acceptance": False})),
        (r"^test -e /etc/openswarm/deployments", Result(1)),
        (r"^python3 -I -c (?s:.*) /etc/openswarm/deployments/\S+/deployment\.json$", Result(3)),
        (r"stat -c", Result(0, b"root:openswarm-gateway 440\n")),
        (r"sha256sum /etc/openswarm", Result(0, b"ab" * 32 + b"  deployment.json\n")),
        (r"curl", Result(0, b"401")),
        (r"^cat \S+/controller-run\.rc", Result(0, b"0\n")),
        (r"ls -1 .*controller\.json", Result(0, (evidence + "\n").encode())),
        (r"^cat .*controller\.json", Result(0, b'{"outcome": "completed"}')),
        (r"cleanup_check\.py", j({"ok": True, "run_id": run.id})),
        # `recover`'s ownership check and stop: this run's descriptor and key, a controller that never started
        (r"^python3 -I -c '# openswarm recover ownership", j({
            "verdict": "stopped", "why": None, "descriptor": {"state": "owned", "run_id": run.id, "sha256": "ab" * 32},
            "keys": {"state": "ours", "entries": 1}, "controller": "never-started",
            "stop": {"exit": 0, "seconds": 0.1}})),
        (r"tar -czf", Result(0, f"helper:same\nmissing:\n{archive_sha}  {work}/evidence.tar.gz\n".encode())),
    ]
    return FakeWorker(handlers=handlers, files={f"{work}/evidence.tar.gz": archive,
                                                f"{work}/salvage.tar.gz": b"simulated salvage\n"})
