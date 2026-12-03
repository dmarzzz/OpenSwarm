#!/usr/bin/env python3
"""Capture the quickstart's real output from a built `openswarm`, for the documentation's snippet blocks.

    python3 -I src/docs/snippets/capture.py BINARY            # writes src/docs/snippets/quickstart/*.txt
    python3 -I src/docs/snippets/capture.py BINARY --check    # exit 1 when a fresh capture differs
    python3 -I src/docs/snippets/capture.py --sync            # rewrite the pages' snippet blocks from the files

Runs, in a fresh temporary directory with an empty project state, exactly what the Quickstart page shows:
`new --from-lab mapnet-topo-stack-m1`, `params`, the knob edit, `check`, `play`, then prints the project's
files. Every output is written as it was observed, with two normalizations so the files are stable across
machines: the home directory is written as `~`, and the carried source tree's digest under `~/.cache/openswarm/
support/` (which changes with every commit) is written as `<digest>`. The `time:` line of `play` and the `openswarm`
version line of the lock change with every build, so `--check` ignores them; everything else must match.

src/docs/check.py then requires every `<!-- snippet: quickstart/NAME -->` block in the pages to equal the
file, so a page never shows output the binary did not produce. (Foundry's weekly command-output update, as a
check.)
"""

from __future__ import annotations

import os
import re
import subprocess
import sys
import tempfile
from pathlib import Path

HERE = Path(__file__).resolve().parent
OUT = HERE / "quickstart"
LAB = "mapnet-topo-stack-m1"
PROJECT = "road-trust"
EDIT_FROM = 'submitters = "leaders"}'
EDIT_TO = 'submitters = "leaders", inventedPenalty = 4}'
VOLATILE = re.compile(r"^(time: |\s*\"openswarm\": )")


def normalize(text: str, home: str) -> str:
    text = text.replace(home.rstrip("/"), "~")
    text = re.sub(r"(~/\.cache/openswarm/support/)[0-9a-f]{64}", r"\1<digest>", text)
    return text


def run(binary: str, args: list[str], cwd: Path, env: dict[str, str]) -> str:
    out = subprocess.run([binary, *args], cwd=cwd, env=env, capture_output=True, text=True, timeout=600)
    if out.returncode != 0:
        sys.exit(f"openswarm {' '.join(args)} failed ({out.returncode}):\n{out.stdout}\n{out.stderr}")
    return out.stdout + out.stderr


def capture(binary: str) -> dict[str, str]:
    home = os.path.expanduser("~")
    captured: dict[str, str] = {}
    with tempfile.TemporaryDirectory(prefix="osw-quickstart-") as tmp:
        work = Path(tmp)
        env = dict(os.environ)
        env.pop("OPENSWARM_DEV_ROOT", None)          # the quickstart is the installed binary, no checkout
        env["OPENSWARM_STATE_DIR"] = str(work / "state")
        env["OPENSWARM_CONFIG_DIR"] = str(work / "config")
        captured["new"] = run(binary, ["new", PROJECT, "--from-lab", LAB], work, env)
        project = work / PROJECT
        captured["params"] = run(binary, ["params"], project, env)
        spec = project / "openswarm.toml"
        text = spec.read_text()
        if EDIT_FROM not in text:
            sys.exit(f"the generated spec no longer contains {EDIT_FROM!r}; update capture.py and the Quickstart")
        spec.write_text(text.replace(EDIT_FROM, EDIT_TO, 1))
        captured["check"] = run(binary, ["check"], project, env)
        captured["play"] = run(binary, ["play"], project, env)
        captured["openswarm.toml"] = spec.read_text()
        captured["openswarm.lock"] = (project / "openswarm.lock").read_text()
        captured["params-after"] = "\n".join(
            line for line in run(binary, ["params"], project, env).splitlines() if "inventedPenalty" in line
        ) + "\n"
    return {k: normalize(v, home) for k, v in captured.items()}


def stable(text: str) -> str:
    return "\n".join(line for line in text.splitlines() if not VOLATILE.match(line))


SNIPPET = re.compile(r"(<!--\s*snippet:\s*([A-Za-z0-9_./-]+)\s*-->\s*\n```[^\n]*\n)(.*?)(^```)", re.M | re.S)


def sync(pages: list[Path]) -> int:
    """Rewrite every `<!-- snippet: NAME -->` block in the pages from src/docs/snippets/NAME.txt."""
    changed = 0
    for page in pages:
        text = page.read_text()

        def repl(m: re.Match) -> str:
            f = HERE / f"{m.group(2)}.txt"
            if not f.exists():
                sys.exit(f"{page}: snippet {m.group(2)} has no file {f}")
            return m.group(1) + f.read_text().rstrip("\n") + "\n" + m.group(4)

        new = SNIPPET.sub(repl, text)
        if new != text:
            page.write_text(new)
            changed += 1
            print(f"synced {page}")
    print(f"{changed} page(s) changed")
    return 0


def main(argv: list[str]) -> int:
    if len(argv) >= 2 and argv[1] == "--sync":
        docs = HERE.parent
        return sync(sorted(p for p in docs.rglob("*.md") if "legacy" not in p.parts))
    if len(argv) < 2:
        sys.exit(__doc__)
    fresh = capture(argv[1])
    if "--check" in argv:
        bad = []
        for name, text in fresh.items():
            f = OUT / f"{name}.txt"
            if not f.exists() or stable(f.read_text()) != stable(text):
                bad.append(name)
        if bad:
            print(f"stale quickstart snippets: {', '.join(bad)} (run capture.py without --check)", file=sys.stderr)
            return 1
        print("quickstart snippets current")
        return 0
    OUT.mkdir(parents=True, exist_ok=True)
    for name, text in fresh.items():
        (OUT / f"{name}.txt").write_text(text if text.endswith("\n") else text + "\n")
        print(f"wrote {OUT / name}.txt")
    return 0


if __name__ == "__main__":
    sys.exit(main(sys.argv))
