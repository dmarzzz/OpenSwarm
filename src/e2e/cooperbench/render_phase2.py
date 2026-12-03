"""Render the phase 2 results figure: three arms, joint correctness, paired differences.

Inputs are the campaign analysis (`analyze_campaign.py` output) and the results
export it was computed from. Every number drawn is read from those files; the
script refuses to draw a model that is absent from both.

    python3 -B render_phase2.py --analysis analysis.json --results results.csv \
        --brand <BRAND_DIR> --output <NEW_DIR> [--model <id>] [--title "..."]
"""

from pathlib import Path
import argparse
import csv
import datetime
import hashlib
import json
import os

ARM_HEADERS = {
    "solo100": ("one agent", "both features"),
    "no-comm": ("two agents", "no messages"),
    "comm": ("two agents", "messages"),
}


def sha(path: Path) -> str:
    return hashlib.sha256(path.read_bytes()).hexdigest()


def pin(path: Path) -> dict:
    return {"path": str(path.resolve()), "sha256": sha(path)}


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--analysis", type=Path, required=True)
    parser.add_argument("--results", type=Path, required=True)
    parser.add_argument("--brand", type=Path, required=True)
    parser.add_argument("--output", type=Path, required=True)
    parser.add_argument("--model", default=None)
    parser.add_argument("--title", default="one agent or two?")
    parser.add_argument("--label", default=None, help="how the model is named on the figure")
    args = parser.parse_args()
    args.output.mkdir()
    os.environ["MPLCONFIGDIR"] = str(args.output / "mpl-cache")
    import matplotlib

    matplotlib.use("Agg")
    import matplotlib.pyplot as plt
    import numpy as np
    from matplotlib.colors import to_rgb
    from matplotlib.font_manager import FontProperties
    from fontTools.ttLib import TTFont
    from fontTools.varLib.instancer import instantiateVariableFont

    analysis = json.loads(args.analysis.read_text())
    models = analysis["models"]
    model = args.model or (next(iter(models)) if len(models) == 1 else None)
    if model not in models:
        raise SystemExit(f"model must be one of {sorted(models)}")
    block = models[model]
    arms = block["arms"]
    contrasts = {
        (c["outcome"], c["first"], c["second"]): c for c in block["contrasts"] if c.get("blocks")
    }
    with args.results.open(newline="") as handle:
        rows = [r for r in csv.DictReader(handle) if r["model"] == model]
    dates = sorted(
        {
            datetime.datetime.fromisoformat(r["started_at_utc"])
            .astimezone(datetime.timezone.utc)
            .date()
            for r in rows
        }
    )
    date_text = (
        dates[0].strftime("%d %b %Y").upper()
        if len(dates) == 1
        else f"{dates[0]:%d}–{dates[-1]:%d %b %Y}".upper()
    )
    label = args.label or model

    tokens = json.loads((args.brand / "dist/tokens.json").read_text())
    colors = tokens["sys"]["color"]
    canvas = tokens["format"]["figure"]["canvas"]
    W, H = canvas["width"], canvas["height"]
    assert W >= canvas["min-width"]
    font_file = args.brand / "fonts/Doto/Doto.ttf"
    font = instantiateVariableFont(TTFont(font_file), {"wght": 900}, inplace=False)
    font.save(args.output / "doto-900.ttf")
    display = FontProperties(fname=str(args.output / "doto-900.ttf"))
    mono = FontProperties(fname=str(args.brand / "fonts/SpaceMono/SpaceMono-Regular.ttf"))
    bold = FontProperties(fname=str(args.brand / "fonts/SpaceMono/SpaceMono-Bold.ttf"))
    plt.rcParams.update(
        {"svg.fonttype": "none", "pdf.fonttype": 42, "savefig.facecolor": colors["void"]}
    )
    fig = plt.figure(figsize=(W / 100, H / 100), dpi=100, facecolor=colors["void"])
    ax = fig.add_axes([0, 0, 1, 1])
    ax.set_xlim(0, W)
    ax.set_ylim(H, 0)
    ax.axis("off")
    y, x = np.mgrid[0:H:4, 0:W:4]
    rgb = np.zeros((*x.shape, 3))
    rgb[:] = to_rgb(colors["void"])
    for role, cx, cy, sx, sy, strength in [
        ("upper", 0, 0, 750, 550, 0.10),
        ("lower", W, H, 900, 600, 0.09),
        ("seam", W * 0.55, H * 0.5, 400, 700, 0.025),
        ("warm", W, 0, 500, 500, 0.02),
    ]:
        value = colors["field"][role]
        parts = value[value.index("(") + 1 : value.index(")")].split(",")
        color = np.array([float(v) / 255 for v in parts[:3]])
        weight = np.exp(-(((x - cx) / sx) ** 2) - ((y - cy) / sy) ** 2) * strength
        rgb = rgb * (1 - weight[:, :, None]) + color * weight[:, :, None]
    ax.imshow(rgb, extent=[0, W, H, 0], zorder=0)
    texts = []

    def text(x, y, value, size=20, color=None, font=None, ha="left"):
        artist = ax.text(
            x,
            y,
            value,
            fontsize=size,
            color=color or colors["ink"],
            fontproperties=font or mono,
            ha=ha,
            va="center",
            zorder=4,
        )
        texts.append(artist)
        return artist

    n_blocks = min(a["runs"] for a in arms.values())
    pools = block["pools"]
    text(90, 92, args.title, 44, font=display)
    text(
        90,
        157,
        f"{n_blocks} TASK PAIRS // {pools} BASE POOLS // {date_text} UTC // {label.upper()}",
        18,
        color=colors["amber"],
    )

    # Three columns: joint successes as a bar of tiles plus the count.
    xs = [90, 700, 1310]
    width = 520
    top = 250
    drawn = {}
    for x0, arm in zip(xs, ("solo100", "no-comm", "comm")):
        a = arms.get(arm)
        if a is None:
            continue
        first, second = ARM_HEADERS[arm]
        text(x0, top, first, 24, font=bold)
        text(x0, top + 36, second, 18, color=colors["dim"])
        k, n = a["joint_successes"], a["runs"]
        text(
            x0,
            top + 120,
            f"{k}",
            96,
            font=display,
            color=colors["state"]["ok"] if k else colors["ink"],
        )
        text(x0 + 150 if k < 10 else x0 + 215, top + 128, f"of {n} both features pass", 20)
        # tile strip: one tile per run, lit for joint success
        tiles = n
        gap = 6
        tw = (width - gap * (tiles - 1)) / tiles
        for i in range(tiles):
            lit = i < k
            ax.add_patch(
                plt.Rectangle(
                    (x0 + i * (tw + gap), top + 200),
                    tw,
                    26,
                    facecolor=colors["state"]["ok"] if lit else colors["void"],
                    edgecolor=colors["state"]["ok"] if lit else colors["dim"],
                    lw=1.2,
                    zorder=3,
                )
            )
        feats = a["individual_feature_successes"]
        text(x0, top + 262, f"{feats} of {2 * n} single features pass", 18, color=colors["dim"])
        if a["raw_conflicts"] is not None:
            text(
                x0,
                top + 296,
                f"{a['raw_conflicts']} of {a['conflict_denominator']} merges conflict",
                18,
                color=colors["amber"],
            )
        if arm == "comm":
            text(x0, top + 330, f"{a['messages_sent']} messages sent", 18, color=colors["dim"])
        drawn[arm] = {"joint": k, "runs": n, "features": feats, "conflicts": a["raw_conflicts"]}

    # Paired differences with cluster bootstrap intervals.
    y0 = 650
    text(90, y0, "paired differences, same task pairs", 24, font=bold)
    text(
        90,
        y0 + 36,
        "95% interval: bootstrap over base pools, no independence assumed",
        18,
        color=colors["dim"],
    )
    lines = [
        (("joint", "solo100", "comm"), "one agent minus two agents with messages"),
        (("joint", "solo100", "no-comm"), "one agent minus two agents, no messages"),
        (("joint", "comm", "no-comm"), "messages minus no messages, both features"),
        (("conflict", "comm", "no-comm"), "messages minus no messages, merge conflicts"),
    ]
    yy = y0 + 90
    for key, caption in lines:
        c = contrasts.get(key)
        if not c:
            continue
        ci = c["cluster_bootstrap_95"]
        text(90, yy, caption, 20)
        text(
            1010,
            yy,
            f"{c['mean_difference_points']:+.0f} pts",
            26,
            font=bold,
            color=colors["state"]["ok"]
            if c["mean_difference_points"] > 0 and key[0] == "joint"
            else colors["ink"],
            ha="right",
        )
        text(
            1050,
            yy,
            f"[{ci['low']:+.0f}, {ci['high']:+.0f}]  over {c['blocks']} pairs, {ci['clusters']} pools",
            20,
            color=colors["dim"],
        )
        drawn[f"{key[0]}:{key[1]}-{key[2]}"] = {
            "mean": c["mean_difference_points"],
            "ci": [ci["low"], ci["high"]],
            "blocks": c["blocks"],
        }
        yy += 48
    text(
        90,
        1000,
        "100 tool actions per agent. Independent grader, hidden tests, pinned CooperBench scorer.",
        16,
    )
    text(
        90,
        1034,
        "Measured in OpenSwarm. Cheap model, one run per pair per arm: exploratory, not a reproduction of the paper's numbers.",
        16,
    )
    mark = plt.imread(args.brand / "marks/cube/cube-still.png")
    size = 80
    ax.imshow(mark, extent=[W - 100 - size, W - 100, H - 40, H - 40 - size], zorder=5)
    fig.canvas.draw()
    renderer = fig.canvas.get_renderer()
    for t in texts:
        box = t.get_window_extent(renderer)
        assert box.x0 >= 0 and box.y0 >= 0 and box.x1 <= W and box.y1 <= H, (t.get_text(), str(box))
    for ext in ["png", "svg", "pdf"]:
        fig.savefig(args.output / f"phase2-outcomes.{ext}", dpi=100)
    plt.close(fig)
    solo = drawn.get("solo100", {})
    comm = drawn.get("comm", {})
    nocomm = drawn.get("no-comm", {})
    alt = (
        f"Three columns compare {n_blocks} CooperBench task pairs run with {label} through OpenSwarm. "
        f"One agent with both features passes both in {solo.get('joint')} of {solo.get('runs')} pairs; two agents without messages in "
        f"{nocomm.get('joint')} of {nocomm.get('runs')}; two agents with messages in {comm.get('joint')} of {comm.get('runs')}. "
        f"Merge conflicts: {nocomm.get('conflicts')} without messages, {comm.get('conflicts')} with messages. "
        "Below, paired differences with 95% cluster-bootstrap intervals over base pools."
    )
    metadata = {
        "status": "Phase 2 results figure",
        "model": model,
        "analysis": pin(args.analysis),
        "results": pin(args.results),
        "producer": pin(Path(__file__)),
        "brand_inputs": [
            pin(args.brand / "dist/tokens.json"),
            pin(font_file),
            pin(args.brand / "fonts/SpaceMono/SpaceMono-Regular.ttf"),
            pin(args.brand / "fonts/SpaceMono/SpaceMono-Bold.ttf"),
            pin(args.brand / "marks/cube/cube-still.png"),
        ],
        "canvas": {"width": W, "height": H},
        "drawn": drawn,
        "alt_text": alt,
        "outputs": [pin(args.output / f"phase2-outcomes.{ext}") for ext in ["png", "svg", "pdf"]],
    }
    (args.output / "figure.json").write_text(json.dumps(metadata, indent=2) + "\n")
    print(json.dumps({"output": str(args.output), "drawn": drawn}))


if __name__ == "__main__":
    main()
