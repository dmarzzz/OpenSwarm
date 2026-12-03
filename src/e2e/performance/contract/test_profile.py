"""Local contract checks. These establish no native, archive or model acceptance."""

from collections import Counter
from dataclasses import asdict
import hashlib
import json
from pathlib import Path
import sys
import tempfile
import unittest


sys.path.insert(0, str(Path(__file__).resolve().parents[2]))
from performance.contract.profile import (  # noqa: E402
    DEFAULT_PROFILE, MAX_PROFILE_BYTES, Profile, ProfileError, load_profile, message_recipients,
)


class ProfileTests(unittest.TestCase):
    def setUp(self):
        self.profile = load_profile()
        self.value = asdict(self.profile)
        self.fixture_dir = Path(__file__).with_name("fixtures")

    def test_pinned_fixture_bytes_match_manifest(self):
        manifest = json.loads((self.fixture_dir / "manifest.json").read_text())
        self.assertEqual(manifest["profile_digest"], self.profile.digest())
        for entry in manifest["files"]:
            with self.subTest(path=entry["path"]):
                data = (self.fixture_dir.parent / entry["path"]).read_bytes()
                self.assertEqual(len(data), entry["bytes"])
                self.assertEqual("sha256:" + hashlib.sha256(data).hexdigest(), entry["digest"])

    def test_full_profile_matches_reviewed_exact_work(self):
        expected = json.loads((self.fixture_dir / "expected-baseline.json").read_text())
        self.assertEqual(self.profile.expected_counts(), expected)
        self.assertEqual(self.profile.max_attempts_total, 3600)
        self.assertEqual(self.profile.active_work_deadline_s, 600)
        self.assertEqual(self.profile.episodes * self.profile.max_attempts_per_episode, 36)

    def test_invalid_fixture_corpus_has_exact_refusals(self):
        cases = json.loads((self.fixture_dir / "invalid-profiles.json").read_text())
        for case in cases:
            with self.subTest(case=case["name"]):
                with self.assertRaises(ProfileError) as raised:
                    Profile.from_dict(self.value | case["changes"])
                self.assertEqual(str(raised.exception), case["error"])

    def test_routing_has_uniform_coverage_for_every_supported_cohort(self):
        # Enumerate messages independently of the aggregate count formula. A
        # collision, self-delivery or accidental deduplication changes this census.
        for agents in range(2, 101):
            profile = Profile.from_dict(self.value | {
                "agents": agents, "max_attempts_total": agents * 36,
            })
            delivered = Counter()
            for episode in range(profile.episodes):
                for sender in range(1, agents + 1):
                    for kind in ("broadcast", "direct"):
                        for ordinal in (1, 2):
                            recipients = message_recipients(profile, sender, kind, ordinal)
                            self.assertNotIn(sender, recipients)
                            self.assertEqual(len(recipients), len(set(recipients)))
                            delivered.update(recipients)
            with self.subTest(agents=agents):
                self.assertEqual(set(delivered), set(range(1, agents + 1)))
                self.assertEqual(set(delivered.values()), {
                    profile.expected_counts()["deliveries_per_agent"]
                })
                self.assertEqual(sum(delivered.values()), profile.expected_counts()["deliveries"])

    def test_direct_routing_wraps_and_keeps_two_messages_to_small_peer(self):
        self.assertEqual(message_recipients(self.profile, 100, "direct", 1), (1,))
        self.assertEqual(message_recipients(self.profile, 1, "direct", 2), (100,))
        small = Profile.from_dict(self.value | {"agents": 2, "max_attempts_total": 72})
        self.assertEqual([message_recipients(small, 1, "direct", n) for n in (1, 2)],
                         [(2,), (2,)])

    def test_bad_identities_and_message_kinds_fail(self):
        for sender, kind, ordinal in [(0, "direct", 1), (101, "direct", 1),
                                      (True, "direct", 1), (1, "group", 1),
                                      (1, "direct", True), (1, "direct", 3)]:
            with self.subTest(sender=sender, kind=kind, ordinal=ordinal):
                with self.assertRaises(ProfileError):
                    message_recipients(self.profile, sender, kind, ordinal)

    def test_all_count_fields_refuse_floats_booleans_and_unbounded_values(self):
        for name, original in self.value.items():
            if type(original) is not int:
                continue
            for bad in (True, -1, 0.5, float("nan"), float("inf"), 10**100):
                with self.subTest(field=name, value=bad):
                    with self.assertRaises(ProfileError):
                        Profile.from_dict(self.value | {name: bad})

    def test_reduced_fixture_has_distinct_digest(self):
        small = Profile.from_dict(self.value | {
            "profile_id": "echo-fixture-2-v1", "agents": 2,
            "episodes": 1, "decisions_per_episode": 1,
            "views_per_episode": 1, "waits_per_episode": 1,
            "max_attempts_total": 24,
        })
        self.assertEqual(small.expected_counts()["nominal_requests"], 34)
        self.assertNotEqual(small.digest(), self.profile.digest())

    def test_missing_fields_and_non_object_fail(self):
        reduced = self.value.copy()
        del reduced["agents"]
        for bad in (reduced, [], None, 100):
            with self.assertRaises(ProfileError):
                Profile.from_dict(bad)

    def test_json_input_is_bounded_and_does_not_accept_duplicate_keys(self):
        with tempfile.TemporaryDirectory(prefix="openswarm-perf-contract-") as owned:
            path = Path(owned) / "profile.json"
            cases = [b"[", b"\xff", b"[]", b"{" + b'"agents":2,"agents":100}',
                     b" " * (MAX_PROFILE_BYTES + 1)]
            for data in cases:
                with self.subTest(data_length=len(data)):
                    path.write_bytes(data)
                    with self.assertRaises(ProfileError):
                        load_profile(path)

    def test_digest_is_order_independent_and_changes_with_limits(self):
        reverse = dict(reversed(list(self.value.items())))
        self.assertEqual(Profile.from_dict(reverse).digest(), self.profile.digest())
        changed = Profile.from_dict(self.value | {"active_work_deadline_s": 599})
        self.assertNotEqual(changed.digest(), self.profile.digest())
        self.assertEqual(load_profile(DEFAULT_PROFILE).canonical_bytes(),
                         self.profile.canonical_bytes())


if __name__ == "__main__":
    unittest.main()
