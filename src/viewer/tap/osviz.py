#!/usr/bin/env python3
"""osviz: tap an OpenSwarm run directory and stream `openswarm.viz/0` events to the viewer.

    osviz serve  [--root DIR ...] [--run DIR] [--ssh HOST --remote-root DIR [--native]] [--port 8787]
                 [--bind ADDR] [--allow-host NAME[:PORT] ...] [--api URL] [--archive-url URL ... [--archive-password-file FILE]]
    osviz ghost  RUN_DIR [--root DIR] [--speed N]      re-play a recorded run as if it were live
    osviz emit   KIND [k=v ...] [--json '{...}']        inject one event (build, deploy, notes)
    osviz pipe   cargo|lines [--kind KIND] [--name N]   turn a stdin stream into events

stdlib only; python >= 3.9.
"""
import argparse
import json
import math
import os
import queue
import shutil
import subprocess
import sys
import threading
import time
import socket
import urllib.request
from collections import OrderedDict, deque
from urllib.parse import urlsplit
from http.server import SimpleHTTPRequestHandler, ThreadingHTTPServer
from pathlib import Path

V = "openswarm.viz/0"
HERE = Path(__file__).resolve().parent
WEB = HERE.parent / "web"
DEFAULT_ROOTS = ["~/OpenSwarm/runs", "~/OpenSwarm/src/rust/runs", "~/OpenSwarm/.runs"]
JSONL = ["timings.jsonl", "facts.jsonl", "probes.jsonl", "inputs.jsonl", "events.jsonl", "stats.jsonl", "access.jsonl", "spend.jsonl"]
ONCE = ["host.json", "plan.json", "spec.toml", "config.json", "world.json", "gateway.json", "edge.json", "final.json", "replay.json", "manifest.json", "report.md"]
HOSTS = ["gateway", "world", "edge"]


def short_agent(a):
    """The edge tags agents `local/agent-1`; the world says `agent-1`. One name everywhere."""
    return a.split("/")[-1] if isinstance(a, str) and a else a


def now_ms():
    return int(time.time() * 1000)


def log(*a):
    print("osviz:", *a, file=sys.stderr, flush=True)


# ---------------------------------------------------------------- the event log

# events that mark where a run's stages begin: kept when the capped log drops old events, so a client that connects
# late in a busy run (100+ agents fill the log in minutes) still learns when the run started
ANCHORS = {"build.started", "deploy.started", "run.plan", "run.created", "run.seen", "host.info", "run.native", "host.spawned",
           "vm.starting", "vm.started", "arena.open", "arena.closed", "run.sealed"}


# record lines: the kinds the stage's record counter counts (web/app.js `apply`, the same test)
LINE_PREFIXES = ("agent.", "arena.", "edge.", "gateway.call", "vm.")


def call_key(ev):
    """One model call's identity across its dispatch and its settlement: the gateway's call number, else the request."""
    c = ev.get("call")
    return c if c is not None else ev.get("request")


class Totals:
    """One run's running counters, updated as each event is emitted and independent of the capped event log, so a
    page that connects late (or reconnects) after the log has dropped old events still shows the record's totals.
    The counting rules are the page's (web/app.js `apply`); a snapshot carries them as of its own last seq.

    In flight is dispatched minus settled, matched by call key. A settlement can arrive before its dispatch (a spend
    row's time is the call's start, so a time-ordered feed such as the remote playout can deliver it first), so the
    tap marks each event instead of shipping key sets: a dispatch whose settlement came first has `late: true`, a
    settlement that ended an open dispatch has `closes: true`. The page then keeps in flight as a plain count. A
    record without dispatch rows (or a gateway self-check) settles calls that never opened: in flight stays 0."""

    SCALARS = ("acts", "calls", "tokIn", "tokOut", "cached", "messages", "dispatched", "edge",
               "probesOk", "probesFail", "hostProbesOk", "hostProbesFail", "lines")
    EARLY_MAX = 4096   # settlements remembered while their dispatch may still come; the oldest are forgotten first

    def __init__(self):
        self.c = dict.fromkeys(self.SCALARS, 0)
        self.usd, self.priced, self.agents = 0.0, False, {}
        self.open, self.early = set(), OrderedDict()   # dispatched and not settled; settled and not (yet) dispatched

    def agent(self, name):
        a = self.agents.get(name)
        if a is None:
            a = self.agents[name] = {"acts": 0, "calls": 0, "usd": 0.0, "priced": False, "tokIn": 0, "tokOut": 0, "messages": 0}
        return a

    def count(self, ev):
        """Count one event. Marks gateway.dispatch with `late` and gateway.call with `closes` (see the class)."""
        k, c, name = ev["kind"], self.c, short_agent(ev.get("agent"))
        a = self.agent(name) if isinstance(name, str) and name else None
        if k == "agent.act":
            c["acts"] += 1
            if a:
                a["acts"] += 1
        elif k == "gateway.call":
            c["calls"] += 1
            tin, tout, usd = num(ev.get("tokensIn")), num(ev.get("tokensOut")), ev.get("usd")
            c["tokIn"] += tin
            c["tokOut"] += tout
            c["cached"] += num(ev.get("cached"))
            priced = is_price(usd)
            if priced:   # a row without a price ("usd": null or absent) is unpriced, never $0
                self.usd += usd
                self.priced = True
            key = call_key(ev)
            ev["closes"] = key is not None and key in self.open
            if ev["closes"]:
                self.open.discard(key)
            elif key is not None:
                self.early[key] = True
                if len(self.early) > self.EARLY_MAX:
                    self.early.popitem(last=False)
            if a:
                a["calls"] += 1
                a["tokIn"] += tin
                a["tokOut"] += tout
                if priced:
                    a["usd"] += usd
                    a["priced"] = True
        elif k == "gateway.dispatch":
            c["dispatched"] += 1
            key = call_key(ev)
            ev["late"] = key is not None and key in self.early
            if ev["late"]:
                del self.early[key]
            elif key is not None:
                self.open.add(key)
        elif k == "agent.message":
            c["messages"] += 1
            if a:
                a["messages"] += 1
        elif k == "edge.request":
            c["edge"] += 1
        elif k == "vm.probe":
            c["probesOk" if ev.get("ok") else "probesFail"] += 1
        elif k == "host.probe":
            c["hostProbesOk" if ev.get("ok") else "hostProbesFail"] += 1
        if k.startswith(LINE_PREFIXES) and k != "arena.closed":
            c["lines"] += 1

    def export(self):
        return {**self.c, "usd": self.usd, "priced": self.priced, "inflight": len(self.open),
                "agents": {n: dict(a) for n, a in self.agents.items()}}


def num(v):
    return v if isinstance(v, (int, float)) and not isinstance(v, bool) else 0


def is_price(v):
    return isinstance(v, (int, float)) and not isinstance(v, bool) and math.isfinite(v)


class Sub(queue.Queue):
    """One page's stream. `gap` is set when an event could not be queued (the page fell too far behind): its counters
    would be short from then on, so the stream ends and the page reconnects for a fresh snapshot."""
    gap = False


class Log:
    TOTALS_RUNS = 64   # runs whose totals are kept (the newest live run is the one a snapshot sends)

    def __init__(self, cap=50000, queue_max=100000):
        self.events = deque(maxlen=cap)
        self.anchors = deque(maxlen=2000)
        self.totals = OrderedDict()   # run -> Totals, least recently counted first
        self.seq = 0
        self.subs = []
        self.queue_max = queue_max
        self.lock = threading.Lock()

    def emit(self, kind, t=None, run=None, **fields):
        ev = {"v": V, "seq": 0, "t": t if t is not None else now_ms(), "rx": now_ms(), "kind": kind}
        if run:
            ev["run"] = run
        ev.update(fields)
        with self.lock:
            self.seq += 1
            ev["seq"] = self.seq
            if len(self.events) == self.events.maxlen and self.events[0]["kind"] in ANCHORS:
                self.anchors.append(self.events[0])   # about to fall off the front
            self.events.append(ev)
            if run:   # inside the lock: a snapshot's totals are exactly the events up to its seq
                tot = self.totals.get(run)
                if tot is None or kind == "run.seen":
                    # run.seen opens a tail of the run from its first line; a tail that reads the run again (the tap
                    # went to another run and came back) starts its counts again, or every line would count twice
                    tot = self.totals[run] = Totals()
                self.totals.move_to_end(run)   # least recently counted is evicted: never the run being watched
                while len(self.totals) > self.TOTALS_RUNS:
                    self.totals.popitem(last=False)
                tot.count(ev)
            subs = list(self.subs)
        for q in subs:
            try:
                q.put_nowait(ev)
            except queue.Full:
                q.gap = True
        return ev

    def subscribe(self):
        """(queue, tail, snap): the queue gets every event after snap["seq"]; tail is the snapshot's events; snap has
        the snapshot's seq, the oldest seq the log still holds, the newest live run and that run's totals at seq."""
        q = Sub(maxsize=self.queue_max)
        with self.lock:
            self.subs.append(q)
            tail = list(self.anchors) + list(self.events)
            seq, first = self.seq, (self.events[0]["seq"] if self.events else self.seq + 1)
            # the snapshot is the newest run only: earlier runs' seals and spin-downs are history the page must not replay
            newest = next((ev.get("run") for ev in reversed(tail) if ev.get("run") and ev.get("mode", "live") == "live"), None)
            totals = self.totals[newest].export() if newest in self.totals else None
        if newest:
            tail = [ev for ev in tail if ev.get("run") in (None, newest) or ev.get("mode") not in (None, "live")]
        return q, tail, {"seq": seq, "first": first, "run": newest, "totals": totals}

    def unsubscribe(self, q):
        with self.lock:
            if q in self.subs:
                self.subs.remove(q)


class ModeLog:
    """The same Log, with a fixed `mode` on every event: live (the watched roots) or replay (the ghost folder)."""

    def __init__(self, log, mode):
        self.log, self.mode = log, mode

    def emit(self, kind, t=None, run=None, **fields):
        fields.setdefault("mode", self.mode)
        return self.log.emit(kind, t=t, run=run, **fields)


