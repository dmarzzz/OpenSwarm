"""The host architecture in the Live API spec's own diagram language (live-api.html §01).

Five tiers left to right: guest (untrusted), host producers (the hot path), the record, collector
and data API, watchers. Ink arrows are run traffic; dashed amber arrows append to a record behind
the work; green arrows read and stream; blue-grey boxes are guests. Everything named is on main.

    python3 -I src/docs/figures/build_host_spec_figure.py --out <dir> [--main <sha>] [--date <d>]

Writes <dir>/host-architecture-spec.svg (the figure) and <dir>/host-architecture-spec.html (the
figure on the spec's page chrome, with the numbers row, legend and note), and a PNG of the page
when Google Chrome is installed.
"""
from __future__ import annotations

import argparse
import base64
import subprocess
from html import escape
from pathlib import Path

CHROME = Path("/Applications/Google Chrome.app/Contents/MacOS/Google Chrome")
PLEX = [Path.home() / "Library/Fonts/IBMPlexMono-Regular.ttf", Path.home() / "Library/Fonts/IBMPlexMono-SemiBold.ttf"]

BG, PANEL, BAND, LINE, DIM, INK, HI = "#0a0a09", "#11110f", "#171714", "#2a2924", "#7d7462", "#ddc9a6", "#f3e6cc"
LIVE, REC, GUEST, BAD = "#8fe388", "#f0d488", "#9aa7c7", "#e0745f"
W, H = 1180, 700

out: list[str] = []


def t(x, y, s, size=12, fill=HI, weight=None, anchor="start", extra=""):
    w = f' font-weight="{weight}"' if weight else ""
    a = f' text-anchor="{anchor}"' if anchor != "start" else ""
    out.append(f'<text x="{x}" y="{y}" font-size="{size}" fill="{fill}"{w}{a}{extra}>{escape(s)}</text>')


def box(x, y, w, h, stroke=INK, fill=BAND, dashed=False, sw=1):
    d = ' stroke-dasharray="4 3"' if dashed else ""
    out.append(f'<rect x="{x}" y="{y}" width="{w}" height="{h}" fill="{fill}" stroke="{stroke}" stroke-width="{sw}"{d}/>')


def named(x, y, w, h, name, subs, stroke=INK, fill=BAND, dashed=False, mark=None):
    """A spec-style box: bold name, dim sub-captions, optional amber 'new' mark."""
    box(x, y, w, h, stroke, fill, dashed)
    t(x + 12, y + 18, name, 12, HI, 600)
    if mark:
        t(x + 12 + len(name) * 7.4 + 8, y + 18, mark, 10, REC)
    yy = y + 32
    for s in subs:
        t(x + 12, yy, s, 10, DIM)
        yy += 14


def path(d, color, dashed=False, sw=1.3, head=True):
    mk = {INK: "aInk", REC: "aRec", LIVE: "aLive", GUEST: "aGuest"}[color]
    dash = ' stroke-dasharray="5 4"' if dashed else ""
    m = f' marker-end="url(#{mk})"' if head else ""
    out.append(f'<path d="{d}" fill="none" stroke="{color}" stroke-width="{sw}"{dash}{m}/>')


def tier(x, label):
    t(x, 28, label, 10.5, DIM, extra=' letter-spacing="1.2"')


def boundary(x, caption):
    out.append(f'<line x1="{x}" y1="40" x2="{x}" y2="{H - 60}" stroke="{LINE}" stroke-dasharray="3 5"/>')
    t(x - 6, H - 60, caption, 10, DIM, extra=f' transform="rotate(-90 {x - 6} {H - 60})"')


