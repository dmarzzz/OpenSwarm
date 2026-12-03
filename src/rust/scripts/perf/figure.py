#!/usr/bin/env python3
"""Small-multiples latency figure from extract.py samples, written as a PNG.

    python3 -I scripts/perf/figure.py samples.ndjson --out latency.png [--by experiment] [--width 2400]

One panel per component metric in ms (edge request_ms split by path). In a
panel each experiment (or --by group) is one row: its samples sorted and
drawn as an ECDF dot strip (x = value on a log-ms axis shared by every
panel, y within the row = rank / n), with a bone tick at the p50. Values at
or below the axis floor (0 ms requests) sit on the floor and are counted in
the panel header. Pure Python 3.9 stdlib: a tiny raster, a 5x9 bitmap font (5x7 plus descenders)
and a zlib + struct PNG writer.
"""
import argparse
import json
import math
import struct
import sys
import zlib

BG = (0, 0, 0)
BONE = (0xDD, 0xC9, 0xA6)
DIM = (0x7A, 0x6F, 0x5C)
GRID = (0x24, 0x22, 0x1D)
GREEN = (0x39, 0xFF, 0x7A)

ORDER = ["vm", "orchestrator", "collector", "gateway", "edge", "world", "run"]
METRIC_ORDER = ["start_ms", "boot_ms", "runner_start_ms", "guest_ready_ms", "host_ready_ms",
                "first_ready_to_open", "last_ready_to_open", "open_ms", "close_ms", "replay_ms",
                "seal_ms", "runner_exit_ms", "teardown_ms", "stopped_ms", "lag_p50_ms", "lag_max_ms",
                "admission_ms", "model_rtt_ms", "request_ms", "act_p50_ms", "act_p95_ms",
                "loop_lag_p95_ms", "wall_ms"]
LATENCY_UNITS = {"ms"}

# 5x7 glyphs (padded to 5x9 below), rows top to bottom, '#' on. Uppercase renders as lowercase.
GLYPHS = {
    "0": ".###.#...##..###.#.###..##...#.###.", "1": "..#...##....#....#....#....#...###.",
    "2": ".###.#...#....#...#...#...#...#####", "3": "####.....#....#.###.....#....#####.",
    "4": "...#...##..#.#.#..#.#####...#....#.", "5": "######....####.....#....##...#.###.",
    "6": "..##..#...#....####.#...##...#.###.", "7": "#####....#...#...#...#....#....#...",
    "8": ".###.#...##...#.###.#...##...#.###.", "9": ".###.#...##...#.####....#...#..##..",
    "a": "..........###.....#.#####...#.####", "b": "#....#....#.##.##..##...##...#####.",
    "c": "...........###.#....#....#...#.###.", "d": "....#....#.##.##..##...##...#.####",
    "e": "...........###.#...######.....###.", "f": "..##..#..#.#...###...#....#....#...",
    "g": ".....####.#...##...#.####....#.###.", "h": "#....#....#.##.##..##...##...##...#",
    "i": "..#.........##....#....#....#...###.", "j": "...#.......##....#....#.#..#..##..",
    "k": "#....#....#..#.#.#..##...#.#..#..#.", "l": ".##....#....#....#....#....#...###.",
    "m": "..........##.#.#.#.##.#.##...##...#", "n": "..........#.##.##..##...##...##...#",
    "o": "...........###.#...##...##...#.###.", "p": "..........####.#...#####.#....#....",
    "q": "...........##.##..##.####....#....#", "r": "..........#.##.##..##....#....#....",
    "s": "...........###.#.....###.....#####.", "t": ".#....#...###...#....#....#..#..##.",
    "u": "..........#...##...##...##..##.##.#", "v": "..........#...##...##...#.#.#...#..",
    "w": "..........#...##...##.#.##.#.#.#.#.", "x": "..........#...#.#.#...#...#.#.#...#",
    "y": "..........#...##...#.####....#.###.", "z": "..........#####...#...#...#...#####",
    " ": "." * 35, "_": "." * 30 + "#####", "-": "." * 15 + "#####" + "." * 15,
    ".": "." * 25 + ".##...##..", "/": "....#....#...#...#...#...#....#....",
    ":": ".....##...##.........##...##.......", "(": "...#...#...#....#....#.....#.....#.",
    ")": ".#.....#.....#....#....#...#...#...", "=": "..........#####.....#####..........",
    ",": "....................##....#...#....", "%": "##..###..#...#...#...#...#..###..##",
    "+": ".......#....#..#####..#....#.......", "|": "..#....#....#....#....#....#....#..",
    "[": ".###..#....#....#....#....#....###.", "]": ".###....#....#....#....#....#..###.",
    "?": ".###.#...#....#...#...#.........#..", ">": ".#.....#.....#.....#...#...#...#...",
    "<": "...#...#...#...#.....#.....#.....#.",
}
GLYPHS.update({
    "a": "".join(["....."] * 2 + [".###.", "....#", ".####", "#...#", ".####"]),
    "d": "".join(["....#"] * 2 + [".##.#", "#..##", "#...#", "#...#", ".####"]),
    "e": "".join(["....."] * 2 + [".###.", "#...#", "#####", "#....", ".###."]),
    "i": "".join(["..#..", "....."] + [".##.."] + ["..#.."] * 3 + [".###."]),
    "j": "".join(["...#.", ".....", "..##.", "...#.", "...#.", "#..#.", ".##.."]),
    ":": "".join([".....", ".##..", ".##..", ".....", ".##..", ".##..", "....."]),
})
# Two descender rows below the 7-row cell: every glyph is 5x9, and g, j, p, q, y use them.
GLYPHS = {k: v + "." * 10 for k, v in GLYPHS.items()}
_B = ["....."] * 2
GLYPHS.update({
    "g": "".join(_B + [".####", "#...#", "#...#", "#...#", ".####", "....#", ".###."]),
    "j": "".join(["...#.", ".....", "..##.", "...#.", "...#.", "...#.", "...#.", "#..#.", ".##.."]),
    "p": "".join(_B + ["####.", "#...#", "#...#", "#...#", "####.", "#....", "#...."]),
    "q": "".join(_B + [".####", "#...#", "#...#", "#...#", ".####", "....#", "....#"]),
    "y": "".join(_B + ["#...#", "#...#", "#...#", "#...#", ".####", "....#", ".###."]),
})
assert all(len(v) == 45 for v in GLYPHS.values())


