#!/usr/bin/env python3
"""report.py <samples.ndjson> --out <index.html> [--title T] [--note TEXT]

A standalone dashboard of latency distributions from extract.py samples, laid out like a Grafana board: a
row of stat panels, then collapsible rows along the life of a run (spin-up, model calls, world calls, the
world engine, observation, close-out), each a grid of compact panels. A panel is one metric: its title, an
(i) that shows what is timed from where to where, on which clock, and what one sample is, and a log-binned
histogram per experiment (share of that experiment's samples per bin) with p50 (solid) and p95 (dashed)
marked and one legend line per experiment. Pure stdlib; the page embeds its SVG and needs no network.
"""
import argparse, collections, html, json, math

HUES = ["#73bf69", "#f2cc0c", "#5794f2", "#ff780a"]


def pct(xs, p):
    """The p-th percentile of sorted xs, nearest rank: always a real sample."""
    if not xs:
        return None
    return xs[max(1, math.ceil(p / 100 * len(xs))) - 1]


def fmt(v, unit="ms"):
    if v is None:
        return "–"
    if unit == "B":
        return f"{v/1e6:.2f} MB" if v >= 1e6 else f"{v/1e3:.0f} kB"
    if unit != "ms":
        return f"{v:,.0f}"
    if v >= 10000:
        return f"{v/1000:.1f} s"
    if v >= 1000:
        return f"{v/1000:.2f} s"
    if v >= 100:
        return f"{v:.0f} ms"
    return f"{v:.1f} ms" if v < 10 else f"{v:.0f} ms"


def load(path):
    with open(path, encoding="utf-8") as f:
        rows = [json.loads(line) for line in f if line.strip()]
    # Old datasets remain readable without reviving monetary totals or displays.
    rows = [r for r in rows if r.get("metric") != "usd" and r.get("unit") != "usd"]
    by = collections.defaultdict(lambda: collections.defaultdict(list))
    runs = collections.defaultdict(dict)
    for r in rows:
        key = (r["component"], r["metric"] + ("|" + r["path"] if r["component"] == "edge" and r.get("path") else ""))
        if r["component"] == "edge" and r.get("path") == "/v1/responses" and r.get("status") is not None and not 200 <= int(r["status"]) < 300:
            key = (key[0], key[1] + "|refused")  # a refused model call (429) is fast and never reaches the gateway's round trip
        v = r.get("value")
        if isinstance(v, (int, float)) and v >= 0:
            by[key][r.get("experiment", r["run"])].append(float(v))
        if r["component"] == "run":
            runs[r["run"]][r["metric"]] = v
            runs[r["run"]]["experiment"] = r.get("experiment")
            runs[r["run"]]["agents"] = r.get("agents")
            runs[r["run"]]["world"] = r.get("world")
    for key in by:
        for e in by[key]:
            by[key][e].sort()
    return rows, by, runs


# ---------------------------------------------------------------- histogram panel

def hist(xs, lo, hi, nb):
    """Counts per log-spaced bin over [lo, hi]; values under lo land in the first bin."""
    counts = [0] * nb
    span = math.log10(hi) - math.log10(lo)
    for v in xs:
        i = int((math.log10(max(v, lo)) - math.log10(lo)) / span * nb)
        counts[min(max(i, 0), nb - 1)] += 1
    return counts


def ticks(lo, hi):
    """Axis ticks inside [lo, hi]: decades when the span is wide, 1-2-5 per decade when it is a few
    decades, and a nice linear step when it is under half a decade."""
    span = math.log10(hi / lo)
    if span < 0.5:
        raw = (hi - lo) / 4
        step = 10 ** math.floor(math.log10(raw))
        step *= min((1, 2, 5, 10), key=lambda m: abs(m * step - raw))
        t = math.ceil(lo / step) * step
        out = []
        while t <= hi:
            out.append(round(t, 6))
            t += step
        return out
    decades = [10**e for e in range(-1, 9) if lo <= 10**e <= hi]
    steps = (1,) if len(decades) > 3 else (1, 2, 5) if span > 1.2 else (1, 1.5, 2, 3, 5, 7)
    return [m * 10**e for e in range(-1, 9) for m in steps if lo <= m * 10**e <= hi]


def tick_label(t):
    if t >= 1000:
        return f"{t/1000:g} s"
    return f"{t:g} ms"


