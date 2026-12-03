"""The world state record end to end (OpenSwarm #8 A12): a tic-tac-toe-sized world records a snapshot or a diff for
every move, and the provider's `GET /v1/runs/{rid}/state?at=n` returns the right board for every n.

The real binaries do the work: `openswarm world` runs the test world (`tests/fixtures/world-state/tictactoe.py`)
as an SDK world program with a `state` object in its config, and two agents play it through the agent socket with
the edge's tags (as `openswarm bench` drives it), with a refused move between real ones; `openswarm collector --once`
projects the record into `live/state/` and folds `world.state`; `openswarm provider` serves it. A custom world runs
in a development run only inside Docker (`sandbox.kind = "docker"`), so the orchestrator's two documents the
collector needs to seal, `plan.json` and `manifest.json` with `replay.json`, are written here as minimal stand-ins;
the replay check itself is `crates/openswarm-record/tests/replay.rs` (`state_snapshots_are_compared_at_the_same_move`).
The expected board after each move is computed here from the moves played, independently of the world's code."""

from __future__ import annotations

import hashlib
import hmac
import json
import os
import shutil
import socket
import subprocess
import sys
import tempfile
import time
import urllib.error
import urllib.request
from pathlib import Path

import pytest
from conftest import ROOT, write_summary

WORLD = ROOT / "tests" / "fixtures" / "world-state" / "tictactoe.py"
RID = "01K7P8Q4F3ZV8X2J9NBW6T5RCD"
LINES = ((0, 1, 2), (3, 4, 5), (6, 7, 8), (0, 3, 6), (1, 4, 7), (2, 5, 8), (0, 4, 8), (2, 4, 6))


def http(path: str, method: str, target: str, headers: str = "", body: str = "") -> tuple[int, dict]:
    s = socket.socket(socket.AF_UNIX)
    s.connect(path)
    s.sendall(
        f"{method} {target} HTTP/1.1\r\nhost: openswarm\r\nconnection: close\r\n{headers}"
        f"content-length: {len(body)}\r\n\r\n{body}".encode()
    )
    data = b""
    while chunk := s.recv(65536):
        data += chunk
    s.close()
    head, _, rest = data.partition(b"\r\n\r\n")
    return int(head.split(b" ", 2)[1]), json.loads(rest or b"{}")


class Board:
    """Tic-tac-toe as the fixture's rules say, kept here: x is agent-1, a won or full board scores and clears."""

    def __init__(self) -> None:
        self.cells, self.turn, self.games, self.wins = ["."] * 9, "x", 0, {"agent-1": 0, "agent-2": 0}

    def mark(self, agent: str, cell: int) -> None:
        mark = "x" if agent == "agent-1" else "o"
        self.cells[cell] = mark
        won = any(all(self.cells[i] == mark for i in line) for line in LINES)
        if won or "." not in self.cells:
            self.games += 1
            self.wins[agent] += won
            self.cells = ["."] * 9
        self.turn = "o" if self.turn == "x" else "x"

    def state(self) -> dict:
        rows = {str(r): "".join(self.cells[3 * r : 3 * r + 3]) for r in range(3)}
        return {"rows": rows, "turn": self.turn, "games": self.games, "wins": dict(self.wins)}


def python() -> str:
    given = os.environ.get("OPENSWARM_PYTHON")
    if not given or not Path(given).is_file():
        pytest.skip("OPENSWARM_PYTHON (the SDK's interpreter) is not set: the world program cannot run")
    return given


