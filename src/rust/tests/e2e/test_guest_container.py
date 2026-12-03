"""Journey: the guest image under Apple `container` with a fake edge (T05, docs/GUEST.md).

Runs `openswarm-guest` with `--network none --ssh`, `SSH_AUTH_SOCK` pointing at a tiny fake edge (a unix-socket HTTP
server in this file) and the facts socket published out. Asserts the facts (ready, every probe ok, done, survivors 0),
that the scripted client played its moves through the forwarder, and that no interface but `lo` existed. The
transcript lands in `<evidence root>/e2e/guest-container/<stamp>-<journey>/` (conftest.py: `OPENSWARM_EVIDENCE_DIR`).

Needs `container` (macOS 26) with its system service running; without it every journey is reported as skipped.
Builds the binaries and the image unless OPENSWARM_GUEST_IMAGE names one; an image it builds itself is deleted
afterwards.
"""

from __future__ import annotations

import json
import os
import shutil
import socket
import socketserver
import subprocess
import tempfile
import threading
import time
from collections.abc import Iterator
from dataclasses import dataclass
from http.server import BaseHTTPRequestHandler
from pathlib import Path

import pytest
from conftest import evidence_root

ROOT = Path(__file__).resolve().parents[2]
MOVES_TO_CLOSE = 3

pytestmark = pytest.mark.skipif(
    shutil.which("container") is None
    or subprocess.run(["container", "system", "status"], capture_output=True).returncode != 0,
    reason="needs Apple container with its system service running",
)


class FakeEdge:
    """The edge as one guest sees it: identity is the socket, so every request is agent-1's."""

    def __init__(self, path: str) -> None:
        self.lock = threading.Lock()
        self.state = "waiting"
        self.cursor = 0
        self.moves: list[dict] = []
        self.requests: list[dict] = []
        edge = self

        class Handler(BaseHTTPRequestHandler):
            protocol_version = "HTTP/1.1"

            def log_message(self, format: str, *args: object) -> None:
                pass

            def reply(self, status: int, body: object) -> None:
                data = json.dumps(body).encode()
                self.send_response(status)
                self.send_header("content-type", "application/json")
                self.send_header("content-length", str(len(data)))
                self.send_header("connection", "close")
                self.end_headers()
                self.wfile.write(data)
                self.close_connection = True

            def do_GET(self) -> None:
                self.route("GET", b"")

            def do_POST(self) -> None:
                n = int(self.headers.get("content-length", "0"))
                self.route("POST", self.rfile.read(min(n, 4096)))

            def route(self, method: str, body: bytes) -> None:
                path, _, query = self.path.partition("?")
                forged = {k: v for k, v in self.headers.items() if k.lower().startswith("x-openswarm-")}
                with edge.lock:
                    edge.requests.append({"method": method, "path": self.path, "forged": forged})
                    status, reply = edge.answer(method, path, query, body)
                self.reply(status, reply)

        class Server(socketserver.ThreadingMixIn, socketserver.UnixStreamServer):
            daemon_threads = True

        self.server = Server(path, Handler)
        os.chmod(path, 0o666)
        threading.Thread(target=self.server.serve_forever, daemon=True).start()

    def view(self) -> dict:
        move = {"a": "echo", "n": len(self.moves) + 1} if self.state == "open" else None
        return {
            "you": "agent-1",
            "state": self.state,
            "cursor": self.cursor,
            "of": 1,
            "actionsLeft": 10 - len(self.moves),
            "secondsLeft": 30,
            "stubMove": move,
        }

    def answer(self, method: str, path: str, query: str, body: bytes) -> tuple[int, object]:
        if (method, path) == ("GET", "/world/rules"):
            rules = {"rules": "Echo back.", "actions": {"echo": "say a number"}, "budget": {"actions": 10}}
            return 200, {**rules, "channels": {}, "durationS": 30}
        if (method, path) == ("GET", "/world/view"):
            return 200, self.view()
        if (method, path) == ("POST", "/world/act"):
            act = json.loads(body)
            if self.state != "open" or act.get("a") != "echo":
                return 200, {"ok": False, "error": "not now"}
            self.moves.append(act)
            self.cursor += 1
            if len(self.moves) >= MOVES_TO_CLOSE:
                self.state = "closed"
            return 200, {"ok": True, "n": len(self.moves)}
        if (method, path) == ("GET", "/world/wait"):
            topics = dict(p.split("=", 1) for p in query.split("&") if "=" in p).get("topics", "").split(",")
            if self.state == "waiting" and "open" in topics:
                self.state = "open"  # the world opens when the runner first parks on it
                return 200, {"ready": ["open"], "cursor": self.cursor}
            return 200, {"ready": ["closed"] if self.state == "closed" else ["mine"], "cursor": self.cursor}
        return 404, {"error": "no such route"}