def histogram_svg(series, unit="ms"):
    """One SVG: a histogram per (name, sorted values) in series, p50 solid and p95 dashed, one legend
    line per series with p50, p95, max and n."""
    w, h, L, T, R = 440, 120, 40, 8, 10
    series = [(name, xs) for name, xs in series if xs]
    if not series:
        return ""
    allv = [v for _, xs in series for v in xs]
    positive = [v for v in allv if v > 0]
    lo = 0.5 if not positive or len(positive) < len(allv) or min(positive) < 1 else min(positive) * 0.85
    hi = max(max(allv) * 1.15, lo * 2)
    pw = w - L - R
    span = math.log10(hi) - math.log10(lo)
    # bins by sample count: 8 runs give 8 bars, a few hundred samples 40
    nb = min(40, max(8, int(2 * math.sqrt(min(len(xs) for _, xs in series)))))

    def X(v):
        return L + (math.log10(max(v, lo)) - math.log10(lo)) / span * pw

    hists = [(name, xs, hist(xs, lo, hi, nb)) for name, xs in series]
    ymax = max(c / len(xs) for _, xs, cs in hists for c in cs) or 1
    base = T + h
    legend_h = 6 + len(hists) * 15
    svg = [f'<svg viewBox="0 0 {w} {base + 18 + legend_h}" class="p" role="img">']
    clamped = any(v < lo for v in allv)
    tk = sorted(set(ticks(lo, hi)) | ({lo} if clamped else set()))
    if clamped:
        tk = [t for t in tk if t == lo or math.log10(t / lo) > 0.4]
    for t in tk:
        x = X(t)
        svg.append(f'<line x1="{x:.1f}" y1="{T}" x2="{x:.1f}" y2="{base}" class="g"/>')
        lab = ("≤" if t == lo and clamped else "") + tick_label(t)
        svg.append(f'<text x="{x:.1f}" y="{base+11}" class="ax" text-anchor="middle">{lab}</text>')
    svg.append(f'<line x1="{L}" y1="{base}" x2="{w-R}" y2="{base}" class="g"/>')
    svg.append(f'<text x="{L-4}" y="{T+8}" class="ax" text-anchor="end">{ymax*100:.0f}%</text>')
    svg.append(f'<text x="{L-4}" y="{base+3}" class="ax" text-anchor="end">0</text>')
    for i, (name, xs, cs) in enumerate(hists):
        hue = HUES[i % len(HUES)]
        n = len(xs)
        d = f"M{L:.1f},{base}"
        for b, c in enumerate(cs):
            x0 = L + b / nb * pw
            x1 = L + (b + 1) / nb * pw
            y = base - (c / n) / ymax * (h - 4)
            d += f" L{x0:.1f},{y:.1f} L{x1:.1f},{y:.1f}"
        d += f" L{w-R:.1f},{base} Z"
        svg.append(f'<path d="{d}" class="h" style="fill:{hue};stroke:{hue}"/>')
    for i, (name, xs, cs) in enumerate(hists):
        hue = HUES[i % len(HUES)]
        p50, p95 = pct(xs, 50), pct(xs, 95)
        for q, cls in ((p50, "q50"), (p95, "q95")):
            x = X(q)
            svg.append(f'<line x1="{x:.1f}" y1="{T}" x2="{x:.1f}" y2="{base}" class="{cls}" style="stroke:{hue}"/>')
        ly = base + 18 + 8 + i * 15
        svg.append(f'<rect x="{L}" y="{ly-7}" width="7" height="7" rx="1" style="fill:{hue}"/>')
        svg.append(f'<text x="{L+11}" y="{ly}" class="lg">{html.escape(name)}</text>')
        svg.append(f'<text x="{L+118}" y="{ly}" class="lv">p50 <tspan class="lvv">{fmt(p50, unit)}</tspan></text>')
        svg.append(f'<text x="{L+196}" y="{ly}" class="lv">p95 <tspan class="lvv">{fmt(p95, unit)}</tspan></text>')
        svg.append(f'<text x="{L+274}" y="{ly}" class="lv">max <tspan class="lvv">{fmt(xs[-1], unit)}</tspan></text>')
        svg.append(f'<text x="{w-R}" y="{ly}" class="lv" text-anchor="end">n {len(xs):,}</text>')
    svg.append("</svg>")
    return "\n".join(svg)


