#!/usr/bin/env python3
"""The world state record's cost on a running world (OpenSwarm #8 A12, ADR-0006 R9: at most 2% slowdown).

Starts `openswarm world` with a world program at N agents, opens the game and drives it straight through the agent
socket with valid edge tags (as `openswarm bench` does), twice per round: once without a `state` object in the config
(the world server records no state) and once with one (`{"every": 1024, "maxBytes": 262144}`), alternating which goes
first. Every arm is a fresh world server in a fresh directory. Two loads per arm:

- closed loop: every agent acts as fast as replies come, for --window seconds after --warm; actions per second is the
  ceiling a world reaches, the worst case for any per-action cost;
- paced: every agent acts once a second (a pixels agent's budget rate), for --window seconds; the client's round-trip
  latency per action, p50, p95 and p99.

The default world is pixels (`src/worlds/pixels/world/task.py:Pixels`, the E2E-2 world) on one shared 32x32 board:
agent i owns the cells c with c mod N == i and repaints them in turn one colour up each pass, so every paint is
accepted and every action is a move (the state record's worst case: a diff per action).
Prints one JSON document: every arm's numbers, then the medians per arm and the slowdown of state on against off.

    python3 -I world-state-overhead.py --bin .build/target/release/openswarm --python .venv-rust-sdk/bin/python \\
        --agents 100 --rounds 5 --window 20 --out result.json

Python 3.9 standard library only. This measures the world server and its world program on this machine; it is not a
native-host or guest measurement.
"""

from __future__ import annotations

import argparse
import hashlib
import hmac
import json
import os
import shutil
import socket
import statistics
import subprocess
import sys
import tempfile
import threading
import time
from pathlib import Path

ROOT = Path(__file__).resolve().parents[3]
PIXELS = ROOT / "worlds" / "pixels" / "world" / "task.py"
STATE = {"every": 1024, "maxBytes": 262144}


def http(sock: socket.socket, buf: bytearray, method: str, path: str, headers: str, body: str) -> tuple[int, bytes]:
    data = f"{method} {path} HTTP/1.1\r\nhost: openswarm\r\n{headers}content-length: {len(body)}\r\n\r\n{body}"
    sock.sendall(data.encode())
    while b"\r\n\r\n" not in buf:
        chunk = sock.recv(65536)
        if not chunk:
            raise ConnectionError("closed")
        buf += chunk
    head, _, rest = bytes(buf).partition(b"\r\n\r\n")
    status = int(head.split(b" ", 2)[1])
    length = 0
    for line in head.split(b"\r\n")[1:]:
        k, _, v = line.partition(b":")
        if k.strip().lower() == b"content-length":
            length = int(v.strip())
    while len(rest) < length:
        chunk = sock.recv(65536)
        if not chunk:
            raise ConnectionError("closed")
        rest += chunk
    del buf[:]
    buf += rest[length:]
    return status, rest[:length]


