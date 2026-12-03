"""Budget checks and actual Rust resolver refusals; no native execution or model calls."""

from dataclasses import replace
import hashlib
import json
import os
from pathlib import Path
import subprocess
import sys
import tempfile
import unittest

sys.path.insert(0, str(Path(__file__).resolve().parents[2]))
from performance.contract.execution import build_manifest  # noqa: E402
from performance.contract.native import (  # noqa: E402
    GatewayBinding, NativeBudget, NativeBudgetError, MAX_JSON,
)
from performance.contract.recipe import REFERENCE, descriptor_bytes  # noqa: E402
from performance.contract.profile import load_profile  # noqa: E402
from performance.contract.test_execution import fixture_manifest, OPS, AUXILIARY  # noqa: E402


def raw(value):
    return json.dumps(value, sort_keys=True, separators=(",", ":")).encode()


def pin(data):
    return "sha256:" + hashlib.sha256(data).hexdigest()


def fixture():
    # Reviewed descriptor; synthetic prices/image pins remain fixture-only.
    recipe = descriptor_bytes(REFERENCE.read_bytes())
    base = fixture_manifest().to_dict()
    for key in ("schema", "profile", "profile_sha256", "expected_work"):
        base.pop(key)
    base["model"].update(provider="openai", name="controlled-versioned-model", settings_sha256=pin(recipe),
                         input_tokens_per_attempt=1536)
    base["traffic"] = {"retry_model_calls": 600, "upstream_attempts_per_call": 1,
                       "auxiliary_max": {source: dict.fromkeys(OPS, 0) for source in AUXILIARY}}
    base["budget"] = {"model_attempts": 3600, "input_tokens": 3600 * 1536, "output_tokens": 3600 * 128,
                      "model_micro_usd": 10_000_000, "host_ms": 660_000, "host_micro_usd": 1_000_000,
                      "workload_ttl_ms": 660_000,
                      "phase_ms": {"setup": 30_000, "work": 600_000, "replay": 30_000, "retention": 1000}}
    for scope in base["required_observations"]:
        scope["min_records"], scope["max_records"] = ((3000, 3600) if scope["op"] == "model.call"
                                                     else (31_200, 31_200))
    manifest = build_manifest(load_profile(), **base)
    adapter = NativeBudget(manifest, recipe, "https://api.openai.com", 36, 36 * (1536 + 128),
                           512, False, "/sbin/swarm", "swarm")
    required = adapter.required_spec()
    plan = {"schema": "openswarm.resolved-plan/1", "profile": "native", "required_vms": 102,
            "required_sandboxes": 102, "spec": required | {"sandbox": {"kind": "firecracker"}},
            "agents": [{"id": f"local/agent-{i}", "short": f"agent-{i}", "client": "command",
                        "policy": "greedy", "settings": {"model": manifest.to_dict()["model"]["name"],
                        "client": "command", "episodes": "3", "command_row": "swarm",
                        "command": raw(required["agents"]["command"]).decode()}} for i in range(1, 101)]}
    config = {"mode": "openai", "upstream": "https://api.openai.com",
              "models": [manifest.to_dict()["model"]["name"]], "record_bodies": False,
              "key_file": "/var/lib/openswarm/fixture/gateway/key",
              "secrets": {"policy": "native", "gid": 2202},
              "peers": {"profile": "native", "edge_uid": 2201, "coordinator_uid": 2203, "witness_uid": 2204},
              "agent": {key: required["gateway"][key] for key in
                        ("rpm", "tpm", "max_input_tokens", "max_output_tokens", "request_overhead_tokens", "media_ceiling_tokens")},
              "ledger": {"max_calls": 3600}}
    binding = GatewayBinding(pin(raw(config)), config["key_file"], 2201, 2203, 2204, 2202)
    return adapter, plan, config, binding