def read_facts(path: str, deadline: float) -> list[dict]:
    """Connect to the published facts socket (retrying until the guest listens) and read until `survivors`."""
    facts: list[dict] = []
    while time.monotonic() < deadline:
        try:
            s = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
            s.connect(path)
        except OSError:
            time.sleep(0.2)  # the guest is not listening yet: a bounded retry, not a fixed wait
            continue
        s.settimeout(max(1.0, deadline - time.monotonic()))
        buf = b""
        try:
            while True:
                chunk = s.recv(65536)
                if not chunk:
                    break
                buf += chunk
                *lines, buf = buf.split(b"\n")
                facts += [json.loads(line) for line in lines if line]
                if any(f["k"] == "survivors" for f in facts):
                    return facts
        except TimeoutError:
            return facts
        finally:
            s.close()
    return facts


def image_names() -> set[str]:
    """Names of the images in `container`'s store."""
    out = subprocess.run(["container", "image", "ls", "--format", "json"], capture_output=True, check=True).stdout
    return {i["configuration"]["name"] for i in json.loads(out or b"[]")}


@pytest.fixture(scope="module")
def image() -> Iterator[str]:
    """The guest image: OPENSWARM_GUEST_IMAGE, or one built here for linux/arm64 and deleted afterwards, together with
    any base image the build pulled into the store (disk is tight)."""
    given = os.environ.get("OPENSWARM_GUEST_IMAGE")
    if given:
        yield given
        return
    if shutil.which("cargo-zigbuild") is None or shutil.which("zig") is None:
        pytest.skip("building the guest binaries needs cargo-zigbuild and zig (or set OPENSWARM_GUEST_IMAGE)")
    tag = f"openswarm-guest:e2e-{time.strftime('%Y%m%dt%H%M%S')}"
    before = image_names()
    try:
        subprocess.run(["just", "guest-bins", "aarch64"], cwd=ROOT, check=True)
        subprocess.run(["scripts/build-guest.sh", "aarch64", tag], cwd=ROOT, check=True)
        yield tag
    finally:
        subprocess.run(["container", "image", "delete", tag], capture_output=True)
        pulled = sorted(n for n in image_names() - before if n.startswith("docker.io/library/debian"))
        if pulled:
            subprocess.run(["container", "image", "delete", *pulled], capture_output=True)


@dataclass
class Run:
    facts: list[dict]
    edge: FakeEdge
    returncode: int
    out: Path

    def kinds(self) -> list[str]:
        return [f["k"] for f in self.facts]

    def probes(self) -> list[dict]:
        return [f for f in self.facts if f["k"] == "probe"]

    def done(self) -> list[str]:
        return [f["why"] for f in self.facts if f["k"] == "done"]

    def survivors(self) -> list[int]:
        return [f["n"] for f in self.facts if f["k"] == "survivors"]

    def phases(self) -> list[str]:
        return [f["phase"] for f in self.facts if f["k"] == "timing"]

    def logs(self) -> list[str]:
        return [f["line"] for f in self.facts if f["k"] == "log"]


