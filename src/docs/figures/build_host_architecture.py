"""Render everything that lives on one OpenSwarm host as one figure.

Everything drawn here is read from main: bin/openswarm/src/run.rs (what the orchestrator spawns and
writes), the crates' module headers, guest/swarm-init, the record files of a real run, the Live API
spec (src/docs/specs/LIVE_API.md), src/ops/grafana and src/docs/DEPLOY.md. Boxes show containment.
Solid arrows are commands or data in motion; dashed arrows are reads. The one amber edge is where
money leaves the host: the gateway's TLS call to the model provider.

    python3 -I src/docs/figures/build_host_architecture.py --out <dir> [--main <sha>] [--date <d>]

Writes <dir>/host-architecture.svg (fonts and the mark embedded) and, when Google Chrome is
installed, the same as PNG.
"""
from __future__ import annotations

import argparse
import base64
import subprocess
from html import escape
from pathlib import Path

KIT = Path.home() / "brand-kit/brand"
CHROME = Path("/Applications/Google Chrome.app/Contents/MacOS/Google Chrome")

W = 3600
VOID = "#03050a"
INK = "#e8eaed"
DIM = "#7f8896"
BODY = "rgba(232,234,237,0.74)"
AMBER = "#f2b661"
ZIP = "#3cffe6"
LIFT1 = "rgba(232,234,237,0.04)"
LIFT2 = "rgba(232,234,237,0.07)"
EDGE = "rgba(232,234,237,0.22)"
MONO = "'Space Mono', ui-monospace, Menlo, monospace"
DISPLAY = "Doto, ui-monospace, Menlo, monospace"
CH = 0.62

under: list[str] = []
parts: list[str] = []
boxes: dict[str, tuple[float, float, float, float]] = {}


def b64(path: Path) -> str:
    return base64.b64encode(path.read_bytes()).decode()


def wrap(s: str, size: int, width: float) -> list[str]:
    cols = max(8, int(width / (size * CH)))
    out: list[str] = []
    for raw in s.split("\n"):
        line = ""
        for word in raw.split(" "):
            cand = word if not line else f"{line} {word}"
            if len(cand) <= cols:
                line = cand
            else:
                if line:
                    out.append(line)
                line = word
        out.append(line)
    return out


def text(x, y, s, size=24, fill=INK, weight=400, anchor="start", family=MONO, tracking=0.0, upper=False, into=None):
    if upper:
        s = s.upper()
    ls = f' letter-spacing="{tracking * size:.1f}"' if tracking else ""
    (parts if into is None else into).append(
        f'<text x="{x:.0f}" y="{y:.0f}" font-family="{family}" font-size="{size}" font-weight="{weight}" '
        f'fill="{fill}" text-anchor="{anchor}"{ls}>{escape(s)}</text>'
    )


def rect(x, y, w, h, fill=LIFT1, stroke=EDGE, r=6, sw=2.0, into=None):
    (parts if into is None else into).append(
        f'<rect x="{x:.0f}" y="{y:.0f}" width="{w:.0f}" height="{h:.0f}" rx="{r}" fill="{fill}" '
        f'stroke="{stroke}" stroke-width="{sw}"/>'
    )


def block(key, x, y, w, title, body, size=21, title_size=24, stroke=EDGE, fill=LIFT2, name_fill=INK):
    """A component box sized to its text: a bold name, a dim wrapped locator, then body lines."""
    name, _, sub = title.partition("   ")
    sub_lines = wrap(sub, size - 2, w - 40) if sub else []
    lines = [ln for raw in body for ln in wrap(raw, size, w - 40)]
    h = 20 + title_size + len(sub_lines) * (size + 5) + 12 + len(lines) * (size + 9) + 14
    rect(x, y, w, h, fill, stroke)
    text(x + 20, y + 20 + title_size, name, title_size, name_fill, 700)
    cy = y + 20 + title_size
    for ln in sub_lines:
        cy += size + 5
        text(x + 20, cy, ln, size - 2, DIM)
    cy += 12 + size
    for ln in lines:
        text(x + 20, cy, ln, size, BODY)
        cy += size + 9
    boxes[key] = (x, y, w, h)
    return y + h


