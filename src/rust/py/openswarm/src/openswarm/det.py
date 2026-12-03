"""A small deterministic random source that is the same on every Python version (sha256 in counter mode).

Byte for byte the lab's `tasks/det.py`, so a seed reproduces a lab game. The standard library's helpers have changed
between versions; a replay on another machine must draw the same numbers.
"""

from __future__ import annotations

import hashlib
from collections.abc import Sequence
from typing import TypeVar

T = TypeVar("T")


class Rng:
    def __init__(self, *seed: object) -> None:
        self.key = ":".join(str(s) for s in seed).encode()
        self.n = 0

    def bits(self) -> int:
        """64 fresh bits."""
        self.n += 1
        return int.from_bytes(hashlib.sha256(self.key + b"#%d" % self.n).digest()[:8], "big")

    def below(self, n: int) -> int:
        """A whole number in [0, n)."""
        if n <= 1:
            return 0
        limit = (1 << 64) - ((1 << 64) % n)
        while True:
            v = self.bits()
            if v < limit:
                return v % n

    def between(self, lo: int, hi: int) -> int:
        """A whole number in [lo, hi]."""
        return lo + self.below(hi - lo + 1)

    def chance(self, per_thousand: int) -> bool:
        return self.below(1000) < per_thousand

    def pick(self, items: Sequence[T]) -> T:
        return items[self.below(len(items))]

    def shuffle(self, items: Sequence[T]) -> list[T]:
        out = list(items)
        for i in range(len(out) - 1, 0, -1):
            j = self.below(i + 1)
            out[i], out[j] = out[j], out[i]
        return out


def order_key(*parts: object) -> int:
    """A fixed pseudo-random rank for a thing named by its parts (used to break ties without rewarding arrival time)."""
    return int.from_bytes(hashlib.sha256(":".join(str(p) for p in parts).encode()).digest()[:8], "big")
