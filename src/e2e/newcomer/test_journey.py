"""Local newcomer-report regressions; no cloud, provider or native acceptance."""

import contextlib
import importlib.util
import io
import json
from pathlib import Path
import tempfile
from types import SimpleNamespace
import unittest
from unittest import mock


SPEC = importlib.util.spec_from_file_location("newcomer_journey", Path(__file__).with_name("journey.py"))
journey = importlib.util.module_from_spec(SPEC)
SPEC.loader.exec_module(journey)


class JourneyEvidenceTests(unittest.TestCase):
    def setUp(self):
        self.stack = contextlib.ExitStack()
        self.addCleanup(self.stack.close)
        owned = tempfile.TemporaryDirectory(prefix="openswarm-newcomer-test-")
        self.addCleanup(owned.cleanup)
        self.root = Path(owned.name)
        self.args = SimpleNamespace(
            out=str(self.root / "report"),
            key_file="",  # Redactor reads no key; the fake cloud receives only an unused path.
            openswarm=str(self.root / "checkout"),
            cloud=str(self.root / "cloud/scripts/openswarm-cloud"),
            mode="baseline-current",
            agents=2,
            ref="fixture",
            ssh_cidr="192.0.2.1/32",
            world_id="fixture-world",
            run_size="local",
            ttl="1h",
            kit=None,
            run_timeout=1,
        )
        self.run = journey.Journey(self.args)
        self.stack.enter_context(mock.patch.object(
            journey.subprocess, "run", side_effect=AssertionError("unexpected external process")
        ))

    def export_fixture(self, export, calls, access=()):
        tree = export / "tree/var/lib/openswarm/fixture"
        (tree / "gateway").mkdir(parents=True)
        (tree / "edge").mkdir()
        (tree / "witness").mkdir()
        (export / "acceptance.json").write_text(json.dumps({
            "export_acceptance_passed": True,
            "world_replay_match": True,
            "ledger_zero_held": True,
            "agents": 2,
            "agent_clean_episodes": 2,
            "actions": 2,
        }))
        (tree / "witness/final.json").write_text(json.dumps({
            "firstActionMs": {"agent-1": 1200, "agent-2": 2500},
            "closeReason": "completed",
            "task_final": {"combinedPct": 75},
        }))
        spend = tree / "gateway/spend.jsonl"
        spend.write_text("".join(json.dumps(row) + "\n" for row in calls))
        (tree / "edge/access.jsonl").write_text(
            "".join(json.dumps(row) + "\n" for row in access)
        )
        return spend

    def test_evidence_counts_calls_and_refusals_without_converting_historical_money(self):
        export = self.root / "export"
        spend = self.export_fixture(export, [
            {"status": 200, "input_tokens": 10, "usd": "not-a-number"},
            {"status": 429, "basis": "refused", "cost_usd": {"historical": "ignored"}},
            {"status": 200, "output_tokens": 5, "cost_usd": "also-not-a-number"},
        ], [
            {"status": 200},
            {"http_status": 503},
            {"status": 200, "refusal": "denied"},
        ])
        original = spend.read_bytes()

        evidence = self.run.evidence(export)

        self.assertEqual(evidence["gateway_calls"], 3)
        self.assertEqual(evidence["edge_gateway_refusals"], 3)
        self.assertEqual(evidence["first_action_s"], 1.2)
        self.assertEqual(evidence["agents_acted"], 2)
        self.assertNotIn("spend_usd", evidence)
        self.assertNotIn("usd", evidence)
        self.assertNotIn("cost_usd", evidence)
        self.assertEqual(spend.read_bytes(), original)

    def test_local_baseline_records_calls_but_manual_does_not_pass_journey(self):
        spec_path = Path(self.args.openswarm) / "src/worlds/mapnet/specs/e2e-road-trust.toml"
        spec_path.parent.mkdir(parents=True)
        spec_text = 'name = "fixture"\n[agents]\ncount = 2\n'
        self.run.host = mock.Mock(spec=journey.Host)
        self.run.host.sh.return_value = (0, spec_text, "", 0.01)
        export = (self.root / "cloud/tofu/environments/openswarm-cloud/runs"
                  / "fixture-world-r/openswarm/fixture-world-r/export")
        self.export_fixture(export, [
            {"status": 200, "input_tokens": 10, "usd": "historical-not-a-number"},
            {"status": 200, "output_tokens": 5, "cost_usd": "historical-not-a-number"},
        ])
        cloud = self.stack.enter_context(mock.patch.object(self.run, "cloud", return_value=SimpleNamespace(
            returncode=0, stdout=json.dumps({"ok": True, "all_hosts_down": True}), stderr=""
        )))
        self.run.facts["egress_ip_start"] = "192.0.2.1"
        self.stack.enter_context(mock.patch.object(journey, "egress_ip", return_value="192.0.2.1"))
        printed = io.StringIO()

        with contextlib.redirect_stdout(printed):
            self.run.baseline_run()
            result = self.run.finish()

        self.run.host.sh.assert_called_once_with(
            "cat /root/OpenSwarm/src/worlds/mapnet/specs/e2e-road-trust.toml", 30
        )
        cloud.assert_called_once()
        self.assertEqual(cloud.call_args.args[:3], ("world", "mapnet", str(spec_path)))
        self.assertEqual(spec_path.read_text(), spec_text)
        card_text = (self.run.out / "scorecard.json").read_text()
        card = json.loads(card_text)
        self.assertTrue(card["facts"]["run"]["export_acceptance_passed"])
        self.assertEqual(card["facts"]["run"]["gateway_calls"], 2)
        self.assertEqual(card["facts"]["run"]["edge_gateway_refusals"], 0)
        self.assertEqual(card["steps"][0]["status"], "MANUAL")
        self.assertEqual(card["counts"]["MANUAL"], 1)
        self.assertEqual(card["counts"]["PASS"], 0)
        self.assertEqual(card["verdict"], "FAIL")
        self.assertEqual(result, 1)
        run_log = (self.run.out / "steps/01-run.log").read_text()
        for rendered in (card_text, run_log, printed.getvalue()):
            self.assertIn("calls 2", rendered)
            self.assertNotIn("spend_usd", rendered)
            self.assertNotIn("$", rendered.replace("$ openswarm-cloud", "openswarm-cloud"))
            self.assertNotIn("historical-not-a-number", rendered)


if __name__ == "__main__":
    unittest.main()