def run_guest(image: str, journey: str, run_args: list[str], env_args: list[str]) -> Run:
    """One guest under `container run`, its edge faked and its facts read from the published socket."""
    stamp = time.strftime("%Y%m%dT%H%M%S")
    out = evidence_root() / "e2e" / "guest-container" / f"{stamp}-{journey}"
    out.mkdir(parents=True)
    tmp = tempfile.mkdtemp(prefix="osg-", dir="/tmp")  # unix socket paths must stay short
    name = f"osg-{journey}-{stamp.lower()}"
    try:
        edge = FakeEdge(f"{tmp}/edge.sock")
        facts_sock = f"{tmp}/facts.sock"
        cmd = ["container", "run", "--rm", "--name", name, *run_args, "--ssh", "--cpus", "1", "--memory", "512M"]
        for e in ["OPENSWARM_AGENT=local/agent-1", "OPENSWARM_LINGER_S=30", *env_args]:
            cmd += ["--env", e]
        cmd += ["--publish-socket", f"{facts_sock}:/run/openswarm/facts.sock", image]
        env = {**os.environ, "SSH_AUTH_SOCK": f"{tmp}/edge.sock"}
        (out / "command.txt").write_text(" ".join(cmd) + "\n")
        with open(out / "container.log", "wb") as log:
            proc = subprocess.Popen(cmd, env=env, stdout=log, stderr=subprocess.STDOUT)
            facts = read_facts(facts_sock, time.monotonic() + 120)
            try:
                proc.wait(timeout=60)
            except subprocess.TimeoutExpired:
                subprocess.run(["container", "kill", name], capture_output=True)
                proc.wait(timeout=30)
        (out / "facts.jsonl").write_text("".join(json.dumps(f) + "\n" for f in facts))
        (out / "edge.jsonl").write_text("".join(json.dumps(r) + "\n" for r in edge.requests))
        edge.server.shutdown()
        return Run(facts, edge, proc.returncode, out)
    finally:
        shutil.rmtree(tmp, ignore_errors=True)


def test_scripted_guest_plays_and_ends_clean(image: str) -> None:
    r = run_guest(image, "scripted", ["--network", "none"], ["OPENSWARM_CLIENT=scripted", "OPENSWARM_EPISODES=2"])
    probes = r.probes()
    assert "ready" in r.kinds(), r.facts
    expected = {"root/no-iface", "agent/no-iface", "agent/no-privs", "agent/facts-closed"}
    assert {p["name"] for p in probes} >= expected
    assert len(probes) == 14, probes
    assert all(p["ok"] for p in probes), [p for p in probes if not p["ok"]]
    no_iface = next(p for p in probes if p["name"] == "root/no-iface")
    assert no_iface["detail"].startswith("interfaces [lo];"), no_iface
    assert r.done() == ["runner exited 0"], r.facts
    assert r.survivors() == [0], r.facts
    assert r.phases() == ["boot", "ready", "runner-start", "runner-exit"]
    assert [m["n"] for m in r.edge.moves] == list(range(1, MOVES_TO_CLOSE + 1))
    assert any(q["forged"].get("x-openswarm-agent", "").startswith("forged-") for q in r.edge.requests)
    assert r.returncode == 0, (r.out / "container.log").read_text()


def test_a_failed_probe_means_no_agent(image: str) -> None:
    # The default network gives the guest an interface: probe 1 must fail and the runner must never start.
    r = run_guest(image, "probe-fails", [], ["OPENSWARM_CLIENT=scripted"])
    assert r.done()[0].startswith("probe failed: root/no-iface: interfaces ["), r.facts
    assert "ready" not in r.kinds()
    assert "runner-start" not in r.phases()
    assert r.edge.moves == []
    assert r.survivors() == [0]


def test_cohort_kill_finds_escaped_processes(image: str) -> None:
    # A client that leaves a process in its own session (out of the episode's process group) behind.
    escape = json.dumps(["/bin/sh", "-c", "setsid sleep 1000 </dev/null >/dev/null 2>&1 & sleep 1; exit 0"])
    env = ["OPENSWARM_CLIENT=command", f"OPENSWARM_COMMAND={escape}", "OPENSWARM_EPISODES=1"]
    r = run_guest(image, "cohort", ["--network", "none"], env)
    assert r.done() == ["runner exited 0"], r.facts
    killed = [line for line in r.logs() if line.startswith("cohort kill: ")]
    assert killed == ["cohort kill: 1 processes of uid 1000 killed"], r.facts
    assert r.survivors() == [0]


def test_escaped_process_holding_the_client_pipes_does_not_hang_the_runner(image: str) -> None:
    # The escapee keeps the client's stdout/stderr open: the runner must stop draining them and exit anyway.
    escape = json.dumps(["/bin/sh", "-c", "setsid sleep 1000 & sleep 1; echo client-exits; exit 0"])
    env = ["OPENSWARM_CLIENT=command", f"OPENSWARM_COMMAND={escape}", "OPENSWARM_EPISODES=1"]
    r = run_guest(image, "cohort-pipes", ["--network", "none"], env)
    assert r.done() == ["runner exited 0"], r.facts
    killed = [line for line in r.logs() if line.startswith("cohort kill: ")]
    assert killed == ["cohort kill: 1 processes of uid 1000 killed"], r.facts
    assert r.survivors() == [0]