def section(key, x, y, w, h, label):
    rect(x, y, w, h, LIFT1, EDGE, r=8, into=under)
    cols = int((w - 48) / (22 * (CH + 0.16)))
    ly = y + 42
    for ln in wrap(label.upper(), 1, cols * CH):
        text(x + 24, ly, ln, 22, DIM, upper=True, tracking=0.16, into=under)
        ly += 30
    boxes[key] = (x, y, w, h)


def column(x, y, w, items, gap=22, size=21, title_size=24):
    for key, title, body in items:
        y = block(key, x, y, w, title, body, size, title_size) + gap
    return y - gap


def halo(x, y, s, size, fill, anchor="middle"):
    tw = len(s) * size * CH + 16
    bx = x - tw / 2 if anchor == "middle" else (x - 8 if anchor == "start" else x - tw + 8)
    parts.append(f'<rect x="{bx:.0f}" y="{y - size - 2:.0f}" width="{tw:.0f}" height="{size + 10}" fill="{VOID}"/>')
    text(x, y, s, size, fill, anchor=anchor)


def arrow(d, color=INK, dashed=False, sw=2.5, head=True):
    dash = ' stroke-dasharray="10 8"' if dashed else ""
    mk = {INK: "ink", DIM: "dim", AMBER: "amber"}[color]
    m = f' marker-end="url(#{mk})"' if head else ""
    parts.append(f'<path d="{d}" fill="none" stroke="{color}" stroke-width="{sw}"{dash}{m}/>')


def right_of(key):
    x, y, w, h = boxes[key]
    return x + w, y + h / 2


def left_of(key):
    x, y, w, h = boxes[key]
    return x, y + h / 2


def h_edge(a, b, label, dashed=False, dy=0.0, color=None):
    x0, y0 = right_of(a)
    x1, _ = left_of(b)
    y = y0 + dy
    c = color or (DIM if dashed else INK)
    arrow(f"M {x0:.0f} {y:.0f} H {x1 - 3:.0f}", c, dashed)
    assert len(label) <= 17, label
    text((x0 + x1) / 2, y - 10, label, 18, INK if c == INK else DIM, anchor="middle")


def v_edge(a, b, label, dashed=False, dx=0.0, color=None):
    """From a's bottom to b's top at a's mid-x (+dx)."""
    ax, ay, aw, ah = boxes[a]
    bx, by, bw, bh = boxes[b]
    x = ax + aw / 2 + dx
    c = color or (DIM if dashed else INK)
    arrow(f"M {x:.0f} {ay + ah:.0f} V {by - 3:.0f}", c, dashed)
    halo(x + 14, ay + ah + 36, label, 19, INK if c == INK else DIM, "start")