class ReplayLimitError(ValueError):
    """A replay cannot fit its bounded, complete event buffer."""


class ReplayLog(Log):
    """Unlike the live tail, a finite replay needs its opening events. Refuse an oversized record instead of
    silently dropping its beginning. Each replay is built on one request thread before it is served."""

    def __init__(self, cap=1000000):
        super().__init__(cap=cap)

    def emit(self, kind, t=None, run=None, **fields):
        if self.seq >= self.events.maxlen:
            raise ReplayLimitError(f"replay exceeds {self.events.maxlen} viewer events")
        return super().emit(kind, t=t, run=run, **fields)


class PacedLog(threading.Thread):
    """A playout buffer for a mirrored (remote) run. The mirror delivers each file's new lines in one batch every
    couple of seconds, and the stage draws an event when it arrives, so a batch of calls spread over 2-3 s would
    all flash in one frame. Each event is held and released at its own record time + `delay` (events without a
    record time: arrival + `delay`), in record order, so the stage replays the true spacing `delay` s behind."""

    def __init__(self, log, delay_s):
        super().__init__(daemon=True)
        import heapq
        self.heapq, self.log, self.delay = heapq, log, int(delay_s * 1000)
        self.heap, self.n, self.cv = [], 0, threading.Condition()
        self.out = threading.Lock()   # held across one release (pop and emit), so a flush cannot interleave with it
        self.start()

    def emit(self, kind, t=None, run=None, **fields):
        if kind == "run.seen":
            # a tail's first event, before its lines: the run's totals start again at it (Log.emit). Held like the
            # rest it would be due after the lines that carry older record times, so it goes out now, after whatever
            # an earlier tail of the same run still holds here
            with self.out:
                with self.cv:
                    mine = sorted(x for x in self.heap if x[4] == run)
                    self.heap = [x for x in self.heap if x[4] != run]
                    self.heapq.heapify(self.heap)
                for _, _, k, tt, r, f in mine:
                    self.log.emit(k, t=tt, run=r, **f)
                self.log.emit(kind, t=t, run=run, **fields)
            return
        now = now_ms()
        due = (t if t is not None else now) + self.delay
        due = min(due, now + self.delay)  # a host clock ahead of ours never holds an event longer than the delay
        with self.cv:
            self.n += 1
            self.heapq.heappush(self.heap, (due, self.n, kind, t, run, fields))
            self.cv.notify()

    def run(self):
        while True:
            with self.cv:
                while not self.heap or self.heap[0][0] > now_ms():
                    self.cv.wait(timeout=0.05 if self.heap else None)
            with self.out:
                with self.cv:
                    if not self.heap or self.heap[0][0] > now_ms():
                        continue   # a flush took it
                    _, _, kind, t, run, fields = self.heapq.heappop(self.heap)
                self.log.emit(kind, t=t, run=run, **fields)


# ---------------------------------------------------------------- one run directory

class RunTail:
    """Tails one `openswarm run` record directory and maps its files to viz events."""

    def __init__(self, log, d: Path, host_info=None):
        self.log = log
        self.dir = d
        self.name = d.name
        self.off = {}
        self.done = set()
        self.hosts = set()
        self.open_epoch = None
        self.agents = []
        self.fact_t = {}
        self.game_s = None
        self.emit("run.seen", path=str(d))
        if host_info is not None and not (d / "plan.json").exists():
            self.emit("host.info", **host_info)

    def emit(self, kind, t=None, **f):
        return self.log.emit(kind, t=t, run=self.name, **f)

    # -- files that appear once
    def once(self, name):
        p = self.dir / name
        if name in self.done or not p.exists():
            return
        try:
            raw = p.read_text()
        except OSError:
            return
        if name.endswith(".json"):
            try:
                data = json.loads(raw)
            except ValueError:
                return  # still being written
        else:
            data = raw
        self.done.add(name)
        getattr(self, "on_" + name.replace(".", "_"))(data)

    def on_host_json(self, h):
        if h.get("host"):
            self.emit("host.info", **h["host"])
        if h.get("image"):
            self.emit("image.resolved", **h["image"])

    def on_plan_json(self, pl):
        # the plan lands before the first VM: agents with slot/client/model, image, gateway, host
        ag = pl.get("agents") or []
        self.agents = [a.get("agent") for a in ag]
        host = pl.get("host") or {}
        if host.get("name"):
            self.emit("host.info", name=host["name"], ip=host.get("ip"), os=host.get("os"), plan=True)
        self.emit("run.plan", live=pl.get("live"), spec=pl.get("spec"), world=pl.get("world"), agents=ag, services=pl.get("services"),
                  sandbox=pl.get("sandbox"), image=pl.get("image"), gateway=pl.get("gateway"), concurrent=pl.get("concurrent"), hostLoad=pl.get("hostLoad"))
        im = pl.get("image") or {}
        if im.get("reference") or im.get("digest"):
            self.emit("image.resolved", reference=im.get("reference"), digest=im.get("digest"), runtime=(pl.get("sandbox") or {}).get("runtime"))
        for a in ag:
            self.emit("vm.registered", agent=a.get("agent"), slot=a.get("slot"), client=a.get("client"), model=a.get("model"))

    def on_spec_toml(self, raw):
        self.emit("run.spec", text=raw[:4000])

    def on_config_json(self, c):
        self.agents = list(c.get("agents", []))
        self.emit("run.created", t=(c.get("clock") or {}).get("epochMs"), world=c.get("task"), seed=c.get("seed"),
                  durationS=c.get("durationS"), agents=self.agents, policies=c.get("policies"),
                  recordFormat=c.get("recordFormat"))

    def on_world_json(self, w):
        self.emit("world.resolved", name=w.get("name"), via=w.get("via"), source=w.get("source_sha256"), files=w.get("source_files"))

    def on_gateway_json(self, g):
        self.emit("gateway.config", mode=g.get("mode"), models=g.get("models"), perAgent=g.get("agent"), totalUsd=g.get("total_usd"))

    def on_edge_json(self, e):
        self.emit("edge.config", agents=[a.get("agent") for a in e.get("agents", [])])

    def on_final_json(self, f):
        gs = f.get("gameSeconds")
        t = int(self.open_epoch + gs * 1000) if (self.open_epoch and gs is not None) else None
        self.emit("arena.closed", t=t, state=f.get("state"), closeReason=f.get("closeReason"), gameSeconds=f.get("gameSeconds"),
                  unit=f.get("unit"), scale=f.get("scale"), scores=f.get("scores"), ranks=f.get("ranks"),
                  actionsUsed=f.get("actionsUsed"), actionsRefused=f.get("actionsRefused"))

    def on_replay_json(self, r):
        self.emit("replay.verdict", match=r.get("match"), events=r.get("events"), inputs=r.get("inputs"),
                  error=r.get("error"), refused=r.get("refused"))

    def on_manifest_json(self, m):
        o = m.get("outcome") or {}
        sb = m.get("sandbox") or {}
        if sb.get("image") and "host.json" not in self.done and "plan.json" not in self.done:
            im = sb["image"]
            self.emit("image.resolved", reference=im.get("reference"), digest=im.get("digest"), runtime=im.get("runtime"), late=True)
        self.emit("run.sealed", t=m.get("endedAtMs"), startedAtMs=m.get("startedAtMs"), endedAtMs=m.get("endedAtMs"),
                  wallMs=m.get("wallMs"), ok=o.get("ok"), phase=o.get("phase"), why=o.get("why"),
                  closeReason=o.get("closeReason"), version=(m.get("openswarm") or {}).get("version"),
                  commit=(m.get("git") or {}).get("commit"), sandbox=(m.get("sandbox") or {}).get("kind"))

    def on_report_md(self, raw):
        self.emit("run.report", text=raw[:20000])

    # -- host processes: their log files appear when spawned
    def hosts_poll(self):
        for row in self.lines("services.jsonl"):
            svc, st = row.get("svc"), row.get("state")
            if st == "up":
                self.hosts.add(svc)
                self.emit("host.spawned", t=row.get("atMs"), proc=svc, pid=row.get("pid"))
            elif st in ("exited", "failed"):
                self.emit("host.exited", t=row.get("atMs"), proc=svc, code=row.get("code"), failed=st == "failed")
        logs = self.dir / "logs"
        if not logs.is_dir():
            return
        for h in HOSTS:
            if h not in self.hosts and (logs / f"{h}.log").exists():
                self.hosts.add(h)
                self.emit("host.spawned", proc=h)

    # -- append-only files
    def lines(self, name):
        p = self.dir / name
        if not p.exists():
            return []
        off = self.off.get(name, 0)
        try:
            with open(p, "rb") as f:
                f.seek(off)
                chunk = f.read()
        except OSError:
            return []
        if not chunk:
            return []
        end = chunk.rfind(b"\n")
        if end < 0:
            return []
        self.off[name] = off + end + 1
        out = []
        for ln in chunk[: end + 1].splitlines():
            ln = ln.strip()
            if not ln:
                continue
            try:
                out.append(json.loads(ln))
            except ValueError:
                pass
        return out

    def poll(self):
        for n in ONCE:
            if n not in ("final.json", "replay.json", "manifest.json", "report.md"):
                self.once(n)
        self.hosts_poll()
        fact_rows = self.lines("facts.jsonl")
        for row in fact_rows:  # remember the guest's own times for the timings lines, which carry none
            if row.get("k") == "timing":
                self.fact_t[(row.get("agent"), row.get("phase"))] = row.get("atMs")
            elif row.get("k") == "ready":
                self.fact_t[(row.get("agent"), "host-ready")] = row.get("atMs")
        for row in self.lines("timings.jsonl"):
            src, ph, ag, ms, at = row.get("source"), row.get("phase"), row.get("agent"), row.get("ms"), row.get("atMs")
            if src == "host" and ph == "starting":
                self.emit("vm.starting", t=at, agent=ag)
            elif src == "host" and ph == "stopped":
                self.emit("vm.stopped", t=at, agent=ag)
            elif src == "host" and ph == "start":
                boot = self.fact_t.get((ag, "boot"))
                self.emit("vm.started", t=at or ((boot - 250) if boot else None), agent=ag, ms=ms)
            elif src == "host" and ph == "ready":
                self.emit("vm.ready", t=at or self.fact_t.get((ag, "host-ready")), agent=ag, ms=ms, source="host")
            elif src == "guest":
                kind = {"boot": "vm.booted", "ready": "vm.guest_ready", "runner-start": "agent.started", "runner-exit": "agent.exited"}.get(ph, "vm.timing")
                self.emit(kind, t=at or self.fact_t.get((ag, ph)), agent=ag, ms=ms, phase=ph)
        for row in fact_rows:
            k, ag, t = row.get("k"), row.get("agent"), row.get("atMs")
            if k == "probe":
                self.emit("vm.probe", t=t, agent=ag, name=row.get("name"), ok=row.get("ok"), detail=row.get("detail"))
            elif k == "ready":
                self.emit("vm.fact_ready", t=t, agent=ag)
            elif k == "done":
                why = row.get("why") or ""
                if "client missing" in why or "exit" in why and "exited 0" not in why:
                    self.emit("vm.failed", t=t, agent=ag, why=why)
                self.emit("vm.done", t=t, agent=ag, why=why)
            elif k == "host":
                self.emit("vm.probe", t=t, agent=ag, name="host/facts", ok=False, detail=(row.get("line") or "")[:200])
            elif k == "survivors":
                self.emit("vm.survivors", t=t, agent=ag, n=row.get("n"))
            elif k == "log":
                self.emit("vm.log", t=t, agent=ag, line=row.get("line"))
            elif k == "timing":
                pass  # mirrored in timings.jsonl, which now carries this time
            else:
                self.emit("vm.fact", t=t, agent=ag, fact=row)
        for row in self.lines("probes.jsonl"):
            if row.get("agent") == "host":
                self.emit("host.probe", t=row.get("atMs"), name=row.get("name"), ok=row.get("ok"), detail=row.get("detail"))
        for row in self.lines("inputs.jsonl"):
            k = row.get("k")
            if k == "open":
                self.open_epoch = row.get("t")
                self.emit("arena.open_input", t=row.get("t"), seq=row.get("seq"))
            elif k == "act":
                self.emit("agent.act", t=row.get("t"), seq=row.get("seq"), agent=row.get("agent"), body=row.get("body"))
            else:
                self.emit("arena.input", t=row.get("t"), seq=row.get("seq"), k=k, agent=row.get("agent"))
        for row in self.lines("events.jsonl"):
            t = (self.open_epoch or 0) + (row.get("t") or 0) if self.open_epoch else None
            kind, actor, data = row.get("kind"), row.get("actor"), row.get("data") or {}
            if kind == "task.post":
                ty = data.get("type")
                if ty == "open":
                    self.emit("arena.open", t=t, n=row.get("n"), seq=row.get("seq"), task=data.get("task"), agents=data.get("agents"),
                              durationS=data.get("durationS"), budget=data.get("budget"), channels=data.get("channels"),
                              params=data.get("params"), move=data.get("move"))
                elif ty == "close":
                    self.emit("arena.close_post", t=t, n=row.get("n"), seq=row.get("seq"), move=data.get("move"), data=data)
                elif ty == "msg":
                    text = data.get("text") or ""
                    self.emit("agent.message", t=t, n=row.get("n"), seq=row.get("seq"), gameMs=row.get("t"), agent=actor, to=data.get("to") or [],
                              channel=data.get("channel"), chars=data.get("chars", len(text)), preview=text[:96], msg=data.get("msg"), messagesLeft=data.get("messagesLeft"))
                else:
                    self.emit("arena.post", t=t, n=row.get("n"), seq=row.get("seq"), gameMs=row.get("t"), type=ty, move=data.get("move"), data=data)
            elif kind == "score":
                self.emit("agent.score", t=t, n=row.get("n"), seq=row.get("seq"), gameMs=row.get("t"), agent=actor,
                          value=data.get("value"), rank=data.get("rank"), data=data)
            else:
                self.emit("arena.event", t=t, n=row.get("n"), seq=row.get("seq"), gameMs=row.get("t"), actor=actor, type=kind, data=data)
        for row in self.lines("stats.jsonl"):
            self.emit("arena.stats", t=row.get("t"), state=row.get("state"), gameMs=row.get("gameMs"),
                      requestsPerS=row.get("requestsPerS"), actionsPerS=row.get("actionsPerS"), inputsPerS=row.get("inputsPerS"),
                      actP50Ms=row.get("actP50Ms"), actP95Ms=row.get("actP95Ms"), loopLagP95Ms=row.get("loopLagP95Ms"),
                      waiters=row.get("waiters"), inputs=row.get("inputs"), events=row.get("events"))
        for row in self.lines("access.jsonl"):
            self.emit("edge.request", t=row.get("at_ms"), agent=short_agent(row.get("agent")), method=row.get("method"), path=row.get("path"),
                      status=row.get("status"), ms=row.get("ms"), bytesIn=row.get("bytes_in"), bytesOut=row.get("bytes_out"))
        for row in self.lines("calls.jsonl"):
            if row.get("phase") == "dispatched":
                self.emit("gateway.dispatch", t=row.get("t") or row.get("at_ms"), agent=short_agent(row.get("agent")), request=row.get("request"), call=row.get("call"),
                          model=row.get("model"), usdReserved=row.get("usd_reserved"), estIn=row.get("est_in"), estOut=row.get("est_out"))
        for row in self.lines("spend.jsonl"):
            self.emit("gateway.call", t=row.get("at_ms"), agent=short_agent(row.get("agent")), route=row.get("route"), model=row.get("model"),
                      status=row.get("status"), tokensIn=row.get("input_tokens"), tokensOut=row.get("output_tokens"),
                      cached=row.get("cached_tokens"), usd=row.get("usd"), basis=row.get("basis"), ms=row.get("ms"), request=row.get("request"), call=row.get("call"))
        for n in ("final.json", "replay.json", "manifest.json", "report.md"):
            self.once(n)