class World:
    def __init__(self, exe: Path, python: Path, world: str, agents: int, state: bool, work: Path) -> None:
        self.dir = Path(tempfile.mkdtemp(prefix="wso-", dir=work))
        budget = {"actions": 10_000_000, "perSecond": 100_000, "burst": 100_000}
        config: dict = {"agents": agents, "durationS": 3600, "seed": 1, "budget": budget, "teams": "all",
                        "params": {"shared": True, "size": 32}}
        if state:
            config["state"] = STATE
        (self.dir / "world.json").write_text(json.dumps(config))
        self.secret = os.urandom(32).hex().encode()
        sf = self.dir / "edge.secret"
        sf.write_bytes(self.secret)
        sf.chmod(0o600)
        self.sock = str(self.dir / "w.sock")
        ctl = str(self.dir / "c.sock")
        program = json.dumps([str(python), "-IB", "-m", "openswarm.host", world])
        args = [str(exe), "world", "--config", str(self.dir / "world.json"), "--socket", self.sock, "--control", ctl,
                "--observer", "127.0.0.1:0", "--out", str(self.dir / "run"), "--edge-secret-file", str(sf),
                "--program", program]
        self.log = open(self.dir / "world.log", "wb")
        self.proc = subprocess.Popen(args, stdout=subprocess.PIPE, stderr=self.log)
        assert self.proc.stdout is not None
        ready = self.proc.stdout.readline()
        if not ready:
            raise RuntimeError(f"the world server did not start: {(self.dir / 'world.log').read_text()[-2000:]}")
        c = socket.socket(socket.AF_UNIX)
        c.connect(ctl)
        status, body = http(c, bytearray(), "POST", "/control/open", "connection: close\r\n", "")
        c.close()
        if status != 200:
            raise RuntimeError(f"/control/open: {status} {body!r}")

    def headers(self, agent: str, n: int) -> str:
        rid = f"{agent}-{n}"
        tag = hmac.new(self.secret, f"{agent}\n{rid}".encode(), hashlib.sha256).hexdigest()
        return f"x-openswarm-agent: {agent}\r\nx-openswarm-request: {rid}\r\nx-openswarm-tag: {tag}\r\n"

    def stop(self) -> dict:
        self.proc.terminate()
        self.proc.wait(timeout=60)
        self.log.close()
        run = self.dir / "run"
        state = run / "world" / "state.jsonl"
        lines = state.read_text().splitlines() if state.exists() else []
        out = {"stateLines": len(lines), "snapshots": sum(1 for x in lines if '"kind":"snapshot"' in x),
               "stateBytes": state.stat().st_size if state.exists() else 0}
        shutil.rmtree(self.dir, ignore_errors=True)
        return out


