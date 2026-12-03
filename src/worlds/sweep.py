"""Retired: `openswarm sweep` does this now (src/docs/WORLD_UX.md, slice 6). A thin shim kept for old callers.

    python3 src/worlds/sweep.py BASE.toml --vary KEY='[v1, v2]' --set KEY=v --out DIR

is `openswarm sweep BASE.toml --vary KEY='[v1, v2]' --set KEY=v --out DIR`: one spec per combination written
into DIR (which must not exist), every arm validated by the shared Rust resolver first, nothing written when
any arm is invalid. `openswarm sweep` also reads `[[sweep]]` tables from the spec, keeps seeds matched across
arms, and (without --out) runs or plays the arms and records them for `openswarm compare`.

Standard library only; it needs the `openswarm` binary (OPENSWARM_BIN, --resolver, or PATH).
"""

from __future__ import annotations

import argparse
import os
import shutil
import subprocess
import sys
from pathlib import Path


def variants(
    base: Path, vary: list[str], fixed: list[str], out: Path, resolver: str | None = None
) -> list[Path]:
    """The arm specs `openswarm sweep --out` wrote, in order; SystemExit with its refusal otherwise."""
    if out.exists():
        raise FileExistsError(out)
    binary = resolver or os.environ.get("OPENSWARM_BIN") or shutil.which("openswarm")
    if not binary:
        raise SystemExit("sweep needs openswarm: install it or pass --resolver /path/to/openswarm")
    argv = [binary, "sweep", str(base), "--out", str(out)]
    for v in vary:
        argv += ["--vary", v]
    for s in fixed:
        argv += ["--set", s]
    result = subprocess.run(argv, capture_output=True, text=True, timeout=120, check=False)
    if result.returncode:
        raise SystemExit(result.stderr.strip() or result.stdout.strip())
    return [Path(line) for line in result.stdout.splitlines() if line.endswith(".toml")]


def main(argv: list[str] | None = None) -> int:
    ap = argparse.ArgumentParser(description=(__doc__ or "").split("\n\n")[0])
    ap.add_argument("base", type=Path)
    ap.add_argument("--vary", action="append", default=[], metavar="KEY=JSON_LIST")
    ap.add_argument("--set", dest="fixed", action="append", default=[], metavar="KEY=JSON")
    ap.add_argument("--out", type=Path, required=True)
    ap.add_argument("--resolver", help="The openswarm binary")
    a = ap.parse_args(argv)
    for p in variants(a.base, a.vary, a.fixed, a.out, a.resolver):
        print(p)
    return 0


if __name__ == "__main__":
    sys.exit(main())