# ---------------------------------------------------------------- a native run (/var/lib/openswarm/<run>)

def mtime_ms(p: Path):
    try:
        return int(p.stat().st_mtime * 1000)
    except OSError:
        return None


class NativeTail(RunTail):
    """Tails a native run: root receipts under evidence/receipts, the Witness record under witness/, the gateway
    under gateway/, the controller report and the deployment descriptor. Receipts carry no timestamps; their file
    mtime (preserved by rsync -a) is the event time."""

    def __init__(self, log, d: Path, host_info=None):
        self.handles = {}          # handle -> {role, name, state}
        self.agent_n = 0
        self.receipts_seen = 0
        self.svc_seen = set()
        self.names_confirmed = False
        super().__init__(log, d, host_info)
        self.emit("run.native", layout="native")

    # the Witness directory is the record; config/inputs/events/final/replay live there
    def rf(self, name):
        return self.dir / "witness" / name

    def once(self, name):
        if name in ("timings.jsonl", "facts.jsonl", "probes.jsonl", "stats.jsonl", "access.jsonl"):
            return
        p = self.rf(name) if name in ("config.json", "final.json", "replay.json") else self.dir / name
        if name == "spec.toml" or name == "world.json" or name == "edge.json" or name == "gateway.json" or name == "manifest.json" or name == "report.md":
            return
        if name in self.done or not p.exists():
            return
        try:
            data = json.loads(p.read_text())
        except (OSError, ValueError):
            return
        self.done.add(name)
        getattr(self, "on_" + name.replace(".", "_"))(data)

    def on_config_json(self, c):
        # Native configs can omit clock. A saved run must start on its recorded timeline, not at the time the
        # viewer opens it; otherwise runlog's time window clamps every historical event to "now".
        clock = dict(c.get("clock") or {})
        if clock.get("epochMs") is None:
            clock["epochMs"] = mtime_ms(self.rf("config.json"))
        c = {**c, "clock": clock}
        super().on_config_json(c)
        self.service("orchestrator")

    def service(self, name):
        if name not in self.svc_seen:
            self.svc_seen.add(name)
            self.emit("host.spawned", proc=name)

    def name_for(self, status):
        h = status.get("handle")
        e = self.handles.get(h)
        if e is None:
            role = status.get("role")
            if role == "agent":
                self.agent_n += 1
                name = self.agents[self.agent_n - 1] if self.agent_n - 1 < len(self.agents) else f"agent-{self.agent_n}"
            else:
                name = role
            e = self.handles[h] = {"role": role, "name": name, "state": None}
        return e

    def receipts(self):
        d = self.dir / "evidence" / "receipts"
        if not d.is_dir():
            return
        while True:
            p = d / f"event-{self.receipts_seen:012d}.json"
            if not p.exists():
                return
            try:
                r = json.loads(p.read_text())
            except (OSError, ValueError):
                return  # still being written
            t = mtime_ms(p)
            self.receipts_seen += 1
            st = r.get("status") or {}
            e = self.name_for(st)
            role, name, state = e["role"], e["name"], st.get("state")
            if role == "live_world":
                if state == "starting":
                    self.service("world")
                if st.get("failure"):
                    self.emit("host.failed", t=t, proc="world", why=st.get("failure"))
                fact = r.get("fact") or {}
                if fact.get("k") == "ready":
                    self.emit("world.ready", t=t)
                continue
            if role == "replay_world":
                if state == "starting":
                    self.service("witness")
                continue
            if role != "agent":
                continue
            if state != e["state"]:
                e["state"] = state
                kind = {"registered": "vm.registered", "starting": "vm.starting", "running": "vm.started", "stopping": "vm.stopping", "stopped": "vm.stopped", "failed": "vm.failed"}.get(state)
                if kind:
                    self.emit(kind, t=t, agent=name, handle=st.get("handle"), why=st.get("failure"))
            if st.get("failure") and state != "failed":
                self.emit("vm.failed", t=t, agent=name, why=st.get("failure"))
            fact = r.get("fact") or {}
            k = fact.get("k")
            if k == "probe":
                self.emit("vm.probe", t=t, agent=name, name=fact.get("name"), ok=fact.get("ok"), detail=fact.get("detail"))
            elif k == "timing":
                ph = fact.get("phase")
                kind = {"boot": "vm.booted", "ready": "vm.guest_ready", "runner-start": "agent.started", "runner-exit": "agent.exited"}.get(ph, "vm.timing")
                self.emit(kind, t=t, agent=name, ms=fact.get("ms"), phase=ph)
            elif k == "ready":
                self.emit("vm.ready", t=t, agent=name, source="root")
            elif k == "done":
                self.emit("vm.done", t=t, agent=name, why=fact.get("why"))
            elif k == "survivors":
                self.emit("vm.survivors", t=t, agent=name, n=fact.get("n"))
            elif k == "log":
                self.emit("vm.log", t=t, agent=name, line=fact.get("line"))
            elif k == "episode":
                self.emit("agent.episode", t=t, agent=name, n=fact.get("n"), state=fact.get("state"), exitCode=fact.get("exit_code"), ms=fact.get("ms"),
                          peakMemBytes=fact.get("peak_mem_bytes"), cpuUsec=fact.get("cpu_usec"), oomKills=fact.get("oom_kills"))
            elif k == "runner":
                self.emit("agent.runner", t=t, agent=name, n=fact.get("n"), why=fact.get("why"), moves=fact.get("moves"))

    def controller(self):
        if "controller.json" in self.done:
            return
        base = self.dir / "controller" / "evidence"
        for p in base.glob("*/*/controller.json"):
            try:
                c = json.loads(p.read_text())
            except (OSError, ValueError):
                return
            self.done.add("controller.json")
            sel = [x.get("participant", "").split("/")[-1] for x in c.get("selected", []) if x.get("role") == "agent"]
            if sel and sel != self.agents[:len(sel)]:
                self.emit("run.agents_confirmed", agents=sel)
            for a in c.get("attached", []):
                ep = a.get("endpoint", "")
                for key, svc in (("lifecycle", "orchestrator"), ("world", "world"), ("gateway", "gateway"), ("witness", "witness")):
                    if ep.startswith(key):
                        self.service(svc)
            self.emit("run.sealed", t=mtime_ms(p), ok=c.get("outcome") == "completed", phase="controller", why=None if c.get("outcome") == "completed" else c.get("outcome"),
                      agents=c.get("agents"), sandbox="firecracker")
            return

    def deployment(self):
        if "deployment.json" in self.done:
            return
        cands = [self.dir / "deployment.json"]
        if len(self.dir.parents) > 3:  # a mirrored /var/lib/openswarm/<run> next to a mirrored /etc
            cands.append(self.dir.parents[3] / "etc" / "openswarm" / "deployments" / self.name / "deployment.json")
        for p in cands:
            if p.exists():
                try:
                    d = json.loads(p.read_text())
                except (OSError, ValueError):
                    return
                self.done.add("deployment.json")
                im = (d.get("artifacts") or {}).get("guest-image") or {}
                if im:
                    self.emit("image.resolved", reference=Path(im.get("path", "")).name, digest=im.get("sha256"), runtime="firecracker")
                self.emit("run.deployment", runId=d.get("run_id"), specDigest=d.get("spec_digest"))
                return

    def poll(self):
        self.deployment()
        for n in ("host.json", "config.json"):
            self.once(n)
        if (self.dir / "gateway").is_dir() and "gateway" not in self.svc_seen:
            self.service("gateway")
        if (self.dir / "edge").is_dir() and "edge" not in self.svc_seen:
            self.service("edge")
        self.receipts()
        # the Witness record: same line formats as the donor run
        for row in self.lines("witness/inputs.jsonl"):
            k = row.get("k")
            if k == "open":
                self.open_epoch = row.get("t")
                self.emit("arena.open_input", t=row.get("t"), seq=row.get("seq"))
            elif k == "act":
                self.emit("agent.act", t=row.get("t"), seq=row.get("seq"), agent=row.get("agent"), body=row.get("body"))
        for row in self.lines("witness/events.jsonl"):
            t = (self.open_epoch or 0) + (row.get("t") or 0) if self.open_epoch else None
            kind, actor, data = row.get("kind"), row.get("actor"), row.get("data") or {}
            if kind == "task.post":
                ty = data.get("type")
                if ty == "open":
                    self.emit("arena.open", t=t, n=row.get("n"), seq=row.get("seq"), task=data.get("task"), agents=data.get("agents"), durationS=data.get("durationS"),
                              budget=data.get("budget"), channels=data.get("channels"), params=data.get("params"), move=data.get("move"))
                elif ty == "close":
                    self.emit("arena.close_post", t=t, n=row.get("n"), seq=row.get("seq"), move=data.get("move"), data=data)
                elif ty == "msg":
                    text = data.get("text") or ""
                    self.emit("agent.message", t=t, n=row.get("n"), seq=row.get("seq"), gameMs=row.get("t"), agent=actor, to=data.get("to") or [],
                              channel=data.get("channel"), chars=data.get("chars", len(text)), preview=text[:96], msg=data.get("msg"), messagesLeft=data.get("messagesLeft"))
                else:
                    self.emit("arena.post", t=t, n=row.get("n"), seq=row.get("seq"), gameMs=row.get("t"), type=ty, move=data.get("move"), data=data)
            elif kind == "score":
                self.emit("agent.score", t=t, n=row.get("n"), seq=row.get("seq"), gameMs=row.get("t"), agent=actor, value=data.get("value"), rank=data.get("rank"), data=data)
            else:
                self.emit("arena.event", t=t, n=row.get("n"), seq=row.get("seq"), gameMs=row.get("t"), actor=actor, type=kind, data=data)
        # the live world's stats, the edge's access lines and the gateway's dispatches: same formats as the donor run
        for row in self.lines("world/stats.jsonl"):
            self.emit("arena.stats", t=row.get("t"), state=row.get("state"), gameMs=row.get("gameMs"),
                      requestsPerS=row.get("requestsPerS"), actionsPerS=row.get("actionsPerS"), inputsPerS=row.get("inputsPerS"),
                      actP50Ms=row.get("actP50Ms"), actP95Ms=row.get("actP95Ms"), loopLagP95Ms=row.get("loopLagP95Ms"),
                      waiters=row.get("waiters"), inputs=row.get("inputs"), events=row.get("events"))
        for row in self.lines("edge/access.jsonl"):
            self.emit("edge.request", t=row.get("at_ms"), agent=short_agent(row.get("agent")), method=row.get("method"), path=row.get("path"),
                      status=row.get("status"), ms=row.get("ms"), bytesIn=row.get("bytes_in"), bytesOut=row.get("bytes_out"))
        for row in self.lines("gateway/calls.jsonl"):
            if row.get("phase") == "dispatched":
                self.emit("gateway.dispatch", t=row.get("t") or row.get("at_ms"), agent=short_agent(row.get("agent")), request=row.get("request"), call=row.get("call"),
                          model=row.get("model"), usdReserved=row.get("usd_reserved"), estIn=row.get("est_in"), estOut=row.get("est_out"))
        for row in self.lines("gateway/spend.jsonl"):
            self.emit("gateway.call", t=row.get("at_ms"), agent=short_agent(row.get("agent")), route=row.get("route"), model=row.get("model"), status=row.get("status"),
                      tokensIn=row.get("input_tokens"), tokensOut=row.get("output_tokens"), cached=row.get("cached_tokens"), usd=row.get("usd"), basis=row.get("basis"), ms=row.get("ms"), call=row.get("call"))
        # A saved native run already has its final record. Read the opening epoch first so the close belongs at
        # epoch + gameSeconds, rather than falling back to the viewer's wall clock and sorting before play.
        for n in ("final.json", "replay.json"):
            self.once(n)
        self.controller()

    def lines(self, name):  # RunTail.lines keyed by the relative name; nested paths are fine
        return super().lines(name)


