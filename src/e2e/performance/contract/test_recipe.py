"""Fixed descriptor/profile checks; fixture proof only, no provider access."""
import json
from pathlib import Path
import unittest

from recipe import REFERENCE, RecipeError, canonical, descriptor_bytes, expected_request
from responses_decoder import decode_echo, DecodeError, EchoProfileError, Pins


class RecipeTests(unittest.TestCase):
    def test_descriptor_refuses_unknown_or_changed_fields_even_if_rehashed(self):
        source = json.loads(REFERENCE.read_bytes())
        self.assertEqual(descriptor_bytes(REFERENCE.read_bytes()), canonical(source))
        for change in (lambda d: d.update(extra=True),
                       lambda d: d['modelRecipe']['settings'].update(service_tier='auto'),
                       lambda d: d['modelRecipe']['settings'].update(reasoning={'effort': 'low'}),
                       lambda d: d['modelRecipe']['settings'].update(max_output_tokens=129),
                       lambda d: d.update(attemptsPerEpisode=13),
                       lambda d: d['modelRecipe'].update(inputTemplate='different')):
            value = json.loads(REFERENCE.read_bytes())
            change(value)
            with self.assertRaises(RecipeError):
                descriptor_bytes(canonical(value))
        for raw in (b'opaque', b'{}', b'{"x":1,"x":2}', b'[' * 4096 + b']' * 4096,
                    b'x' * 65537):
            with self.assertRaises(RecipeError):
                descriptor_bytes(raw)

    def test_expected_request_preserves_identity_and_settings(self):
        body = expected_request('pinned-model', 100, 3, 10, 2)
        self.assertEqual(body['metadata'], {'fixture':'openswarm-perf-echo-v1','agent':'agent-100','episode':'3','index':'10','retry':'2'})
        self.assertEqual(body['reasoning'], {'effort': 'none'})
        self.assertEqual(body['service_tier'], 'default')
        self.assertTrue(body['input'].endswith('agent-100, episode 3, decision 10.'))
        for agent, index, retry in ((True, 10, 0), (100, True, 0), (100, 10, True),
                                    (100, 10, -1), (100, 10, 12)):
            with self.assertRaises(RecipeError):
                expected_request('pinned-model', agent, 3, index, retry)

    def test_shared_raw_profile_cases(self):
        for line in (Path(__file__).with_name('fixtures') / 'echo-profile.jsonl').read_text().splitlines():
            row = json.loads(line)
            with self.subTest(case=row['name']):
                try:
                    decision = decode_echo(outcome='complete', status=200, body=bytes.fromhex(row['body_hex']),
                                           requested_model='fixture-request', pins=Pins('fixture-request','fixture-request',4096))
                except (DecodeError, EchoProfileError) as error:
                    self.assertEqual(str(error), row['reason'])
                else:
                    self.assertIsNone(row['reason'])
                    self.assertEqual(decision.order, tuple(range(10)))
