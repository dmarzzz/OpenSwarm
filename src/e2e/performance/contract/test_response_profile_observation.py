"""Shared raw-byte observation cases; no capture or A14 serialization claim."""

import hashlib
import json
import unittest
from pathlib import Path

from responses_decoder import (
    DecodeError,
    EchoProfileError,
    FieldState,
    Pins,
    ProfileVerdict,
    ReasoningEffort,
    ServedTier,
    decode,
    decode_echo,
    observe_echo_profile,
)

FIXTURES = Path(__file__).with_name("fixtures")


def field(value):
    """Test-only rendering of typed values for shared expectations, not a wire format."""
    if isinstance(value.value, (ServedTier, ReasoningEffort)):
        observed = value.value.value
    else:
        observed = value.value
    return {"state": value.state.value, "value": observed}


class ProfileObservationTests(unittest.TestCase):
    def test_shared_observations_preserve_generic_and_echo_precedence(self):
        original = (FIXTURES / "echo-profile.jsonl").read_bytes()
        self.assertEqual(hashlib.sha256(original).hexdigest(),
                         "46cf7e5fc465ccb6e447bfda82d8867b451b65b064fa4f92eb16dea09a017a30")
        previous = {row["name"]: row for row in map(json.loads, original.splitlines())}
        referenced = set()
        cases = (FIXTURES / "echo-profile-observation.jsonl").read_text().splitlines()
        self.assertEqual(len(cases), 104)
        for row in map(json.loads, cases):
            with self.subTest(row["name"]):
                if "source_profile_case" in row:
                    referenced.add(row["source_profile_case"])
                    body_hex = previous[row["source_profile_case"]]["body_hex"]
                else:
                    body_hex = row["body_hex"]
                body = bytes.fromhex(body_hex) + b" " * row["append_spaces"]
                kwargs = dict(outcome=row["outcome"], status=row["status"],
                              body=body if row["outcome"] == "complete" else None,
                              requested_model=row["requested_model"], pins=Pins(**row["pins"]))
                observation = observe_echo_profile(**kwargs)
                self.assertEqual(dict(verdict=observation.verdict.value,
                                      why=observation.reason.value if observation.reason else None,
                                      served_tier=field(observation.served_tier),
                                      reasoning_tokens=field(observation.reasoning_tokens),
                                      effort_echo=field(observation.effort_echo)), row["expected"])
                for fn, key in [(decode, "generic_reason"), (decode_echo, "echo_reason")]:
                    try:
                        decision = fn(**kwargs)
                    except DecodeError as error:
                        self.assertEqual(error.reason.value, row[key])
                    except EchoProfileError:
                        self.assertEqual("model-profile", row[key])
                    else:
                        self.assertIsNone(row[key])
                        self.assertEqual(sorted(decision.order), list(range(10)))
                if observation.verdict == ProfileVerdict.UNAVAILABLE:
                    for value in (observation.served_tier, observation.reasoning_tokens,
                                  observation.effort_echo):
                        self.assertEqual(value.state, FieldState.UNAVAILABLE)
                        self.assertIsNone(value.value)
                self.assertNotIn("unknown-secret", repr(observation))
                self.assertNotIn("private refusal text", repr(observation))
        self.assertEqual(referenced, set(previous))

    def test_invalid_python_capture_arguments_remain_unavailable(self):
        pins = Pins("requested", "served", 4096)
        for kwargs in [dict(outcome="complete", status=True, body=b"{}"),
                       dict(outcome="transport", status=200, body=b"partial"),
                       dict(outcome="complete", status=200, body="not bytes")]:
            observation = observe_echo_profile(**kwargs, requested_model="requested", pins=pins)
            self.assertEqual(observation.verdict, ProfileVerdict.UNAVAILABLE)
            self.assertEqual(observation.reason.value, "configuration")
            self.assertTrue(all(value.state == FieldState.UNAVAILABLE for value in
                                (observation.served_tier, observation.reasoning_tokens,
                                 observation.effort_echo)))


if __name__ == "__main__":
    unittest.main()