def is_native(d: Path):
    return (d / "evidence" / "receipts").is_dir() or (d / "witness" / "config.json").exists()


# ---------------------------------------------------------------- the tap

class Tap(threading.Thread):
    """Watches the run roots, follows the newest run (or a pinned one) and tails it."""

    def __init__(self, log, roots, pinned=None, interval=0.25, host_info=None):
        super().__init__(daemon=True)
        self.log, self.roots, self.pinned, self.interval = log, roots, pinned, interval
        self.current = None
        self.host_info = host_info

    def newest(self):
        if self.pinned:
            return self.pinned
        best = None
        for r in self.roots:
            if not r.is_dir():
                continue
            for d in r.iterdir():
                if not d.is_dir() or not ((d / "config.json").exists() or (d / "spec.toml").exists() or is_native(d)):
                    continue
                m = d.stat().st_mtime
                if best is None or m > best[0]:
                    best = (m, d)
        return best[1] if best else None

    def retarget(self, d):
        self.pinned = d
        self.current = None

    def run(self):
        tick = 0
        while True:
            tick += 1
            if tick % 4 == 1 or self.current is None:
                d = self.newest()
                if self.pinned and d is not None and not d.is_dir():
                    d = None
                if d is not None and (self.current is None or d != self.current.dir):
                    cls = NativeTail if is_native(d) else RunTail
                    self.current = cls(self.log, d, None if (d / "host.json").exists() else self.host_info)
            if self.current:
                try:
                    self.current.poll()
                except Exception as e:  # keep tailing
                    log("poll error:", e)
            time.sleep(self.interval)