# ---------------------------------------------------------------- the metric cards

# (component, metric key, title, what is timed, from -> to, clock, one sample is)
CARDS = {
    "start_ms": ("vm", "start_ms", "VM start",
        "The host asks the Apple container runtime for one agent's VM and waits until the guest is running and its init has connected back on the facts socket.",
        "start permit acquired → guest facts socket connected", "host", "one VM start (one agent per run)"),
    "start_run_ms": ("vm", "start_run_ms", "VM start · container run",
        "Inside VM start: from the start permit until Apple's `container run --detach` (or the Firecracker jailer spawn) returns. The guest boots inside this window, so it holds the runtime's VM creation plus the kernel boot.",
        "start permit → `container run` returned", "host", "one VM start"),
    "start_verify_ms": ("vm", "start_verify_ms", "VM start · verify",
        "Inside VM start: `container inspect` confirming the image, network, relay and socket (Firecracker: the process reads back as Firecracker in its jail).",
        "`container run` returned → inspect confirmed", "host", "one VM start"),
    "start_facts_ms": ("vm", "start_facts_ms", "VM start · facts handover",
        "Inside VM start: handing the guest's facts reader over. The three sub-phases sum exactly to VM start.",
        "inspect confirmed → facts reader handed over", "host", "one VM start"),
    "facts_first_ms": ("vm", "facts_first_ms", "First fact after start",
        "After VM start: until the guest's first parsed fact (its version header) arrives, i.e. socket connect plus the header, not boot. Near zero means the guest was already up when `container run` returned.",
        "start's end → first fact", "host", "one VM start"),
    "boot_ms": ("vm", "boot_ms", "Guest boot",
        "Inside that VM: the kernel's uptime at the moment the guest init reports boot done. The guest's own claim on its own clock; the host cannot check it.",
        "guest kernel start → init reports boot", "guest (a claim)", "one VM start"),
    "host_ready_ms": ("vm", "host_ready_ms", "Agent ready",
        "From the host deciding to start an agent until the host has seen the guest report ready: its runner is up and every isolation probe has passed (no TCP out, no DNS, edge rules, seccomp on, no user namespaces, and the rest). Includes any wait for a start permit.",
        "`starting` → host sees `ready`", "host", "one agent per run"),
    "first_ready_to_open": ("orchestrator", "first_ready_to_open", "First ready → world open",
        "How long the first agent to become ready waited for the rest: the world opens only when every agent is ready.",
        "earliest `ready` → `open`", "host", "one run"),
    "open_ms": ("orchestrator", "open_ms", "World open",
        "The orchestrator's own work between the last agent being ready and the world declared open.",
        "last `ready` → world open", "host", "one run"),
    "admission_ms": ("gateway", "admission_ms", "Gateway admission",
        "The gateway receives an agent's model request, records admission in the ledger and writes the dispatched line. Everything the gateway does before the request leaves for the provider.",
        "request received → dispatched line queued", "host", "one model call"),
    "model_rtt_ms": ("gateway", "model_rtt_ms", "Model round trip",
        "Request received by the gateway until the call is settled: read the body, admit it, call the provider, record usage and outcome. The provider's share is this minus admission.",
        "request received → settled", "host", "one model call"),
    "edge_responses": ("edge", "request_ms|/v1/responses", "Edge · model call",
        "The same model calls as timed by the edge, which forwards them to the gateway; answered calls only (a refused call is a fast 429). The difference to the gateway's own round trip is the edge's overhead on this path.",
        "edge receives → edge replies", "host", "one model call"),
    "edge_act": ("edge", "request_ms|/world/act", "Edge · act",
        "An agent acts in the world: the edge receives the request, the world applies it, the edge replies. The whole platform hop an agent pays per action.",
        "edge receives → edge replies", "host", "one `/world/act` request"),
    "edge_view": ("edge", "request_ms|/world/view", "Edge · view",
        "An agent reads its view of the world. Replies under 1 ms are logged as 0 and sit in the first bin.",
        "edge receives → edge replies", "host", "one `/world/view` request"),
    "edge_wait": ("edge", "request_ms|/world/wait", "Edge · wait (a long poll)",
        "An agent asks to be woken at the next world event; the edge holds the request until then or for about 8 s. This measures how long agents chose to wait, not the edge.",
        "edge receives → next event or timeout", "host", "one `/world/wait` request"),
    "act_p95_ms": ("world", "act_p95_ms", "World act handling, p95 per window",
        "Inside the world process: from the world receiving an action over HTTP (or releasing a held one) through applying it and writing it durably to the journal, so queue wait and the fsync are in it. Reported as the 95th percentile over each 2 s stats window; windows without actions are dropped.",
        "action received by the world → applied and journaled", "host", "one 2 s window with actions"),
    "loop_lag_p95_ms": ("world", "loop_lag_p95_ms", "World loop lag, p95 per window",
        "How late the world's sequencer thread wakes against its schedule, p95 over each 2 s window. Its headroom: it rises when the host is busy.",
        "scheduled tick → actual tick", "host", "one 2 s window"),
    "lag_p50_ms": ("collector", "lag_p50_ms", "Collector lag, p50 per batch",
        "A record line is written by a producer; the collector polls the files, merges, and appends the event to the live log. The median over the lines in one appended batch.",
        "record line written → appended to the live log", "host", "one collector batch"),
    "lag_max_ms": ("collector", "lag_max_ms", "Collector lag, max per batch",
        "The slowest line in each batch, the same measurement.",
        "record line written → appended to the live log", "host", "one collector batch"),
    "close_ms": ("orchestrator", "close_ms", "Close",
        "From the close decision until every agent has finished its last episode and exited. Close is decided when the world's duration has elapsed (checked every 500 ms, so up to half a second late), when every agent is already done, on an interrupt, or on a host exit.",
        "close decided → every agent done", "host", "one run"),
    "replay_ms": ("orchestrator", "replay_ms", "Replay",
        "The whole run's inputs replayed through the world from its seed to prove the record reproduces the final state.",
        "replay start → final state checked", "host", "one run"),
    "seal_ms": ("orchestrator", "seal_ms", "Seal",
        "Building the manifest: the binaries' digests, provenance and git state. Digesting the record files and publishing the manifest come after this timer and are not in it.",
        "seal start → manifest built", "host", "one run"),
    "teardown_ms": ("vm", "teardown_ms", "VM teardown",
        "From the guest reporting its runner exited until the host has stopped the sandbox and proven it is gone.",
        "runner exit received → sandbox stopped", "host", "one VM per run"),
    "think_ms": ("agent", "think_ms", "Think time",
        "How long an agent took to decide: from the end of its latest finished world request (a view, a wait, a rules read, an earlier act) to the start of its act. Its model calls in between are inside this time; the model round trip is also its own card. A world request still open when the act starts (a long wait) does not count as the previous one.",
        "agent's latest finished `/world/` request → its `/world/act` received", "host", "one `/world/act` request"),
}

