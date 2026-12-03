"""Conservative paired-binary intervals and their exact independent-draw power.

For D=A-B, let q=P(D!=0) and r=P(D=1 | D!=0), so E[D]=q*(2*r-1).
The discordance count M is binomial(n,q); conditional on M, the positive
count is binomial(M,r). Two Clopper-Pearson intervals with errors summing to alpha
cover q and r simultaneously with probability at least 1-alpha by the union
bound. Projecting their rectangle covers E[D]. For M=0, r remains in [0,1].
No independence between the two intervals is assumed. Three contrasts use
alpha=.05/3 separately. A second, more conservative reference constructs
intervals for the positive and negative probabilities and subtracts endpoints.

Binomial inversion reference:
https://www.itl.nist.gov/div898/handbook/prc/section2/prc241.htm
The paired projection and power calculation are derived here. These intervals
are deliberately conservative, not shortest exact paired intervals.

Scope: independent draws with replacement from a fixed frame plus independent
fresh execution noise can justify the iid model. Fixed task lists, shared
provider drift, arbitrary clustered samples and reused outcomes cannot simply
be passed to this procedure. No confirmation design is declared by this module.
"""

from __future__ import annotations

import argparse
import hashlib
import json
import math
from functools import lru_cache
from pathlib import Path

from planning import binomial


def validate(n, alpha):
    if type(n) is not int or not 1 <= n <= 500 or not 0 < alpha < 1:
        raise ValueError("integer n in 1..500 and alpha in (0,1) required")


@lru_cache(maxsize=None)
def log_coefficients(n):
    return tuple(math.log(math.comb(n, k)) for k in range(n + 1))


def tail(n, k, p, upper):
    """Evaluate the selected tail directly, avoiding subtraction from one."""
    indices = range(k, n + 1) if upper else range(k + 1)
    coefficients = log_coefficients(n)
    log_p, log_complement = math.log(p), math.log1p(-p)
    return math.fsum(
        math.exp(coefficients[i] + i * log_p + (n - i) * log_complement)
        for i in indices
    )


@lru_cache(maxsize=None)
def binomial_interval(k, n, alpha=0.05):
    """Equal-tailed Clopper-Pearson inversion with outward root brackets."""
    validate(n, alpha)
    if type(k) is not int or not 0 <= k <= n:
        raise ValueError("integer count in 0..n required")
    if k == 0:
        lower = 0.0
    else:
        low, high = 0.0, 1.0
        for _ in range(52):
            mid = (low + high) / 2
            if tail(n, k, mid, True) < alpha / 2:
                low = mid
            else:
                high = mid
        lower = low
    if k == n:
        upper = 1.0
    else:
        low, high = 0.0, 1.0
        for _ in range(52):
            mid = (low + high) / 2
            if tail(n, k, mid, False) > alpha / 2:
                low = mid
            else:
                high = mid
        upper = high
    return lower, upper


def validate_counts(positive, negative, n, alpha):
    validate(n, alpha)
    if (
        type(positive) is not int
        or type(negative) is not int
        or min(positive, negative) < 0
        or positive + negative > n
    ):
        raise ValueError("nonnegative integer discordances summing to at most n required")


def marginal_difference_interval(positive, negative, n, alpha=0.05):
    """Conservative reference: project two marginal discordance probabilities."""
    validate_counts(positive, negative, n, alpha)
    plus = binomial_interval(positive, n, alpha / 2)
    minus = binomial_interval(negative, n, alpha / 2)
    return max(-1.0, plus[0] - minus[1]), min(1.0, plus[1] - minus[0])


def difference_interval(positive, negative, n, alpha=0.05, q_error_fraction=0.5):
    """Project a simultaneous interval for discordance and conditional direction."""
    validate_counts(positive, negative, n, alpha)
    if type(q_error_fraction) not in (int, float) or not 0 < q_error_fraction < 1:
        raise ValueError("discordance error fraction in (0,1) required")
    m = positive + negative
    q = binomial_interval(m, n, alpha * q_error_fraction)
    r = binomial_interval(positive, m, alpha * (1 - q_error_fraction)) if m else (0.0, 1.0)
    corners = [q_end * (2 * r_end - 1) for q_end in q for r_end in r]
    return min(corners), max(corners)


def operating_characteristics(
    n, difference, discordance, alpha=0.05, method="conditional", q_error_fraction=0.5
):
    """Enumerate the trinomial law, including zero discordances, without simulation."""
    validate(n, alpha)
    if not 0 <= abs(difference) <= discordance <= 1:
        raise ValueError("difference must fit discordance probability")
    if method not in {"conditional", "marginal"}:
        raise ValueError("recognized interval method required")
    if method == "marginal" and q_error_fraction != 0.5:
        raise ValueError("error allocation applies only to the conditional method")
    # Validate even if an endpoint distribution puts all mass on one outcome.
    difference_interval(0, 0, n, alpha, q_error_fraction)
    direction = (1 + difference / discordance) / 2 if discordance else 0.5
    mass, coverage, rejection, width, precision = [], [], [], [], []
    for m, weight in enumerate(binomial(n, discordance)):
        for positive, conditional in enumerate(binomial(m, direction)):
            probability = weight * conditional
            low, high = (
                difference_interval(positive, m - positive, n, alpha, q_error_fraction)
                if method == "conditional"
                else marginal_difference_interval(positive, m - positive, n, alpha)
            )
            mass.append(probability)
            coverage.append(probability * (low - 1e-12 <= difference <= high + 1e-12))
            rejection.append(probability * (low > 0 or high < 0))
            width.append(probability * (high - low))
            precision.append(probability * (high - low <= 0.4))
    return {
        "n": n,
        "difference": difference,
        "discordance": discordance,
        "alpha": alpha,
        "method": method,
        "q_error_fraction": q_error_fraction if method == "conditional" else None,
        "probability_mass": math.fsum(mass),
        "coverage": math.fsum(coverage),
        "probability_interval_excludes_zero": math.fsum(rejection),
        "expected_interval_width": math.fsum(width),
        "probability_width_at_most_40_points": math.fsum(precision),
    }


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--output", type=Path, required=True)
    parser.add_argument("--n", type=int, nargs="+", default=[100, 136, 160, 180, 200, 220])
    parser.add_argument("--method", choices=("conditional", "marginal"), default="conditional")
    parser.add_argument("--q-error-fraction", type=float, default=0.5)
    args = parser.parse_args()
    if args.output.exists():
        raise ValueError("retain previous planning receipts")
    rows = [
        operating_characteristics(n, delta, q, 0.05 / 3, args.method, args.q_error_fraction)
        for n in args.n
        for delta in (0.0, 0.20)
        for q in (0.25, 0.50, 0.75)
    ]
    result = {
        "schema": "cooperbench-paired-interval-planning/1",
        "scope": __doc__,
        "producer_sha256": hashlib.sha256(Path(__file__).read_bytes()).hexdigest(),
        "status": "candidate iid design only; no confirmation declared",
        "rows": rows,
    }
    with args.output.open("x") as file:
        json.dump(result, file, indent=2)
        file.write("\n")
    print(json.dumps({"output": str(args.output), "scenarios": len(rows)}))


if __name__ == "__main__":
    main()