class Remote(threading.Thread):
    """Mirror a remote run root with rsync every `interval` seconds; the Tap tails the mirror.

    `native`: the remote root is ONE native run root (/var/lib/openswarm/<run>). It is mirrored into
    cache/<run>/ with an allowlist (the record the viewer reads and nothing else: never secrets/,
    the guest drives or the kit), so the Tap sees it as a run under its root."""

    # The controller atomically renames this temporary status file. Hide only
    # its sender-side name to avoid a vanished-file race; the later include
    # still lets --delete remove a stale receiver copy of that exact name.
    NATIVE_FILTER = ["H /controller/evidence/controller-run.rc.tmp",
                     "+ /deployment.json", "+ /evidence/", "+ /evidence/receipts/", "+ /evidence/receipts/**",
                     "+ /witness/", "+ /witness/**", "+ /gateway/", "+ /gateway/spend.jsonl", "+ /gateway/calls.jsonl", "+ /gateway/bodies.jsonl",
                     "+ /world/", "+ /world/stats.jsonl", "+ /edge/", "+ /edge/access.jsonl",
                     "+ /controller/", "+ /controller/evidence/", "+ /controller/evidence/**", "- *"]

    def __init__(self, host, remote_root, cache: Path, interval=2.0, native=False):
        super().__init__(daemon=True)
        self.host, self.remote_root, self.cache, self.interval, self.native = host, remote_root, cache, interval, native
        self.ok = None

    def run(self):
        root = self.remote_root.rstrip("/")
        dst = self.cache / Path(root).name if self.native else self.cache
        dst.mkdir(parents=True, exist_ok=True)
        rules = []
        for r in (self.NATIVE_FILTER if self.native else ["- checkpoints/", "- helper/"]):
            rules += ["--filter", r]
        while True:
            t0 = time.time()
            r = subprocess.run(["rsync", "-az", "--delete", *rules, f"{self.host}:{root}/", str(dst)], capture_output=True, text=True)
            ok = r.returncode == 0
            if not ok and (self.ok is not False or "No such file" not in r.stderr):
                log("rsync:", r.stderr.strip()[:200] + (" (waiting for the run to register)" if "No such file" in r.stderr else ""))
            elif self.ok is not True:
                log(f"mirror up: {self.host}:{root} -> {dst} ({time.time() - t0:.1f} s)")
            self.ok = ok
            time.sleep(self.interval)


# ---------------------------------------------------------------- http

GHOST_ROOT = Path(os.environ.get("OSVIZ_GHOST_ROOT", str(HERE.parent / ".ghost-runs")))


def recorded_host_info(src):
    """The execution host belongs to the record, never to the machine serving its replay."""
    for name in ("host.json", "plan.json", "public/plan.json"):
        try:
            host = json.loads((src / name).read_text()).get("host")
        except (OSError, ValueError, AttributeError):
            continue
        if isinstance(host, dict) and (host.get("name") or host.get("host")):
            return {k: host[k] for k in ("name", "host", "ip", "os") if k in host}
    return {"name": "host not recorded"}


