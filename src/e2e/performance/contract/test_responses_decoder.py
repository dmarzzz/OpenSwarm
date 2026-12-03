import hashlib
import json
import random
import unittest
from pathlib import Path

from responses_decoder import DecodeError, Pins, Reason, decode

CORPUS = Path(__file__).with_name("responses-corpus.jsonl")
CORPUS_SHA256 = "876ee250f9b3a9861ae7b7308e6061e14067f31186dedc06fbb4cedb8eaedc6e"


class DecoderTests(unittest.TestCase):
    def test_shared_raw_byte_corpus(self):
        raw = CORPUS.read_bytes()
        self.assertEqual(hashlib.sha256(raw).hexdigest(), CORPUS_SHA256)
        for line in raw.splitlines():
            case = json.loads(line)
            with self.subTest(case["name"]):
                body = bytes.fromhex(case["body_hex"]) + b" " * case["append_spaces"]
                kwargs = dict(outcome=case["outcome"], status=case["status"],
                              body=body if case["outcome"] == "complete" else None,
                              requested_model=case["requested_model"], pins=Pins(**case["pins"]))
                if "reason" in case["expected"]:
                    with self.assertRaises(DecodeError) as caught:
                        decode(**kwargs)
                    self.assertEqual(caught.exception.reason.value, case["expected"]["reason"])
                else:
                    decision = decode(**kwargs)
                    self.assertEqual(list(decision.order), case["expected"]["order"])
                    self.assertEqual(decision.canonical_bytes().hex(), case["expected"]["canonical_hex"])
                    self.assertEqual(decision.sha256(), case["expected"]["decision_sha256"])

    def test_seeded_orders_and_strict_integers(self):
        randomizer = random.Random(0x5A17D31A)
        case = json.loads(CORPUS.read_text().splitlines()[0])
        response = json.loads(bytes.fromhex(case["body_hex"]))
        for _ in range(1000):
            order = list(range(10))
            randomizer.shuffle(order)
            for valid in (True, False):
                if not valid:
                    order[0] = order[1]
                response["output"][0]["content"][0]["text"] = json.dumps({"order": order})
                kwargs = dict(outcome="complete", status=200, body=json.dumps(response).encode(),
                              requested_model=case["requested_model"], pins=Pins(**case["pins"]))
                if valid:
                    self.assertEqual(decode(**kwargs).order, tuple(order))
                else:
                    with self.assertRaises(DecodeError) as caught:
                        decode(**kwargs)
                    self.assertEqual(caught.exception.reason, Reason.SCHEMA)

    def test_configuration_never_accepts_bool_float_or_missing_capture_state(self):
        good = Pins("requested", "served", 4096)
        for value in (True, 1.0, -1, 4097):
            with self.assertRaises(DecodeError) as caught:
                decode(outcome="no-body", status=None, body=None, requested_model="requested",
                       pins=Pins("requested", "served", value))
            self.assertEqual(caught.exception.reason, Reason.CONFIGURATION)
        for outcome, status, body in (("transport", 200, b"partial"), ("complete", True, b""),
                                      ("complete", 200, "not bytes"), ("unknown", None, None)):
            with self.assertRaises(DecodeError) as caught:
                decode(outcome=outcome, status=status, body=body,
                       requested_model="requested", pins=good)
            self.assertEqual(caught.exception.reason, Reason.CONFIGURATION)


if __name__ == "__main__":
    unittest.main()
