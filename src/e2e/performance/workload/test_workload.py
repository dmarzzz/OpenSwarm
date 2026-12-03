"""Exercise the real CLI once, then reject tampering in its retained records.

OPENSWARM_BIN selects the built CLI; an absent binary is an explicit skip. Rust
unit tests separately check parser bounds and all 100 agents' work/recipient sets.
"""

from __future__ import annotations

import json
import os
import shutil
import subprocess
import tempfile
import unittest
from collections import Counter, defaultdict
from pathlib import Path

from fixture import MODEL, journey
from verify import WorkloadError, verify_run
from performance.contract.recipe import canonical, descriptor_bytes
from performance.contract.responses_decoder import decode_echo, DecodeError, Pins


@unittest.skipUnless(os.environ.get("OPENSWARM_BIN"), "OPENSWARM_BIN required for the real CLI fixture")
class WorkloadJourney(unittest.TestCase):
    @classmethod
    def setUpClass(cls):
        root = Path(os.environ["OPENSWARM_EVIDENCE_DIR"])
        root.mkdir(parents=True, exist_ok=True)
        cls.evidence = Path(tempfile.mkdtemp(prefix="workload-", dir=root))
        cls.run_dir = journey(Path(os.environ["OPENSWARM_BIN"]), cls.evidence / "cli", 2)

    def corrupt(self, name, mutate):
        with tempfile.TemporaryDirectory(prefix="corrupted-", dir=self.evidence) as copied:
            target = Path(copied) / "run"
            shutil.copytree(self.run_dir, target)
            path = target / name
            lines = name.endswith(".jsonl")
            value = [json.loads(s) for s in path.read_text().splitlines()] if lines else json.loads(path.read_text())
            changed = mutate(value)
            path.write_text("\n".join(json.dumps(row) for row in changed) + "\n" if lines else json.dumps(changed))
            with self.assertRaises(WorkloadError):
                verify_run(target, 2, expected_model=MODEL)

    def test_description_pins_the_decoder_and_model_equality(self):
        swarm = Path(os.environ["OPENSWARM_BIN"]).with_name("swarm")
        output = subprocess.check_output([str(swarm), "benchmark", "--describe"], timeout=5)
        description = json.loads(output)
        self.assertEqual(descriptor_bytes(output), canonical(description))
        self.assertEqual(description["responseProfile"], "openswarm.echo-model-profile/1")
        self.assertEqual(description["modelRecipe"]["settings"]["reasoning"], {"effort": "none"})
        self.assertEqual(description["modelRecipe"]["settings"]["service_tier"], "default")
        self.assertEqual(description["decisionDecoder"], "openswarm.responses-decoder/1")
        self.assertEqual(description["maxDecisionBytes"], 4096)
        self.assertEqual(description["maxReplyBytes"], 1_048_576)
        self.assertEqual((description["responseDepth"], description["decisionDepth"]), (8, 3))
        self.assertEqual(description["requestedServedModel"], "exact-command-model")

    def test_exact_work_real_episode_launches_and_retry_accounting(self):
        report = verify_run(self.run_dir, 2, expected_model=MODEL)
        self.assertEqual(report["logicalDecisions"], 60)
        self.assertEqual(report["upstreamAttempts"], 66)
        self.assertEqual(report["taskActions"], 600)
        self.assertEqual((report["messages"], report["deliveries"]), (24, 24))
        self.assertFalse(report["performanceEligible"])
        self.assertFalse(report["nativeEpisodeFactsChecked"])
        self.assertFalse(report["parkSpansChecked"])
        # This is the process runner's lifecycle output, explicitly not root VM episode facts.
        facts = [json.loads(s) for s in (self.run_dir / "facts.jsonl").read_text().splitlines()]
        for agent in ("agent-1", "agent-2"):
            rows = [json.loads(line) for line in (self.run_dir / "logs" / f"{agent}.runner.log").read_text().splitlines()]
            self.assertEqual(rows[-1], {"done": True, "why": "episodes spent", "episodes": 3})
            log = (self.run_dir / "logs" / f"{agent}.log").read_text()
            for episode in range(1, 4):
                self.assertEqual(log.count(f"[swarm rehearse] episode {episode} starts"), 1)
        manifest = json.loads((self.run_dir / "manifest.json").read_text())
        self.assertEqual(manifest["sandbox"]["kind"], "process")
        self.assertEqual(manifest["stopErrors"], [])
        survivors = [f for f in facts if f.get("k") == "survivors"]
        self.assertEqual({f["agent"] for f in survivors if f["n"] == 0}, {"agent-1", "agent-2"})

    def test_actual_requests_join_invalid_then_valid_decisions_and_reset_retries(self):
        provider = json.loads((self.evidence / "cli" / "provider.json").read_text())["requests"]
        bodies = [json.loads(line) for line in (self.run_dir / "bodies.jsonl").read_text().splitlines()]
        spend = [json.loads(line) for line in (self.run_dir / "spend.jsonl").read_text().splitlines()]
        booked = {row["call"]: row for row in spend if row.get("call") is not None}
        self.assertEqual(Counter(map(canonical, provider)),
                         Counter(canonical(row["requestBody"]) for row in bodies))
        self.assertEqual(len(booked), len(bodies))
        self.assertEqual(len({row["request"] for row in bodies}), len(bodies))
        sequences = defaultdict(list)
        for row in bodies:
            call = booked[row["call"]]
            self.assertEqual(call["status"], 200)
            self.assertEqual((row["request"], row["agent"], row["route"], row["model"], row["status"]),
                             (call["request"], call["agent"], call["route"], call["model"], 200))
            meta = row["requestBody"]["metadata"]
            self.assertNotIn("decision", meta)
            actor = row["agent"].rsplit("/", 1)[-1]
            self.assertEqual(actor, meta["agent"])
            try:
                decode_echo(outcome="complete", status=row["status"], body=canonical(row["responseBody"]),
                            requested_model=MODEL, pins=Pins(MODEL, MODEL, 4096))
                verdict = "valid"
            except DecodeError as error:
                self.assertEqual(str(error), "schema")
                verdict = "invalid"
            sequences[(actor, meta["episode"])].append((row["call"], meta["index"], meta["retry"], verdict))
        expected = [("1", "0", "invalid"), ("1", "1", "valid")]
        expected += [(str(index), "0", "valid") for index in range(2, 11)]
        self.assertEqual(set(sequences), {(f"agent-{agent}", str(episode))
                                         for agent in (1, 2) for episode in range(1, 4)})
        for rows in sequences.values():
            self.assertEqual([row[1:] for row in sorted(rows)], expected)

    def test_duplicate_task_id_fails_even_when_total_count_matches(self):
        def change(rows):
            pings = [r for r in rows if r.get("body", {}).get("a") == "ping"]
            pings[1]["body"]["x"] = pings[0]["body"]["x"]
            return rows
        self.corrupt("inputs.jsonl", change)

    def test_missing_acknowledgement_fails(self):
        def change(rows):
            item = next(r for r in rows if r["kind"] == "task.ping")
            rows.remove(item)
            return rows
        self.corrupt("events.jsonl", change)

    def test_unexpected_task_event_fails(self):
        def change(rows):
            rows.append({"n": max(r["n"] for r in rows) + 1, "seq": rows[-1]["seq"], "t": rows[-1]["t"],
                         "actor": "agent-1", "kind": "task.unexpected", "data": {}})
            return rows
        self.corrupt("events.jsonl", change)

    def test_wrong_recipients_fail(self):
        def change(rows):
            item = next(r for r in rows if r.get("body", {}).get("a") == "say")
            item["body"]["to"] = "agent-99"
            return rows
        self.corrupt("inputs.jsonl", change)

    def test_reordered_model_decision_fails(self):
        def change(rows):
            item = next(r for r in rows if r["requestBody"]["metadata"]["index"] == "2")
            item["responseBody"]["output"][0]["content"][0]["text"] = json.dumps({"order": list(reversed(range(10)))})
            return rows
        self.corrupt("bodies.jsonl", change)

    def test_missing_model_evidence_fails(self):
        self.corrupt("bodies.jsonl", lambda rows: rows[1:])

    def test_unplanned_model_and_truncated_evidence_fail(self):
        for key, value in (("model", "unplanned"), ("truncated", {"request": False, "response": True})):
            with self.subTest(field=key):
                def change(rows):
                    rows[0][key] = value
                    return rows
                self.corrupt("bodies.jsonl", change)


    def test_model_pin_is_external_to_the_body_and_booking(self):
        def change(rows):
            rows[0]["model"] = "other-model"
            rows[0]["requestBody"]["model"] = "other-model"
            rows[0]["responseBody"]["model"] = "other-model"
            return rows
        self.corrupt("bodies.jsonl", change)
        with self.assertRaisesRegex(WorkloadError, "gateway model differs from pin"):
            verify_run(self.run_dir, 2, expected_model="different-pinned-model")

    def test_booking_and_body_join_request_route_and_model(self):
        for filename in ("spend.jsonl", "bodies.jsonl"):
            for key, value in (("request", "other-request"), ("route", "/v1/chat/completions"),
                               ("model", "other-model")):
                with self.subTest(file=filename, field=key):
                    def change(rows):
                        row = next(r for r in rows if r.get("route") == "/v1/responses")
                        row[key] = value
                        return rows
                    self.corrupt(filename, change)

    def test_request_recipe_and_actual_profile_mismatches_fail(self):
        mutations = [
            lambda b: b["requestBody"].update(reasoning={"effort": "low"}),
            lambda b: b["requestBody"].update(service_tier="auto"),
            lambda b: b["requestBody"].update(input="different work"),
            lambda b: b["requestBody"].update(extra="unplanned"),
            lambda b: b["responseBody"].update(service_tier="priority"),
            lambda b: b["responseBody"].pop("service_tier"),
            lambda b: b["responseBody"]["usage"]["output_tokens_details"].update(reasoning_tokens=1),
            lambda b: b["responseBody"]["usage"].pop("output_tokens_details"),
        ]
        for index, mutate in enumerate(mutations):
            with self.subTest(index=index):
                def change(rows):
                    mutate(rows[0])
                    return rows
                self.corrupt("bodies.jsonl", change)

    def test_missing_duplicate_and_misclaimed_logical_retries_fail(self):
        for index, original_retry, replacement in (
            ("1", "1", "0"),  # Duplicate the invalid attempt's identity.
            ("1", "1", "2"),  # Skip the required retry.
            ("1", "0", "1"),  # A first attempt cannot already be a retry.
            ("2", "0", "1"),  # Retry numbering resets after a valid decision.
            ("1", "1", "01"), ("1", "1", 1), ("1", "1", True),
            ("1", "1", None),
        ):
            with self.subTest(index=index, replacement=replacement):
                def change(rows):
                    meta = next(row["requestBody"]["metadata"] for row in rows
                                if row["requestBody"]["metadata"]["index"] == index
                                and row["requestBody"]["metadata"]["retry"] == original_retry)
                    if replacement is None:
                        meta.pop("retry")
                    else:
                        meta["retry"] = replacement
                    return rows
                self.corrupt("bodies.jsonl", change)
        for field in ("index", "episode"):
            def missing(rows):
                rows[0]["requestBody"]["metadata"].pop(field)
                return rows
            self.corrupt("bodies.jsonl", missing)

    def test_reused_authenticated_request_for_distinct_calls_fails(self):
        with tempfile.TemporaryDirectory(prefix="corrupted-", dir=self.evidence) as copied:
            target = Path(copied) / "run"
            shutil.copytree(self.run_dir, target)
            bodies = [json.loads(line) for line in (target / "bodies.jsonl").read_text().splitlines()]
            source, changed = sorted(bodies, key=lambda row: row["call"])[:2]
            for filename in ("bodies.jsonl", "spend.jsonl"):
                path = target / filename
                rows = [json.loads(line) for line in path.read_text().splitlines()]
                for row in rows:
                    if row.get("call") == changed["call"]:
                        row["request"] = source["request"]
                path.write_text("\n".join(json.dumps(row) for row in rows) + "\n")
            with self.assertRaisesRegex(WorkloadError, "duplicate request record"):
                verify_run(target, 2, expected_model=MODEL)

    def test_replay_or_accounting_failure_rejects_completed_work(self):
        def bad_replay(value):
            value["match"] = False
            return value
        self.corrupt("replay.json", bad_replay)
        def held(value):
            value["heldReservations"] = 1
            return value
        self.corrupt("ledger-detail.json", held)


if __name__ == "__main__":
    unittest.main()