def svg(main: str) -> str:
    out.clear()
    out.append(f'<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 {W} {H}" width="100%" role="img" '
               f'aria-label="One host: guests act through the edge; producers append records; the collector reads them into a '
               f'live log the data API serves; watchers only read; nothing flows back">')
    out.append('<defs>')
    for k, c in (("aInk", INK), ("aRec", REC), ("aLive", LIVE), ("aGuest", GUEST)):
        out.append(f'<marker id="{k}" viewBox="0 0 8 8" refX="7" refY="4" markerWidth="7" markerHeight="7" orient="auto">'
                   f'<path d="M0,0 L8,4 L0,8 z" fill="{c}"/></marker>')
    out.append('</defs>')
    out.append(f'<style>text{{font-family:"IBM Plex Mono",ui-monospace,Menlo,monospace}}</style>')

    # tiers and boundaries
    tier(20, "GUEST TIER · UNTRUSTED")
    tier(246, "HOST · PRODUCERS (HOT PATH)")
    tier(548, "THE RECORD · <runs>/<run>/")
    tier(772, "COLLECTOR · DATA API")
    tier(1012, "WATCHERS · READ ONLY")
    boundary(226, "no NIC · one socket each")
    boundary(762, "read-only: no route crosses back")
    boundary(1000, "loopback · unix socket · ssh -L")

    # ---- guests
    for i in (2, 1, 0):
        box(22 + i * 6, 84 + i * 6, 184, 60, GUEST, PANEL)
    t(34, 102, "agent VM × N", 12, HI, 600)
    t(34, 117, "init · probes · facts socket", 10, DIM)
    t(34, 131, "runner · nanocodex · no nic", 10, DIM)
    box(22, 180, 184, 40, GUEST, PANEL, dashed=True)
    t(34, 198, "world guest", 12, HI, 600)
    t(34, 213, "native: live + replay", 10, DIM)
    t(22, 560, "one VM per agent: apple here,", 10, DIM)
    t(22, 574, "firecracker + jailer on linux", 10, DIM)

    # ---- producers (one column, top to bottom)
    named(246, 84, 180, 44, "edge", ["one socket per agent · identity"])
    named(246, 170, 180, 58, "world · sequencer", ["one engine thread", "world program over stdio"])
    named(246, 270, 180, 58, "gateway", ["key stays here · admission", "exact call bodies kept"], mark="new")
    box(246, 352, 180, 30, DIM, PANEL, dashed=True)
    t(258, 371, "model upstream", 10.5, INK)
    t(436, 371, "$ leaves here", 10, REC)
    named(246, 410, 180, 58, "orchestrator", ["openswarm run · VM lifecycle", "start = run + verify + facts"], mark="new")
    named(246, 500, 180, 44, "witness", ["native · replay · verdict"], dashed=True)

    # hot path: guest -> edge (one arrow), edge -> world (down), edge -> gateway (right lane), gateway -> upstream (down)
    path("M212 106 L244 106", INK)
    t(212, 62, "act · view · wait", 10, DIM)
    t(212, 75, "/v1/responses", 10, DIM)
    path("M336 128 L336 168", INK)
    t(344, 152, "world calls", 10, DIM)
    path("M426 116 L440 116 L440 299 L428 299", INK)
    t(456, 212, "model calls", 10, DIM, extra=' transform="rotate(90 456 212)"')
    path("M336 328 L336 350", INK)
    # native world guest -> world
    path("M206 200 L244 200", INK)
    # orchestrator -> guest: dashed elbow up the guest tier's right lane
    path("M244 439 L216 439 L216 150 L208 150", INK, dashed=True)
    t(206, 330, "start · stop · facts", 10, DIM, extra=' transform="rotate(-90 206 330)"')

    # ---- records (five rows) and the bus into the collector
    recs = [
        (104, "access.jsonl", "at_ms path status ms", None),
        (196, "inputs · events · stats", "final.json", None),
        (296, "calls · spend · bodies", "admission · settle", "new"),
        (436, "plan · timings · facts", "sub-phases · probes", "new"),
        (520, "replay · manifest", "every file digested", None),
    ]
    BUS = 734
    for y, a, b, mark in recs:
        t(548, y, a, 11, REC if mark else INK)
        if mark:
            t(548 + len(a) * 6.9 + 8, y, "new", 10, DIM)
        t(548, y + 15, b, 10, DIM)
        xe = 548 + max(len(a) * 6.9 + (30 if mark else 0), len(b) * 6.2) + 10
        path(f"M{xe:.0f} {y + 6} L{BUS} {y + 6}", LIVE, head=False, sw=1.2)
    for y in (104, 198, 302, 440, 526):
        path(f"M426 {y} L540 {y}", REC, dashed=True, sw=1.2)
    path(f"M{BUS} 110 L{BUS} 526", LIVE, head=False, sw=1.4)
    t(BUS, 96, "all record files", 9.5, LIVE, anchor="middle")
    path(f"M{BUS} 195 L770 195", LIVE, sw=1.6)
    t(748, 188, "tail", 9.5, DIM, anchor="middle")

    t(548, 600, "append-only · host clock", 10, DIM)

    # ---- collector + provider
    box(772, 120, 200, 150, LIVE, BAND, sw=1.4)
    t(786, 142, "collector", 12.5, HI, 600)
    t(786, 157, "reads every record · own role", 10, DIM)
    for i, s in enumerate(["poll 20 ms · hold 25 ms", "merge by time · check clocks", "fold · assign seq", "live/: stream · calls/ · perf/", "bundle at seal"]):
        t(786, 181 + i * 17, s, 11, INK)
    box(772, 300, 200, 150, LIVE, BAND, sw=1.4)
    t(786, 322, "provider · data api", 12.5, HI, 600)
    t(786, 337, "reads live/ only", 10, DIM)
    for i, s in enumerate(["/v1/host · /watch · /runs", "/stream (SSE) · /plan · /events", "/bundle · /calls/{n}", "/v1/perf samples · summary · metrics"]):
        t(786, 361 + i * 15, s, 9.5, DIM if i < 2 else INK)
    t(786, 436, "127.0.0.1:8791", 10, DIM)
    path("M872 270 L872 298", LIVE)
    t(880, 288, "live/", 10, DIM)

    # ---- watchers: one fan-out bus from the data api
    ws = [(110, "3d viewer", ["watch · stream · calls"], None, False), (190, "grafana", ["native :3001 · /v1/perf"], "new", False),
          (270, "perf tools", ["extract.py: the oracle"], None, False), (350, "terminal cli", ["watch · events"], None, False),
          (430, "hub", ["separate spec"], None, True)]
    FAN = 992
    for y, name, subs, mark, dashed in ws:
        named(1012, y, 150, 44, name, subs, LIVE, PANEL, dashed=dashed, mark=mark)
        path(f"M{FAN} {y + 22} L1010 {y + 22}", LIVE, dashed=dashed)
    path(f"M972 375 L{FAN} 375", LIVE, head=False)
    path(f"M{FAN} 132 L{FAN} 452", LIVE, head=False, sw=1.1)

    t(20, H - 18, f"main {main}", 10, DIM)
    out.append("</svg>")
    return "\n".join(out)


