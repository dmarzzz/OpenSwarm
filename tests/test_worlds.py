"""Compatibility and hostile-evidence checks at the public world/replay boundary."""
from copy import deepcopy
import json
import os
from pathlib import Path
import tempfile
import unittest

from openswarm.worlds import Engine, TASKS
from openswarm.worlds.engine import dumps
from openswarm.worlds.replay import ReplayError, replay
from openswarm.replay import check


FIXTURES = Path(__file__).parents[1] / "src" / "openswarm" / "worlds" / "fixtures"
WORLD_NAMES = {
    "market", "sites", "jobs", "recall", "echo", "blackout", "relay",
    "assembly", "dispatch", "escrow", "audit", "quorum", "wildfire", "dossier",
}


class WorldsTest(unittest.TestCase):
    def test_all_predecessor_recordings_reproduce(self):
        """All 14 real-service scripted recordings retain exact events/scores."""
        self.assertEqual(set(TASKS), WORLD_NAMES)
        covered = set()
        for fixture in sorted(FIXTURES.iterdir()):
            if not fixture.is_dir():
                continue
            with self.subTest(world=fixture.name):
                result = check(fixture, legacy=True)
                self.assertTrue(result["ok"], result)
                covered.add(result["final"]["task"])
        self.assertEqual(covered, WORLD_NAMES)

    def test_shared_world_identity_budgets_and_messages(self):
        inputs, events = [], []
        config = {
            "task": "market", "seed": "public-boundary", "agents": ["box/a", "box/b", "box/c"],
            "teams": {"team": ["box/a", "box/b"]}, "durationS": 10,
            "channels": {"topology": "team", "public": False, "messageBudget": 1},
            "budget": {"actions": 1, "perSecond": 1, "burst": 1},
        }
        engine = Engine(config, on_input=lambda value: inputs.append(deepcopy(value)),
                        on_event=lambda value: events.append(deepcopy(value)))
        engine.open(1000)
        cursor = engine.cursor
        self.assertFalse(engine.act(1001, "intruder", {"a": "say", "to": "team", "text": "forged"})["ok"])
        self.assertTrue(engine.act(1002, "box/a", {"a": "say", "to": "team", "text": "hello\x00world"})["ok"])
        self.assertIn("messages", engine.wait_ready("box/b", cursor, ["messages"]))
        self.assertFalse(engine.messages("box/c")["messages"])
        self.assertEqual(engine.messages("box/b")["messages"][0]["from"], "box/a")
        self.assertFalse(engine.act(4000, "box/a", {"a": "say", "to": "team", "text": "over budget"})["ok"])
        first = engine.act(4001, "box/a", {"a": "order", "side": "buy", "price": 10})
        self.assertTrue(first["ok"], first)
        self.assertFalse(engine.act(7000, "box/a", {"a": "order", "side": "buy", "price": 11})["ok"])
        engine.advance(11000)
        rebuilt, rebuilt_events = replay(config, inputs)
        self.assertEqual(events, rebuilt_events)
        self.assertEqual(dumps(engine.final()), dumps(rebuilt.final()))
        self.assertEqual(engine.state, "closed")

    def test_external_world_code_is_never_loaded(self):
        for bundle in ({"dir": "/untrusted/world"}, None, {}):
            with self.subTest(bundle=bundle), self.assertRaisesRegex(ValueError, "sandboxed world host"):
                Engine({"task": "market", "agents": 3, "bundle": bundle})
        with self.assertRaisesRegex(ValueError, "unknown built-in world"):
            Engine({"task": "arbitrary.module", "agents": 3})

    def test_replay_refuses_sequence_kind_and_time_corruption(self):
        config = {"task": "market", "agents": 3, "durationS": 1}
        valid = [{"seq": 1, "t": 100, "k": "open"}]
        for corrupt in (
            [{"seq": 2, "t": 100, "k": "open"}],
            valid + [{"seq": 1, "t": 100, "k": "open"}],
            valid + [{"seq": 2, "t": 99, "k": "close", "why": "test"}],
            valid + [{"seq": 2, "t": 101, "k": "unknown"}],
            [{"seq": True, "t": 100, "k": "open"}],
        ):
            with self.subTest(inputs=corrupt), self.assertRaises(ReplayError):
                replay(config, corrupt)
        engine, _ = replay(config, valid, finish=False)
        self.assertEqual(engine.state, "open")


class EvidenceTest(unittest.TestCase):
    def setUp(self):
        self.temp = tempfile.TemporaryDirectory()
        self.addCleanup(self.temp.cleanup)
        self.root = Path(self.temp.name)
        config = {"task": "market", "agents": 3, "durationS": 1, "seed": "evidence"}
        inputs, events = [], []
        engine = Engine(config, on_input=inputs.append, on_event=events.append)
        engine.open(100)
        engine.act(101, "agent-1", {"a": "order", "side": "buy", "price": 10})
        engine.close(900, "test completed")
        for name, value in (("arena-config.json", config), ("arena-final.json", engine.final())):
            (self.root / name).write_text(dumps(value))
        for name, values in (("arena-inputs.jsonl", inputs), ("arena-events.jsonl", events)):
            (self.root / name).write_text("".join(dumps(value) + "\n" for value in values))

    def test_complete_recording_verifies_every_final_field(self):
        self.assertTrue(check(self.root)["ok"])
        path = self.root / "arena-final.json"
        final = json.loads(path.read_text())
        final["actionsUsed"]["agent-1"] += 1
        path.write_text(dumps(final))
        result = check(self.root)
        self.assertFalse(result["ok"])
        self.assertTrue(result["finalMismatch"])

    def test_missing_evidence_is_not_a_success(self):
        for name in ("arena-config.json", "arena-inputs.jsonl", "arena-events.jsonl", "arena-final.json"):
            path = self.root / name
            saved = path.read_bytes()
            path.unlink()
            with self.subTest(file=name):
                self.assertFalse(check(self.root)["ok"])
            path.write_bytes(saved)

    def test_event_and_score_forgery_are_detected(self):
        path = self.root / "arena-events.jsonl"
        events = [json.loads(line) for line in path.read_text().splitlines()]
        events[0]["actor"] = "forged"
        path.write_text("".join(dumps(event) + "\n" for event in events))
        result = check(self.root)
        self.assertFalse(result["ok"])
        self.assertEqual(result["eventMismatches"], 1)
        path = self.root / "arena-final.json"
        final = json.loads(path.read_text())
        final["scores"]["fake-agent"] = 1000000
        path.write_text(dumps(final))
        self.assertEqual(check(self.root)["scoreMismatches"], 1)

    def test_symlink_and_fifo_evidence_fail_without_blocking(self):
        path = self.root / "arena-events.jsonl"
        other = self.root / "other"
        path.rename(other)
        path.symlink_to(other)
        self.assertFalse(check(self.root)["ok"])
        path.unlink()
        os.mkfifo(path)
        self.assertFalse(check(self.root)["ok"])

    def test_json_ambiguity_is_rejected(self):
        path = self.root / "arena-final.json"
        for invalid in ('{"scores":{},"scores":{}}', '{"scores":{"agent-1":NaN}}'):
            path.write_text(invalid)
            self.assertFalse(check(self.root)["ok"])


if __name__ == "__main__":
    unittest.main()