class Ghosts:
    """Recorded runs the viewer can replay, and the one ghost subprocess at a time."""

    def __init__(self, log, sources, replay_tap=None):
        self.log, self.sources, self.proc, self.lock = log, sources, None, threading.Lock()
        self.replay_tap = replay_tap

    def callbody(self, path, call):
        """One settled call's request and response bodies from the run's bodies.jsonl (OBSERVABILITY-ASKS item 15)."""
        src = Path(path)
        if not any(src.parent == r for r in self.sources) or not src.is_dir():
            return {"error": "unknown run"}, 404
        f = src / "bodies.jsonl"
        if not f.exists():
            return {"error": "not recorded"}, 404
        with f.open() as fh:
            for line in fh:
                try:
                    row = json.loads(line)
                except ValueError:
                    continue
                if row.get("call") == call:
                    return row, 200
        return {"error": "not yet"}, 404

    def runlog(self, path):
        src = Path(path)
        if not any(src.parent == r for r in self.sources) or not src.is_dir():
            return None
        lg = ReplayLog()
        tail = (NativeTail if is_native(src) else RunTail)(ModeLog(lg, "archive"), src)
        # Explicit unknown metadata also replaces a previous live run's host in the page reducer.
        tail.emit("host.info", **recorded_host_info(src))
        for _ in range(3):
            tail.poll()
        # spec 3.2.1 §3.8: the server merges the record by source time. An untimed line inherits the previous
        # line's time; ties keep file order; seq is reassigned so clients replay in seq order and never sort.
        evs = list(lg.events)
        if not evs:
            return evs
        win = [e["t"] for e in evs if e["kind"] in ("agent.act", "gateway.call", "arena.stats", "vm.probe") and e.get("t")]
        created = next((e for e in evs if e["kind"] == "run.created"), None)
        sealed = next((e for e in evs if e["kind"] == "run.sealed"), None)
        lo = (created and created.get("t")) or (min(win) if win else evs[0]["t"])
        hi = (sealed and sealed.get("t")) or (max(win) if win else lo)
        prev = lo
        keyed = []
        for i, e in enumerate(evs):
            t = e.get("t")
            if not (t and lo - 60000 <= t <= hi + 60000):
                t = prev
            prev = t
            keyed.append((t, i, e))
        keyed.sort(key=lambda x: (x[0], x[1]))
        out = []
        for n, (t, _, e) in enumerate(keyed, 1):
            e = dict(e)
            e.pop("late", None)     # the in-flight marks hold for emission order only; this list is re-sorted by time,
            e.pop("closes", None)   # so the page matches call keys itself (web/app.js `flight`)
            e["seq"] = n
            e["t"] = t
            out.append(e)
        return out

    def runs(self):
        out = []
        for r in self.sources:
            if not r.is_dir():
                continue
            for d in sorted(r.iterdir()):
                if not d.is_dir() or "-ghost-" in d.name:
                    continue
                if is_native(d):
                    try:
                        c = json.loads((d / "witness" / "config.json").read_text())
                    except (OSError, ValueError):
                        c = {}
                    row = {"name": d.name, "path": str(d), "world": c.get("task"), "agents": len(c.get("agents", [])), "client": "native", "wallMs": None,
                           "startedAtMs": mtime_ms(d / "witness" / "config.json"), "sandbox": "firecracker", "ok": None, "closeReason": None, "acts": None, "calls": None, "usd": None}
                    try:
                        f = json.loads((d / "witness" / "final.json").read_text()); row["acts"] = sum((f.get("actionsUsed") or {}).values()); row["closeReason"] = f.get("closeReason"); row["ok"] = True
                    except (OSError, ValueError):
                        pass
                    out.append(row)
                    continue
                if not (d / "manifest.json").exists() or not (d / "config.json").exists():
                    continue
                try:
                    m = json.loads((d / "manifest.json").read_text())
                    sp = m.get("spec") or {}
                    o = m.get("outcome") or {}
                    row = {"name": d.name, "path": str(d), "world": sp.get("world"), "agents": sp.get("agents"), "client": sp.get("client"),
                           "wallMs": m.get("wallMs"), "startedAtMs": m.get("startedAtMs"), "sandbox": (m.get("sandbox") or {}).get("kind"),
                           "ok": o.get("ok"), "closeReason": o.get("closeReason"), "acts": None, "calls": None, "usd": None}
                    try:
                        f = json.loads((d / "final.json").read_text())
                        row["acts"] = sum((f.get("actionsUsed") or {}).values())
                    except (OSError, ValueError):
                        pass
                    try:
                        calls = usd = 0
                        for ln in (d / "spend.jsonl").read_text().splitlines():
                            if ln.strip():
                                r = json.loads(ln)
                                if r.get("status") == 200:
                                    calls += 1
                                usd += r.get("usd") or 0
                        row["calls"], row["usd"] = calls, round(usd, 4)
                    except (OSError, ValueError):
                        pass
                    out.append(row)
                except (OSError, ValueError):
                    continue
        out.sort(key=lambda x: x["name"], reverse=True)
        return out

    def start(self, path, speed):
        src = Path(path)
        if not any(src.parent == r for r in self.sources) or not ((src / "manifest.json").exists() or is_native(src)):
            return None
        with self.lock:
            self.stop()
            GHOST_ROOT.mkdir(parents=True, exist_ok=True)
            name = f"{src.name}-ghost-{time.strftime('%H%M%S')}"
            if self.replay_tap:
                self.replay_tap.retarget(GHOST_ROOT / name)
            self.proc = subprocess.Popen([sys.executable, "-I", str(Path(__file__).resolve()), "ghost", str(src), "--root", str(GHOST_ROOT), "--speed", str(speed), "--name", name],
                                         stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
            ev = self.log.emit("ghost.started", source=src.name, speed=speed, run=name, mode="control")
            proc = self.proc
        def watch():
            code = proc.wait()
            self.log.emit("ghost.finished", source=src.name, ok=code == 0, run=name, mode="control")
        threading.Thread(target=watch, daemon=True).start()
        return ev

    def stop(self):
        if self.proc and self.proc.poll() is None:
            self.proc.terminate()
            try:
                self.proc.wait(timeout=2)
            except subprocess.TimeoutExpired:
                self.proc.kill()
        self.proc = None


class Server(ThreadingHTTPServer):
    # a browser opens a dozen connections at once for the modules; the default backlog of five resets the rest
    request_queue_size = 128
    daemon_threads = True
    allow_reuse_address = True

    def handle_error(self, request, client_address):
        # a browser that closes a keep-alive connection (a reload, a hidden tab) is not an error worth a traceback
        if isinstance(sys.exc_info()[1], (ConnectionResetError, BrokenPipeError)):
            return
        super().handle_error(request, client_address)


# ---------------------------------------------------------------- who may talk to the tap

# The tap binds loopback, but a browser on this machine reaches loopback from any page. Two rules keep other pages
# out (the provider's own Host check is LIVE_API.md §7):
#   1. Host: every request must name this tap as an allowed (name, port) pair: 127.0.0.1, localhost or [::1] at the
#      bound port, the bound address itself when it is a specific one, or a pair given with `serve --allow-host`
#      (NAME means NAME at the bound port; NAME:PORT is for a forward that listens on another port, such as
#      `ssh -L 9000:127.0.0.1:8787` or `docker -p 8080:8787`). Anything else is 421, so a DNS-rebinding page
#      (evil.example resolving to 127.0.0.1) can read nothing: not /api/callbody, not /v1, not /archive.
#   2. Writes (any method but GET, HEAD): an Origin header, when sent, must name one of those same pairs over
#      http(s) (403), Sec-Fetch-Site, when sent, must be same-origin or none (403), and the request must carry
#      `Content-Type: application/json` or `X-OpenSwarm-Viewer: 1` (415). Neither is a CORS-safelisted request, so a
#      cross-origin page must preflight first, and the tap grants no preflight and sends no Access-Control-* header.
# A request with Transfer-Encoding is refused (411): bodies are read by Content-Length only, and a connection whose
# body was not read to its end is closed after the answer, so leftover bytes are never parsed as a request.
LOOPBACK_NAMES = ("127.0.0.1", "localhost", "::1")
WILDCARD_BINDS = ("", "0.0.0.0", "::")
READ_METHODS = ("GET", "HEAD")
WRITE_HEADER = "X-OpenSwarm-Viewer"
BODY_MAX = 1 << 20   # a POST body the tap reads at most (an emitted event, a ghost request)
SECURITY_HEADERS = (("X-Content-Type-Options", "nosniff"), ("Cross-Origin-Resource-Policy", "same-origin"))


def split_host(value):
    """`Host` (or an Origin's netloc) as (name, port): name lowercased without IPv6 brackets or one trailing dot,
    port an int or None. Returns None when it does not parse."""
    v = (value or "").strip().lower()
    if not v or any(c in v for c in "/@?#\\ "):
        return None
    if v.startswith("["):
        end = v.find("]")
        if end < 0:
            return None
        name, rest = v[1:end], v[end + 1:]
        if rest and not rest.startswith(":"):
            return None
        port = rest[1:] if rest else None
    elif v.count(":") == 1:
        name, port = v.split(":")
    elif ":" in v:
        return None   # a bare IPv6 address must be bracketed
    else:
        name, port = v, None
    if port is not None:
        if not port.isdigit() or not 0 < int(port) < 65536:
            return None
        port = int(port)
    if name.endswith("."):
        name = name[:-1]   # one trailing dot (the fully qualified spelling), never more
    if not name or name.endswith("."):
        return None
    return name, port


def allowed_pairs(bind, port, extra=()):
    """The (name, port) pairs the tap answers to: loopback and a specific bound address at the bound port, and the
    operator's `--allow-host` entries (NAME at the bound port, NAME:PORT as given)."""
    names = set(LOOPBACK_NAMES)
    if bind not in WILDCARD_BINDS:
        names.add(bind.strip("[]").lower())
    pairs = {(n, port) for n in names}
    for e in extra or ():
        parsed = split_host(e)
        if parsed is None:
            raise ValueError(f"not a host name or NAME:PORT: {e!r}")
        pairs.add((parsed[0], parsed[1] if parsed[1] is not None else port))
    return frozenset(pairs)


def host_ok(value, pairs):
    """The Host header names an allowed pair; a Host without a port means port 80."""
    hp = split_host(value)
    return bool(hp) and (hp[0], hp[1] if hp[1] is not None else 80) in pairs


def origin_ok(value, pairs):
    """An Origin header names an allowed pair over http(s) (an absent port means the scheme's)."""
    u = urlsplit((value or "").strip())
    if u.scheme not in ("http", "https") or u.path or u.query or u.fragment or u.username or u.password:
        return False
    hp = split_host(u.netloc)
    if not hp:
        return False
    return (hp[0], hp[1] if hp[1] is not None else (443 if u.scheme == "https" else 80)) in pairs


def write_ok(headers, pairs):
    """(status, reason) refusing a state-changing request a cross-origin page could have sent, or None to allow it."""
    origin = headers.get("Origin")
    if origin is not None and not origin_ok(origin, pairs):
        return 403, "cross-origin request refused"
    site = (headers.get("Sec-Fetch-Site") or "").strip().lower()
    if site and site not in ("same-origin", "none"):
        return 403, "cross-site request refused"
    ctype = (headers.get("Content-Type") or "").split(";")[0].strip().lower()
    if ctype != "application/json" and (headers.get(WRITE_HEADER) or "").strip() != "1":
        return 415, f"Content-Type must be application/json (or send {WRITE_HEADER}: 1)"
    return None

WHERE = {}   # what this tap is connected to; set by cmd_serve, served at /api/where


def make_handler(log, ghosts=None, api=None, archive=None, allow_hosts=()):
    v1 = None
    if api:   # `--api URL`: /v1/* is forwarded to that `openswarm.events/1` provider (tap/v1proxy.py)
        sys.path.insert(0, str(HERE))
        import v1proxy as v1
    no_archive = {"source": "local", "url": None, "urls": [], "hasPassword": False, "prefix": "/archive"}

    class H(SimpleHTTPRequestHandler):
        protocol_version = "HTTP/1.1"  # keep-alive: a page load reuses a few connections instead of opening one per file

        def __init__(self, *a, **k):
            super().__init__(*a, directory=str(WEB), **k)

        def log_message(self, *a):
            pass

        def send_response(self, *a, **k):
            self._sent = set()
            super().send_response(*a, **k)

        def send_header(self, key, value):
            self._sent = getattr(self, "_sent", set())
            self._sent.add(key.lower())
            super().send_header(key, value)

        def end_headers(self):
            self.send_header("Cache-Control", "no-store")
            for k, v in SECURITY_HEADERS:   # on every answer, the page, the API, the proxies and errors alike
                if k.lower() not in getattr(self, "_sent", ()):
                    self.send_header(k, v)
            super().end_headers()

        def parse_request(self):
            """Every method passes the Host check, every write the origin check, before any route runs."""
            if not super().parse_request():
                return False
            bind, port = self.server.server_address[:2]
            pairs = allowed_pairs(bind, port, allow_hosts)
            # a request body is unread until read_json reads all of it; until then the connection closes after the
            # answer (404, 405, /api/ghost/stop, a refusal), so leftover bytes are never parsed as the next request
            self._keep_alive = not self.close_connection
            cl = (self.headers.get("Content-Length") or "").strip()
            if cl not in ("", "0"):
                self.close_connection = True
            refusal = None
            if not host_ok(self.headers.get("Host"), pairs):
                refusal = 421, "the Host header does not name this viewer (serve --allow-host NAME[:PORT] adds one)"
            elif self.headers.get("Transfer-Encoding") is not None:
                refusal = 411, "Transfer-Encoding is not accepted: send Content-Length"
            elif self.command not in READ_METHODS:
                refusal = write_ok(self.headers, pairs)
            if refusal is None:
                return True
            self.close_connection = True   # the body, if any, is never read
            self.json({"error": refusal[1]}, refusal[0])
            return False

        def do_GET(self):
            if v1 and self.path.startswith("/v1/"):
                return v1.forward(self, api)
            if self.path.startswith("/archive/"):   # the archiver's read routes, credential added here (tap/archiveproxy.py)
                return archive.forward(self) if archive else self.json(no_archive | {"error": "no archive configured"}, 503)
            if self.path.startswith("/api/source"):
                return self.json(archive.describe() if archive else no_archive)
            if self.path.startswith("/api/where"):
                return self.json(WHERE)
            if self.path.startswith("/api/events"):
                return self.sse()
            if self.path.startswith("/api/runs"):
                return self.json(ghosts.runs() if ghosts else [])
            if self.path.startswith("/api/runlog"):
                from urllib.parse import parse_qs, urlparse
                q = parse_qs(urlparse(self.path).query)
                try:
                    evs = ghosts.runlog(q.get("path", [""])[0]) if ghosts else None
                except ReplayLimitError as e:
                    return self.json({"error": str(e)}, 413)
                return self.json(evs if evs is not None else {"error": "unknown run"}, 200 if evs is not None else 404)
            if self.path.startswith("/api/callbody"):
                from urllib.parse import parse_qs, urlparse
                q = parse_qs(urlparse(self.path).query)
                try:
                    call = int(q.get("call", [""])[0])
                except ValueError:
                    return self.json({"error": "bad call"}, 400)
                body, code = ghosts.callbody(q.get("path", [""])[0], call) if ghosts else ({"error": "no runs"}, 404)
                return self.json(body, code)
            if self.path.startswith("/api/log"):
                want = self.path.split("mode=")[1].split("&")[0] if "mode=" in self.path else None
                body = json.dumps([e for e in log.events if not want or e.get("mode") in (want, "control")]).encode()
                self.send_response(200)
                self.send_header("Content-Type", "application/json")
                self.send_header("Content-Length", str(len(body)))
                self.end_headers()
                return self.wfile.write(body)
            return super().do_GET()

        def json(self, obj, code=200):
            body = json.dumps(obj).encode()
            self.send_response(code)
            self.send_header("Content-Type", "application/json")
            self.send_header("Content-Length", str(len(body)))
            self.end_headers()
            if self.command != "HEAD":
                self.wfile.write(body)

        def read_json(self, limit=BODY_MAX):
            """The request's JSON body as (value, None), or (None, (body, status)) to answer with."""
            try:
                n = int(self.headers.get("Content-Length") or 0)
            except ValueError:
                return None, ({"error": "bad Content-Length"}, 400)
            if n < 0:
                return None, ({"error": "bad Content-Length"}, 400)
            if n > limit:
                self.close_connection = True
                return None, ({"error": f"body too large ({limit} bytes at most)"}, 413)
            raw = self.rfile.read(n) if n else b""
            if len(raw) == n and self._keep_alive:
                self.close_connection = False   # the body was read to its end: the connection may serve another request
            try:
                return json.loads(raw or b"{}"), None
            except ValueError:
                return None, ({"error": "bad json"}, 400)

        def do_POST(self):
            if v1 and self.path.startswith("/v1/"):
                return v1.forward(self, api)   # answers 405: the live API is GET only
            if self.path.startswith("/archive/"):
                return archive.forward(self) if archive else self.json({"error": "no archive configured"}, 503)   # 405: read-only
            if self.path.startswith("/api/source"):
                # JSON only: a cross-origin page cannot send this content type without a preflight the tap never grants
                if (self.headers.get("Content-Type") or "").split(";")[0].strip().lower() != "application/json":
                    return self.json({"error": "Content-Type must be application/json"}, 415)
                body, err = self.read_json(4096)
                if err:
                    return self.json(*err)
                if not archive:
                    return self.json(no_archive | {"error": "no archive configured: start the tap with --archive-url URL"}, 503)
                out, code = archive.switch(body)
                return self.json(out, code)
            if self.path.startswith("/api/ghost/stop"):
                if ghosts:
                    ghosts.stop()
                return self.json({"ok": True})
            if self.path.startswith("/api/ghost"):
                body, err = self.read_json()
                if err:
                    return self.json(*err)
                if not isinstance(body, dict):
                    return self.json({"error": "bad json"}, 400)
                try:
                    speed = float(body.get("speed", 4))
                except (TypeError, ValueError):
                    return self.json({"error": "bad speed"}, 400)
                ev = ghosts.start(body.get("path", ""), speed) if ghosts else None
                return self.json(ev or {"error": "unknown run"}, 200 if ev else 404)
            if self.path.startswith("/api/emit"):
                body, err = self.read_json()
                if err:
                    return self.json(*err)
                try:
                    kind = body.pop("kind")
                except (AttributeError, KeyError, TypeError):
                    return self.json({"error": "bad json"}, 400)
                t = body.pop("t", None)
                run = body.pop("run", None)
                ev = log.emit(kind, t=t, run=run, **body)
                out = json.dumps(ev).encode()
                self.send_response(200)
                self.send_header("Content-Type", "application/json")
                self.send_header("Content-Length", str(len(out)))
                self.end_headers()
                self.wfile.write(out)
                return
            self.json({"error": "not found"}, 404)

        def sse(self):
            q, tail, snap = log.subscribe()
            self.close_connection = True
            # a reconnecting client says where it was; it gets only what it missed, not the whole snapshot again
            last = self.headers.get("Last-Event-ID")
            try:
                last = int(last) if last else None
            except ValueError:
                last = None
            try:
                self.send_response(200)
                self.send_header("Content-Type", "text/event-stream")
                self.send_header("Cache-Control", "no-cache")
                self.send_header("Connection", "keep-alive")
                self.end_headers()
                self.close_connection = True   # send_header("Connection", "keep-alive") cleared it: a stream that ends closes
                # resume only when the log still holds every event after `last` (the kept anchors do not count: the
                # events between them are gone); otherwise a fresh snapshot with the run's totals
                if last is not None and snap["first"] <= last + 1 and last <= snap["seq"]:
                    for ev in tail:
                        if ev["seq"] > last:
                            self.wfile.write((f"id: {ev['seq']}\ndata: " + json.dumps(ev) + "\n\n").encode())
                else:
                    self.wfile.write((f"id: {snap['seq']}\ndata: " + json.dumps({"v": V, "kind": "snapshot", "seq": snap["seq"], "run": snap["run"],
                                                                                  "totals": snap["totals"], "events": tail}) + "\n\n").encode())
                self.wfile.flush()
                while True:
                    if q.gap:   # this page fell behind and lost events: tell it to resync, then end the stream
                        self.wfile.write(("data: " + json.dumps({"v": V, "kind": "gap", "seq": log.seq}) + "\n\n").encode())
                        self.wfile.flush()
                        return
                    try:
                        ev = q.get(timeout=15)
                    except queue.Empty:
                        self.wfile.write(b": keepalive\n\n")
                        self.wfile.flush()
                        continue
                    self.wfile.write((f"id: {ev['seq']}\ndata: " + json.dumps(ev) + "\n\n").encode())
                    self.wfile.flush()
            except (BrokenPipeError, ConnectionResetError, OSError):
                pass
            finally:
                log.unsubscribe(q)

    return H


def local_host_info(sandbox=None):
    name = socket.gethostname().split(".")[0]
    ip = None
    try:
        sk = socket.socket(socket.AF_INET, socket.SOCK_DGRAM)
        sk.connect(("10.255.255.255", 1))
        ip = sk.getsockname()[0]
        sk.close()
    except OSError:
        pass
    return {"name": name, "ip": ip or "127.0.0.1", "os": sys.platform}


def cmd_serve(a):
    lg = Log()
    # a remote viewer follows the remote run only, unless local roots are asked for as well
    roots = [Path(os.path.expanduser(r)) for r in (a.root or ([] if a.ssh else DEFAULT_ROOTS))]
    if a.ssh:
        cache = HERE.parent / ".remote-cache" / a.ssh.replace("@", "_")
        Remote(a.ssh, a.remote_root, cache, a.interval, native=a.native).start()
        roots.insert(0, cache)
        log(f"mirroring {a.ssh}:{a.remote_root} -> {cache}")
    pinned = Path(os.path.expanduser(a.run)) if a.run else None
    sources = [r for r in roots if r != GHOST_ROOT]
    GHOST_ROOT.mkdir(parents=True, exist_ok=True)
    host_info = {"name": a.host_name or a.ssh.split("@")[-1], "ip": a.host_ip or a.ssh.split("@")[-1], "os": "linux"} if a.ssh else local_host_info()
    if a.ssh:
        WHERE.update(kind="ssh", label="remote host", ip=a.host_ip or a.ssh.split("@")[-1], name=a.host_name or a.ssh.split("@")[-1], via="ssh mirror every %g s" % a.interval)
    elif a.api:
        WHERE.update(kind="api", label="live API", url=a.api, name=host_info.get("name"), ip=host_info.get("ip"))
    else:
        WHERE.update(kind="local", label="this machine", name=host_info.get("name"), ip=host_info.get("ip"))
    live = ModeLog(lg, "live")
    if a.ssh:  # the mirror arrives in batches: replay its true spacing a fixed delay behind
        live = PacedLog(live, a.pace if a.pace is not None else a.interval + 2.5)
        log(f"remote playout delay {live.delay / 1000:.1f} s")
    tap = Tap(live, sources, pinned, host_info=host_info)
    tap.start()
    replay_tap = Tap(ModeLog(lg, "replay"), [], GHOST_ROOT / "none", host_info=host_info)
    replay_tap.start()
    archive = [Path(os.path.expanduser(r)) for r in (a.archive or [])]
    ghosts = Ghosts(lg, sources + [r for r in archive if r not in sources], replay_tap)
    # the archiver (VW-2): the page's /archive/v1/* goes to one of these URLs with the reader credential added here
    sys.path.insert(0, str(HERE))
    import archiveproxy
    try:
        source = archiveproxy.Source(a.archive_url, archiveproxy.load_password(a.archive_password_file))
    except ValueError as e:
        sys.exit(f"osviz: --archive-url: {e}")
    try:
        allowed_pairs(a.bind, a.port, a.allow_host)
    except ValueError as e:
        sys.exit(f"osviz: --allow-host: {e}")
    srv = Server((a.bind, a.port), make_handler(lg, ghosts, api=a.api, archive=source, allow_hosts=a.allow_host or ()))
    log(f"viewer http://{a.bind}:{a.port}/  live roots: {', '.join(str(r) for r in sources)}" + (f"  pinned: {pinned}" if pinned else "") + f"  replays: {GHOST_ROOT}")
    if source.urls:
        log(f"archive: {', '.join(source.urls)}  reader password: {'set' if source.describe()['hasPassword'] else 'none (requests go out unauthenticated)'}")
    try:
        srv.serve_forever()
    except KeyboardInterrupt:
        pass


# ---------------------------------------------------------------- ghost: re-play a recorded run as live files

def ghost_native(a, src: Path, dst: Path):
    """Re-play a native run by file mtimes: each receipt at its own time, Witness lines at theirs."""
    plan = []
    rec = sorted((src / "evidence" / "receipts").glob("event-*.json"))
    for p in rec:
        plan.append((mtime_ms(p), ("copy", str(p.relative_to(src)))))
    for rel in ["witness/config.json", "witness/final.json", "witness/replay.json", "witness/world-verdict.json", "gateway/ledger.json", "gateway/ledger-detail.json"]:
        p = src / rel
        if p.exists():
            plan.append((mtime_ms(p), ("copy", rel)))
    for p in (src / "controller" / "evidence").glob("*/*/controller.json"):
        plan.append((mtime_ms(p), ("copy", str(p.relative_to(src)))))
    t0 = min(ts for ts, _ in plan) if plan else now_ms()
    dep = src.parents[3] / "etc" / "openswarm" / "deployments" / src.name / "deployment.json" if len(src.parents) > 3 else None
    if dep and dep.exists():
        shutil.copyfile(dep, dst / "deployment.json")
    (dst / "host.json").write_text(json.dumps({"host": dict(local_host_info(), ghost=True, sandbox="firecracker")}))
    def rows(rel):
        p = src / rel
        return [json.loads(l) for l in p.read_text().splitlines() if l.strip()] if p.exists() else []
    inputs = rows("witness/inputs.jsonl")
    open_epoch = next((r["t"] for r in inputs if r.get("k") == "open"), t0)
    for r in inputs:
        plan.append((r.get("t") or t0, ("append", "witness/inputs.jsonl", r)))
    for r in rows("witness/events.jsonl"):
        plan.append((open_epoch + (r.get("t") or 0), ("append", "witness/events.jsonl", r)))
    for r in rows("gateway/spend.jsonl"):
        plan.append((r.get("at_ms") or t0, ("append", "gateway/spend.jsonl", r)))
    plan.sort(key=lambda x: x[0])
    log(f"ghost native {src.name} -> {dst}  {len(plan)} steps  speed x{a.speed}")
    prev = plan[0][0] if plan else t0
    handles = {}
    for ts, act in plan:
        wait = (ts - prev) / 1000.0 / a.speed
        if wait > 0:
            time.sleep(min(wait, 30))
        prev = ts
        if act[0] == "copy":
            (dst / act[1]).parent.mkdir(parents=True, exist_ok=True)
            shutil.copyfile(src / act[1], dst / act[1])
            os.utime(dst / act[1], None)  # the tap reads the mtime as the event time: now
        else:
            f = handles.get(act[1])
            if f is None:
                (dst / act[1]).parent.mkdir(parents=True, exist_ok=True)
                f = handles[act[1]] = open(dst / act[1], "a")
            f.write(json.dumps(act[2], separators=(",", ":")) + "\n")
            f.flush()
    for f in handles.values():
        f.close()
    log("ghost done")


def cmd_ghost(a):
    src = Path(os.path.expanduser(a.run_dir))
    root = Path(os.path.expanduser(a.root))
    root.mkdir(parents=True, exist_ok=True)
    name = a.name or f"{src.name}-ghost-{time.strftime('%H%M%S')}"
    dst = root / name
    if dst.exists():
        shutil.rmtree(dst)
    dst.mkdir()
    if is_native(src):
        return ghost_native(a, src, dst)
    (dst / "logs").mkdir()
    man = json.loads((src / "manifest.json").read_text()) if (src / "manifest.json").exists() else {}
    cfg = json.loads((src / "config.json").read_text())
    t0 = man.get("startedAtMs") or (cfg.get("clock") or {}).get("epochMs") or now_ms()
    tend = man.get("endedAtMs") or t0

    def rows(n):
        p = src / n
        if not p.exists():
            return []
        return [json.loads(l) for l in p.read_text().splitlines() if l.strip()]

    inputs = rows("inputs.jsonl")
    open_epoch = next((r["t"] for r in inputs if r.get("k") == "open"), t0)
    facts = rows("facts.jsonl")
    fact_t = {}
    for r in facts:
        if r.get("k") == "timing":
            fact_t[(r.get("agent"), r.get("phase"))] = r.get("atMs")
        if r.get("k") == "ready":
            fact_t[(r.get("agent"), "host-ready")] = r.get("atMs")
    plan = []  # (ts, action)
    sb = man.get("sandbox") or {}
    hj = {"host": dict(local_host_info(), ghost=True), "image": sb.get("image")}
    (dst / "host.json").write_text(json.dumps(hj))
    for n in ["spec.toml", "config.json", "world.json", "gateway.json", "edge.json"]:
        if (src / n).exists():
            plan.append((t0 + 50, ("copy", n)))
    for i, h in enumerate(HOSTS):
        plan.append((t0 + 300 + 250 * i, ("touch", f"logs/{h}.log")))
    for r in rows("timings.jsonl"):
        ag, ph, src_ = r.get("agent"), r.get("phase"), r.get("source")
        if src_ == "host" and ph == "start":
            # the host saw the VM start a moment before the guest reported its boot
            ts = fact_t.get((ag, "boot"), t0 + 600 + (r.get("ms") or 0) + 250) - 250
        elif src_ == "host" and ph == "ready":
            ts = fact_t.get((ag, "host-ready"), t0 + 600 + (r.get("ms") or 0))
        else:
            ts = fact_t.get((ag, ph), t0 + 600 + (r.get("ms") or 0))
        plan.append((ts, ("append", "timings.jsonl", r)))
    for r in facts:
        plan.append((r.get("atMs") or t0, ("append", "facts.jsonl", r)))
    for r in rows("probes.jsonl"):
        plan.append((r.get("atMs") or t0, ("append", "probes.jsonl", r)))
    for r in inputs:
        plan.append((r.get("t") or t0, ("append", "inputs.jsonl", r)))
    for r in rows("events.jsonl"):
        plan.append((open_epoch + (r.get("t") or 0), ("append", "events.jsonl", r)))
    last_stats = t0
    for r in rows("stats.jsonl"):
        last_stats = max(last_stats, r.get("t") or t0)
        plan.append((r.get("t") or t0, ("append", "stats.jsonl", r)))
    for r in rows("access.jsonl"):
        plan.append((r.get("at_ms") or t0, ("append", "access.jsonl", r)))
    for r in rows("spend.jsonl"):
        plan.append((r.get("at_ms") or t0, ("append", "spend.jsonl", r)))
    close_t = max(last_stats, tend - 3000)
    for n, dt in [("final.json", 0), ("replay.json", 1500), ("manifest.json", 2500), ("report.md", 2600)]:
        if (src / n).exists():
            plan.append((close_t + dt, ("copy", n)))
    plan.sort(key=lambda x: x[0])
    log(f"ghost {src.name} -> {dst}  {len(plan)} steps  speed x{a.speed}")
    handles = {}
    prev = plan[0][0] if plan else t0
    start_wall = time.time()
    for ts, act in plan:
        wait = (ts - prev) / 1000.0 / a.speed
        if wait > 0:
            time.sleep(min(wait, 30))
        prev = ts
        if act[0] == "copy":
            shutil.copyfile(src / act[1], dst / act[1])
        elif act[0] == "touch":
            (dst / act[1]).touch()
        else:
            f = handles.get(act[1])
            if f is None:
                f = handles[act[1]] = open(dst / act[1], "a")
            f.write(json.dumps(act[2], separators=(",", ":")) + "\n")
            f.flush()
    for f in handles.values():
        f.close()
    log(f"ghost done in {time.time() - start_wall:.1f}s")


# ---------------------------------------------------------------- emit / pipe

def post(port, body):
    req = urllib.request.Request(f"http://127.0.0.1:{port}/api/emit", data=json.dumps(body).encode(),
                                 headers={"Content-Type": "application/json"}, method="POST")
    try:
        with urllib.request.urlopen(req, timeout=2) as r:
            return r.read()
    except Exception as e:  # the viewer may not be up; never break a build pipeline
        log("emit failed:", e)


def parse_kv(items):
    out = {}
    for it in items:
        if "=" not in it:
            continue
        k, v = it.split("=", 1)
        try:
            out[k] = json.loads(v)
        except ValueError:
            out[k] = v
    return out


def cmd_emit(a):
    body = {"kind": a.kind}
    body.update(parse_kv(a.fields))
    if a.json:
        body.update(json.loads(a.json))
    post(a.port, body)


def cmd_pipe(a):
    name = a.name or os.path.basename(os.getcwd())
    if a.what == "cargo":
        post(a.port, {"kind": "build.started", "name": name, "tool": "cargo"})
        ok = None
        n = 0
        for line in sys.stdin:
            sys.stdout.write(line)
            sys.stdout.flush()
            try:
                m = json.loads(line)
            except ValueError:
                continue
            r = m.get("reason")
            if r == "compiler-artifact":
                n += 1
                post(a.port, {"kind": "build.step", "name": name, "n": n, "crate": (m.get("target") or {}).get("name"), "fresh": m.get("fresh")})
            elif r == "compiler-message":
                lvl = ((m.get("message") or {}).get("level"))
                if lvl in ("error", "warning"):
                    post(a.port, {"kind": "build.message", "name": name, "level": lvl, "text": ((m.get("message") or {}).get("message") or "")[:200]})
            elif r == "build-finished":
                ok = m.get("success")
        post(a.port, {"kind": "build.finished", "name": name, "ok": bool(ok), "steps": n})
    else:
        for line in sys.stdin:
            sys.stdout.write(line)
            sys.stdout.flush()
            post(a.port, {"kind": a.kind, "name": name, "line": line.rstrip()[:300]})


def main():
    p = argparse.ArgumentParser(prog="osviz", description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    sp = p.add_subparsers(dest="cmd", required=True)
    s = sp.add_parser("serve")
    s.add_argument("--root", action="append", help="a runs root to watch (newest run wins); repeatable")
    s.add_argument("--archive", action="append", help="a runs root for replay only (never shown as live); repeatable")
    s.add_argument("--run", help="pin one run directory instead of watching roots")
    s.add_argument("--ssh", help="user@host whose runs root to mirror with rsync")
    s.add_argument("--remote-root", default="runs", help="run root on the ssh host")
    s.add_argument("--interval", type=float, default=2.0, help="rsync interval in seconds")
    s.add_argument("--pace", type=float, help="remote playout delay in seconds (default: --interval + 2.5); 0 draws on arrival")
    s.add_argument("--native", action="store_true", help="--remote-root is one native run root (/var/lib/openswarm/<run>)")
    s.add_argument("--host-name", help="the remote machine's name on the stage (default: the ssh host)")
    s.add_argument("--host-ip", help="the remote machine's address on the stage")
    s.add_argument("--port", type=int, default=8787)
    s.add_argument("--bind", default="127.0.0.1")
    s.add_argument("--allow-host", action="append", metavar="NAME[:PORT]", help="a further name the page may be reached by (its Host header): NAME at --port, or NAME:PORT for a forward on another port (ssh -L 9000:127.0.0.1:8787 needs localhost:9000); 127.0.0.1, localhost, [::1] and a specific --bind address at --port are always allowed; repeatable")
    s.add_argument("--api", help="an openswarm.events/1 provider URL; /v1/* is proxied to it for the page's ?api= mode")
    s.add_argument("--archive-url", action="append", help="an archiver URL the page may replay from; /archive/v1/* is proxied to it with the reader credential added; repeatable, the first is the default")
    s.add_argument("--archive-password-file", help=f"a 0600 file holding the archiver's reader password (default: the {'OPENSWARM_ARCHIVE_READER_PASSWORD'} environment variable)")
    s.set_defaults(fn=cmd_serve)
    g = sp.add_parser("ghost")
    g.add_argument("run_dir")
    g.add_argument("--root", default=str(HERE.parent / ".ghost-runs"))
    g.add_argument("--speed", type=float, default=4.0)
    g.add_argument("--name")
    g.set_defaults(fn=cmd_ghost)
    e = sp.add_parser("emit")
    e.add_argument("kind")
    e.add_argument("fields", nargs="*", help="k=v pairs; v parsed as JSON when it is JSON")
    e.add_argument("--json")
    e.add_argument("--port", type=int, default=8787)
    e.set_defaults(fn=cmd_emit)
    pi = sp.add_parser("pipe")
    pi.add_argument("what", choices=["cargo", "lines"])
    pi.add_argument("--kind", default="note")
    pi.add_argument("--name")
    pi.add_argument("--port", type=int, default=8787)
    pi.set_defaults(fn=cmd_pipe)
    a = p.parse_args()
    a.fn(a)


if __name__ == "__main__":
    main()
