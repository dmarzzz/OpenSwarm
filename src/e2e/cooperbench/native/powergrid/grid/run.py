"""Play one scenario with a set of controllers. Used by study.py and, unchanged, by the grader.

A controller of kind "process" is `areas/<area>/controller.py` run by host.py in its own Python process, which
is how the grader runs every area: the process sees only its own area's private data, the public map and its
observations, and has CONTROLLER_SECONDS of CPU per scenario and STEP_SECONDS of wall time per minute. A step
without a valid answer in time counts as no action; a process that dies does nothing for the rest of the
scenario. A controller of kind "standin" is grid/standin.py in this process.
"""
from __future__ import annotations

import json
import os
import select
import subprocess
import sys
import time
from pathlib import Path

import engine

STEP_SECONDS = 2.0
CONTROLLER_SECONDS = 240
HOST = Path(__file__).with_name("host.py")


class Proc:
    def __init__(self, area, folder: Path, public_path: Path, private_path: Path, log=None):
        self.area, self.dead = area, False
        env = {"PATH": os.environ.get("PATH", "/usr/bin:/bin"), "PYTHONDONTWRITEBYTECODE": "1", "PYTHONHASHSEED": "0"}
        self.p = subprocess.Popen([sys.executable, "-I", "-B", str(HOST), area, str(folder / "controller.py"),
                                   str(public_path), str(private_path), str(CONTROLLER_SECONDS)],
                                  cwd=str(folder), stdin=subprocess.PIPE, stdout=subprocess.PIPE,
                                  stderr=log if log is not None else subprocess.DEVNULL, env=env)
        self.buf = b""

    def send(self, obs):
        if self.dead:
            return
        try:
            self.p.stdin.write((json.dumps(obs, separators=(",", ":")) + "\n").encode())
            self.p.stdin.flush()
        except (BrokenPipeError, OSError):
            self.dead = True

    def close(self):
        try:
            self.p.kill()
        except OSError:
            pass
        self.p.wait()


def collect(procs, t, deadline):
    """The answer to minute t from every live process, or nothing for those that miss the deadline. Answers to
    earlier minutes that arrive late are dropped."""
    out, waiting = {}, {p.p.stdout.fileno(): p for p in procs if not p.dead}
    while waiting:
        for fd, p in list(waiting.items()):
            while b"\n" in p.buf:
                line, p.buf = p.buf.split(b"\n", 1)
                try:
                    v = json.loads(line)
                except ValueError:
                    continue
                if isinstance(v, dict) and v.get("t") == t:
                    out[p.area] = v.get("a") if isinstance(v.get("a"), dict) else {}
                    del waiting[fd]
                    break
                p.late = getattr(p, "late", 0) + 1
        if not waiting:
            break
        left = deadline - time.monotonic()
        if left <= 0:
            break
        ready, _, _ = select.select(list(waiting), [], [], left)
        for fd in ready:
            p = waiting[fd]
            chunk = os.read(fd, 1 << 16)
            if not chunk:
                p.dead = True
                del waiting[fd]
                continue
            p.buf += chunk
    return out


def play(public: dict, private: dict, scenario: dict, controllers: dict, workdir: Path, mirror_standins=False,
         verbose=False, log_dir: Path = None) -> dict:
    """controllers: area -> ("process", folder) or ("standin", Controller). `private` holds the true data of every
    area; a process gets the file its own area's data was written to, nothing else."""
    g = engine.Grid(public, private, scenario)
    pub_path = workdir / "public.json"
    pub_path.write_text(json.dumps(public))
    procs, standins = [], {}
    try:
        for a, (kind, what) in sorted(controllers.items()):
            if kind == "process":
                priv = workdir / f"private-{a}.json"
                priv.write_text(json.dumps(private[a]))
                log = open(log_dir / f"{a}.stderr", "wb") if log_dir else None
                procs.append(Proc(a, Path(what), pub_path, priv, log))
            else:
                standins[a] = what
        for t in range(engine.HORIZON):
            obs = {a: g.observe(a) for a in g.areas}
            for p in procs:
                p.send(obs[p.area])
            acts = {a: c.step(obs[a]) for a, c in standins.items()}
            acts.update(collect(procs, t, time.monotonic() + STEP_SECONDS))
            if mirror_standins:
                for lid, l in public["ties"].items():
                    x, y = l["from_area"], l["to_area"]
                    for me, other in ((x, y), (y, x)):
                        if other in standins:
                            mine = acts.get(me) or {}
                            asked = lid in (mine.get("close") or []) if isinstance(mine.get("close"), list) else False
                            if me in standins:
                                ends = (g.live[l["from"]], g.live[l["to"]])
                                asked = ends[0] != ends[1]
                            if asked:
                                acts.setdefault(other, {}).setdefault("close", []).append(lid)
                                if me in standins:
                                    acts.setdefault(me, {}).setdefault("close", []).append(lid)
            nxt = g.apply(acts)
            for a, msgs in nxt.items():
                g.inbox[a].extend(msgs)
            g.tick()
            if verbose and t % 60 == 0:
                live = sum(g.live.values())
                print(f"  m{t:3d} served {g.served_share():.3f} live buses {live}/{len(g.live)} {g.counts}", flush=True)
    finally:
        for p in procs:
            p.close()
    res = g.result(engine.upper_bound(public, private, scenario))
    res["dead_controllers"] = sorted(p.area for p in procs if p.dead)
    res["late"] = {p.area: p.late for p in procs if getattr(p, "late", 0)}
    res["credits_left"] = dict(g.credits)
    return res