# The Grafana board's "Per agent" row (build_dashboard.py): these cards, drawn for the one
# agent the board's `agent` variable selects, beside a table of the selected run's agents.
AGENT_ROW = ["start_run_ms", "start_verify_ms", "start_facts_ms", "edge_act", "model_rtt_ms", "think_ms"]

SECTIONS = [
    ("spin-up", "1 · Spin-up: from a start request to an open world",
        ["start_ms", "start_run_ms", "start_verify_ms", "start_facts_ms", "facts_first_ms", "boot_ms", "host_ready_ms", "first_ready_to_open", "open_ms"]),
    ("model", "2 · Agents calling the model",
        ["admission_ms", "model_rtt_ms", "edge_responses"]),
    ("world-calls", "3 · Agents calling the world",
        ["edge_act", "edge_view", "edge_wait"]),
    ("agent", "3b · Per agent: between an answer and an act",
        ["think_ms"]),
    ("engine", "4 · The world engine",
        ["act_p95_ms", "loop_lag_p95_ms"]),
    ("observe", "5 · Observation: from a record line to the live log",
        ["lag_p50_ms", "lag_max_ms"]),
    ("close", "6 · Close-out: close, replay, seal, teardown",
        ["close_ms", "replay_ms", "seal_ms", "teardown_ms"]),
]


def P(xs, p):
    return pct(xs, p)