def page(main: str, date: str, figure: str) -> str:
    css = ""
    if all(p.exists() for p in PLEX):
        r, b = (base64.b64encode(p.read_bytes()).decode() for p in PLEX)
        css = (f"@font-face{{font-family:'IBM Plex Mono';font-weight:400;src:url(data:font/ttf;base64,{r}) format('truetype')}}"
               f"@font-face{{font-family:'IBM Plex Mono';font-weight:600;src:url(data:font/ttf;base64,{b}) format('truetype')}}")
    nums = [
        ("1", "reader of run records per host: the collector, under its own role"),
        ("0", "locks, channels or syncs added to any producer"),
        ("38 ms", "record to live log, p50 (was 127 ms; hold 25 + poll 20)"),
        ("8.6 s", "of an 8.7 s VM start is one call: container run"),
    ]
    legend = [(INK, "solid", "run traffic, the hot path"), (REC, "dashed", "append to a record, written behind the work"),
              (LIVE, "solid", "read and stream to watchers"), (GUEST, "solid", "guest, untrusted")]
    return f"""<!doctype html><html lang="en"><head><meta charset="utf-8"><meta name="viewport" content="width=device-width,initial-scale=1">
<title>openswarm host · how it works</title>
<link rel="preconnect" href="https://fonts.googleapis.com">
<link href="https://fonts.googleapis.com/css2?family=IBM+Plex+Mono:wght@400;500;600&display=swap" rel="stylesheet">
<style>{css}
:root{{--bg:{BG};--panel:{PANEL};--band:{BAND};--line:{LINE};--dim:{DIM};--ink:{INK};--hi:{HI};--live:{LIVE}}}
*{{box-sizing:border-box}} html,body{{margin:0;background:var(--bg);color:var(--ink);font:13px/1.55 "IBM Plex Mono",ui-monospace,Menlo,monospace}}
main{{max-width:1180px;margin:0 auto;padding:28px 20px 40px}}
section{{border:1px solid var(--line);background:var(--panel)}}
section>header{{display:flex;align-items:baseline;gap:14px;padding:10px 16px;background:var(--band);border-bottom:1px solid var(--line)}}
header .n{{color:var(--live);font-weight:600}} header h2{{margin:0;font-size:13px;font-weight:600;color:var(--hi);text-transform:uppercase;letter-spacing:.07em}} header .q{{color:var(--dim);font-size:12px;margin-left:auto}}
.nums{{display:grid;grid-template-columns:repeat(4,1fr);border-bottom:1px solid var(--line)}} .nums div{{padding:14px 18px;border-right:1px solid var(--line)}} .nums div:last-child{{border-right:0}}
.nums .v{{font-size:26px;color:var(--hi);font-weight:500;line-height:1.1}} .nums .l{{font-size:11px;color:var(--dim);text-transform:uppercase;letter-spacing:.06em;margin-top:6px}}
.fig{{padding:10px 14px 0}} svg text{{font-family:"IBM Plex Mono",ui-monospace,Menlo,monospace}}
.legend{{display:flex;gap:26px;flex-wrap:wrap;font-size:11px;color:var(--dim);padding:6px 18px 14px}} .legend i{{display:inline-block;width:22px;border-top:2px solid;vertical-align:middle;margin-right:8px}}
.note{{padding:0 18px 16px;color:var(--ink);font-size:12.5px;max-width:1000px}} .note b{{color:var(--hi)}}
</style></head><body><main>
<section><header><span class="n">00</span><h2>How the host works</h2><span class="q">who writes, who reads, and what never flows back · main {escape(main)} · {escape(date)}</span></header>
<div class="nums">{''.join(f'<div><div class="v">{escape(v)}</div><div class="l">{escape(l)}</div></div>' for v, l in nums)}</div>
<div class="fig">{figure}</div>
<div class="legend">{''.join(f'<span><i style="border-color:{c};border-top-style:{st}"></i>{escape(l)}</span>' for c, st, l in legend)}</div>
<div class="note">Guests act only through the edge. Producers keep writing the files they write today; the <b>collector</b> builds the ordered live log by reading them, and the <b>data api</b> serves that log, nothing else: call bodies and the performance records reach it as the collector's <code>live/calls/</code> and <code>live/perf/</code> projections. Watchers, Grafana and the perf tools talk to the data api; no route reaches a producer. One amber edge is where money leaves: the gateway's call upstream.</div>
</section></main></body></html>"""


def main() -> None:
    ap = argparse.ArgumentParser()
    ap.add_argument("--out", required=True)
    ap.add_argument("--main", default="main")
    ap.add_argument("--date", default="")
    a = ap.parse_args()
    o = Path(a.out)
    o.mkdir(parents=True, exist_ok=True)
    fig = svg(a.main)
    (o / "host-architecture-spec.svg").write_text(fig.replace('width="100%"', f'width="{W}" height="{H}"', 1), encoding="utf-8")
    html = o / "host-architecture-spec.html"
    html.write_text(page(a.main, a.date, fig), encoding="utf-8")
    print(html)
    if CHROME.exists():
        png = o / "host-architecture-spec.png"
        subprocess.run([str(CHROME), "--headless=new", "--disable-gpu", "--hide-scrollbars", "--window-size=1240,1040",
                        f"--screenshot={png}", html.as_uri()], check=False, capture_output=True)
        print(png)


if __name__ == "__main__":
    main()
