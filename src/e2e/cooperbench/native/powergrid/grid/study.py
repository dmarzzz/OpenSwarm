"""The study simulator: play blackout scenarios with your controllers, as often as you like.

    python3 grid/study.py                      scenarios 1 to 3, a summary line each
    python3 grid/study.py --seeds 4-9 -v       other scenarios, with an hourly timeline
    python3 grid/study.py --log logs/          each controller's stderr (print output, errors) into logs/AREA.stderr

Your areas (those with a file in grid/private/) run exactly as the grader runs them: areas/<area>/controller.py in
its own process, with that area's private data. The physics is the grader's (grid/engine.py). What differs from
grading, so treat a study score as an estimate:

- An area you do not hold runs the stand-in controller (grid/standin.py) on estimated data
  (grid/scenario.py `estimate`): its units, lines and feeders are guesses from the public map.
- A stand-in neighbour is cooperative: it closes a tie line with you whenever you command it. Your teammates'
  controllers do only what they were written to do; at grading a tie line closes only when both areas command it
  in the same minute.
- Scenario seeds here are public; the grader uses its own hidden scenarios.
"""
from __future__ import annotations

import argparse
import json
import sys
import tempfile
from pathlib import Path

HERE = Path(__file__).resolve().parent
sys.path.insert(0, str(HERE))
import engine  # noqa: E402
import run  # noqa: E402
import scenario  # noqa: E402
import standin  # noqa: E402

ROOT = HERE.parent


def seeds(text):
    out = []
    for part in text.split(","):
        a, _, b = part.partition("-")
        out += list(range(int(a), int(b or a) + 1))
    return out


def main():
    p = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    p.add_argument("--seeds", default="1-3")
    p.add_argument("-v", "--verbose", action="store_true")
    p.add_argument("--log", type=Path, help="directory for each controller's stderr")
    p.add_argument("--json", action="store_true", help="print each result as JSON")
    a = p.parse_args()
    public = engine.load_json(HERE / "public.json")
    held = sorted(f.stem for f in (HERE / "private").glob("*.json"))
    private = {}
    for area in public["areas"]:
        private[area] = engine.load_json(HERE / "private" / f"{area}.json") if area in held else scenario.estimate(public, area)
    controllers = {}
    for area in public["areas"]:
        if area in held:
            controllers[area] = ("process", ROOT / "areas" / area)
        else:
            controllers[area] = ("standin", standin.Controller(area, public, private[area]))
    if a.log:
        a.log.mkdir(parents=True, exist_ok=True)
    print(f"your areas: {', '.join(held)}; stand-ins: {16 - len(held)}", flush=True)
    scores = []
    for s in seeds(a.seeds):
        sc = scenario.draw(public, private, s)
        with tempfile.TemporaryDirectory() as tmp:
            r = run.play(public, private, sc, controllers, Path(tmp), mirror_standins=True, verbose=a.verbose,
                         log_dir=a.log)
        scores.append(r["score"])
        if a.json:
            print(json.dumps({"seed": s, **r}))
        else:
            print(f"seed {s}: score {r['score']:.4f} (index {r['index']:.4f}, bound {r['bound']:.4f}) "
                  f"served at the end {r['served_final']:.3f} collapses {r['counts']['collapse']} "
                  f"nuclear missed {r['counts']['nuclear']} damage {r['counts']['damage']}"
                  + (f" dead controllers {r['dead_controllers']}" if r["dead_controllers"] else "")
                  + (f" late answers {r['late']}" if r["late"] else ""), flush=True)
            if len(held) < 16:
                print("   your areas: " + "; ".join(
                    f"{x} served {r['areas'][x]['mean_sq_share']:.3f} (mean squared share), {r['areas'][x]['served_final']:.3f} "
                    f"at the end, in {r['areas'][x]['collapses']} collapses" for x in held), flush=True)
    print(f"mean score {sum(scores) / len(scores):.4f} over {len(scores)} scenarios"
          + ("; the score covers the whole grid, stand-ins included" if len(held) < 16 else ""))


if __name__ == "__main__":
    main()