ROW_SUMMARY = {
    # (section id) -> list of (label, card key, percentile)
    "spin-up": [("VM start p50", "start_ms", 50), ("guest boot p50", "boot_ms", 50), ("ready p50", "host_ready_ms", 50), ("first ready → open", "first_ready_to_open", 50)],
    "model": [("round trip p50", "model_rtt_ms", 50), ("round trip p95", "model_rtt_ms", 95), ("admission p50", "admission_ms", 50)],
    "world-calls": [("act p50", "edge_act", 50), ("act p95", "edge_act", 95), ("view p95", "edge_view", 95)],
    "agent": [("think p50", "think_ms", 50), ("think p95", "think_ms", 95)],
    "engine": [("act handling p95, median window", "act_p95_ms", 50), ("loop lag p95, median window", "loop_lag_p95_ms", 50), ("loop lag p95, worst window", "loop_lag_p95_ms", 100)],
    "observe": [("lag p50", "lag_p50_ms", 50), ("lag p95 of batch max", "lag_max_ms", 95)],
    "close": [("close p50", "close_ms", 50), ("replay p50", "replay_ms", 50), ("seal p50", "seal_ms", 50), ("teardown p50", "teardown_ms", 50)],
}


def row_summary(sid, by):
    out = []
    for label, key, q in ROW_SUMMARY.get(sid, []):
        comp, met = CARDS[key][0], CARDS[key][1]
        xs = sorted(v for e in by.get((comp, met), {}).values() for v in e)
        if xs:
            out.append(f"{label} <b>{fmt(xs[-1] if q == 100 else pct(xs, q))}</b>")
    return " · ".join(out)


def panel(key, by, exps):
    comp, met, title, what, span, clock, sample = CARDS[key]
    d = by.get((comp, met))
    if not d:
        return ""
    series = [(e, d[e]) for e in exps if d.get(e)]
    if not series:
        return ""
    tip = (f'<b>{html.escape(title)}</b><br>{html.escape(what)}<br><br>'
           f'<span class="k">timed</span> {html.escape(span)}<br><span class="k">clock</span> {html.escape(clock)}<br>'
           f'<span class="k">one sample</span> {html.escape(sample)}')
    return (f'<div class="panel" id="m-{html.escape(key)}"><div class="ph"><span class="pt">{html.escape(title)}</span>'
            f'<span class="info" tabindex="0">i<span class="tip">{tip}</span></span></div>'
            f'{histogram_svg(series, "ms")}</div>')


