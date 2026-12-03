"""Prepare an isolated, silent layout preview; never mutate the owning film.

This is review source, not a rendered or narrated final deliverable. The input
audit supplies checked cells. Missing cells remain visibly pending. Preview
timings are estimated; final production requires regenerated voice and timing.
"""

import argparse
import ast
import hashlib
import json
from pathlib import Path
import shutil


TASKS = [
    ("pallets_click-2068", "Click /12"),
    ("pallets_jinja-1621", "Jinja /10"),
    ("samuelcolvin_dirty_equals-43", "Dirty /9"),
    ("dspy-8563", "DSPy A /6"),
    ("dspy-8635", "DSPy B /6"),
]
LABELS = {
    "G1": "Plain integrator 1", "G2": "Plain integrator 2",
    "G3": "Plain integrator 3", "L1": "Leading integrator",
    "M1": "Delegating integrator", "D1": "Self-dividing team",
    "W1": "Solo 1", "W2": "Solo 2", "W3": "Solo 3",
}


def read(path):
    return json.loads(path.read_text())


def checked_score(audit, tag, task):
    cells = [c for c in audit["cells"] if c["tag"] == tag and c["task"] == task]
    if len(cells) != 1:
        raise ValueError(f"Expected one declared cell: {tag}/{task}")
    cell = cells[0]
    if cell["selection"] != "unique":
        return None
    valid = [a for a in cell["attempts"] if not a["errors"] and a["score"] is not None]
    if len(valid) != 1:
        raise ValueError(f"Ambiguous accepted score: {tag}/{task}")
    return valid[0]["score"]


