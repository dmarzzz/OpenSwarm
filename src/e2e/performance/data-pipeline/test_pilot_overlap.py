"""Boundary and aggregation tests for exploratory interval analysis."""

import importlib.util
from pathlib import Path
import unittest

s = importlib.util.spec_from_file_location("overlap", Path(__file__).with_name("pilot_overlap.py"))
m = importlib.util.module_from_spec(s)
s.loader.exec_module(m)


class OverlapTests(unittest.TestCase):
    def test_union_clips_and_does_not_double_count(self):
        self.assertEqual(m.union_length([(-10, 3), (2, 7), (7, 9), (12, 40)], 0, 20), 17)
        self.assertEqual(m.union_length([(21, 23), (-4, -1)], 0, 20), 0)

    def test_overlap_rounding_boundary_and_padding(self):
        self.assertTrue(m.overlaps(9, 10, [(10, 20)]))
        self.assertFalse(m.overlaps(1, 8, [(10, 20)]))
        self.assertTrue(m.overlaps(1, 8, [(10, 20)], 2))

    def test_empty_and_nearest_rank_percentile(self):
        self.assertEqual(m.summary([]), {"n": 0, "median_ns": None, "p95_ns": None})
        self.assertEqual(m.summary(list(range(1, 21))), {"n": 20, "median_ns": 10.5, "p95_ns": 19})


if __name__ == "__main__":
    unittest.main()