def main():
    ap = argparse.ArgumentParser()
    ap.add_argument("samples")
    ap.add_argument("--out", required=True)
    ap.add_argument("--title", default="OpenSwarm latency")
    ap.add_argument("--note", default="", help="one closing line under the board")
    ap.add_argument("--model", default="", help="the model the agents called, shown in the header")
    ap.add_argument("--vm", default="", help="the VM shape, e.g. '2 vCPU / 1 GiB', shown in the header")
    ap.add_argument("--observe-note", default="", help="one line under the observation row (e.g. the collector's settings in these runs)")
    a = ap.parse_args()
    rows, by, runs = load(a.samples)
    exps = sorted({r.get("experiment", r["run"]) for r in rows})
    nruns = len(runs)
    agents = sum(r.get("agents") or 0 for r in runs.values())
    per_exp = collections.Counter(r.get("experiment") for r in runs.values())
    walls = sorted(v for xs in by.get(("run", "wall_ms"), {}).values() for v in xs)
    sealed = sum(1 for r in runs.values() if r.get("wall_ms") is not None)

    def allp(comp, met, p):
        xs = sorted(v for e in by.get((comp, met), {}).values() for v in e)
        return fmt(pct(xs, p))

    stats = [
        (f"{nruns}", "runs", f"{sealed} sealed"),
        (f"{agents}", "agent VMs", f"{agents // max(nruns, 1)} per run" + (f" · {a.vm}" if a.vm else "")),
        (f"{len(rows):,}", "samples", "one per measurement"),
        (allp("vm", "start_ms", 50), "VM start p50", "host clock"),
        (allp("gateway", "model_rtt_ms", 50), "model call p50", a.model or "gateway → provider → gateway"),
        (allp("edge", "request_ms|/world/act", 50), "edge act p50", "edge → world → edge"),
        (allp("collector", "lag_p50_ms", 50), "collector lag p50", "record write → live log"),
    ]
    chips = "".join(f'<span class="chip"><i style="background:{HUES[i % len(HUES)]}"></i>{html.escape(e)} ×{per_exp[e]}</span>' for i, e in enumerate(exps))
    world_of = {e: next((r.get("world") for r in runs.values() if r.get("experiment") == e), "") for e in exps}
    exp_tip = {
        "commons": "a repeated public-goods game: every 15 s round each agent gets 10 tokens and contributes any number to a pot that is multiplied by 1.6 and split equally among all agents",
        "jobs": "compute tasks (primes, medians, decoding, modular exponents, linear systems, mazes) an agent solves with local tool use and submits",
    }
    exp_lines = "<br>".join(f"<b>{html.escape(e)}</b>: {per_exp[e]} runs, world <b>{html.escape(str(world_of[e]))}</b>" + (f" — {html.escape(exp_tip[world_of[e]])}" if world_of[e] in exp_tip else "") for e in exps)
    howto = ('<b>Reading a panel.</b> One metric per panel; the (i) says what is timed, from where to where, on which clock, and what one sample is. '
             'Histogram per experiment: x latency (log), y share of that experiment\'s samples per bin. Solid line p50, dashed p95. '
             'Values under 1 ms are logged as 0 and sit in the first bin (≤). Percentiles are nearest-rank over real samples.<br><br>' + exp_lines)
    rows_html, nrows, npanels = [], 0, 0
    for sid, title, keys in SECTIONS:
        ps = [panel(k, by, exps) for k in keys]
        ps = [x for x in ps if x]
        if not ps:
            continue
        nrows += 1
        npanels += len(ps)
        num, rest = title.split(" · ", 1)
        name, _, sub = rest.partition(": ")
        extra = f'<div class="rn">{html.escape(a.observe_note)}</div>' if sid == "observe" and a.observe_note else ""
        rows_html.append(f'<details class="row" id="{sid}" open><summary><span class="rt">{html.escape(name)}</span>'
                         f'<span class="rs">{html.escape(sub)}</span><span class="rv">{row_summary(sid, by)}</span></summary>'
                         f'{extra}<div class="grid">{"".join(ps)}</div></details>')
    trs = "".join(
        f"<tr><td>{html.escape(rid)}</td><td>{html.escape(str(r.get('experiment')))}</td><td>{html.escape(str(r.get('world')))}</td><td>{html.escape(str(r.get('agents')))}</td>"
        f"<td>{fmt(r.get('wall_ms'))}</td><td>{r.get('acts')}</td><td>{r.get('calls')}</td></tr>"
        for rid, r in sorted(runs.items()))
    page = f"""<!doctype html><html lang="en"><head><meta charset="utf-8"><meta name="viewport" content="width=device-width,initial-scale=1">
<title>{html.escape(a.title)}</title>
<style>
:root{{--bg:#111217;--panel:#181b1f;--line:#2c3235;--dim:#9fa7b3;--ink:#ccccdc;--hi:#ffffff;--acc:#5794f2}}
*{{box-sizing:border-box}} html{{scroll-behavior:smooth}}
body{{margin:0;background:var(--bg);color:var(--ink);font:12.5px/1.4 Inter,-apple-system,"Segoe UI",Roboto,Helvetica,Arial,sans-serif;padding:0 12px 40px}}
header{{display:flex;align-items:center;gap:14px;flex-wrap:wrap;padding:10px 4px 8px;border-bottom:1px solid var(--line);margin-bottom:10px}}
h1{{font-size:15px;font-weight:600;color:var(--hi);margin:0}}
.chip{{display:inline-flex;align-items:center;gap:6px;background:var(--panel);border:1px solid var(--line);border-radius:3px;padding:3px 8px;font-size:11.5px}} .chip i{{width:9px;height:9px;border-radius:2px;display:inline-block}}
.meta{{color:var(--dim);font-size:11.5px}} header .info{{margin-left:auto}}
.stats{{display:grid;grid-template-columns:repeat(auto-fit,minmax(150px,1fr));gap:8px;margin-bottom:10px}}
.stat{{background:var(--panel);border:1px solid var(--line);border-radius:3px;padding:10px 12px}}
.stat .v{{font-size:24px;font-weight:500;color:var(--hi);line-height:1.1}} .stat .l{{font-size:11px;color:var(--dim);margin-top:4px}} .stat .s{{font-size:10.5px;color:#6e7680;margin-top:2px}}
details.row{{margin:0 0 8px}} summary{{list-style:none;cursor:pointer;display:flex;align-items:baseline;gap:12px;padding:6px 4px;border-bottom:1px solid var(--line);margin-bottom:8px}}
summary::-webkit-details-marker{{display:none}} summary::before{{content:"▾";color:var(--dim);font-size:11px;align-self:center}} details:not([open]) summary::before{{content:"▸"}}
.rt{{font-size:13.5px;font-weight:600;color:var(--hi)}} .rs{{color:var(--dim);font-size:12px}} .rv{{margin-left:auto;color:var(--dim);font-size:11.5px;white-space:nowrap;overflow:hidden;text-overflow:ellipsis}} .rv b{{color:var(--ink);font-weight:500}}
.rn{{color:var(--dim);font-size:11.5px;margin:-2px 4px 8px}}
.grid{{display:grid;grid-template-columns:repeat(auto-fill,minmax(400px,1fr));gap:8px}}
.panel{{background:var(--panel);border:1px solid var(--line);border-radius:3px;padding:6px 8px 4px}}
.ph{{display:flex;align-items:center;justify-content:space-between;margin-bottom:2px}} .pt{{font-size:12.5px;font-weight:500;color:var(--ink)}}
.info{{position:relative;display:inline-flex;align-items:center;justify-content:center;width:15px;height:15px;border:1px solid var(--dim);border-radius:50%;color:var(--dim);font:italic 600 10px Georgia,serif;cursor:help}}
.info .tip{{display:none;position:absolute;right:0;top:20px;z-index:5;width:340px;background:#24272d;border:1px solid #3d444c;border-radius:3px;padding:10px 12px;font:12px/1.45 Inter,-apple-system,sans-serif;color:var(--ink);box-shadow:0 6px 20px rgba(0,0,0,.5);white-space:normal}}
.info:hover .tip,.info:focus .tip{{display:block}} .tip .k{{color:var(--dim);font-size:10.5px;text-transform:uppercase;letter-spacing:.05em;display:inline-block;width:82px}} .tip b{{color:var(--hi)}}
svg.p{{width:100%;display:block}}
.ax{{font-size:9.5px;fill:#8e95a0}} .g{{stroke:#262a2f;stroke-width:1}}
.h{{fill-opacity:.16;stroke-width:1.3;stroke-linejoin:round}} .q50{{stroke-width:1.3}} .q95{{stroke-width:1;stroke-dasharray:3 3;stroke-opacity:.85}}
.lg{{font-size:10.5px;fill:#ccccdc}} .lv{{font-size:10px;fill:#8e95a0}} .lvv{{fill:#ccccdc}}
table{{border-collapse:collapse;width:100%;font-size:11.5px;background:var(--panel);border:1px solid var(--line)}} th{{text-align:left;color:var(--dim);font-weight:500;padding:6px 10px;border-bottom:1px solid var(--line)}} td{{padding:4px 10px;border-bottom:1px solid #22252a}}
.note{{color:var(--dim);font-size:11.5px;margin-top:10px}}
@media (max-width:700px){{.grid{{grid-template-columns:1fr}} .rv{{display:none}} .info .tip{{width:260px}}}}
</style></head><body>
<header><h1>{html.escape(a.title)}</h1>{chips}<span class="meta">{nruns} runs · {len(rows):,} samples{(' · ' + html.escape(a.model)) if a.model else ''}</span>
<span class="info" tabindex="0">i<span class="tip">{howto}</span></span></header>
<div class="stats">{''.join(f'<div class="stat"><div class="v">{html.escape(v)}</div><div class="l">{html.escape(l)}</div><div class="s">{html.escape(s)}</div></div>' for v, l, s in stats)}</div>
{''.join(rows_html)}
<details class="row" id="runs"><summary><span class="rt">Runs</span><span class="rs">{nruns} runs, {sealed} sealed · {fmt(walls[0]) if walls else '–'} to {fmt(walls[-1]) if walls else '–'} wall each</span></summary>
<table><tr><th>run</th><th>experiment</th><th>world</th><th>agents</th><th>wall</th><th>acts</th><th>calls</th></tr>{trs}</table></details>
{('<div class="note">' + html.escape(a.note) + '</div>') if a.note else ''}
</body></html>"""
    open(a.out, "w").write(page)
    print(f"wrote {a.out}: {nrows} rows, {npanels} panels, {nruns} runs, {len(rows):,} samples")


if __name__ == "__main__":
    main()
