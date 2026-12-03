#!/usr/bin/env python3
"""Latency samples from recorded OpenSwarm runs, one NDJSON row per measurement.

    python3 -I scripts/perf/extract.py <run-dir>... > samples.ndjson

Each row: {run, world, agents, experiment, component, metric, value, unit,
agent?, path?, status?, source?, t}. ``t`` is the epoch ms the measurement
refers to, on the host clock. On guest rows (source=guest) the value is the
guest's own claim and ``t`` is the host's receipt time of that claim.
Every record file is optional: a missing or malformed file yields no rows
for it and a note on stderr. Python 3.9 stdlib only; reads, never writes,
the run directory. README.md beside this file says what each metric means.
"""
import bisect
import json
import os
import re
import sys

AGENT_RE = re.compile(r"agent-?0*(\d+)$")
ORCH_PHASES = {"open", "close", "replay", "seal", "image"}


def note(msg):
    print(f"extract: {msg}", file=sys.stderr)


def agent_name(raw):
    if not raw or not isinstance(raw, str):
        return None
    tail = raw.rsplit("/", 1)[-1]
    m = AGENT_RE.search(tail)
    return f"agent-{int(m.group(1))}" if m else tail


def request_id(raw):
    """The request id in its canonical spelling (agent-N-K); an older record's local/agent-N-K loses
    its namespace."""
    if not raw or not isinstance(raw, str):
        return None
    return raw.rsplit("/", 1)[-1]


def num(x):
    if isinstance(x, bool):
        return None
    if isinstance(x, (int, float)):
        return x
    if isinstance(x, str):
        try:
            return float(x)
        except ValueError:
            return None
    return None


def read_json(path):
    try:
        with open(path, encoding="utf-8") as f:
            return json.load(f)
    except FileNotFoundError:
        return None
    except (OSError, ValueError) as e:
        note(f"{path}: {e}")
        return None


def read_jsonl(path):
    try:
        f = open(path, encoding="utf-8")
    except FileNotFoundError:
        return []
    except OSError as e:
        note(f"{path}: {e}")
        return []
    rows, bad = [], 0
    with f:
        for line in f:
            line = line.strip()
            if not line:
                continue
            try:
                d = json.loads(line)
            except ValueError:
                bad += 1  # a torn last line of a live file is normal
                continue
            if isinstance(d, dict):
                rows.append(d)
    if bad:
        note(f"{path}: skipped {bad} unparsable line(s)")
    return rows


def matrix_index(run_dir):
    """experiment/index from a matrix-*.json beside the run, when one lists it."""
    parent, name = os.path.split(os.path.abspath(run_dir).rstrip(os.sep))
    try:
        names = sorted(n for n in os.listdir(parent) if n.startswith("matrix-") and n.endswith(".json"))
    except OSError:
        return {}
    for n in names:
        m = read_json(os.path.join(parent, n))
        if not isinstance(m, dict):
            continue
        for r in m.get("runs") or []:
            if isinstance(r, dict) and r.get("run") == name:
                return {"matrix": n[:-5], "index": r.get("index"), "experiment": m.get("experiment")}
    return {}