def prepare(source, output, audit_path, historical_path):
    here = Path(__file__).resolve().parent
    corrections = read(here / "film-corrections.json")
    original = source / "script.json"
    if hashlib.sha256(original.read_bytes()).hexdigest() != corrections["sourceSha256"]:
        raise ValueError("Owner script changed; review anchors before preparing a new copy")
    audit, historical = read(audit_path), read(historical_path)
    script = read(original)
    script["cover"]["inst"] = "OpenSwarm // CooperBench // coordination trials"
    script["cover"]["line"] = "43 features, 5 tasks. Messaging, leadership and task division."
    shots = {s["id"]: s for s in script["shots"]}
    changed_voice = set()
    for edit in corrections["replacements"]:
        target = shots[edit["shot"]]
        keys = edit["field"].split(".")
        for key in keys[:-1]:
            target = target[key]
        if target[keys[-1]] != edit["before"]:
            raise ValueError(f"Copy anchor changed: {edit['shot']}/{edit['field']}")
        target[keys[-1]] = edit["after"]
        if edit["field"] == "say":
            changed_voice.add(edit["shot"])
    followup = {"tasks": [{"task": t, "label": label} for t, label in TASKS], "rows": []}
    for tag, label in LABELS.items():
        origin = historical if tag in ("G1", "W1") else audit
        followup["rows"].append({"tag": tag, "label": label,
                                "scores": [checked_score(origin, tag, t) for t, _ in TASKS]})
    complete = all(score is not None for row in followup["rows"] for score in row["scores"])
    new = [
        {"id": "rteams", "say": "I also changed the instructions. One integrator was told to lead, another to assign work, and one team could divide the work itself. The table shows each task separately, alongside repeats of the plain integrator. These are prompt changes. Every team still had the same all-to-all messaging routes.",
         "screen": {"part": "new trials", "head": "Change the instructions. Keep each task visible.",
                    "notes": [("Measured features passing hidden tests. All 35 new cells checked."
                               if complete else "Measured features passing hidden tests. Pending cells have no score."),
                              "Same server sizes as before. Team response cap: 16,384 tokens."]}},
        {"id": "rsolo", "say": "I repeated the solo runs too. The newer solos could produce longer responses: sixty-four thousand tokens, compared with sixteen thousand for most of the first solo runs. That matters when interpreting a reversal. These are observed outcomes, with both repetition and a response limit change.",
         "screen": {"part": "solo repeats", "head": "Solo repeats also changed the response limit.",
                    "notes": ["New solos: 65,536 response tokens. Most first solos: 16,384.",
                              "The first dirty-equals solo already used 65,536. No pure repeat claim."]}},
        {"id": "rroles", "say": "Permission to divide the work is only part of the experiment. On Click, the self-dividing team proposed one central implementation, yet eleven submitted patches conflicted with it. The delegating integrator kept the original assignments. And higher-priority instructions still told workers to implement their assigned feature. A cleaner follow-up would align those instructions, then test a real hub where workers can message only the leader.",
         "screen": {"part": "what the agents did", "head": "Check the roles they actually followed.",
                    "rows": [["Self-dividing Click: one patch kept", "Eleven other submitted patches conflicted."],
                             ["Delegating Click: original assignments kept", "Permission to reassign did not demonstrate reassignment."],
                             ["Next: align role instructions, then test a hub", "Proposed follow-up. Restricted worker-to-worker routing is untested."]]}},
    ]
    at = next(i for i, s in enumerate(script["shots"]) if s["id"] == "s17")
    script["shots"][at:at] = new
    shots["s17"]["say"] = "The task matters. Messages and a clean merge did not guarantee working code. The integrator helped relative to the earlier team setups, while the solo comparison varied by task. The new trials separate leadership instructions from observed behavior. More matched repeats are needed before claiming a reliable advantage."
    shots["s17"]["screen"]["rows"] = [
        "Read the results task by task.", "A clean merge does not guarantee working features.",
        "Check observed roles, response limits and repetitions.", "Prompt leadership and restricted routing are separate tests.",
    ]
    shots["s17"]["screen"]["p1"] = "Measured on 2026-11-15 // historical batch plus new trials"
    shots["s17"]["screen"]["p2"] = "earlier results:"
    changed_voice.update(["s17", *[s["id"] for s in new]])
    output.mkdir(parents=True, exist_ok=False)
    names = ["build.py", "film.src.html", "data.json", "qr.svg", "vo.py", "mix.py", "record.mjs"]
    for name in names:
        shutil.copy2(source / name, output / name)
    (output / "script.json").write_text(json.dumps(script, indent=2) + "\n")
    (output / "followup.json").write_text(json.dumps(followup, indent=2) + "\n")
    build = (output / "build.py").read_text()
    profile = source.parents[2] / "notes/research/task-profile-v0.1.json"
    build = build.replace("(HERE.parents[2] / 'notes' / 'research' / 'task-profile-v0.1.json')", f"Path({str(profile)!r})")
    build = build.replace("NUM = numbers()", "NUM = numbers()\n    NUM['followup'] = json.loads((HERE / 'followup.json').read_text())")
    (output / "build.py").write_text(build)
    html = (output / "film.src.html").read_text()
    anchor = "/* s17: what to keep, sources, end card */"
    if html.count(anchor) != 1:
        raise ValueError("Film insertion anchor changed")
    html = html.replace(anchor, (here / "film-extension.js").read_text() + "\n" + anchor)
    html = html.replace("<title>can agents share one codebase?</title>",
                        "<title>Silent review preview: cooperation trials</title>")
    html = html.replace(
        "Film: four ways for AI agents to cooperate inside one software project, and how many features worked under each.",
        "Film: messaging, leadership and task division inside one software project, with results by task.",
    )
    # Count the retained patches; avoid depicting all twelve as the final product.
    old = "const wraps = Array.from({ length: 12 },"
    if html.count(old) != 1:
        raise ValueError("Trial-merge graphic anchor changed")
    html = html.replace(old, "const wraps = Array.from({ length: 10 },")
    (output / "film.src.html").write_text(html)
    (output / "preview.py").write_text('''"""Silent layout preview with estimated speech timings, not final narration."""
import build
def estimated():
    clips, t = {}, build.PREROLL
    for s in build.S['shots']:
        d = max(8, len(s['say'].split()) / 2.4)
        clips[s['id']] = {'s': t, 'd': d, 'a': t, 'b': t+d}
        t += d + 2.5
    return {'clips': clips, 'order': [s['id'] for s in build.S['shots']], 'E': t, 'duration': t+5}
build.timeline = estimated
build.build()
''')
    # These inputs are read by the copied builder and recorder outside its folder.
    # Parse only literal path declarations; never execute an owner's build script.
    constants = {}
    for node in ast.parse((source / "build.py").read_text()).body:
        if (isinstance(node, ast.Assign) and len(node.targets) == 1
                and isinstance(node.targets[0], ast.Name)
                and node.targets[0].id in {"KIT", "FONTS"}
                and isinstance(node.value, ast.Call)
                and isinstance(node.value.func, ast.Name)
                and node.value.func.id == "Path" and len(node.value.args) == 1):
            constants[node.targets[0].id] = Path(ast.literal_eval(node.value.args[0]))
    kit, fonts = constants["KIT"], constants["FONTS"]
    visual_inputs = [fonts, kit / "dist/tokens.css", kit / "marks/cube/cube-still.png",
                     kit / "marks/cube/cube-loop-alpha.webm"]
    inputs = [Path(__file__).resolve(), original, audit_path, historical_path, here / "film-corrections.json",
              here / "film-extension.js", profile, *[source / n for n in names], *visual_inputs]
    manifest = {"scope": "isolated silent preview; estimated timings; no final video",
                "changedVoiceClips": sorted(changed_voice),
                "pendingCells": sum(s is None for r in followup["rows"] for s in r["scores"]),
                "inputs": {str(p): hashlib.sha256(p.read_bytes()).hexdigest() for p in inputs}}
    (output / "review-manifest.json").write_text(json.dumps(manifest, indent=2) + "\n")
    print(json.dumps({"preview": str(output), "pendingCells": manifest["pendingCells"],
                      "changedVoiceClips": manifest["changedVoiceClips"]}))


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--source", type=Path, required=True)
    parser.add_argument("--output", type=Path, required=True)
    parser.add_argument("--audit", type=Path, required=True)
    parser.add_argument("--historical", type=Path, required=True)
    args = parser.parse_args()
    prepare(args.source.resolve(), args.output.resolve(), args.audit.resolve(), args.historical.resolve())
