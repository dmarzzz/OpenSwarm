"""Exact independent-pair planning sensitivity, not a clustered power guarantee.

Repeated trials and feature pairs sharing a pool are not automatically independent.
This calculation is an optimistic reference for a later cluster-aware design.
No observed confirmation outcomes are inputs.
"""

from __future__ import annotations

import argparse
import hashlib
import json
import math
from functools import lru_cache
from pathlib import Path


@lru_cache(maxsize=None)
def binomial(n: int, probability: float) -> tuple[float, ...]:
    return tuple(
        math.comb(n, k) * probability**k * (1 - probability) ** (n - k) for k in range(n + 1)
    )


@lru_cache(maxsize=None)
def rejection_region(discordant: int, alpha: float) -> tuple[int, ...]:
    """Two-sided exact McNemar: condition on discordances, null direction is 1/2."""
    probabilities = binomial(discordant, 0.5)
    cumulative = [sum(probabilities[: k + 1]) for k in range(discordant + 1)]
    return tuple(
        k
        for k in range(discordant + 1)
        if min(1.0, 2 * cumulative[min(k, discordant - k)]) <= alpha
    )


def power(n: int, difference: float, discordance: float, alpha: float = 0.05) -> float:
    if type(n) is not int or n < 1 or not 0 < alpha < 1:
        raise ValueError("positive integer sample size and alpha in (0,1) required")
    if not 0 <= abs(difference) <= discordance <= 1:
        raise ValueError("difference must fit the discordance probability")
    if discordance == 0:
        return 0.0
    direction = (1 + difference / discordance) / 2
    return sum(
        weight * sum(binomial(m, direction)[k] for k in rejection_region(m, alpha))
        for m, weight in enumerate(binomial(n, discordance))
    )


def sensitivity(max_n: int) -> dict:
    rows = []
    for difference in (0.25, 0.20, 0.10):
        for discordance in (0.25, 0.50, 0.75):
            for alpha in (0.05, 0.025):
                values = [power(n, difference, discordance, alpha) for n in range(1, max_n + 1)]
                rows.append(
                    {
                        "difference": difference,
                        "discordance": discordance,
                        "alpha": alpha,
                        "minimum_n_for_80_percent": next(
                            (n for n, p in enumerate(values, 1) if p >= 0.8), None
                        ),
                        "power": {
                            str(n): values[n - 1]
                            for n in (12, 26, 40, 60, 80, 100, 120, 200)
                            if n <= max_n
                        },
                    }
                )
    return {
        "schema": "cooperbench-independent-power/1",
        "scope": __doc__,
        "max_n_searched": max_n,
        "assumptions": [
            "independent paired binary observations, no repository or shared-feature dependence",
            "two-sided exact conditional test; alpha .025 illustrates two-comparison Bonferroni",
            "discordance is a sensitivity parameter, not estimated from a single calibration pair",
            "minimum sample size is for one comparison, not proof of affordable four-arm completion",
            "failure to reject is not equivalence; equivalence needs a separate precision design",
        ],
        "rows": rows,
    }


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--output", type=Path, required=True)
    parser.add_argument("--max-n", type=int, default=250)
    args = parser.parse_args()
    if args.output.exists():
        raise ValueError("retain previous planning receipts")
    if not 1 <= args.max_n <= 500:
        raise ValueError("max-n must be in 1..500")
    result = sensitivity(args.max_n)
    result["producer_sha256"] = hashlib.sha256(Path(__file__).read_bytes()).hexdigest()
    args.output.write_text(json.dumps(result, indent=2) + "\n")
    print(json.dumps({"output": str(args.output), "scenarios": len(result["rows"])}))


if __name__ == "__main__":
    main()