class Run:
    def __init__(self, path):
        self.dir = path.rstrip(os.sep)
        self.name = os.path.basename(self.dir)
        self.manifest = read_json(self.p("manifest.json")) or {}
        self.plan = read_json(self.p("plan.json")) or {}
        self.row = read_json(self.p("live", "row.json")) or {}
        spec = self.manifest.get("spec") or {}
        world = spec.get("world") or (self.plan.get("world") or {}).get("name") or self.row.get("world")
        agents = spec.get("agents") or len(self.plan.get("agents") or []) or self.row.get("agents")
        experiment = spec.get("name") or self.plan.get("spec") or self.row.get("name")
        self.base = {"run": self.name, "world": world, "agents": agents, "experiment": experiment}
        self.base.update({k: v for k, v in matrix_index(self.dir).items() if v is not None})
        if not self.manifest:
            note(f"{self.name}: no manifest.json (unsealed run?); run totals from live/row.json if any")
        self.out = []

    def p(self, *parts):
        return os.path.join(self.dir, *parts)

    def emit(self, component, metric, value, unit, t=None, **extra):
        v = num(value)
        if v is None:
            return
        row = dict(self.base)
        row.update({"component": component, "metric": metric, "value": v, "unit": unit})
        for k, x in extra.items():
            if x is not None and x != "":
                row[k] = x
        row["t"] = num(t)
        self.out.append(row)

    # -- vm and orchestrator: timings.jsonl ---------------------------------
    def timings(self):
        rows = read_jsonl(self.p("timings.jsonl"))
        starting, exits, readies = {}, {}, []
        orch = {}
        names = {
            ("host", "start"): "start_ms",
            ("host", "start.run"): "start_run_ms",
            ("host", "start.verify"): "start_verify_ms",
            ("host", "start.facts"): "start_facts_ms",
            ("host", "facts.first"): "facts_first_ms",
            ("host", "ready"): "host_ready_ms",
            ("guest", "boot"): "boot_ms",
            ("guest", "ready"): "guest_ready_ms",
            ("guest", "runner-start"): "runner_start_ms",
            ("guest", "runner-exit"): "runner_exit_ms",
        }
        for d in rows:
            phase, src, at = d.get("phase"), d.get("source"), num(d.get("atMs"))
            agent = agent_name(d.get("agent"))
            if phase == "record" or (phase not in ORCH_PHASES and "bytes" in d and not agent):
                self.emit("orchestrator", "record_bytes", d.get("bytes"), "B", at)
                continue
            if phase in ORCH_PHASES and not agent:
                self.emit("orchestrator", f"{phase}_ms", d.get("ms"), "ms", at)
                if at is not None:
                    orch[phase] = at
                continue
            if not agent:
                continue
            if src == "host" and phase == "starting" and at is not None:
                starting[agent] = at
            elif src == "host" and phase == "stopped":
                s, e = starting.get(agent), exits.get(agent)
                if at is not None and s is not None:
                    self.emit("vm", "stopped_ms", at - s, "ms", at, agent=agent, source="host")
                if at is not None and e is not None:
                    self.emit("vm", "teardown_ms", at - e, "ms", at, agent=agent, source="host")
            elif (src, phase) in names:
                if (src, phase) == ("host", "start") and at is not None and agent in starting:
                    ms = num(d.get("ms"))
                    if ms is not None:  # starting -> permit acquired: the wait for a start slot
                        self.emit("vm", "start_wait_ms", at - ms - starting[agent], "ms", at - ms,
                                  agent=agent, source="host")
                self.emit("vm", names[(src, phase)], d.get("ms"), "ms", at, agent=agent, source=src)
                if (src, phase) == ("host", "ready") and at is not None:
                    readies.append(at)
                if (src, phase) == ("guest", "runner-exit") and at is not None:
                    exits[agent] = at
        return orch, readies

    def open_t(self, orch):
        if "open" in orch:
            return orch["open"]
        for d in read_jsonl(self.p("live", "stream.jsonl")):
            if d.get("kind") == "world.open":
                return num(d.get("t"))
        cur = read_json(self.p("live", "cursor.json")) or {}
        return num(((cur.get("pipeline") or {}).get("merge") or {}).get("open_t"))

    def orchestrator(self, orch, readies):
        opened_at = self.open_t(orch)
        if opened_at is not None and readies:
            self.emit("orchestrator", "first_ready_to_open", opened_at - min(readies), "ms", opened_at)
            self.emit("orchestrator", "last_ready_to_open", opened_at - max(readies), "ms", opened_at)

    # -- edge: access.jsonl -------------------------------------------------
    def edge(self):
        rows = read_jsonl(self.p("access.jsonl"))
        for d in rows:
            at, ms = num(d.get("at_ms")), num(d.get("ms"))
            path = (d.get("path") or "").split("?", 1)[0] or None
            kw = dict(agent=agent_name(d.get("agent")), path=path, status=d.get("status"),
                      req=request_id(d.get("request")))
            end = at + ms if at is not None and ms is not None else at
            self.emit("edge", "request_ms", ms, "ms", end, **kw)
            self.emit("edge", "bytes", d.get("bytes_out"), "B", end, **kw)
            self.emit("edge", "bytes_in", d.get("bytes_in"), "B", at, **kw)
        self.think(rows)

    # -- agent: access.jsonl, derived ---------------------------------------
    def think(self, rows):
        """think_ms: per /world/act, its start minus the latest end (at_ms + ms) of the same
        agent's /world/ requests (any status) that started strictly before it and had ended by
        then (so never the act itself, nor anything starting with it). Model calls (/v1/...) are
        not bounds: their round trips fall inside think time."""
        ends = {}  # agent -> sorted (end, start) of its requests: (at_ms + ms, at_ms)
        acts = []  # (agent, at_ms) in file order
        for d in rows:
            agent = agent_name(d.get("agent"))
            at, ms = num(d.get("at_ms")), num(d.get("ms"))
            if not agent or at is None or ms is None:
                continue
            path = (d.get("path") or "").split("?", 1)[0]
            if not path.startswith("/world/"):
                continue
            ends.setdefault(agent, []).append((at + ms, at))
            if path == "/world/act":
                acts.append((agent, at))
        for xs in ends.values():
            xs.sort()
        for agent, at in acts:
            xs = ends[agent]
            # requests that ended at or before this act started, latest end first; one that
            # started at the act's own at_ms (the act itself when its ms is 0) is not earlier
            i = bisect.bisect_right(xs, (at, float("inf")))
            while i and xs[i - 1][1] >= at:
                i -= 1
            if i:
                self.emit("agent", "think_ms", at - xs[i - 1][0], "ms", at, agent=agent, path="/world/act")

    # -- gateway: spend.jsonl + calls.jsonl ---------------------------------
    def gateway(self):
        for d in read_jsonl(self.p("spend.jsonl")):
            at = num(d.get("at_ms"))
            agent = agent_name(d.get("agent"))
            kw = dict(agent=agent, path=d.get("route"), status=d.get("status"), req=request_id(d.get("request")))
            if d.get("basis") == "refused":
                # The agentless startup /v1/models 401 is the gateway's own key check, not a call.
                # A refusal of an agent's call (429, policy, ...) is a count: value 1 per refusal.
                if agent:
                    self.emit("gateway", "refused", 1, "calls", at, **kw)
                continue
            self.emit("gateway", "model_rtt_ms", d.get("ms"), "ms", at, **kw)
            self.emit("gateway", "input_tokens", d.get("input_tokens"), "tokens", at, **kw)
            self.emit("gateway", "output_tokens", d.get("output_tokens"), "tokens", at, **kw)
            self.emit("gateway", "cached_tokens", d.get("cached_tokens"), "tokens", at, **kw)
        for d in read_jsonl(self.p("calls.jsonl")):
            if d.get("phase") not in (None, "dispatched"):
                continue
            at, t = num(d.get("at_ms")), num(d.get("t"))
            if at is not None and t is not None:
                self.emit("gateway", "admission_ms", t - at, "ms", t, agent=agent_name(d.get("agent")),
                          req=request_id(d.get("request")))

    # -- world: stats.jsonl -------------------------------------------------
    def world(self):
        for d in read_jsonl(self.p("stats.jsonl")):
            t = num(d.get("t"))
            acting = (num(d.get("actionsPerS")) or 0) > 0 or (num(d.get("actP95Ms")) or 0) > 0
            if acting:  # act percentiles are 0.0 placeholders in windows with no act
                self.emit("world", "act_p50_ms", d.get("actP50Ms"), "ms", t)
                self.emit("world", "act_p95_ms", d.get("actP95Ms"), "ms", t)
            self.emit("world", "loop_lag_p95_ms", d.get("loopLagP95Ms"), "ms", t)
            self.emit("world", "requests_per_s", d.get("requestsPerS"), "1/s", t)

    # -- collector: live/ ---------------------------------------------------
    def collector(self):
        for d in read_jsonl(self.p("live", "metrics.jsonl")):
            t = num(d.get("appendedAt")) or num(d.get("t"))
            lag = d.get("lagMs")
            p50 = mx = None
            if isinstance(lag, list):
                xs = sorted(v for v in (num(x) for x in lag) if v is not None)
                if xs:
                    p50, mx = xs[(len(xs) - 1) // 2], xs[-1]
            elif isinstance(lag, dict):
                p50, mx = num(lag.get("p50")), num(lag.get("max"))
            elif num(lag) is not None:
                p50 = mx = num(lag)
            p50 = num(d.get("lagP50Ms")) if num(d.get("lagP50Ms")) is not None else p50
            mx = num(d.get("lagMaxMs")) if num(d.get("lagMaxMs")) is not None else mx
            self.emit("collector", "lag_p50_ms", p50, "ms", t)
            self.emit("collector", "lag_max_ms", mx, "ms", t)
        stream = self.p("live", "stream.jsonl")
        cur = read_json(self.p("live", "cursor.json")) or {}
        sealed = num(self.row.get("sealed"))
        size = num(cur.get("streamBytes"))
        if size is None and os.path.exists(stream):
            size = os.path.getsize(stream)
        self.emit("collector", "stream_bytes", size, "B", sealed)
        events = num(cur.get("seq"))
        if events is None and os.path.exists(stream):
            with open(stream, "rb") as f:
                events = sum(1 for _ in f)
        self.emit("collector", "events", events, "events", sealed)

    # -- run totals ---------------------------------------------------------
    def totals(self):
        m, row = self.manifest, self.row
        end = num(m.get("endedAtMs")) or num(row.get("sealed"))
        self.emit("run", "wall_ms", m.get("wallMs", row.get("wallMs")), "ms", end)
        acts = row.get("acts")
        if acts is None:
            final = read_json(self.p("final.json")) or {}
            used = final.get("actionsUsed")
            acts = sum(v for v in used.values() if num(v) is not None) if isinstance(used, dict) else None
        self.emit("run", "acts", acts, "acts", end)
        calls = ((m.get("ledger") or {}).get("calls")) if m else None
        self.emit("run", "calls", calls if calls is not None else row.get("calls"), "calls", end)

    def extract(self):
        orch, readies = self.timings()
        self.orchestrator(orch, readies)
        self.edge()
        self.gateway()
        self.world()
        self.collector()
        self.totals()
        return self.out


def main(argv):
    if not argv or argv[0] in ("-h", "--help"):
        print(__doc__.strip())
        return 0 if argv else 2
    out = sys.stdout
    rc = 0
    for path in argv:
        if not os.path.isdir(path):
            note(f"{path}: not a directory")
            rc = 1
            continue
        rows = Run(path).extract()
        for r in rows:
            out.write(json.dumps(r, separators=(",", ":")) + "\n")
        note(f"{os.path.basename(path.rstrip(os.sep))}: {len(rows)} samples")
    return rc


if __name__ == "__main__":
    sys.exit(main(sys.argv[1:]))
