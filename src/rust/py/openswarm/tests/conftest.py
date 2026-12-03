"""Shared helpers: the lab's reference harness, when this machine has it.

The reference is the lab's `implementation/lab/harness` at the pinned commit
`1e29369b4a48934dd6d9d6c537dbccfbc2944ff2` (the source the worlds and the deterministic RNG were ported from).
It is found, in this order:

1. `OPENSWARM_LAB_HARNESS`: the harness directory, set explicitly. A harness that is present but is not the pinned
   revision FAILS the comparison tests (an explicit reference must be the right one; never a silent downgrade).
2. `<repository root>/src/_ref/lab-harness` (REF_DEFAULT): the lanes' conventional checkout, used when the
   variable is unset.

Without either, the comparison tests skip and say so. `OPENSWARM_REQUIRE_LAB=1` turns that skip into a failure, for
the parity gate that must not pass by absence.
"""

from __future__ import annotations

import hashlib
import os
import sys
from pathlib import Path
from types import ModuleType

import pytest

sys.dont_write_bytecode = (
    True  # a test run never leaves __pycache__ under src/ (the source gate hashes it) or in the reference
)

LAB_COMMIT = "1e29369b4a48934dd6d9d6c537dbccfbc2944ff2"
# sha256 of the files every comparison depends on, at LAB_COMMIT (tasks/ under the harness directory)
LAB_PINNED = {
    "tasks/det.py": "91d4d7f7b5c9f5602bdc04e04617ed25360e106b262e48d6353824097b70eb7c",
    "tasks/engine.py": "0533e5f1cf1c9e00073c79f8ecb3294206546dc0e5ba0ffa3cf709af80092d69",
    "tasks/channels.py": "df4ae79b047a2616899463b88a6ff9117a65a9f94b9f6df896b652c3c8da0ca0",
    "tasks/base.py": "ae6f9d0f4b7e83cd9cf05a0ed5fe2543f338958e04dfd9d6277f32fde70dfbbf",
    "tasks/market.py": "75b5108fa67e96dafb5cdbe5dc31e420514dc7df8fa6596869828f4eccb6d9b5",
    "tasks/scripted.py": "2fbcc672ac4e2f1e6329bac3009ef3358b307cb5c4de739b3a0ca142582d8479",
    "tasks/sites.py": "c4ad9ecd473ceacbf5d62a2acae040f03f704b4a610f684b4ba9afb7337e9b00",
    "tasks/jobs.py": "f2bc47ae92e8e8827d3e1142ce0cfead29abc8f3c12ed53c9b52718863c3b7d2",
    "tasks/recall.py": "74da3940628f9f063c31f24c5f6d02db4024ad2c8387d56b6e1ac1beb5719a90",
    "tasks/research.py": "571d2cb9b0ff20f0d6ed917a6b27712f4cdc190d96300d29048517e1066f232c",
    "tasks/research_margin.py": "2203234db756d0bb2780f518bc405320a987d20b63ffeea419bf0c018986d10e",
    "tasks/research_strategies.py": "d961c2e998c204af62bf91fb8ea56891f3fdc2a8558205aea1d6bbca3fb1e897",
}
REF_DEFAULT = Path(__file__).resolve().parents[4] / "_ref" / "lab-harness"


def lab_harness() -> Path | None:
    """The reference harness directory: `OPENSWARM_LAB_HARNESS`, else the lanes' `_ref/lab-harness`, else None."""
    env = os.environ.get("OPENSWARM_LAB_HARNESS")
    if env:
        return Path(env).expanduser().resolve()
    return REF_DEFAULT if (REF_DEFAULT / "tasks" / "det.py").is_file() else None


def lab_mismatches(harness: Path) -> list[str]:
    """Pinned files that are missing or differ from LAB_COMMIT, as `path: expected..., got ...` lines."""
    out = []
    for rel, want in LAB_PINNED.items():
        p = harness / rel
        if not p.is_file():
            out.append(f"{rel}: missing")
            continue
        got = hashlib.sha256(p.read_bytes()).hexdigest()
        if got != want:
            out.append(f"{rel}: expected sha256 {want[:12]}… (lab {LAB_COMMIT[:8]}), got {got[:12]}…")
    return out


def lab(module: str) -> ModuleType:
    """`tasks.<module>` from the lab's reference harness at LAB_COMMIT.

    Skips when no reference is available (fails instead under `OPENSWARM_REQUIRE_LAB=1`); fails when the reference
    that was named is not the pinned revision.
    """
    harness = lab_harness()
    if harness is None:
        why = (
            f"no lab reference: set OPENSWARM_LAB_HARNESS to the harness at {LAB_COMMIT[:8]}, "
            f"or check it out at {REF_DEFAULT}"
        )
        if os.environ.get("OPENSWARM_REQUIRE_LAB") == "1":
            pytest.fail(why)
        pytest.skip(why)
    bad = lab_mismatches(harness)
    if bad:
        pytest.fail(f"the lab reference at {harness} is not commit {LAB_COMMIT[:8]}:\n  " + "\n  ".join(bad))
    if str(harness) not in sys.path:
        sys.path.insert(0, str(harness))
    sys.dont_write_bytecode = True  # never leave __pycache__ in the reference (or under src/) from a test run
    return __import__(f"tasks.{module}", fromlist=[module])