def test_every_move_is_recorded_and_served_at_its_n(openswarm_bin: Path, evidence: Path) -> None:
    runs = evidence / "runs"
    run = runs / "tictactoe-state"
    run.mkdir(parents=True)
    secret = os.urandom(32).hex().encode()
    (evidence / "edge.secret").write_bytes(secret)
    (evidence / "edge.secret").chmod(0o600)
    budget = {"actions": 1000, "perSecond": 1000, "burst": 1000}
    config = {"agents": 2, "durationS": 600, "seed": 1, "budget": budget, "state": {"every": 4, "maxBytes": 262144}}
    (evidence / "world.json").write_text(json.dumps(config))
    # sockets in a short private directory: an evidence path is longer than a unix socket path may be
    sockets = Path(tempfile.mkdtemp(prefix="osw-a12-", dir="/tmp"))
    sock, ctl = str(sockets / "w.sock"), str(sockets / "c.sock")
    program = json.dumps([python(), "-IB", "-m", "openswarm.host", f"{WORLD}:TicTacToe"])
    world = subprocess.Popen(
        [str(openswarm_bin), "world", "--config", str(evidence / "world.json"), "--socket", sock, "--control", ctl,
         "--observer", "127.0.0.1:0", "--out", str(run), "--edge-secret-file", str(evidence / "edge.secret"),
         "--program", program],
        stdout=subprocess.PIPE, stderr=open(evidence / "world.log", "wb"),
    )
    assert world.stdout is not None and world.stdout.readline(), (evidence / "world.log").read_text()
    try:
        assert http(ctl, "POST", "/control/open")[0] == 200
        board, played, k = Board(), [], 0
        for _ in range(40):
            agent = "agent-1" if board.turn == "x" else "agent-2"
            other = "agent-2" if agent == "agent-1" else "agent-1"
            for who in (other, agent):  # the agent out of turn is refused: no move
                k += 1
                cell = board.cells.index(".")
                rid = f"{who}-{k}"
                tag = hmac.new(secret, f"{who}\n{rid}".encode(), hashlib.sha256).hexdigest()
                headers = f"x-openswarm-agent: {who}\r\nx-openswarm-request: {rid}\r\nx-openswarm-tag: {tag}\r\n"
                status, reply = http(sock, "POST", "/world/act", headers, json.dumps({"a": "mark", "cell": cell}))
                assert (status == 200) == (who == agent), (who, status, reply)
            board.mark(agent, cell)
            played.append(board.state())
        assert http(ctl, "POST", "/control/close", body="")[0] == 200
    finally:
        world.terminate()
        world.wait(timeout=60)
        shutil.rmtree(sockets, ignore_errors=True)

    record = [json.loads(line) for line in (run / "world" / "state.jsonl").read_text().splitlines()]
    moves = sorted({r["n"] for r in record} - {0})
    assert moves == list(range(1, 41)), "a snapshot or a diff for every move"
    assert sorted(r["n"] for r in record if r["kind"] == "diff") == list(range(1, 41)), "a diff for every move"
    assert [r["kind"] for r in record if r["kind"] == "snapshot"] == ["snapshot"] * 12, "open, every 4th, close"

    # the orchestrator's documents the collector seals on, as minimal stand-ins (see the module docs)
    epoch = json.loads((run / "config.json").read_text())["clock"]["epochMs"]
    plan = {"schema": "openswarm.plan/1", "rid": RID, "sourceName": run.name, "atMs": epoch, "live": True,
            "world": {"name": "tictactoe"}, "agents": [{"agent": f"agent-{i}", "slot": i} for i in (1, 2)]}
    (run / "plan.json").write_text(json.dumps(plan))
    (run / "replay.json").write_text(json.dumps({"match": True}))
    (run / "manifest.json").write_text(json.dumps({"rid": RID, "endedAtMs": int(time.time() * 1000), "files": {},
                                                   "outcome": {"ok": True, "phase": "sealed"}}))
    collected = subprocess.run([str(openswarm_bin), "collector", "--once", str(run)], capture_output=True, text=True,
                               timeout=120)
    (evidence / "collector.txt").write_text(collected.stdout + collected.stderr)
    assert collected.returncode == 0, collected.stderr
    assert (run / "live" / "state" / "snapshots.jsonl").is_file()

    provider = subprocess.Popen([str(openswarm_bin), "provider", "--runs", str(runs), "--bind", "127.0.0.1:0"],
                                stdout=subprocess.PIPE, stderr=open(evidence / "provider.log", "wb"), text=True)
    try:
        assert provider.stdout is not None
        ready = json.loads(provider.stdout.readline())
        base = f"http://{ready['provider']}/v1/runs/{RID}"
        served = {}
        for n in range(0, 41):
            with urllib.request.urlopen(f"{base}/state?at={n}", timeout=10) as r:
                served[n] = json.loads(r.read())
        with urllib.request.urlopen(f"{base}/state", timeout=10) as r:
            newest = json.loads(r.read())
        with pytest.raises(urllib.error.HTTPError) as bad:
            urllib.request.urlopen(f"{base}/state?at=01", timeout=10)
        with urllib.request.urlopen(base, timeout=10) as r:
            snapshot = json.loads(r.read())["snapshot"]
    finally:
        provider.terminate()
        provider.wait(timeout=30)

    write_summary(evidence, run=run, moves=len(played), lines=len(record), served=len(served),
                  newest_n=newest["n"], world_state=snapshot["world"].get("worldState"))
    assert served[0]["state"] == Board().state() and served[0]["digest"] == record[0]["digest"]
    for n in range(0, 41):
        assert sorted(served[n]) == ["digest", "g", "n", "rid", "schema", "state", "t"], served[n]
        assert served[n]["schema"] == "openswarm.state/1" and served[n]["rid"] == RID
        canon = json.dumps(served[n]["state"], sort_keys=True, separators=(",", ":")).encode()
        assert served[n]["digest"] == "sha256:" + hashlib.sha256(canon).hexdigest()
    for n in range(1, 41):
        assert served[n]["n"] == n and served[n]["state"] == played[n - 1], f"move {n}: {served[n]}"
    assert newest["n"] == 40 and newest["state"] == played[-1]
    assert bad.value.code == 400
    assert snapshot["world"]["worldState"]["n"] == 40, "the snapshot carries the last world.state"
    assert snapshot["world"]["worldState"]["state"] == played[-1]
    print(json.dumps({"moves": 40, "lines": len(record)}), file=sys.stderr)
