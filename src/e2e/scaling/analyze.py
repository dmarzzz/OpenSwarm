#!/usr/bin/env python3
"""Read run records of the jobs-world scaling sweep and write one row per run to data.json.

A run directory holds events.jsonl (the world's record), final.json and, for a real run, the gateway's spend
records. Everything here is computed from those files; nothing is taken from a run's console output.

Usage: python3 -I analyze.py OUT.json RUN_DIR [RUN_DIR ...]
       each RUN_DIR may carry a `cell.json` written by sweep.py: {"arm": ..., "n": ..., "seed": ..., "order": ...}
"""
from __future__ import annotations

import json
import sys
from pathlib import Path


def find(run: Path, name: str) -> Path | None:
    """The record file `name` under a run directory, wherever the layout puts it."""
    for p in [run / name, run / "play" / name, run / "public" / "world" / name, run / "gateway" / name]:
        if p.exists():
            return p
    hits = sorted(run.rglob(name))
    return hits[0] if hits else None


def lines(path: Path | None) -> list[dict]:
    if path is None:
        return []
    return [json.loads(x) for x in path.read_text().splitlines() if x.strip()]


def analyze(run: Path) -> dict:
    events = lines(find(run, "events.jsonl"))
    final = json.loads(find(run, "final.json").read_text()) if find(run, "final.json") else {}
    cell = json.loads((run / "cell.json").read_text()) if (run / "cell.json").exists() else {}
    opened = next(e for e in events if e["data"].get("type") == "open")["data"]
    agents = int(opened["agents"])
    game = float(opened["durationS"])
    model = gateway(run)
    blocked = bool(model and model["blocked"])
    # A run whose gateway blocked (one model call settled with unknown usage, after which every call is refused)
    # has a live window that ends at the last thing any agent did. Rates are taken over the live window.
    # Lease expiries are the world's doing, not the agent's, so they do not extend the live window.
    acted = [e["t"] / 1000.0 for e in events if e["actor"].startswith("agent-") and e["kind"] != "score"
             and not (e["data"].get("type") == "job.release" and "expired" in e["data"].get("why", ""))]
    duration = min(game, max(acted) + 0.001) if blocked and acted else game
    refusal_why: dict[str, int] = {}
    for e in events:
        if e["kind"] == "task.refused":
            why = str(e.get("reason") or e["data"].get("why") or "?")
            key = ("already solved" if "already solved" in why else "claimed by another agent" if "is claimed by" in why
                   else "not the claim holder" if "not claimed by you" in why else "already holds a job" if "already hold" in why
                   else "other")
            refusal_why[key] = refusal_why.get(key, 0) + 1
    posted = sum(1 for e in events if e["data"].get("type") == "job.post")
    if posted == 0:
        # The world opened and stopped before it posted a job. Reported as its own kind of row.
        return {"run": run.name, "path": str(run), "arm": cell.get("arm"), "seed": cell.get("seed"), "agents": agents,
                "run_id": cell.get("run_id"), "attempt": cell.get("attempt"), "error": "world stopped at open, no job posted"}

    # One interval per claim: from the claim to the solve, wrong answer, release or lease expiry that ends it.
    holding: dict[str, tuple[int, int]] = {}  # agent -> (job, t of claim)
    spans = {"solved": 0.0, "wrong": 0.0, "released": 0.0, "expired": 0.0, "open_at_close": 0.0}
    solves: list[float] = []
    wrong = expired = released = 0
    first_claim: dict[str, float] = {}
    per_agent_solved: dict[str, int] = {}
    claim_to_solve: list[float] = []
    gaps: list[float] = []  # from the end of one claim to the agent's next claim
    last_end: dict[str, float] = {}
    for e in events:
        d, t, actor = e["data"], e["t"] / 1000.0, e["actor"]
        typ = d.get("type")
        if typ == "job.claim":
            holding[actor] = (d["job"], e["t"])
            first_claim.setdefault(actor, t)
            if actor in last_end:
                gaps.append(t - last_end[actor])
        elif typ == "job.solve":
            holder = d.get("claimedBy") or actor
            if holder in holding:
                dt = (e["t"] - holding.pop(holder)[1]) / 1000.0
                spans["solved"] += dt
                claim_to_solve.append(dt)
            last_end[holder] = t
            solves.append(t)
            per_agent_solved[actor] = per_agent_solved.get(actor, 0) + 1
        elif typ == "job.wrong":
            wrong += 1
            if actor in holding:
                spans["wrong"] += (e["t"] - holding.pop(actor)[1]) / 1000.0
            last_end[actor] = t
        elif typ == "job.release":
            why = d.get("why", "")
            if actor in holding and holding[actor][0] == d["job"]:
                dt = (e["t"] - holding.pop(actor)[1]) / 1000.0
                if "expired" in why:
                    expired += 1
                    spans["expired"] += dt
                else:
                    released += 1
                    spans["released"] += dt
                last_end[actor] = t
    for _agent, (_job, t0) in holding.items():
        spans["open_at_close"] += duration - t0 / 1000.0

    solves.sort()
    half = posted // 2
    t_half = solves[half - 1] if half and len(solves) >= half else None
    agent_seconds = agents * duration
    held = sum(spans.values())
    startup = sum(first_claim.get(f"agent-{i}", duration) for i in range(1, agents + 1))
    refused = final.get("actionsRefused", {})
    used = final.get("actionsUsed", {})

    row = {
        "run": run.name,
        "path": str(run),
        "arm": cell.get("arm"),
        "seed": cell.get("seed", opened.get("seed")),
        "order": cell.get("order"),
        "agents": agents,
        "duration_s": duration,
        "game_s": game,
        "blocked": blocked,
        "accepted": cell.get("accepted"),
        "host_vcpus": cell.get("host_vcpus"),
        "host_size": cell.get("host_size"),
        "world_act_p95_ms": world_act(run),
        "turns": turns(run, opened_at(events, run), duration),
        "run_id": cell.get("run_id"),
        "attempt": cell.get("attempt"),
        "refusals": refusal_why,
        "solves_by_20s": [sum(1 for x in solves if b <= x < b + 20) for b in range(0, int(game), 20)],
        # The steady window skips start-up and the run's tail. It only counts when work was still on the board at
        # its end and the gateway had not blocked before then.
        "emptied_at_s": (solves[-1] if solves and len(solves) == posted else None),
        "steady_per_min": (60.0 * sum(1 for x in solves if 30 <= x < 150) / 120.0)
        if game >= 180 and duration >= 150 and not (len(solves) == posted and solves[-1] < 150) else None,
        "last_action_s": {a: max(e["t"] / 1000.0 for e in events if e["actor"] == a and e["kind"] != "score")
                          for a in {e["actor"] for e in events if e["actor"].startswith("agent-") and e["kind"] != "score"}},
        "jobs_posted": posted,
        "solved": len(solves),
        "wrong": wrong,
        "leases_expired": expired,
        "released": released,
        "score": sum(final.get("scores", {}).values()),
        "solves_per_min": 60.0 * len(solves) / duration,
        "t_half_s": t_half,
        "half_rate_per_min": (60.0 * half / t_half) if t_half else None,
        "solve_times_s": solves,
        "claim_to_solve_s": sorted(claim_to_solve),
        "gap_s": sorted(gaps),
        "agents_with_zero_solves": agents - len(per_agent_solved),
        "first_claim_s": first_claim,
        "per_agent_solved": [per_agent_solved.get(f"agent-{i}", 0) for i in range(1, agents + 1)],
        "actions_used": sum(used.values()),
        "actions_refused": sum(refused.values()),
        # Where the team's agent-seconds went. `startup` is the wait before each agent's first claim; `between`
        # is everything else outside a claim (reading the board, choosing, waiting for a model reply).
        "agent_seconds": agent_seconds,
        "seconds": {**spans, "startup": startup, "between": agent_seconds - held - startup},
        "model": model,
    }
    return row