def build(main: str, date: str) -> str:
    # ----------------------------------------------------------------- row A: one run on one host
    A_TOP = 250
    GUT = 160
    C1 = (80, 620)
    C2 = (C1[0] + C1[1] + GUT, 760)
    C3 = (C2[0] + C2[1] + GUT, 900)
    C4 = (C3[0] + C3[1] + GUT, W - 80 - (C3[0] + C3[1] + GUT))
    PAD = 24
    LBL = 66

    # ---- column 1: the orchestrator and the operator
    x, w = C1
    y1 = column(x + PAD, A_TOP + LBL, w - 2 * PAD, [
        ("operator", "operator   <runs>/host.json", [
            "hostId, name, profile dev | native, securityAccepted, sandbox kinds",
            "the provider serves it as /v1/host; a dev profile records call bodies",
        ]),
        ("orch", "orchestrator   openswarm run <spec.toml>   bin/openswarm", [
            "spec -> plan.json: world, agents, services, sandbox, image digest",
            "start permits bound starts in flight; one VM per agent",
            "spawns world, edge, gateway as host processes (services.jsonl, logs/); writes plan, facts, probes, timings",
            "guest facts over the facts socket: boot, probes, ready, episodes, done",
            "timings.jsonl: starting, start = run + verify + facts, facts.first, ready, open, close, replay, seal, record",
            "close: duration elapsed | every agent done | interrupt | host exit",
            "endgame stops every service and VM, then replays the run from its seed",
            "seal: manifest.json with every record file's digest, report.md",
        ]),
    ])

    # ---- column 2: the agent VMs
    x, w = C2
    g_top = A_TOP + LBL
    yg = column(x + PAD, g_top, w - 2 * PAD, [
        ("init", "swarm-init   guest/swarm-init   pid 1 in the VM", [
            "mounts, cgroup, seccomp; probes: no-tcp-out, no-dns, edge-rules, seccomp-on, no-userns",
            "facts socket /run/openswarm/facts.sock -> host: boot, ready, episode, log, done",
            "control: start, cancel; reaper; template wait (firecracker snapshots)",
        ]),
        ("runner", "runner + agent tools   guest/swarm", [
            "the episode loop: view -> think -> act, up to N episodes per agent",
            "world calls over the edge socket mounted at /var/host-services/ssh-auth.sock",
        ]),
        ("client", "agent client   nanocodex", [
            "the model-calling agent; POST /v1/responses through the edge, never a key in the guest",
            "local tool use inside the VM (the jobs world's compute tasks run here)",
        ]),
    ], size=20, title_size=23)
    G_BOT = yg + PAD
    section("guests", x, A_TOP, w, G_BOT - A_TOP,
            "agent vms // one per agent")

    # ---- column 3: host services
    x, w = C3
    ys = column(x + PAD, A_TOP + LBL, w - 2 * PAD, [
        ("edge", "edge   crates/openswarm-edge", [
            "owns agent identity: bound to the socket, numbers agents; never from guest headers",
            "/world/act view wait rules messages -> world; /v1/responses -> gateway",
            "per-agent request limits; access.jsonl: at_ms, path, status, ms, bytes",
        ]),
        ("world", "world   crates/openswarm-world + world-transport", [
            "one sequencer thread owns input order and time: inputs.jsonl, events.jsonl",
            "world program as a subprocess over bounded stdio (python sdk: commons, jobs, market...)",
            "waits (long polls), stats.jsonl every 2 s: act p50/p95, loop lag, rates; final.json",
        ]),
        ("gateway", "gateway   crates/openswarm-gateway", [
            "the only process holding the provider key (key_file, 0600)",
            "admission: ledger.jsonl + ledger.lock, calls.jsonl dispatched; rpm; refusals",
            "spend.jsonl per settled call: tokens, usd, ms; bodies.jsonl: request + reply verbatim",
        ]),
    ], size=20, title_size=23)
    S_BOT = ys + PAD
    section("services", x, A_TOP, w, S_BOT - A_TOP, "host services // per run, loopback + unix sockets")

    # ---- column 4: the record
    x, w = C4
    yr = column(x + PAD, A_TOP + LBL, w - 2 * PAD, [
        ("plan", "plan and config   plan.json config.json spec.toml edge.json world.json gateway.json", [
            "what was asked and what was resolved: image digest, host, services, recordBodies",
        ]),
        ("rec", "the run's record   append-only jsonl, host clock", [
            "inputs.jsonl events.jsonl stats.jsonl (world)   access.jsonl (edge)",
            "ledger.jsonl calls.jsonl spend.jsonl bodies.jsonl (gateway)",
            "facts.jsonl probes.jsonl timings.jsonl services.jsonl (orchestrator)",
        ]),
        ("seal", "the seal   replay.json final.json manifest.json report.md ledger.json", [
            "replay must match every event and the final state; the manifest digests every file above",
            "a run is ok only if nothing failed and the seal succeeded",
        ]),
        ("live", "live/   written by the collector, never by a service", [
            "stream.jsonl (seq) cursor.json row.json snapshot.json metrics.jsonl",
        ]),
    ], size=20, title_size=23)
    R_BOT = yr + PAD
    section("record", x, A_TOP, w, R_BOT - A_TOP, "the record // <runs>/<run>/")

    A_BOT = max(y1 + PAD, G_BOT, S_BOT, R_BOT)
    section("orchestrator", C1[0], A_TOP, C1[1], A_BOT - A_TOP, "one run // openswarm run")
    for k in ("guests", "services", "record"):
        bx, by, bw, bh = boxes[k]
        boxes[k] = (bx, by, bw, A_BOT - A_TOP)
    section("guests", C2[0], A_TOP, C2[1], A_BOT - A_TOP,
            "agent vms // one per agent")
    section("services", C3[0], A_TOP, C3[1], A_BOT - A_TOP, "host services // per run, loopback + unix sockets")
    section("record", C4[0], A_TOP, C4[1], A_BOT - A_TOP, "the record // <runs>/<run>/")

    # ---- model provider, outside, right of the gateway
    # drawn as a box floating under the services column's bottom edge is not possible; put it inside column 3's band
    # below the gateway, amber.
    gx, gy, gw, gh = boxes["gateway"]
    prov_y = gy + gh + 40
    prov_lines = wrap("TLS from the gateway only. money leaves here. a refused call never leaves; a settled one is in spend.jsonl.", 19, gw - 40)
    ph = 76 + len(prov_lines) * 27
    if prov_y + ph + PAD > A_BOT:
        A_BOT = prov_y + ph + PAD
    rect(gx, prov_y, gw, ph, "rgba(242,182,97,0.08)", AMBER, sw=2.5)
    text(gx + 20, prov_y + 42, "model provider   remote, gpt-6-luna", 23, AMBER, 700)
    for i, ln in enumerate(prov_lines):
        text(gx + 20, prov_y + 76 + i * 27, ln, 19, BODY)
    boxes["provider"] = (gx, prov_y, gw, ph)
    arrow(f"M {gx + gw / 2:.0f} {gy + gh:.0f} V {prov_y - 3:.0f}", AMBER, sw=3.5)
    text(gx + gw / 2 + 16, (gy + gh + prov_y) / 2 + 8, "$", 24, AMBER, 700)

    # ---- row A edges
    h_edge("orch", "init", "starts the VM", dy=-120)
    h_edge("orch", "init", "facts", dashed=True, dy=-80)
    h_edge("runner", "edge", "act view wait", dy=-30)
    h_edge("client", "edge", "/v1/responses", dy=0)
    # edge -> world and edge -> gateway inside column 3
    ex, ey, ew, eh = boxes["edge"]
    wx, wy, ww, wh = boxes["world"]
    arrow(f"M {ex + ew / 2:.0f} {ey + eh:.0f} V {wy - 3:.0f}", INK)
    halo(ex + ew / 2 + 14, ey + eh + 26, "world calls", 18, INK, "start")
    # edge -> gateway: down the section's left margin, past the world
    mx = ex - 12
    arrow(f"M {ex:.0f} {ey + eh - 24:.0f} H {mx:.0f} V {gy + 40:.0f} H {ex - 3:.0f}", INK)
    halo(mx - 6, (ey + eh + gy) / 2, "model calls", 18, INK, "end")
    # services -> record (writes)
    h_edge("edge", "rec", "access.jsonl", dy=0)
    h_edge("world", "rec", "inputs, events", dy=-20)
    h_edge("gateway", "rec", "ledger, spend", dy=-20)

    # ----------------------------------------------------------------- row B: the read side
    B_TOP = A_BOT + 110
    b_top = B_TOP + LBL
    B1 = (80, 760)
    B2 = (B1[0] + B1[1] + 120, 900)
    B3 = (B2[0] + B2[1] + 120, 760)
    B4 = (B3[0] + B3[1] + 120, W - 80 - (B3[0] + B3[1] + 120))

    x, w = B1
    yc = column(x + PAD, b_top, w - 2 * PAD, [
        ("collector", "collector   openswarm collector <run>   crates/openswarm-collector", [
            "polls the record every 20 ms, merges every file by source time with a 25 ms hold",
            "normalizes to openswarm.events/1, folds the hot kinds, assigns seq",
            "writes live/: stream.jsonl, cursor.json, row.json, snapshot.json, metrics.jsonl (its own lag)",
            "a sealed run is rebuilt in one pass; live: false runs are dark until sealed",
        ]),
    ], size=20, title_size=23)

    x, w = B2
    yp = column(x + PAD, b_top, w - 2 * PAD, [
        ("api", "live api   openswarm provider --runs <runs> --bind 127.0.0.1:8791   crates/openswarm-provider", [
            "GET /v1/host  /v1/watch (SSE rows)  /v1/runs/{rid}  /plan  /events?since=  /stream (SSE, Last-Event-ID)",
            "/bundle (ustar of the record)  /calls/{call} (a model call's exact request and reply)",
            "/v1/perf/samples summary metrics: every latency in the records, across runs; extract.py is its oracle",
            "read-only; serves what the collector wrote plus the record files; lag measured from appendedAt",
        ]),
    ], size=20, title_size=23)

    x, w = B3
    yv = column(x + PAD, b_top, w - 2 * PAD, [
        ("viewer", "viewer   ~/openswarm-viz   osviz.py serve --api http://127.0.0.1:8791", [
            "one 3d page and one plain page on the same state; an agent's card opens its calls",
            "its conformance oracle checks the provider against the spec (1,342+ checks)",
        ]),
        ("grafana", "grafana   src/ops/grafana   native, 127.0.0.1:3001", [
            "one datasource: the live api's /v1/perf, nothing else reachable; no loki, no alloy, no copy",
            "the board is generated from the same metric cards as the static report",
        ]),
    ], size=20, title_size=23)

    x, w = B4
    yt = column(x + PAD, b_top, w - 2 * PAD, [
        ("perf", "perf tools   src/rust/scripts/perf", [
            "matrix.sh: n identical runs, collector attached; extract.py -> samples.ndjson (the oracle for /v1/perf)",
            "summarize.py, report.py -> src/reports/<dataset>/ : a sealed board of distributions",
        ]),
    ], size=20, title_size=23)

    B_BOT = max(yc, yp, yv, yt) + PAD
    section("read1", B1[0], B_TOP, B1[1], B_BOT - B_TOP, "builds the live log")
    section("read2", B2[0], B_TOP, B2[1], B_BOT - B_TOP, "the data api // one reader for everything")
    section("read3", B3[0], B_TOP, B3[1], B_BOT - B_TOP, "viewers")
    section("read4", B4[0], B_TOP, B4[1], B_BOT - B_TOP, "offline reports")

    # row B edges
    h_edge("collector", "api", "live/", dashed=True, dy=0)
    h_edge("api", "viewer", "/v1 over http", dashed=True, dy=-20)
    h_edge("api", "grafana", "/v1/perf", dashed=True, dy=40)
    # record -> collector / api / perf (reads)
    rx, ry, rw, rh = boxes["record"]
    cx = boxes["collector"][0] + boxes["collector"][2] / 2
    arrow(f"M {rx + 80:.0f} {A_BOT:.0f} V {A_BOT + 50:.0f} H {cx:.0f} V {B_TOP - 3:.0f}", DIM, dashed=True)
    halo(cx + 14, A_BOT + 80, "reads the record files", 19, DIM, "start")
    tx = boxes["perf"][0] + boxes["perf"][2] / 2
    arrow(f"M {rx + rw - 80:.0f} {A_BOT:.0f} V {B_TOP - 3:.0f}", DIM, dashed=True)
    halo(rx + rw - 66, A_BOT + 80, "reads sealed runs", 19, DIM, "start")

    # ----------------------------------------------------------------- row C: a linux host you bring
    C_TOP = B_BOT + 110
    c_top = C_TOP + LBL
    D1 = (80, 1100)
    D2 = (D1[0] + D1[1] + 120, 1100)
    D3 = (D2[0] + D2[1] + 120, W - 80 - (D2[0] + D2[1] + 120))

    x, w = D1
    yk = column(x + PAD, c_top, w - 2 * PAD, [
        ("kit", "native kit   openswarm-host build-kit   src/host, src/docs/NATIVE_KITS.md", [
            "one committed ref -> x86_64 host binaries (openswarm, Witness, lifecycle helper)",
            "pinned firecracker + jailer + kernel; agent and world drives from the nix flake (src/rust/nix)",
            "registration.toml from the reviewed profile; kit pack + kit verify; every hash checked locally",
        ]),
    ], size=20, title_size=23)
    x, w = D2
    yh = column(x + PAD, c_top, w - 2 * PAD, [
        ("hostwf", "deploy   openswarm-host setup | run | view | export | close   src/docs/DEPLOY.md", [
            "an x86_64 linux host with /dev/kvm, root over ssh, host key pinned; you create, pay for and destroy it",
            "registers the run, runs it under firecracker, exports and verifies the evidence",
            "Witness: an independent verifier whose verdict is bound into the seal",
        ]),
    ], size=20, title_size=23)
    x, w = D3
    yn = column(x + PAD, c_top, w - 2 * PAD, [
        ("native", "native live path   roadmap R10 N1..N5", [
            "receipts gain at_ms; public/ projections of plan, lifecycle, world events, calls",
            "collector and provider read public/ and the built log only; bundle from public/",
            "then this whole read side runs on that host and the viewer points at its /v1",
        ]),
    ], size=20, title_size=23)
    C_BOT = max(yk, yh, yn) + PAD
    section("deploy1", D1[0], C_TOP, D1[1], C_BOT - C_TOP, "the same host, built as a kit")
    section("deploy2", D2[0], C_TOP, D2[1], C_BOT - C_TOP, "on a linux/kvm host you bring")
    section("deploy3", D3[0], C_TOP, D3[1], C_BOT - C_TOP, "what is still to land before the read side runs there")
    h_edge("kit", "hostwf", "kit + spec", dy=0)
    h_edge("hostwf", "native", "", dashed=True, dy=0)

    # ----------------------------------------------------------------- frame
    H = C_BOT + 240
    css = (
        f"@font-face{{font-family:'Doto';font-weight:100 900;src:url(data:font/ttf;base64,{b64(KIT / 'fonts/Doto/Doto.ttf')}) format('truetype');}}"
        f"@font-face{{font-family:'Space Mono';font-weight:400;src:url(data:font/ttf;base64,{b64(KIT / 'fonts/SpaceMono/SpaceMono-Regular.ttf')}) format('truetype');}}"
        f"@font-face{{font-family:'Space Mono';font-weight:700;src:url(data:font/ttf;base64,{b64(KIT / 'fonts/SpaceMono/SpaceMono-Bold.ttf')}) format('truetype');}}"
    )
    head = [
        f'<svg xmlns="http://www.w3.org/2000/svg" xmlns:xlink="http://www.w3.org/1999/xlink" width="{W}" height="{H}" '
        f'viewBox="0 0 {W} {H}" role="img" aria-labelledby="t d">',
        '<title id="t">openswarm host architecture</title>',
        '<desc id="d">Everything that lives on one OpenSwarm host for one run: the orchestrator and the operator file, '
        'one VM per agent with its init, runner and model-calling client, the host services (edge, world, gateway) '
        'and the record they write, the one amber edge to the model provider, the read side (collector, live API, '
        'viewer, grafana, perf tools) that only reads, and the same host built as a native kit for a Linux/KVM '
        'machine you bring.</desc>',
        "<defs>", f"<style>{css}</style>",
    ]
    for key, color in (("ink", INK), ("dim", DIM), ("amber", AMBER)):
        head.append(
            f'<marker id="{key}" viewBox="0 0 10 10" refX="9" refY="5" markerWidth="7" markerHeight="7" '
            f'orient="auto-start-reverse"><path d="M 0 0 L 10 5 L 0 10 z" fill="{color}"/></marker>'
        )
    head.append("</defs>")
    head.append(f'<rect width="{W}" height="{H}" fill="{VOID}"/>')
    head.append(f'<rect x="40" y="120" width="2" height="{H - 240}" fill="{ZIP}" opacity="0.9"/>')
    title: list[str] = []
    text(80, 136, "openswarm host", 88, INK, 900, family=DISPLAY, into=title)
    text(80, 190, f"main {main} // {date} // one host, one run, one record // apple vms on this mac, firecracker on linux",
         22, DIM, upper=True, tracking=0.16, into=title)
    tail: list[str] = []
    text(80, H - 70, "solid: command or data in motion   //   dashed: read   //   amber: money leaves", 20, DIM,
         upper=True, tracking=0.12, into=tail)
    mark = KIT / "marks/cube/cube-still.png"
    size = 150
    tail.append(
        f'<image x="{W - 100 - size}" y="{H - 40 - size}" width="{size}" height="{size}" '
        f'xlink:href="data:image/png;base64,{b64(mark)}"/>'
    )
    tail.append("</svg>")
    return "\n".join(head + title + under + parts + tail)


def main() -> None:
    ap = argparse.ArgumentParser()
    ap.add_argument("--out", required=True)
    ap.add_argument("--main", default="main")
    ap.add_argument("--date", default="")
    a = ap.parse_args()
    out = Path(a.out)
    out.mkdir(parents=True, exist_ok=True)
    svg = out / "host-architecture.svg"
    svg.write_text(build(a.main, a.date), encoding="utf-8")
    print(svg)
    if CHROME.exists():
        import re
        h = int(re.search(r'height="(\d+)"', svg.read_text()).group(1))
        png = out / "host-architecture.png"
        subprocess.run(
            [str(CHROME), "--headless=new", "--disable-gpu", "--hide-scrollbars", f"--window-size={W},{h}",
             f"--screenshot={png}", svg.as_uri()],
            check=True, capture_output=True,
        )
        print(png)


if __name__ == "__main__":
    main()
