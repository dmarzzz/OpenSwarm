"""Finite manifest admission checks, with controlled identities and no model calls."""

from concurrent.futures import ThreadPoolExecutor
from dataclasses import asdict, replace
import hashlib
from itertools import count
import json
from pathlib import Path
import sys
import tempfile
import unittest
from unittest.mock import patch

sys.path.insert(0, str(Path(__file__).resolve().parents[2]))
from performance.contract.execution import (  # noqa: E402
    ExecutionManifest,
    ManifestError,
    ModelAdmission,
    MAX_BYTES,
    OPS,
    PIN_NAMES,
    AUXILIARY,
    build_manifest,
    load_execution_manifest,
)
from performance.contract.profile import Profile, load_profile  # noqa: E402
from performance.supervisor import Binding, Refused, Trial  # noqa: E402


def pin(text):
    return "sha256:" + hashlib.sha256(text.encode()).hexdigest()


def fixture_manifest():
    """Explicit synthetic pins and prices; never an operational baseline."""
    profile = Profile.from_dict(
        asdict(load_profile())
        | {
            "profile_id": "execution-fixture-2",
            "agents": 2,
            "episodes": 1,
            "decisions_per_episode": 1,
            "views_per_episode": 1,
            "waits_per_episode": 1,
            "max_attempts_per_episode": 2,
            "max_attempts_per_agent": 2,
            "max_attempts_total": 4,
            "active_work_deadline_s": 30,
        }
    )
    auxiliary = {source: dict.fromkeys(OPS, 0) for source in AUXILIARY}
    auxiliary["guest_setup"].update({"world.view": 1, "world.rules": 2})
    auxiliary["guest_runtime"].update({"world.view": 2, "world.wait": 3})
    auxiliary["host_probe"].update({"model.call": 1, "world.act": 2})
    observations = [
        {
            "origin": origin,
            "boundary": boundary,
            "op": op,
            "min_records": minimum,
            "max_records": maximum if origin == "host" else guest_max,
        }
        for origin, boundary in (
            ("host", "edge-response-sent"),
            ("guest", "caller-response-consumed"),
        )
        for op, minimum, maximum, guest_max in (("model.call", 2, 5, 4), ("world.act", 28, 30, 28))
    ]
    observations.append(
        {
            "origin": "host",
            "boundary": "gateway-upstream-complete",
            "op": "model.call",
            "min_records": 2,
            "max_records": 5,
        }
    )
    return build_manifest(
        profile,
        mode="fixture",
        campaign="fixture-campaign",
        trial="fixture-trial",
        role="diagnostic",
        seed=17,
        pins={key: pin("controlled fixture " + key) for key in PIN_NAMES} | {"template": None},
        model={
            "provider": "controlled",
            "name": "fixture-model-v1",
            "settings_sha256": pin("controlled settings"),
            "input_tokens_per_attempt": 20,
            "output_tokens_per_attempt": 128,
            "input_micro_usd_per_million": 400_000,
            "output_micro_usd_per_million": 800_000,
            "host_micro_usd_per_hour": 1_000_000,
        },
        budget={
            "model_attempts": 5,
            "input_tokens": 100,
            "output_tokens": 640,
            "model_micro_usd": 555,
            "host_ms": 60_000,
            "host_micro_usd": 16_667,
            "workload_ttl_ms": 32_000,
            "phase_ms": {"setup": 1000, "work": 30_000, "replay": 1000, "retention": 1000},
        },
        retention={
            "reserve_ms": 60_000,
            "reserve_micro_usd": 16_667,
            "quarantine_owner": "fixture-owner",
            "on_exhaustion": "stop-and-quarantine",
        },
        cache_policy={
            "agent_vm_start": "cold",
            "host_reuse": "verified-clean",
            "model_prompt_cache": "disabled",
        },
        traffic={
            "retry_model_calls": 2,
            "upstream_attempts_per_call": 1,
            "auxiliary_max": auxiliary,
        },
        required_observations=observations,
    )


