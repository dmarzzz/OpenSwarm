"""Semantic checks for comparison fixtures; no performance runs on the operator."""
import importlib.util
from pathlib import Path
import tempfile
import unittest

s = importlib.util.spec_from_file_location('metrics_compare', Path(__file__).with_name('metrics_compare.py'))
m = importlib.util.module_from_spec(s)
s.loader.exec_module(m)


class Fixture(unittest.TestCase):
    def test_both_arms_receive_identical_initial_and_append_records(self):
        with tempfile.TemporaryDirectory() as root:
            a, b = Path(root) / 'a', Path(root) / 'b'
            first = m.fixture(a, m.MIB, 32)
            second = m.fixture(b, m.MIB, 32)
            self.assertEqual(first, second)
            names = sorted(str(p.relative_to(a)) for p in a.rglob('*') if p.is_file())
            self.assertEqual(len(names), 32 * 12)
            for name in names:
                self.assertEqual(m.digest(a / name), m.digest(b / name))
            self.assertEqual(len((a / 'run-0000/witness/events.jsonl').read_bytes().splitlines()), first[0])
            self.assertEqual(len(first[1].splitlines()), 10)
            self.assertEqual(len(first[2].splitlines()), 10)

    def test_validation_rejects_wrong_counts(self):
        with self.assertRaises(ValueError):
            m.validate(None, 'openswarm_runs 2\n', 1, 10)

    def test_analysis_keeps_initial_and_small_cases_outside_primary_gate(self):
        cases = []
        for size in (m.MIB, 24 * m.MIB):
            for runs in (1, 32):
                for pair in range(6):
                    ratios = {mode: {key: (0.05 if mode != 'initial' else 2.0)
                                    for key in ('cpu_ns', 'rchar', 'wall_ns')}
                              for mode in ('initial', 'idle', 'append')}
                    cases.append({'size': size, 'runs': runs, 'pair': pair, 'ratios': ratios})
        result = m.analyze(cases)
        self.assertTrue(result['component_qualified'])
        self.assertFalse(result['native_qualified'])
        for case in cases:
            if case['size'] == 24 * m.MIB and case['runs'] == 32:
                case['ratios']['append']['rchar'] = 0.2
        self.assertFalse(m.analyze(cases)['component_qualified'])
        with self.assertRaisesRegex(ValueError, 'incomplete'):
            m.analyze(cases[:-1])


if __name__ == '__main__':
    unittest.main()
