"""Check exact probability limits and a hand-enumerable McNemar alternative."""

import pytest
from planning import power


def test_all_six_discordances_in_one_direction_reject_at_five_percent():
    # Under the null the two extreme outcomes total 2 / 2**6 = .03125.
    assert power(6, 1, 1) == 1
    assert power(5, 1, 1) == 0
    assert power(6, 0, 1) == pytest.approx(0.03125)
    assert power(6, 1, 1, 0.025) == 0


def test_null_size_and_direction_symmetry():
    for n in (12, 26, 60, 100):
        for q in (0, 0.25, 0.5, 1):
            assert power(n, 0, q) <= 0.05 + 1e-12
        assert power(n, 0.25, 0.5) == pytest.approx(power(n, -0.25, 0.5))


def test_impossible_probabilities_refused():
    with pytest.raises(ValueError):
        power(20, 0.5, 0.25)