def opened_at(events: list[dict], run: Path) -> float | None:
    """Wall-clock ms of game time zero, from the world's stats record (its first row with game time running)."""
    for r in lines(find(run, "stats.jsonl")):
        if r.get("gameMs", 0) > 0 and r.get("state") not in ("waiting", "closed"):
            return r["t"] - r["gameMs"]
    return None


def world_act(run: Path) -> float | None:
    """Median over the run's 2 s samples of the world's 95th-percentile time to answer an action, in ms."""
    xs = sorted(r["actP95Ms"] for r in lines(find(run, "stats.jsonl")) if r.get("actP95Ms"))
    return xs[len(xs) // 2] if xs else None


def turns(run: Path, t0: float | None, duration: float) -> dict | None:
    """Model calls dispatched in the steady window (game seconds 30 to 150): how many, how long they took in
    total, and the time each agent spent between the end of one call and the dispatch of its next."""
    path = find(run, "spend.jsonl")
    if path is None or t0 is None or duration < 150:
        return None
    by: dict[str, list[tuple[float, float]]] = {}
    for r in lines(path):
        if r.get("basis") == "usage" and isinstance(r.get("ms"), (int, float)):
            by.setdefault(r["agent"], []).append(((r["at_ms"] - t0) / 1000.0, r["ms"] / 1000.0))
    calls, busy, gaps, tin = 0, 0.0, [], 0
    for cs in by.values():
        cs.sort()
        for i, (at, ms) in enumerate(cs):
            if 30 <= at < 150:
                calls += 1
                busy += ms
                if i + 1 < len(cs):
                    gaps.append(max(0.0, cs[i + 1][0] - at - ms))
    return {"calls": calls, "in_call_s": busy, "between_calls_s": sum(gaps), "window_s": 120.0}


def gateway(run: Path) -> dict | None:
    """Model calls, tokens and call latency from the gateway's spend record, when the run has one."""
    path = find(run, "spend.jsonl")
    if path is None:
        return None
    calls = 0
    tin = tout = cached = 0
    lat: list[float] = []
    status: dict[str, int] = {}
    blocked = False
    for r in lines(path):
        if r.get("basis") == "refused":
            # 409 after a block, or 503 once the world has closed: not a model call either way
            key = f"refused {r.get('status')}"
            status[key] = status.get(key, 0) + 1
            continue
        if r.get("basis") == "reservation":
            blocked = True
        calls += 1
        u = r.get("usage") or r
        tin += int(u.get("input_tokens") or u.get("inputTokens") or u.get("input") or 0)
        tout += int(u.get("output_tokens") or u.get("outputTokens") or u.get("output") or 0)
        cached += int(u.get("cached_tokens") or u.get("cachedTokens") or u.get("cached") or 0)
        for k in ("ms", "latencyMs", "latency_ms", "elapsedMs"):
            if isinstance(r.get(k), (int, float)):
                lat.append(float(r[k]) / 1000.0)
                break
        s = str(r.get("status") or r.get("outcome") or r.get("kind") or "?")
        status[s] = status.get(s, 0) + 1
    lat.sort()
    return {
        "calls": calls,
        "input_tokens": tin,
        "output_tokens": tout,
        "cached_tokens": cached,
        "latency_s": lat,
        "status": status,
        "blocked": blocked,
        "file": str(path),
    }


def discover(project: Path) -> list[Path]:
    """Every attempt of every cell: accepted runs under PROJECT/runs, failed ones from the controller's kept
    diagnostics. A failed attempt gets a cell.json beside its record so it is analysed like any other."""
    import re

    found: list[Path] = []
    state = Path.home() / ".local/state/openswarm/projects"
    for log in sorted(project.glob("lanes/*/*.try*.log")):
        lane = log.parent.name
        m = re.match(r"(ample|fixed|deep|b16|b32)-n(\d+)-s(\d+)\.try(\d+)", log.name)
        if not m:
            continue
        arm, n, seed, attempt = m.group(1), int(m.group(2)), int(m.group(3)), int(m.group(4))
        text = log.read_text()
        ids = re.findall(r"\b(r\d{4}-\d{6})\b", text)
        if not ids:
            continue
        rid = ids[-1]
        # A lane keeps the host its first cell leased, so the lane's host is the largest size any of its logs names.
        sizes = [(int(v), n) for lg in log.parent.glob("*.try*.log") for n, v in re.findall(r"size (\S+?), vcpus (\d+)", lg.read_text())]
        host = {"host_size": max(sizes)[1], "host_vcpus": max(sizes)[0]} if sizes else {}
        ok = project / "runs" / f"{arm}-n{n}-s{seed}"
        if (ok / "cell.json").exists() and json.loads((ok / "cell.json").read_text()).get("run_id") == rid:
            c = json.loads((ok / "cell.json").read_text())
            c["accepted"] = True
            c.update(host)
            (ok / "cell.json").write_text(json.dumps(c, indent=1))
            found.append(ok)
            continue
        for tree in state.glob(f"{lane}-*/host/{rid}/export/tree/var/lib/openswarm/{rid}"):
            if not (tree / "public/world/events.jsonl").exists():
                continue
            order = None
            (tree / "cell.json").write_text(json.dumps({"arm": arm, "n": n, "seed": seed, "order": order, "lane": lane,
                                                        "run_id": rid, "attempt": attempt, "accepted": False, **host}, indent=1))
            found.append(tree)
    return found


if __name__ == "__main__":
    out = Path(sys.argv[1])
    runs = discover(Path(sys.argv[3]).expanduser()) if sys.argv[2] == "--project" else [Path(p) for p in sys.argv[2:]]
    rows = []
    for r in runs:
        try:
            rows.append(analyze(r))
        except Exception as exc:  # a run with a broken record is reported, never dropped silently
            rows.append({"run": r.name, "path": str(r), "error": f"{type(exc).__name__}: {exc}"})
    out.write_text(json.dumps({"runs": rows}, indent=1))
    for r in rows:
        if "error" in r:
            print(f"{r['run']:28} ERROR {r['error']}")
        else:
            print(f"{str(r.get('arm')):6}s{r.get('seed')} try{r.get('attempt')} {'BLOCKED' if r['blocked'] else 'ok     '} live={r['duration_s']:.0f}s "
                  f"N={r['agents']:<3} posted={r['jobs_posted']:<4} solved={r['solved']:<4} "
                  f"wrong={r['wrong']:<3} per_min={r['solves_per_min']:.1f} refused={r['actions_refused']}")