class ManifestTests(unittest.TestCase):
    def setUp(self):
        self.manifest = fixture_manifest()
        self.value = self.manifest.to_dict()

    def test_exact_work_retry_and_auxiliary_census_have_separate_bounds(self):
        self.assertEqual(self.value["expected_work"]["nominal_requests"], 34)
        self.assertEqual(self.value["traffic"]["retry_model_calls"], 2)
        self.assertEqual(
            sum(sum(ops.values()) for ops in self.value["traffic"]["auxiliary_max"].values()), 11
        )
        self.assertEqual(self.value["budget"]["model_attempts"], 5)
        self.assertEqual(self.value["required_observations"][1]["max_records"], 30)
        self.assertEqual(self.value["required_observations"][3]["max_records"], 28)

    def test_current_gateway_retry_policy_is_pinned_to_one_upstream_dispatch(self):
        self.value["traffic"]["upstream_attempts_per_call"] = 2
        with self.assertRaisesRegex(ManifestError, "upstream_attempts_per_call"):
            ExecutionManifest(self.value)

    def test_setup_model_dispatch_is_explicitly_unsupported(self):
        self.value["traffic"]["auxiliary_max"]["guest_setup"]["model.call"] = 1
        with self.assertRaisesRegex(ManifestError, "setup model calls unsupported"):
            ExecutionManifest(self.value)

    def test_baseline_keeps_3600_total_attempts_without_auxiliary_model_calls(self):
        profile = load_profile()
        config = self.manifest.to_dict()
        for key in ("schema", "profile", "profile_sha256", "expected_work"):
            config.pop(key)
        config["traffic"] = {
            "retry_model_calls": 600,
            "upstream_attempts_per_call": 1,
            "auxiliary_max": {source: dict.fromkeys(OPS, 0) for source in AUXILIARY},
        }
        config["budget"] = {
            "model_attempts": 3600,
            "input_tokens": 72_000,
            "output_tokens": 460_800,
            "model_micro_usd": 399_600,
            "host_ms": 602_000,
            "host_micro_usd": 167_223,
            "workload_ttl_ms": 602_000,
            "phase_ms": {"setup": 1000, "work": 600_000, "replay": 1000, "retention": 1000},
        }
        for scope in config["required_observations"]:
            scope["min_records"], scope["max_records"] = (
                (3000, 3600) if scope["op"] == "model.call" else (31_200, 31_200)
            )
        manifest = build_manifest(profile, **config)
        self.assertEqual(manifest.supervisor_budget().max_model_attempts, 3600)
        self.assertEqual(manifest.to_dict()["expected_work"]["nominal_requests"], 40_200)

    def test_canonical_roundtrip_is_order_independent_and_defensively_copied(self):
        reverse = dict(reversed(list(self.value.items())))
        self.assertEqual(
            ExecutionManifest(reverse).canonical_bytes(), self.manifest.canonical_bytes()
        )
        self.value["model"]["name"] = "changed"
        self.assertEqual(self.manifest.to_dict()["model"]["name"], "fixture-model-v1")
        with tempfile.TemporaryDirectory(prefix="perf-manifest-") as owned:
            path = Path(owned) / "execution.json"
            path.write_bytes(self.manifest.canonical_bytes())
            self.assertEqual(load_execution_manifest(path).digest(), self.manifest.digest())

    def test_every_external_pin_changes_identity_and_missing_pin_refuses(self):
        for name in PIN_NAMES - {"template"}:
            changed = self.manifest.to_dict()
            changed["pins"][name] = pin("new " + name)
            self.assertNotEqual(ExecutionManifest(changed).digest(), self.manifest.digest())
            del changed["pins"][name]
            with self.assertRaisesRegex(ManifestError, "pins"):
                ExecutionManifest(changed)
        for name in ("provider", "name", "settings_sha256"):
            changed = self.manifest.to_dict()
            changed["model"][name] = pin("new") if name.endswith("sha256") else "different"
            self.assertNotEqual(ExecutionManifest(changed).digest(), self.manifest.digest())

    def test_profile_hash_exact_counts_and_retry_oracle_cannot_be_forged(self):
        for section, name in (("expected_work", "actions"), ("traffic", "retry_model_calls")):
            changed = self.manifest.to_dict()
            changed[section][name] += 1
            with self.assertRaises(ManifestError):
                ExecutionManifest(changed)
        self.value["profile_sha256"] = pin("wrong")
        with self.assertRaisesRegex(ManifestError, "profile digest"):
            ExecutionManifest(self.value)

    def test_missing_unknown_boolean_nonfinite_and_huge_values_refuse(self):
        for name in self.value:
            missing = self.manifest.to_dict()
            del missing[name]
            with self.assertRaises(ManifestError):
                ExecutionManifest(missing)
        for bad in (True, float("nan"), float("inf"), 2**63, -1, 0.5):
            changed = self.manifest.to_dict()
            changed["budget"]["input_tokens"] = bad
            with self.assertRaises(ManifestError):
                ExecutionManifest(changed)
        for section in (None, "pins", "model", "budget", "retention", "traffic", "cache_policy"):
            changed = self.manifest.to_dict()
            (changed if section is None else changed[section])["unknown"] = 1
            with self.assertRaises(ManifestError):
                ExecutionManifest(changed)

    def test_token_spend_time_and_reserve_allocations_must_cover_worst_case(self):
        cases = [
            ("budget", "input_tokens", 99),
            ("budget", "output_tokens", 639),
            ("budget", "model_attempts", 4),
            ("budget", "model_micro_usd", 554),
            ("budget", "host_ms", 31_999),
            ("budget", "workload_ttl_ms", 31_999),
            ("budget", "host_micro_usd", 16_666),
            ("retention", "reserve_ms", 999),
            ("retention", "reserve_micro_usd", 16_666),
        ]
        for section, key, value in cases:
            with self.subTest(section=section, key=key):
                changed = self.manifest.to_dict()
                changed[section][key] = value
                with self.assertRaises(ManifestError):
                    ExecutionManifest(changed)

    def test_observation_scopes_require_both_caller_and_host_and_correct_maxima(self):
        for change in (
            "missing",
            "duplicate",
            "origin",
            "max",
            "min",
            "guest-probe-count",
            "gateway-op",
        ):
            changed = self.manifest.to_dict()
            scopes = changed["required_observations"]
            if change == "missing":
                scopes.pop()
            elif change == "duplicate":
                scopes.append(scopes[0])
            elif change == "origin":
                scopes[0]["origin"] = "guest"
            elif change == "max":
                scopes[0]["max_records"] = 2  # nominal-only silently omits retries/auxiliary
            elif change == "min":
                scopes[0]["min_records"] = 1
            elif change == "guest-probe-count":
                scopes[2]["max_records"] = 5
            else:
                scopes[-1]["op"] = "world.act"
            with self.assertRaises(ManifestError):
                ExecutionManifest(changed)

    def test_warm_policy_requires_template_and_changes_digest(self):
        self.value["cache_policy"]["agent_vm_start"] = "warm"
        with self.assertRaisesRegex(ManifestError, "template"):
            ExecutionManifest(self.value)
        self.value["pins"]["template"] = pin("controlled template")
        self.assertNotEqual(ExecutionManifest(self.value).digest(), self.manifest.digest())

    def test_loader_refuses_duplicate_nested_oversized_malformed_and_noninteger_json(self):
        with tempfile.TemporaryDirectory(prefix="perf-manifest-") as owned:
            path = Path(owned) / "execution.json"
            for data in (
                b'{"seed":1,"seed":2}',
                b"[" * 2000 + b"]" * 2000,
                b" " * (MAX_BYTES + 1),
                b"\xff",
                b"{",
                b'{"seed":NaN}',
                b'{"seed":1.0}',
                b'{"seed":' + b"9" * 5000 + b"}",
            ):
                path.write_bytes(data)
                with self.assertRaises(ManifestError):
                    load_execution_manifest(path)
        nested = {}
        for _ in range(20):
            nested = {"child": nested}
        with self.assertRaisesRegex(ManifestError, "nesting"):
            ExecutionManifest(nested)

    def test_builder_has_no_execution_defaults_or_ability_to_override_derived_fields(self):
        with self.assertRaisesRegex(ManifestError, "choices"):
            build_manifest(load_profile())
        config = self.manifest.to_dict()
        profile = Profile.from_dict(config.pop("profile"))
        for name in ("schema", "profile_sha256", "expected_work"):
            config.pop(name)
        config["expected_work"] = {}
        with self.assertRaisesRegex(ManifestError, "choices"):
            build_manifest(profile, **config)

    def test_model_identity_limit_and_budget_conversion_are_explicit(self):
        budget = self.manifest.supervisor_budget()
        self.assertEqual(
            (budget.max_model_attempts, budget.ttl_s, budget.work_s, budget.retention_s),
            (5, 32, 30, 1),
        )
        changed = self.manifest.to_dict()
        changed["model"]["output_tokens_per_attempt"] = 127
        with self.assertRaisesRegex(ManifestError, "output limit"):
            ExecutionManifest(changed)


