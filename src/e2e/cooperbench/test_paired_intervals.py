"""Analytical endpoints, exact coverage enumeration and direction symmetry."""

import math

import pytest

from paired_intervals import (
    binomial_interval,
    difference_interval,
    marginal_difference_interval,
    operating_characteristics,
)
from planning import binomial


def test_boundary_intervals_equal_analytical_binomial_roots():
    for n in (1, 12, 136, 500):
        alpha = 0.05 / 6
        assert binomial_interval(0, n, alpha) == pytest.approx(
            (0, 1 - (alpha / 2) ** (1 / n)), abs=1e-12
        )
        assert binomial_interval(n, n, alpha) == pytest.approx(
            ((alpha / 2) ** (1 / n), 1), abs=1e-12
        )


def test_published_binomial_example_and_reflection():
    # NIST's 4 failures in 20 trials: approximate 90% bounds .0714 and .4010.
    assert binomial_interval(4, 20, 0.1) == pytest.approx((0.0714, 0.4010), abs=0.0001)
    for count in range(21):
        low, high = binomial_interval(count, 20)
        other = binomial_interval(20 - count, 20)
        assert (low, high) == pytest.approx((1 - other[1], 1 - other[0]), abs=1e-12)


def test_exact_binomial_coverage_over_all_count_outcomes():
    for n in (1, 6, 12):
        for p in (0, 0.01, 0.1, 0.3, 0.5, 0.8, 0.99, 1):
            coverage = math.fsum(
                probability
                for k, probability in enumerate(binomial(n, p))
                if binomial_interval(k, n)[0] <= p <= binomial_interval(k, n)[1]
            )
            assert coverage >= 0.95 - 1e-12


@pytest.mark.parametrize("method", ["conditional", "marginal"])
def test_paired_projection_coverage_and_null_size_with_exact_enumeration(method):
    for q in (0, 0.1, 0.5, 1):
        for delta in (-q, 0, q / 2, q):
            r = operating_characteristics(12, delta, q, 0.05 / 3, method)
            assert r["probability_mass"] == pytest.approx(1)
            assert r["coverage"] >= 1 - 0.05 / 3 - 1e-12
            if delta == 0:
                assert r["probability_interval_excludes_zero"] <= 0.05 / 3 + 1e-12
    positive = operating_characteristics(12, 0.5, 0.75, method=method)
    negative = operating_characteristics(12, -0.5, 0.75, method=method)
    for key in ("coverage", "probability_interval_excludes_zero", "expected_interval_width"):
        assert positive[key] == pytest.approx(negative[key])


@pytest.mark.parametrize("interval", [difference_interval, marginal_difference_interval])
def test_no_discordances_do_not_prove_equivalence_and_concordances_affect_precision(interval):
    low, high = interval(0, 0, 12)
    assert low < 0 < high
    assert low == pytest.approx(-high)
    short = interval(3, 1, 4)
    long = interval(3, 1, 100)
    assert long[1] - long[0] < short[1] - short[0]
    assert interval(1, 3, 4) == pytest.approx((-short[1], -short[0]))


def test_conditional_projection_is_exact_rectangle_extrema():
    # Explicit hand composition checks both the negative and positive endpoints.
    q = binomial_interval(6, 20, 0.025)
    r = binomial_interval(4, 6, 0.025)
    assert r[0] < 0.5 < r[1]
    assert difference_interval(4, 2, 20) == pytest.approx(
        (q[1] * (2 * r[0] - 1), q[1] * (2 * r[1] - 1))
    )


@pytest.mark.parametrize("args", [(0, 0, 0), (True, 0, 5), (3, 3, 5), (-1, 0, 5), (1, 1, 501)])
def test_invalid_counts_are_refused(args):
    with pytest.raises(ValueError):
        difference_interval(*args)


def test_invalid_probabilities_are_refused():
    for delta, q in ((0.6, 0.5), (float("nan"), 0.5), (0, 1.1)):
        with pytest.raises(ValueError):
            operating_characteristics(12, delta, q)
    with pytest.raises(ValueError):
        binomial_interval(0, 12, float("nan"))
    with pytest.raises(ValueError):
        operating_characteristics(12, 0, 0.5, method="unknown")


@pytest.mark.parametrize("fraction", [0.1, 0.5, 0.9])
def test_unequal_error_allocation_retains_exact_coverage_and_reflection(fraction):
    for q in (0, 0.1, 0.5, 1):
        for delta in (0, q / 2, q):
            row = operating_characteristics(12, delta, q, 0.05 / 3, q_error_fraction=fraction)
            assert row["probability_mass"] == pytest.approx(1)
            assert row["coverage"] >= 1 - 0.05 / 3 - 1e-12
            if delta == 0:
                assert row["probability_interval_excludes_zero"] <= 0.05 / 3 + 1e-12
    low, high = difference_interval(4, 2, 20, q_error_fraction=fraction)
    assert difference_interval(2, 4, 20, q_error_fraction=fraction) == pytest.approx((-high, -low))
    zero = difference_interval(0, 0, 20, q_error_fraction=fraction)
    assert zero == pytest.approx((-(1 - (0.05 * fraction / 2) ** (1 / 20)),
                                1 - (0.05 * fraction / 2) ** (1 / 20)))


@pytest.mark.parametrize("fraction", [0, 1, -0.1, float("nan"), float("inf"), True, "0.1"])
def test_invalid_error_allocation_is_refused(fraction):
    with pytest.raises(ValueError, match="error fraction"):
        difference_interval(1, 1, 12, q_error_fraction=fraction)


def test_marginal_method_cannot_silently_ignore_error_allocation():
    with pytest.raises(ValueError, match="conditional method"):
        operating_characteristics(12, 0, 0.5, method="marginal", q_error_fraction=0.1)
