import copy
import unittest

import verify_native
from verify_native import clean_episode, pairs, receipt_version, restored_identity, world_agent_names


class EpisodeAcceptance(unittest.TestCase):
    def setUp(self):
        self.episode = {
            "state": "exited", "exit_code": 0, "oom_kills": 0, "escaped": 0,
            "cgroup_empty": True, "agent_procs": 0, "truncated": False,
        }

    def test_usage_only_ledger_and_historical_holds(self):
        ledger = {"formatVersion": 2, "complete": True, "reconciled": True,
                  "sealed": True, "spendReconciled": True, "blocked": False,
                  "heldReservations": 0, "unknownSettlements": 0,
                  "uncertainSettlements": 0, "budgetViolations": 0,
                  "storageFailures": 0, "agents": {"agent-1": {"calls": 1, "open": 0}}}
        verify_native.clean_ledger(ledger)
        for change in ({"heldReservations": 1}, {"unknownSettlements": 1},
                       {"uncertainSettlements": 1}, {"formatVersion": 3},
                       {"formatVersion": True}, {"heldNusd": 0},
                       {"agents": {"agent-1": {"calls": 1, "open": 1}}}):
            with self.subTest(change=change), self.assertRaises(ValueError):
                verify_native.clean_ledger(dict(ledger, **change))
        historical = dict(ledger, formatVersion=1, heldNusd=0, spentNusd=123,
                          agents={"agent-1": {"calls": 1, "open": 0, "heldNusd": 0}})
        verify_native.clean_ledger(historical)
        with self.assertRaises(ValueError):
            verify_native.clean_ledger(dict(historical, heldNusd=1))

    def test_start_timings_are_summarised_per_role_and_stage(self):
        facts = {"a": [{"k": "timing", "phase": "boot", "ms": 700}, {"k": "ready"}],
                 "b": [{"k": "timing", "phase": "boot", "ms": 900}], "w": [{"k": "timing", "phase": "boot", "ms": 650}]}
        selected = {"a": {"role": "agent"}, "b": {"role": "agent"}, "w": {"role": "world-live"}}
        self.assertEqual(verify_native.start_timings(facts, selected),
                         {"agent/boot": {"count": 2, "min": 700, "median": 900, "max": 900},
                          "world-live/boot": {"count": 1, "min": 650, "median": 650, "max": 650}})

    def test_edge_and_gateway_refusals_are_counted(self):
        import tempfile, json as j, pathlib
        d = pathlib.Path(tempfile.mkdtemp())
        rows = [{"status": 200, "path": "/world/view"},
                {"status": 429, "path": "", "refused": "connections"},
                {"status": 0, "path": "/world/wait", "refused": "client gone"}]
        (d / "access.jsonl").write_text("".join(j.dumps(r) + "\n" for r in rows))
        self.assertEqual(verify_native.edge_refusals(d / "access.jsonl"),
                         {"limit_refusals": 1, "reasons": {"connections": 1, "client gone": 1}})
        self.assertIsNone(verify_native.edge_refusals(d / "absent.jsonl"))
        (d / "spend.jsonl").write_text(j.dumps({"call": None, "basis": "refused", "status": 401}) + "\n"
                                       + j.dumps({"call": 3, "basis": "usage", "status": 200}) + "\n")
        self.assertEqual(verify_native.gateway_refusals(d / "spend.jsonl"), {"401": 1})

    def test_an_earlier_episode_may_end_at_its_deadline_the_last_must_exit_0(self):
        ep = {"state": "deadline", "exit_code": 1, "oom_kills": 0, "escaped": 0, "cgroup_empty": True,
              "agent_procs": 0, "truncated": False}
        verify_native.clean_episode(ep, None, last=False)  # mapw9: nanocodex worked a whole 240 s episode
        with self.assertRaises(ValueError):
            verify_native.clean_episode(ep, None)
        with self.assertRaises(ValueError):
            verify_native.clean_episode(dict(ep, state="oom"), None, last=False)
        with self.assertRaises(ValueError):
            verify_native.clean_episode(dict(ep, oom_kills=1), None, last=False)

    def test_truncated_agent_output_is_allowed_only_where_asked(self):
        ep = {"state": "exited", "exit_code": 0, "oom_kills": 0, "escaped": 0, "cgroup_empty": True,
              "agent_procs": 0, "truncated": True}
        verify_native.clean_episode(ep, None, allow_truncated=True)
        with self.assertRaises(ValueError):
            verify_native.clean_episode(ep, None)
        with self.assertRaises(ValueError):
            verify_native.clean_episode(dict(ep, exit_code=1), None, allow_truncated=True)

    def test_agent_episodes_are_capped_world_episodes_exact(self):
        ok = verify_native.episode_count_ok
        self.assertTrue(ok([1, 2], "agent", 2))
        self.assertTrue(ok([1], "agent", 2))  # mapint-mock3: an agent not woken again
        self.assertFalse(ok([], "agent", 2))
        self.assertFalse(ok([1, 2, 3], "agent", 2))
        self.assertFalse(ok([2], "agent", 2))
        self.assertFalse(ok([1, 1], "agent", 2))
        self.assertTrue(ok([1], "live_world", 2))
        self.assertFalse(ok([1, 2], "replay_world", 2))

    def test_world_may_close_itself_or_be_closed_last(self):
        o, a, c = {"k": "open"}, {"k": "act"}, {"k": "close"}
        closed, open_ = {"state": "closed"}, {"state": "open"}
        self.assertTrue(verify_native.world_opened_and_closed([o, a, c], closed))
        # mapint-mock3: mapnet closed itself at its time limit; no close input was recorded
        self.assertTrue(verify_native.world_opened_and_closed([o, a, a], closed))
        self.assertFalse(verify_native.world_opened_and_closed([o, a, a], open_))
        self.assertFalse(verify_native.world_opened_and_closed([a, o, c], closed))
        self.assertFalse(verify_native.world_opened_and_closed([o, c, a], closed))
        self.assertFalse(verify_native.world_opened_and_closed([], closed))

    def test_cleaned_failure_is_not_successful_work(self):
        clean_episode(self.episode)
        for mutation in (
            {"state": "deadline"}, {"exit_code": 1}, {"signal": 9},
            {"oom_kills": 1}, {"escaped": 1}, {"truncated": True},
            {"cgroup_empty": False}, {"agent_procs": 1},
        ):
            with self.subTest(mutation=mutation), self.assertRaises(ValueError):
                clean_episode(dict(self.episode, **mutation))

    def test_world_eof_is_role_specific_and_bounded(self):
        ended = dict(self.episode, state="cancelled", exit_code=None, signal=15)
        clean_episode(ended, "world stream closed by the host")
        for reason in (None, "world deadline", "world ended"):
            with self.subTest(reason=reason), self.assertRaises(ValueError):
                clean_episode(ended, reason)
        forced = copy.deepcopy(ended)
        forced["signal"] = 9
        with self.assertRaises(ValueError):
            clean_episode(forced, "world stream closed by the host")

    def test_native_world_identity_mapping_is_exact_and_unique(self):
        guests = [{"role": "agent", "participant": "local/agent-1"},
                  {"role": "agent", "participant": "local/agent-2"},
                  {"role": "world-live", "participant": "world"}]
        self.assertEqual(world_agent_names(guests), {"agent-1", "agent-2"})
        for name in ("remote/agent-1", "local/", "local/local/agent-1"):
            with self.subTest(name=name), self.assertRaises(ValueError):
                world_agent_names([{"role": "agent", "participant": name}])
        with self.assertRaises(ValueError):
            world_agent_names([guests[0], guests[0]])

    def test_duplicate_result_fields_refuse(self):
        with self.assertRaises(ValueError):
            pairs([("match", False), ("match", True)])

    def test_warm_protocol_does_not_relax_cold_or_unknown_types(self):
        row = {"protocol": "openswarm.lifecycle.receipt.v2",
               "status": {"role": "template", "state": "sealing"}, "fact": None}
        receipt_version(row, True)
        with self.assertRaises(ValueError):
            receipt_version(row, False)
        row["protocol"] = "openswarm.lifecycle.receipt.v1"
        with self.assertRaises(ValueError):
            receipt_version(row, True)
        row["status"] = {"role": "agent", "state": "running"}
        row["fact"] = {"k": "bound"}
        with self.assertRaises(ValueError):
            receipt_version(row, False)
        row["protocol"] = "openswarm.lifecycle.receipt.v99"
        with self.assertRaises(ValueError):
            receipt_version(row, True)

    def test_no_clone_identity_without_actual_ordered_restore_facts(self):
        facts = [{"k": "facts", "v": 2}, {"k": "restored", "generation": 1},
                 {"k": "bound", "boot_id": "00112233-4455-4677-8899-aabbccddeeff",
                  "random_sample": "12" * 32, "realtime_s": 1791940000},
                 {"k": "launches", "digest": "34" * 32}]
        restored_identity(facts)
        for bad in (facts[:1] + facts[2:], facts + [facts[2]],
                    facts[:1] + [{"k": "restored", "generation": 0}] + facts[2:]):
            with self.subTest(bad=bad), self.assertRaises(ValueError):
                restored_identity(bad)


if __name__ == "__main__":
    unittest.main()