class AdmissionTests(unittest.TestCase):
    def setUp(self):
        self.temp = tempfile.TemporaryDirectory(prefix="perf-admission-")
        self.addCleanup(self.temp.cleanup)
        self.manifest = fixture_manifest()
        self.trial = Trial(
            Path(self.temp.name),
            Binding("fixture-host", "fixture-lease", "fixture-trial"),
            self.manifest.supervisor_budget(),
        )
        self.addCleanup(self.trial.close)
        self.admission = ModelAdmission(self.manifest, self.trial)
        self.next_call = count(1)
        self.trial.advance("setup")
        self.trial.advance("work")

    def reserve(self, **updates):
        model = self.manifest.to_dict()["model"]
        args = dict(
            call=f"call-{next(self.next_call)}",
            provider=model["provider"],
            model=model["name"],
            settings_sha256=model["settings_sha256"],
            input_tokens=20,
            output_tokens=128,
            agent=1,
            episode=1,
        )
        return self.admission.reserve(**(args | updates))

    def test_reserves_durably_before_send_and_charges_failed_attempt_without_refund(self):
        first = self.reserve()
        second = self.reserve()  # a retry consumes another allocation even without useful work
        self.assertEqual((first.attempt, second.attempt, first.micro_usd), (1, 2, 111))
        with self.assertRaisesRegex(Refused, "allocation exhausted"):
            self.reserve()
        self.reserve(agent=2)
        self.reserve(agent=2)
        self.reserve(agent=None, episode=None, auxiliary="host_probe")
        with self.assertRaisesRegex(Refused, "auxiliary"):
            self.reserve(agent=None, episode=None, auxiliary="host_probe")
        rows = [
            json.loads(line)
            for line in (self.trial.directory / "ledger.jsonl").read_text().splitlines()
        ]
        self.assertEqual([row["attempt"] for row in rows if "attempt" in row], [1, 2, 3, 4, 5])
        self.assertEqual(self.trial.model_attempts, 5)
        self.assertEqual(rows[2]["event"], "execution_manifest_bound")
        self.assertEqual(rows[2]["sha256"], self.manifest.digest())
        first_row = next(row for row in rows if row["event"] == "model_attempt_reserved")
        metadata = first_row["reservation"]
        self.assertEqual(metadata["manifest_sha256"], self.manifest.digest())
        self.assertEqual(
            (
                metadata["agent"],
                metadata["episode"],
                metadata["input_tokens"],
                metadata["output_tokens"],
                metadata["micro_usd"],
            ),
            (1, 1, 20, 128, 111),
        )
        self.assertEqual(metadata["model"], "fixture-model-v1")
        path = self.trial.directory / "execution.json"
        self.assertEqual(path.read_bytes(), self.manifest.canonical_bytes())
        self.assertEqual(path.stat().st_mode & 0o777, 0o400)

    def test_duplicate_call_and_auxiliary_budget_borrowing_refuse(self):
        reservation = self.reserve(call="owned-call")
        self.assertEqual(reservation.upstream_attempt, 1)
        with self.assertRaisesRegex(Refused, "already reserved"):
            self.reserve(call="owned-call")
        with self.assertRaisesRegex(Refused, "auxiliary"):
            self.reserve(agent=None, episode=None, auxiliary="guest_runtime")
        self.assertEqual(self.trial.model_attempts, 1)

    def test_wrong_model_settings_tokens_and_entity_do_not_spend_reservations(self):
        for updates in (
            {"model": "other"},
            {"settings_sha256": pin("other")},
            {"provider": "other"},
            {"input_tokens": 21},
            {"input_tokens": True},
            {"output_tokens": 127},
            {"agent": 3},
            {"episode": 2},
            {"auxiliary": 1},
        ):
            with self.subTest(updates=updates):
                with self.assertRaises(ManifestError):
                    self.reserve(**updates)
        self.assertEqual(self.trial.model_attempts, 0)

    def test_concurrent_callers_cannot_overspend_one_agents_episode(self):
        def attempt(index):
            try:
                return self.reserve(call=f"concurrent-{index}").attempt
            except Refused:
                return None

        with ThreadPoolExecutor(max_workers=8) as pool:
            results = list(pool.map(attempt, range(32)))
        self.assertEqual(sorted(item for item in results if item is not None), [1, 2])
        self.assertEqual(self.trial.model_attempts, 2)

    def test_trial_mismatch_outside_reservation_and_reinitialization_refuse(self):
        with self.assertRaisesRegex(Refused, "metadata"):
            self.trial.reserve_model_attempt()
        self.reserve()
        rows = [
            json.loads(line)
            for line in (self.trial.directory / "ledger.jsonl").read_text().splitlines()
        ]
        metadata = rows[-1]["reservation"] | {"call": "outside-call"}
        self.trial.reserve_model_attempt(reservation=metadata)
        with self.assertRaisesRegex(Refused, "outside"):
            self.reserve()
        with self.assertRaisesRegex(ManifestError, "already exist"):
            ModelAdmission(self.manifest, self.trial)
        self.trial.budget = replace(self.trial.budget, max_model_attempts=6)
        with self.assertRaisesRegex(Refused, "budget changed"):
            self.reserve()

    def test_bound_reservation_metadata_is_required_bounded_and_digest_bound(self):
        self.reserve()
        rows = [
            json.loads(line)
            for line in (self.trial.directory / "ledger.jsonl").read_text().splitlines()
        ]
        metadata = rows[-1]["reservation"]
        for updates in (
            {"manifest_sha256": pin("wrong")},
            {"input_tokens": True},
            {"input_tokens": 2**63},
            {"upstream_attempt": 2},
            {"model": "x" * 129},
            {"extra": 1},
            {"auxiliary": "guest_setup", "agent": None, "episode": None},
        ):
            with self.assertRaises(Refused):
                self.trial.reserve_model_attempt(reservation=metadata | updates)
        self.assertEqual(self.trial.model_attempts, 1)

    def test_manifest_cannot_bind_after_setup_or_rebind_existing_trial(self):
        with self.assertRaisesRegex(Refused, "before setup"):
            ModelAdmission(self.manifest, self.trial)
        with tempfile.TemporaryDirectory(prefix="perf-late-binding-") as owned:
            trial = Trial(Path(owned), self.trial.binding, self.manifest.supervisor_budget())
            try:
                trial.advance("setup")
                with self.assertRaisesRegex(Refused, "before setup"):
                    ModelAdmission(self.manifest, trial)
                self.assertFalse((trial.directory / "execution.json").exists())
            finally:
                trial.close()

    def test_manifest_persistence_failure_prevents_setup_and_rebinding(self):
        with tempfile.TemporaryDirectory(prefix="perf-failed-binding-") as owned:
            trial = Trial(Path(owned), self.trial.binding, self.manifest.supervisor_budget())
            try:
                with patch("performance.supervisor.os.fsync", side_effect=OSError("injected")):
                    with self.assertRaises(OSError):
                        ModelAdmission(self.manifest, trial)
                self.assertTrue(trial.claim.exists())
                self.assertTrue((trial.directory / "execution.json").exists())
                with self.assertRaisesRegex(Refused, "storage failed"):
                    trial.advance("setup")
                with self.assertRaisesRegex(Refused, "unavailable"):
                    ModelAdmission(self.manifest, trial)
            finally:
                trial.close()

    def test_failed_durable_reservation_cannot_authorize_send(self):
        with patch("performance.supervisor.os.fsync", side_effect=OSError("injected")):
            with self.assertRaises(OSError):
                self.reserve()
        with self.assertRaisesRegex(Refused, "storage failed"):
            self.reserve()
        self.assertTrue(self.trial.claim.exists())


if __name__ == "__main__":
    unittest.main()
