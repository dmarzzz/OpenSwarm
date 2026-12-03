from conftest import lab
from openswarm.det import Rng, order_key


def test_rng_matches_the_lab_first_ten():
    ref = lab("det")
    ours, theirs = Rng(7, "market", "x"), ref.Rng(7, "market", "x")
    assert [ours.bits() for _ in range(10)] == [theirs.bits() for _ in range(10)]


def test_helpers_match_the_lab():
    ref = lab("det")
    ours, theirs = Rng("seed", 3), ref.Rng("seed", 3)
    items = list(range(20))
    assert [ours.below(n) for n in (1, 2, 7, 1000, 2**40)] == [theirs.below(n) for n in (1, 2, 7, 1000, 2**40)]
    assert [ours.between(-5, 5) for _ in range(20)] == [theirs.between(-5, 5) for _ in range(20)]
    assert [ours.chance(300) for _ in range(20)] == [theirs.chance(300) for _ in range(20)]
    assert ours.shuffle(items) == theirs.shuffle(items)
    assert ours.pick(items) == theirs.pick(items)
    assert order_key(7, "order", 12) == ref.order_key(7, "order", 12)


def test_rng_is_fixed_without_the_lab():
    # sha256("7:market:x#1")[:8], big-endian: pinned so a change to det.py is caught on any machine
    assert Rng(7, "market", "x").bits() == 10186323350509576194
