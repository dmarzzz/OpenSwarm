"""The archive contract end to end on a development run (ARCHIVE_CONTRACT.md, OpenSwarm #8 A3): `tests/archive_stub.py`
stands in for the service; `openswarm run` with an `[archive]` table registers this machine, asks a grant, announces
the run, writes the bundle at the seal, pushes it and sends the sealed notice; `openswarm archive has` then says the
run is stored, and the stub holds this machine's SSH address and the run's duration (the pull fallback's inputs). A
`--no-archive` run announces itself as not archived and does nothing else. The gate's `down` paths
(service unreachable with the object stored, object missing) have no development verb: they are covered at the
function level in `src/host/tests/test_host.py` (`ArchiveContract`)."""

from __future__ import annotations

import json
import subprocess
import sys
import urllib.request
from collections.abc import Callable, Iterator
from pathlib import Path

import pytest
from conftest import ROOT, Run, write_summary

REPOSITORY = ROOT.parents[1]
STUB = REPOSITORY / "tests" / "archive_stub.py"
TOKEN = "e2e-controller-token"


class Stub:
    def __init__(self, state: Path):
        self.proc = subprocess.Popen(
            [sys.executable, "-I", str(STUB), "--state", str(state), "--token", TOKEN, "--port", "0"],
            stdout=subprocess.PIPE, stderr=subprocess.DEVNULL, text=True,
        )
        assert self.proc.stdout is not None
        ready = json.loads(self.proc.stdout.readline())
        self.url: str = ready["url"]
        self.base = self.url[: -len("/v1")]
        self.state = state

    def admin(self, path: str) -> dict:
        with urllib.request.urlopen(self.base + path, timeout=10) as r:
            return json.loads(r.read())

    def requests(self) -> list[str]:
        return [f"{r['method']} {r['path']}" for r in self.admin("/admin/requests")["requests"]
                if not r["path"].startswith("/admin/")]

    def stop(self) -> None:
        self.proc.kill()
        self.proc.wait()


@pytest.fixture
def stub(evidence: Path) -> Iterator[Stub]:
    s = Stub(evidence / "stub")
    yield s
    s.stop()


def archived_spec(evidence: Path, stub: Stub, name: str) -> Path:
    text = (ROOT / "examples" / "rehearsal-50.toml").read_text().replace('name = "rehearsal-50"', f'name = "{name}"')
    text = text.replace("count = 50", "count = 4") + f'\n[archive]\nenabled = true\nurl = "{stub.url}"\n'
    spec = evidence / f"{name}.toml"
    spec.write_text(text)
    return spec


def test_a_dev_run_is_archived_through_the_stub(run_spec: Callable[..., Run], evidence: Path, stub: Stub,
                                                openswarm_bin: Path) -> None:
    spec = archived_spec(evidence, stub, "archived-4")
    run = run_spec(spec, env={"OPENSWARM_ARCHIVE_TOKEN": TOKEN})
    plan = run.json("plan.json")
    push = run.dir / "archive" / "push.json"
    receipt = json.loads(push.read_text()) if push.is_file() else None
    seen = stub.requests()
    write_summary(evidence, run=run.dir, exit=run.returncode, stderr_tail=run.stderr[-1500:], requests=seen,
                  push=receipt, plan_archive=plan.get("archive"))
    assert run.returncode == 0, run.stdout + run.stderr[-3000:]
    assert plan["archive"] == {"enabled": True, "bodies": True, "url": stub.url}, plan.get("archive")
    assert (run.dir / "archive" / "bundle.tar.zst").is_file(), "the collector wrote the bundle at the seal"
    assert receipt is not None and receipt["notice"] == 202 and receipt["rid"] == plan["rid"], receipt
    assert receipt["digest"].startswith("sha256:") and receipt["size"] > 0 and receipt["etag"], receipt
    for want in ("POST /v1/hosts", "POST /v1/uploads", "POST /v1/runs"):
        assert want in seen, (want, seen)
    assert sum(1 for s in seen if s == "POST /v1/runs") == 2, ("planned and sealed", seen)
    assert any(s.startswith("PUT /blob/inbox/dev/") for s in seen), seen
    stub_state = stub.admin("/admin/state")
    hosts = stub_state["hosts"]
    (host_key,) = [k for k, h in hosts.items() if h["target"] == "dev"]
    # the archiver's pull fallback inputs (§5.1, §5.3): this machine on port 22, the world's 60 s
    address = hosts[host_key].get("address") or {}
    assert address.get("port") == 22 and isinstance(address.get("host"), str) and address["host"], hosts[host_key]
    assert stub_state["runs"][plan["rid"]].get("duration_secs") == 60, stub_state["runs"]
    target, lease = host_key.split("/", 1)
    has = subprocess.run(
        [str(openswarm_bin), "archive", "has", "--url", stub.url, "--target", target, "--lease", lease],
        capture_output=True, text=True, env={"OPENSWARM_ARCHIVE_TOKEN": TOKEN, "PATH": "/usr/bin:/bin"},
    )
    gate = json.loads(has.stdout.strip().splitlines()[-1])
    assert has.returncode == 0 and gate["ok"] is True and gate["secured"] == [plan["rid"]], (has.stdout, has.stderr)
    text = push.read_text() + run.stderr
    assert TOKEN not in text and "sig=" not in text, "no credential in the receipt or the output"


def test_a_no_archive_run_is_announced_and_nothing_else(run_spec: Callable[..., Run], evidence: Path,
                                                        stub: Stub) -> None:
    spec = archived_spec(evidence, stub, "opted-out-4")
    run = run_spec(spec, "--no-archive", env={"OPENSWARM_ARCHIVE_TOKEN": TOKEN})
    plan = run.json("plan.json")
    seen = stub.requests()
    runs = stub.admin("/admin/state")["runs"]
    write_summary(evidence, run=run.dir, exit=run.returncode, requests=seen, plan_archive=plan.get("archive"),
                  runs=runs)
    assert run.returncode == 0, run.stdout + run.stderr[-3000:]
    assert plan["archive"] == {"enabled": False, "url": stub.url}
    assert not (run.dir / "archive").exists(), "no bundle, no receipt"
    assert sorted(seen) == ["POST /v1/hosts", "POST /v1/runs"], seen
    assert runs[plan["rid"]]["archive"] is False and runs[plan["rid"]]["state"] == "planned", runs


def test_without_an_archive_table_nothing_is_sent(run_spec: Callable[..., Run], evidence: Path, stub: Stub) -> None:
    text = (ROOT / "examples" / "rehearsal-50.toml").read_text().replace("count = 50", "count = 4")
    spec = evidence / "plain-4.toml"
    spec.write_text(text)
    run = run_spec(spec, env={"OPENSWARM_ARCHIVE_TOKEN": TOKEN})
    seen = stub.requests()
    write_summary(evidence, run=run.dir, exit=run.returncode, requests=seen)
    assert run.returncode == 0, run.stdout + run.stderr[-3000:]
    assert "archive" not in run.json("plan.json")
    assert not (run.dir / "archive").exists()
    assert seen == [], seen