class Canvas:
    def __init__(self, w, h, bg):
        self.w, self.h = w, h
        self.px = bytearray(bytes(bg) * (w * h))

    def put(self, x, y, c, a=1.0):
        if 0 <= x < self.w and 0 <= y < self.h:
            i = (y * self.w + x) * 3
            if a >= 1.0:
                self.px[i:i + 3] = bytes(c)
            else:
                p = self.px
                p[i] = int(p[i] + (c[0] - p[i]) * a)
                p[i + 1] = int(p[i + 1] + (c[1] - p[i + 1]) * a)
                p[i + 2] = int(p[i + 2] + (c[2] - p[i + 2]) * a)

    def rect(self, x0, y0, x1, y1, c, a=1.0):
        for y in range(max(0, int(y0)), min(self.h, int(y1))):
            for x in range(max(0, int(x0)), min(self.w, int(x1))):
                self.put(x, y, c, a)

    def dot(self, cx, cy, r, c, a):
        for dy in range(-int(r) - 1, int(r) + 2):
            for dx in range(-int(r) - 1, int(r) + 2):
                d = math.hypot(dx, dy)
                if d <= r + 0.5:
                    cov = min(1.0, r + 0.5 - d)
                    self.put(int(round(cx)) + dx, int(round(cy)) + dy, c, a * cov)

    def text(self, x, y, s, scale, c):
        for ch in s:
            g = GLYPHS.get(ch) or GLYPHS.get(ch.lower()) or GLYPHS["?"]
            for i, bit in enumerate(g):
                if bit == "#":
                    gx, gy = x + (i % 5) * scale, y + (i // 5) * scale
                    self.rect(gx, gy, gx + scale, gy + scale, c)
            x += 6 * scale

    def png(self, path):
        raw = bytearray()
        row = self.w * 3
        for y in range(self.h):
            raw.append(0)
            raw += self.px[y * row:(y + 1) * row]

        def chunk(tag, data):
            body = tag + data
            return struct.pack(">I", len(data)) + body + struct.pack(">I", zlib.crc32(body) & 0xFFFFFFFF)

        hdr = struct.pack(">IIBBBBB", self.w, self.h, 8, 2, 0, 0, 0)
        with open(path, "wb") as f:
            f.write(b"\x89PNG\r\n\x1a\n" + chunk(b"IHDR", hdr) + chunk(b"IDAT", zlib.compress(bytes(raw), 9))
                    + chunk(b"IEND", b""))


def text_w(s, scale):
    return len(s) * 6 * scale - scale


def tick_label(v):
    if v >= 1000:
        s = v / 1000
        return (f"{s:g}" + "s")
    return f"{v:g}"


def load(path, by):
    panels = {}
    groups = set()
    f = sys.stdin if path == "-" else open(path, encoding="utf-8")
    with f:
        for line in f:
            try:
                r = json.loads(line)
            except ValueError:
                continue
            if r.get("unit") not in LATENCY_UNITS or not isinstance(r.get("value"), (int, float)):
                continue
            comp, metric = r.get("component"), r.get("metric")
            path_ = r.get("path") if comp == "edge" else None
            g = str(r.get(by)) if r.get(by) is not None else "(none)"
            groups.add(g)
            panels.setdefault((comp, metric, path_), {}).setdefault(g, []).append(float(r["value"]))
    return panels, sorted(groups)


def order_key(k):
    comp, metric, path_ = k
    ci = ORDER.index(comp) if comp in ORDER else len(ORDER)
    mi = METRIC_ORDER.index(metric) if metric in METRIC_ORDER else len(METRIC_ORDER)
    return (ci, mi, metric or "", path_ or "")


def draw(panels, groups, out, width, by):
    keys = sorted(panels, key=order_key)
    if not keys:
        raise SystemExit("figure: no ms samples to draw")
    allv = [v for k in keys for vs in panels[k].values() for v in vs]
    pos = [v for v in allv if v > 0]
    lo = 10 ** math.floor(math.log10(min(pos))) if pos else 0.1
    lo = max(lo, 0.1)
    hi = 10 ** math.ceil(math.log10(max(pos))) if pos else 10.0
    if hi <= lo:
        hi = lo * 10

    cols = 3
    margin, gap = 48, 36
    pw = (width - 2 * margin - (cols - 1) * gap) // cols
    row_h, head_h, axis_h = 34, 64, 34
    ph = head_h + row_h * len(groups) + axis_h
    rows = math.ceil(len(keys) / cols)
    top = 150
    height = top + rows * (ph + gap) + margin
    cv = Canvas(width, height, BG)

    runs = sum(1 for _ in groups)
    cv.text(margin, 44, "openswarm latency, by " + by, 4, BONE)
    cv.text(margin, 92, f"{len(allv)} samples, {runs} groups, {len(keys)} panels. "
                        f"x: ms, log, shared by every panel. per row: samples sorted, y = rank/n, "
                        f"bone tick = p50", 2, DIM)

    label_w = 18 * 12 + 8
    n_w = 7 * 12 + 8
    for idx, k in enumerate(keys):
        comp, metric, path_ = k
        px0 = margin + (idx % cols) * (pw + gap)
        py0 = top + (idx // cols) * (ph + gap)
        dx0, dx1 = px0 + label_w, px0 + pw - n_w
        data = panels[k]
        n = sum(len(v) for v in data.values())
        floor_n = sum(1 for vs in data.values() for v in vs if v <= lo)
        title = f"{comp} {metric}" + (f" {path_}" if path_ else "")
        cv.text(px0, py0, title, 2, BONE)
        sub = f"n={n}, ms" + (f", {floor_n} at <= {tick_label(lo)} ms (on the floor)" if floor_n else "")
        cv.text(px0, py0 + 24, sub, 2, DIM)

        def xof(v):
            v = min(max(v, lo), hi)
            return dx0 + (math.log10(v) - math.log10(lo)) / (math.log10(hi) - math.log10(lo)) * (dx1 - dx0)

        y_rows = py0 + head_h
        y_axis = y_rows + row_h * len(groups)
        d = lo
        while d <= hi * 1.0001:
            x = int(round(xof(d)))
            cv.rect(x, y_rows - 4, x + 1, y_axis + 4, GRID)
            lab = tick_label(d)
            cv.text(int(x - text_w(lab, 2) / 2), y_axis + 10, lab, 2, DIM)
            d *= 10
        cv.rect(dx0, y_axis + 3, dx1 + 1, y_axis + 4, GRID)

        for gi, g in enumerate(groups):
            yb = y_rows + gi * row_h
            name = g if len(g) <= 18 else g[:17] + "~"
            cv.text(px0, yb + row_h // 2 - 7, name, 2, BONE if g in data else DIM)
            vs = sorted(data.get(g, []))
            if not vs:
                cv.text(dx1 + 8, yb + row_h // 2 - 7, "-", 2, DIM)
                continue
            m = len(vs)
            r, a = (3.2, 0.95) if m <= 20 else (2.2, 0.7) if m <= 200 else (1.8, 0.45)
            y_top, y_bot = yb + 5, yb + row_h - 6
            for i, v in enumerate(vs):
                frac = (i + 0.5) / m
                cv.dot(xof(v), y_bot - frac * (y_bot - y_top), r, GREEN, a)
            p50 = vs[max(1, math.ceil(0.5 * m)) - 1]
            x = int(round(xof(p50)))
            cv.rect(x - 1, yb + 2, x + 2, yb + row_h - 2, BONE)
            cv.text(dx1 + 8, yb + row_h // 2 - 7, f"{m}", 2, DIM)
    cv.png(out)
    return width, height, len(keys)


def main(argv):
    ap = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    ap.add_argument("samples")
    ap.add_argument("--out", required=True)
    ap.add_argument("--by", default="experiment")
    ap.add_argument("--width", type=int, default=2400)
    a = ap.parse_args(argv)
    if a.width < 1600:
        ap.error("--width must be at least 1600")
    panels, groups = load(a.samples, a.by)
    w, h, n = draw(panels, groups, a.out, a.width, a.by)
    print(f"figure: wrote {a.out} ({w}x{h}, {n} panels)", file=sys.stderr)
    return 0


if __name__ == "__main__":
    sys.exit(main(sys.argv[1:]))