class NativeBudgetTests(unittest.TestCase):
    def setUp(self):
        self.adapter, self.plan, self.config, self.binding = fixture()

    def verify(self, config=None, plan=None, repin=True):
        payload = raw(self.config if config is None else config)
        binding = replace(self.binding, config_sha256=pin(payload)) if repin else self.binding
        return self.adapter.verify_gateway(payload, resolved_plan=raw(self.plan if plan is None else plan), binding=binding)

    def test_exact_baseline_requirements_and_explicit_caps(self):
        requirements = self.adapter.required_spec()
        self.assertEqual(requirements["agents"]["count"], 100)
        self.assertEqual(requirements["agents"]["episodes"], 3)
        self.assertEqual(requirements["gateway"]["max_calls"], 3600)
        self.assertEqual(requirements["gateway"]["max_input_tokens"], 1536)
        self.assertIsNone(requirements["gateway"]["media_ceiling_tokens"])
        result = self.verify()
        self.assertEqual((result.model_attempts, result.input_tokens_per_attempt, result.output_tokens_per_attempt),
                         (3600, 1536, 128))
        self.assertEqual(result.gateway_config_sha256, self.binding.config_sha256)
        self.assertNotIn("/var/lib", repr(self.binding))
        requirements["gateway"]["max_calls"] = 100_000
        self.assertEqual(self.adapter.required_spec()["gateway"]["max_calls"], 3600)

    def test_recipe_bytes_rates_provider_and_policy_need_explicit_consistency(self):
        for change in ({"recipe_bytes": b"changed"}, {"rpm": 35}, {"tpm": 1000},
                       {"request_overhead_tokens": 1536}, {"record_bodies": 0},
                       {"upstream": "http://localhost"}, {"upstream": "https://user:secret@example.com"},
                       {"guest_binary": "/a/../swarm"}, {"command_row": ""}):
            with self.subTest(change=list(change)), self.assertRaises(NativeBudgetError):
                replace(self.adapter, **change)

    def test_model_settings_hash_is_consistency_not_arbitrary_guest_output(self):
        self.assertEqual(pin(self.adapter.recipe_bytes), self.adapter.manifest.to_dict()["model"]["settings_sha256"])
        with self.assertRaises(NativeBudgetError):
            replace(self.adapter, manifest=fixture_manifest())

    def test_rehashed_opaque_or_changed_descriptor_is_not_recipe_evidence(self):
        for recipe in (b"opaque", raw({"modelRecipe": {"reasoning": "none"}}),
                       self.adapter.recipe_bytes + b"\n"):
            data = self.adapter.manifest.to_dict()
            for key in ("schema", "profile", "profile_sha256", "expected_work"):
                data.pop(key)
            data["model"]["settings_sha256"] = pin(recipe)
            manifest = build_manifest(load_profile(), **data)
            with self.assertRaises(NativeBudgetError):
                replace(self.adapter, manifest=manifest, recipe_bytes=recipe)

    def test_missing_renderer_fields_never_take_defaults_or_rate_substitutions(self):
        for section, keys in (("gateway", ("max_calls", "max_input_tokens", "request_overhead_tokens", "media_ceiling_tokens")),
                              ("agents", ("command_row", "count", "episodes"))):
            for key in keys:
                plan = json.loads(raw(self.plan))
                del plan["spec"][section][key]
                with self.subTest(key=key), self.assertRaises(NativeBudgetError):
                    self.verify(plan=plan)
        for key in tuple(self.config["agent"]):
            config = json.loads(raw(self.config))
            del config["agent"][key]
            with self.subTest(key=key), self.assertRaises(NativeBudgetError):
                self.verify(config=config)

    def test_each_effective_budget_and_native_identity_mismatch_refuses(self):
        cases = []
        for section, key, value in (("agent", "max_input_tokens", 1537), ("agent", "max_output_tokens", 129),
                                    ("agent", "request_overhead_tokens", 511), ("agent", "media_ceiling_tokens", 0),
                                    ("agent", "rpm", 37), ("agent", "tpm", 60000), ("ledger", "max_calls", 3601),
                                    ("peers", "edge_uid", 9999), ("secrets", "gid", True)):
            c = json.loads(raw(self.config))
            c[section][key] = value
            cases.append(c)
        for key, value in (("mode", "mock"), ("models", ["other"]), ("key_file", "/other/key"),
                           ("record_bodies", True), ("upstream", "https://other.example")):
            c = json.loads(raw(self.config))
            c[key] = value
            cases.append(c)
        for config in cases:
            with self.subTest(config=pin(raw(config))), self.assertRaises(NativeBudgetError):
                self.verify(config=config)

    def test_unknown_fields_refuse_including_nested_budget_or_role_fields(self):
        for section in (None, "agent", "ledger", "peers", "secrets"):
            config = json.loads(raw(self.config))
            target = config if section is None else config[section]
            target["PRIVATE_UNKNOWN_KEY"] = "PRIVATE_VALUE"
            with self.assertRaises(NativeBudgetError) as raised:
                self.verify(config=config)
            self.assertNotIn("PRIVATE", str(raised.exception))
        self.plan["spec"]["gateway"]["total_usd"] = 10
        with self.assertRaises(NativeBudgetError):
            self.verify()

    def test_entire_config_byte_pin_detects_restarts_even_outside_journal_policy(self):
        self.verify(repin=False)
        self.config["ledger"]["max_bytes"] = 192 << 20
        with self.assertRaises(NativeBudgetError):
            self.verify(repin=False)
        # Whitespace still changes the complete registered byte identity.
        with self.assertRaises(NativeBudgetError):
            self.adapter.verify_gateway(raw(self.config) + b"\n", resolved_plan=raw(self.plan), binding=self.binding)

    def test_every_resolved_agent_is_checked(self):
        for edit in (lambda p: p["agents"].pop(),
                     lambda p: p["agents"][99]["settings"].update(model="other"),
                     lambda p: p["agents"][49]["settings"].update(episodes="4"),
                     lambda p: p["agents"][79]["settings"].update(command='["/bin/true"]'),
                     lambda p: p["agents"][99].update(short="agent-99"),
                     lambda p: p.update(required_vms=100),
                     lambda p: p["spec"]["sandbox"].update(kind="process")):
            plan = json.loads(raw(self.plan))
            edit(plan)
            with self.assertRaises(NativeBudgetError):
                self.verify(plan=plan)

    def test_missing_and_malformed_readbacks_fail_closed(self):
        for data in (None, b"", b"x" * (MAX_JSON + 1), b'{"private": NaN}',
                     b'{"agent":1,"agent":2}', b'{"x":' + b'[' * 1200 + b'0' + b']' * 1200 + b'}'):
            with self.assertRaises(NativeBudgetError) as raised:
                self.adapter.verify_gateway(data, resolved_plan=raw(self.plan), binding=self.binding)
            self.assertNotIn("private", str(raised.exception))

    def test_role_binding_requires_distinct_ids_and_pinned_private_path(self):
        for change in ({"edge_uid": True}, {"edge_uid": 2203}, {"config_sha256": "unknown"},
                       {"provider_key_path": "/var/../secret"}):
            with self.assertRaises(NativeBudgetError):
                replace(self.binding, **change)


