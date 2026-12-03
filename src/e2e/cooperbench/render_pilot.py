"""Render every completed pilot case without inferential error bars."""

from pathlib import Path
import argparse
import datetime
import hashlib
import json
import os


def main():
    parser = argparse.ArgumentParser()
    parser.add_argument("--data", type=Path, required=True)
    parser.add_argument("--brand", type=Path, required=True)
    parser.add_argument("--output", type=Path, required=True)
    args = parser.parse_args()
    args.output.mkdir()
    os.environ["MPLCONFIGDIR"] = str(args.output / "mpl-cache")
    import matplotlib

    matplotlib.use("Agg")
    import matplotlib.pyplot as plt
    import numpy as np
    from matplotlib.font_manager import FontProperties
    from matplotlib.colors import to_rgb
    from fontTools.ttLib import TTFont
    from fontTools.varLib.instancer import instantiateVariableFont

    def sha(p):
        return hashlib.sha256(p.read_bytes()).hexdigest()

    def pin(p):
        return {"path": str(p.resolve()), "sha256": sha(p)}

    source = json.loads(args.data.read_text())
    rows = source["rows"]
    assert len(rows) == 24 and {r["stage"] for r in rows} == {"calibration"}
    tokens = json.loads((args.brand / "dist/tokens.json").read_text())
    colors = tokens["sys"]["color"]
    canvas = tokens["format"]["figure"]["canvas"]
    W, H = canvas["width"], canvas["height"]
    assert W >= canvas["min-width"]
    font_file = args.brand / "fonts/Doto/Doto.ttf"
    font = TTFont(font_file)
    font = instantiateVariableFont(font, {"wght": 900}, inplace=False)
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
    # A subdued field uses the canonical brand roles; it never encodes data.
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

    text(90, 92, "cooperbench pilot", 44, font=display)
    dates = sorted(
        {
            datetime.datetime.fromisoformat(r["started_at_utc"])
            .astimezone(datetime.timezone.utc)
            .date()
            for r in rows
        }
    )
    assert len(dates) == 1, "Use an explicit date range if this input spans multiple UTC dates"
    text(
        90,
        157,
        f"24 RUNS // 6 TASK PAIRS // {dates[0].strftime('%d %b %Y').upper()} UTC // CALIBRATION",
        18,
        color=colors["amber"],
    )
    arms = ["solo100", "no-comm", "comm", "solo200"]
    xs = [785, 1090, 1395, 1700]
    headers = [
        ("solo", "100 actions"),
        ("two agents", "no messages"),
        ("two agents", "messages"),
        ("solo", "200 actions"),
    ]
    for x, arm, (first, second) in zip(xs, arms, headers):
        text(x, 235, first, 22, font=bold, ha="center")
        text(x, 274, second, 18, ha="center")
        passed = sum(r["joint_correct"] for r in rows if r["arm"] == arm)
        text(
            x,
            323,
            f"{passed}/6 joint",
            22,
            ha="center",
            color=colors["state"]["ok"] if passed else colors["ink"],
        )
    text(90, 290, "repository / task", 18)
    text(90, 323, "feature pair", 16, color=colors["dim"])
    names = {
        "dspy_task": "DSPy",
        "go_chi_task": "Go Chi",
        "pallets_click_task": "Click",
        "pallets_jinja_task": "Jinja",
        "pillow_task": "Pillow",
        "react_hook_form_task": "React Hook Form",
    }
    cases = sorted({r["case_index"] for r in rows})
    cells = []
    for i, index in enumerate(cases):
        y = 405 + i * 79
        a = next(r for r in rows if r["case_index"] == index)
        text(90, y - 10, f"{names[a['repository']]} / {a['task']}", 22, font=bold)
        text(90, y + 22, f"features {a['feature_1']} + {a['feature_2']}", 16, color=colors["dim"])
        ax.plot([90, 1820], [y + 43, y + 43], color=colors["dim"], alpha=0.22, lw=0.7)
        for x, arm in zip(xs, arms):
            r = next(r for r in rows if r["case_index"] == index and r["arm"] == arm)
            n = int(r["feature_1_correct"]) + int(r["feature_2_correct"])
            assert (n == 2) == r["joint_correct"]
            text(
                x,
                y,
                f"{n}/2",
                30,
                ha="center",
                font=bold,
                color=colors["state"]["ok"] if n == 2 else colors["ink"] if n else colors["dim"],
            )
            cells.append(
                {"case_index": index, "arm": arm, "features_passed": n, "run_id": r["run_id"]}
            )
    text(90, 895, "Paired conditions: 100 actions per agent.", 16)
    text(90, 935, "Cells: features passed. Joint: both features passed in the same run.", 16)
    text(90, 977, "Six calibration cases; no population estimate or confidence interval.", 16)
    text(90, 1017, "Measured in OpenSwarm // GPT-5.4 Nano (2026-03-17)", 16)
    mark = plt.imread(args.brand / "marks/cube/cube-still.png")
    size = 80
    ax.imshow(mark, extent=[W - 100 - size, W - 100, H - 40, H - 40 - size], zorder=5)
    fig.canvas.draw()
    renderer = fig.canvas.get_renderer()
    for t in texts:
        box = t.get_window_extent(renderer)
        assert box.x0 >= 0 and box.y0 >= 0 and box.x1 <= W and box.y1 <= H, (t.get_text(), str(box))
    for ext in ["png", "svg", "pdf"]:
        fig.savefig(args.output / f"pilot-outcomes.{ext}", dpi=100)
    plt.close(fig)
    alt = "A matrix shows six CooperBench calibration task pairs under four conditions. Solo with 100 actions and solo with 200 actions each solve both features in 2 of 6 cases, but on different task sets. Both two-agent conditions solve both features in 0 of 6 cases. Cells show individual feature pass counts out of 2. These are calibration observations, not a population estimate."
    caption = "The same six task pairs were run under four conditions using GPT-5.4 Nano (2026-03-17) through OpenSwarm. The 100-action solo and 200-action solo conditions each achieved joint correctness in two cases; the successful task sets differed. Both paired conditions achieved zero joint successes. Every cell is independently graded. These convenience calibration cases do not support a confirmatory effect estimate. The two-agent conditions allow 100 actions per agent; solo-200 is a separate aggregate-resource comparison."

    metadata = {
        "status": "Audited pilot figure; calibration only",
        "data": pin(args.data),
        "producer": pin(Path(__file__)),
        "brand_inputs": [
            pin(args.brand / "dist/tokens.json"),
            pin(font_file),
            pin(args.brand / "fonts/SpaceMono/SpaceMono-Regular.ttf"),
            pin(args.brand / "fonts/SpaceMono/SpaceMono-Bold.ttf"),
            pin(args.brand / "marks/cube/cube-still.png"),
        ],
        "canvas": {"width": W, "height": H},
        "all_text_inside_canvas": True,
        "cells": cells,
        "alt_text": alt,
        "caption": caption,
        "outputs": [pin(args.output / f"pilot-outcomes.{ext}") for ext in ["png", "svg", "pdf"]],
    }
    (args.output / "figure.json").write_text(json.dumps(metadata, indent=2) + "\n")
    print(json.dumps({"output": str(args.output), "cells": len(cells), "canvas": [W, H]}))


if __name__ == "__main__":
    main()