def body(i: int, agents: int, k: int) -> str:
    """Agent i owns the cells c with c mod agents == i and walks them in turn, one colour up per pass (starting at 1
    on a board of 0s), so every paint changes its cell and is accepted: every action is a move."""
    owned = range(i, 1024, agents)
    cell = owned[(k - 1) % len(owned)]
    colour = ((k - 1) // len(owned) + 1) % 8
    return json.dumps({"a": "paint", "x": cell % 32, "y": cell // 32, "c": colour}, separators=(",", ":"))


def drive(w: World, agents: int, seconds: float, warm: float, pace: float | None) -> dict:
    """Every agent on its own connection; closed loop (pace None) or one action every `pace` s. Counts and
    latencies only inside the window after `warm`."""
    stop = threading.Event()
    t_window = [0.0, 0.0]
    done = [0] * agents
    accepted = [0] * agents
    lat: list[list[float]] = [[] for _ in range(agents)]
    errors: list[str] = []

    def agent(i: int) -> None:
        name = f"agent-{i + 1}"
        try:
            s = socket.socket(socket.AF_UNIX)
            for tries in range(50):
                try:
                    s.connect(w.sock)
                    break
                except OSError:
                    time.sleep(0.005 * (tries + 1))
            buf = bytearray()
            k = 0
            nxt = time.monotonic() + (i / agents) * (pace or 0)
            while not stop.is_set():
                if pace is not None:
                    delay = nxt - time.monotonic()
                    if delay > 0:
                        time.sleep(delay)
                    nxt += pace
                k += 1
                t0 = time.monotonic()
                status, b = http(s, buf, "POST", "/world/act", w.headers(name, k), body(i, agents, k))
                t1 = time.monotonic()
                if status not in (200, 400):
                    raise RuntimeError(f"act: {status} {b[:200]!r}")
                if t_window[0] <= t0 and (t_window[1] == 0 or t1 <= t_window[1]) and t_window[0] > 0:
                    done[i] += 1
                    accepted[i] += status == 200
                    lat[i].append((t1 - t0) * 1000)
            s.close()
        except Exception as e:  # noqa: BLE001
            errors.append(f"{name}: {e}")
            stop.set()

    threads = [threading.Thread(target=agent, args=(i,), daemon=True) for i in range(agents)]
    for t in threads:
        t.start()
    time.sleep(warm)
    t_window[0] = time.monotonic()
    time.sleep(seconds)
    t_window[1] = time.monotonic()
    stop.set()
    for t in threads:
        t.join(timeout=30)
    if errors:
        raise RuntimeError(errors[0])
    secs = t_window[1] - t_window[0]
    flat = sorted(x for li in lat for x in li)

    def q(p: float) -> float | None:
        return round(flat[min(len(flat) - 1, int(p * len(flat)))], 3) if flat else None

    return {"actions": sum(done), "accepted": sum(accepted), "perS": round(sum(done) / secs, 1),
            "p50Ms": q(0.50), "p95Ms": q(0.95), "p99Ms": q(0.99)}


def main() -> int:
    ap = argparse.ArgumentParser(description=__doc__.split("\n\n")[0])
    ap.add_argument("--bin", required=True, type=Path)
    ap.add_argument("--python", required=True, type=Path)
    ap.add_argument("--world", default=f"{PIXELS}:Pixels")
    ap.add_argument("--agents", type=int, default=100)
    ap.add_argument("--rounds", type=int, default=5)
    ap.add_argument("--window", type=float, default=20.0)
    ap.add_argument("--warm", type=float, default=3.0)
    ap.add_argument("--loads", default="closed,paced", help="which loads to run, comma-separated")
    ap.add_argument("--work", type=Path, default=Path(tempfile.gettempdir()))
    ap.add_argument("--out", type=Path)
    a = ap.parse_args()
    loads = [x for x in a.loads.split(",") if x in ("closed", "paced")]
    arms: list[dict] = []
    for r in range(a.rounds):
        order = (False, True) if r % 2 == 0 else (True, False)
        for state in order:
            for load in loads:
                w = World(a.bin, a.python, a.world, a.agents, state, a.work)
                try:
                    m = drive(w, a.agents, a.window, a.warm, None if load == "closed" else 1.0)
                finally:
                    rec = w.stop()
                arm = {"round": r + 1, "state": state, "load": load, **m, **rec}
                arms.append(arm)
                print(json.dumps(arm), file=sys.stderr, flush=True)
    summary: dict = {}
    for load in loads:
        for state in (False, True):
            xs = [x for x in arms if x["load"] == load and x["state"] == state]
            summary[f"{load}-{'on' if state else 'off'}"] = {
                k: statistics.median(x[k] for x in xs) for k in ("perS", "p50Ms", "p95Ms", "p99Ms")
            }
    if "closed" in loads:
        off, on = summary["closed-off"]["perS"], summary["closed-on"]["perS"]
        summary["closedSlowdownPct"] = round(100.0 * (off - on) / off, 2)
        # per round, on against the off arm of the same round
        pairs = [(x, y) for x in arms for y in arms if x["load"] == y["load"] == "closed" and x["round"] == y["round"]
                 and not x["state"] and y["state"]]
        summary["closedSlowdownPctByRound"] = [round(100.0 * (x["perS"] - y["perS"]) / x["perS"], 2) for x, y in pairs]
    if "paced" in loads:
        for k in ("p50Ms", "p95Ms"):
            o, n = summary["paced-off"][k], summary["paced-on"][k]
            summary[f"paced{k[:3].upper()}DeltaPct"] = round(100.0 * (n - o) / o, 2)
    load1 = os.getloadavg()[0]
    doc = {"schema": "openswarm.world-state-overhead/1", "world": a.world, "agents": a.agents, "rounds": a.rounds,
           "windowS": a.window, "warmS": a.warm, "state": STATE, "host": os.uname().nodename,
           "cpus": os.cpu_count(), "load1AtEnd": round(load1, 2),
           "at": time.strftime("%Y-%m-%dT%H:%M:%SZ", time.gmtime()), "arms": arms, "summary": summary}
    text = json.dumps(doc, indent=1)
    if a.out:
        a.out.write_text(text + "\n")
    print(text)
    return 0


if __name__ == "__main__":
    sys.exit(main())