@unittest.skipUnless(os.environ.get("OPENSWARM_BIN"), "actual Rust CLI prerequisite not supplied")
class RustResolverTests(unittest.TestCase):
    def test_actual_current_resolver_requires_new_renderer_support(self):
        adapter, _, _, _ = fixture()
        with tempfile.TemporaryDirectory(prefix="perf-native-budget-") as temp:
            root = Path(temp)
            gateway = adapter.required_spec()["gateway"]
            old_keys = {"max_calls", "max_input_tokens", "request_overhead_tokens", "media_ceiling_tokens"}
            header = '''name = "native-budget-fixture"
[world]
name = "commons"
duration_s = 600
[agents]
count = 100
client = "command"
model = "controlled-versioned-model"
episodes = 3
command = ["/sbin/swarm", "benchmark", "{agent}", "100", "{episode}", "{model}"]
command_row = "swarm"
[sandbox]
kind = "firecracker"
[gateway]
'''
            def invoke(additions):
                path = root / "spec.toml"
                lines = [f"{k} = {json.dumps(v)}" for k, v in gateway.items() if k not in old_keys and v is not None]
                path.write_text(header + "\n".join(lines + additions))
                result = subprocess.run([os.environ["OPENSWARM_BIN"], "plan", str(path), "--json", "--profile", "native"],
                                        capture_output=True, timeout=30, cwd=root)
                self.assertFalse((root / "runs").exists())
                return result
            current = invoke([])
            self.assertEqual(current.returncode, 0, current.stderr.decode(errors="replace"))
            plan = json.loads(current.stdout)
            self.assertEqual((plan["required_vms"], len(plan["agents"])), (102, 100))
            with self.assertRaises(NativeBudgetError):
                adapter.verify_resolved(current.stdout)
            for key, value in (("max_calls", 3600), ("max_input_tokens", 1536), ("request_overhead_tokens", 512),
                               ("media_ceiling_tokens", 0)):
                result = invoke([f"{key} = {value}"])
                self.assertNotEqual(result.returncode, 0)
                self.assertEqual(result.stdout, b"")
                self.assertIn(b"unknown field", result.stderr)


if __name__ == "__main__":
    unittest.main()
