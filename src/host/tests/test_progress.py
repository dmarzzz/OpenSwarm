"""Offline tests for a host run's progress: the persisted phase and heartbeat, and `ps` freshness.

A scripted remote stands in for SSH and the clock is injected; nothing here touches a network or a VM.
Run: python3 -I -m unittest discover -s src/host/tests -v
"""
import argparse
import contextlib
import io
import json
import os
import shutil
import subprocess
import sys
import tempfile
import threading
import time
import unittest
from pathlib import Path
from unittest import mock

HOST = Path(__file__).resolve().parents[1]
sys.path.insert(0, str(HOST))

from oswhost import deploy  # noqa: E402
from oswhost.core import read_json  # noqa: E402

T0 = 1_792_000_000.0  # 2026-10-14T17:46:40Z


class Clock:
    def __init__(self, t: float = T0):
        self.t = t

    def __call__(self) -> float:
        return self.t


class Answer:
    def __init__(self, rc: int, text: str):
        self.rc, self.text = rc, text


class ScriptedRun:
    """A run whose host answers each poll from `answers` in order (an exception is raised, not returned)."""

    def __init__(self, answers):
        self.id = "r1021-120000"
        self.answers = list(answers)
        self.commands = []

    def remote(self, user):
        assert user == "root"
        return self

    def run(self, command, stdin=None, timeout=None):
        self.commands.append((command, stdin, timeout))
        a = self.answers.pop(0)
        if isinstance(a, Exception):
            raise a
        return a


SUMMARY = {"ready": 2, "agents_seen": 2, "acting": 1, "actions": 3, "calls": 4, "input_tokens": 10,
           "output_tokens": 5}


class Project:
    """A project with its own state directory, removed at the test's end."""

    def __init__(self, case: unittest.TestCase):
        self.dir = Path(tempfile.mkdtemp(prefix="osw-progress-test-"))
        case.addCleanup(shutil.rmtree, self.dir, True)
        (self.dir / "proj").mkdir()
        (self.dir / "proj" / "openswarm.toml").write_text("")
        env = mock.patch.dict(os.environ, {"OPENSWARM_STATE_DIR": str(self.dir / "state")})
        env.start()
        case.addCleanup(env.stop)
        self.project = deploy.Project(self.dir / "proj" / "openswarm.toml")


CLEAN = deploy.clean_summary(SUMMARY)


class Heartbeat(unittest.TestCase):
    RUN = "r1021-120000"

    def setUp(self):
        self.p = Project(self).project
        self.record = {"id": self.RUN, "state": "running", "started_at": T0, "agents": 2}
        self.p.save_run(self.record)
        self.clock = Clock()

    def progress(self, answers):
        return deploy.Progress(ScriptedRun(answers), 2, project=self.p, clock=self.clock)

    def saved(self) -> dict:
        return read_json(deploy.progress_path(self.p, self.RUN))

    def test_a_poll_persists_heartbeat_and_summary_and_a_step_its_phase(self):
        before = self.p.run_record(self.RUN).read_bytes()
        pr = self.progress([Answer(0, "noise\n" + json.dumps(SUMMARY) + "\n")])
        pr.step("execute")
        self.clock.t += 12
        self.assertEqual(pr.tick(), CLEAN)
        saved = self.saved()
        self.assertEqual((saved["id"], saved["phase"], saved["phase_at"]), (self.RUN, "execute", "2026-10-14T17:46:40Z"))
        self.assertEqual(saved["heartbeat_at"], "2026-10-14T17:46:52Z")
        self.assertEqual((saved["progress"], saved["failed_polls"]), (CLEAN, 0))
        self.assertEqual(self.p.run_record(self.RUN).read_bytes(), before, "the run record is never written")
        self.assertEqual([r["id"] for r in self.p.runs()], [self.RUN], "the progress file is no run record")

    def test_failed_polls_count_up_keep_the_last_heartbeat_and_reset_on_success(self):
        pr = self.progress([Answer(0, json.dumps(SUMMARY)), Answer(255, ""), OSError("ssh: timeout"),
                            Answer(0, "not json"), Answer(0, json.dumps(SUMMARY))])
        pr.tick()
        first = self.saved()["heartbeat_at"]
        for n in (1, 2, 3):
            self.clock.t += 10
            self.assertIsNone(pr.tick())
            self.assertEqual((self.saved()["failed_polls"], self.saved()["heartbeat_at"]), (n, first))
        self.clock.t += 10
        pr.tick()
        self.assertEqual((self.saved()["failed_polls"], self.saved()["heartbeat_at"]), (0, "2026-10-14T17:47:20Z"))

    def test_a_concurrent_stop_is_never_overwritten_and_ends_the_heartbeat(self):
        """`openswarm stop RUN` from a second shell leaves its `.stop` marker and then writes `stopped` with its
        receipt; the heartbeat of the still-polling `run` writes neither the record nor anything after."""
        pr = self.progress([Answer(0, json.dumps(SUMMARY))] * 4)
        pr.tick()
        (self.p.state / "runs" / f"{self.RUN}.stop").write_text(str(T0))
        stopped = dict(self.record, state="stopped", finished_at=T0 + 5, stop={"clean": True})
        self.p.save_run(stopped)
        heartbeat = self.saved()["heartbeat_at"]
        self.clock.t += 10
        self.assertIsNone(pr.tick())
        self.assertEqual(read_json(self.p.run_record(self.RUN)), stopped)
        self.assertEqual(self.saved()["heartbeat_at"], heartbeat)
        self.assertTrue(pr.halted)

    def test_a_terminal_record_alone_ends_the_heartbeat(self):
        """`down` (or the run's own failure path) writes a terminal state without a marker."""
        pr = self.progress([Answer(0, json.dumps(SUMMARY))] * 2)
        self.p.save_run(dict(self.record, state="failed"))
        pr.tick()
        self.assertFalse(deploy.progress_path(self.p, self.RUN).exists())
        self.assertEqual(read_json(self.p.run_record(self.RUN))["state"], "failed")

    def test_the_thread_stops_polling_once_halted(self):
        run = ScriptedRun([Answer(0, json.dumps(SUMMARY))] * 50)
        pr = deploy.Progress(run, 2, interval=0.01, project=self.p, clock=self.clock)
        self.p.save_run(dict(self.record, state="stopped"))
        pr.start()
        pr.join(5)
        self.assertFalse(pr.is_alive())
        self.assertEqual(len(run.commands), 1, "one poll found the run stopped; no more")

    def test_finish_removes_the_probe_state_on_the_host(self):
        run = ScriptedRun([Answer(0, json.dumps(SUMMARY)), Answer(0, "")])
        pr = deploy.Progress(run, 2, project=self.p, clock=self.clock)
        pr.tick()
        pr.finish()
        self.assertEqual(run.commands[-1][0], "rm -f /run/openswarm-progress/r1021-120000.json "
                         "/run/openswarm-progress/r1021-120000.lock /run/openswarm-progress/r1021-120000.*.tmp")
        never = ScriptedRun([])
        deploy.Progress(never, 2, project=self.p, clock=self.clock).finish()
        self.assertEqual(never.commands, [], "a run that never polled is never reached")

    def test_a_failed_cleanup_never_raises(self):
        run = ScriptedRun([Answer(0, json.dumps(SUMMARY)), OSError("ssh: gone")])
        pr = deploy.Progress(run, 2, project=self.p, clock=self.clock)
        pr.tick()
        pr.finish()

    def test_nothing_is_written_after_finish(self):
        pr = self.progress([Answer(0, json.dumps(SUMMARY))])
        pr.finish()
        self.assertIsNone(pr.tick())
        pr.step("execute")
        self.assertFalse(deploy.progress_path(self.p, self.RUN).exists())

    def test_finish_waits_for_a_write_in_flight(self):
        pr = self.progress([])
        done = threading.Event()
        with pr.lock:
            t = threading.Thread(target=lambda: (pr.finish(), done.set()))
            t.start()
            self.assertFalse(done.wait(0.2), "finish returned while a write held the lock")
            self.assertTrue(pr.stop_.is_set(), "stop_ is set before the lock is taken")
        self.assertTrue(done.wait(5))
        t.join(5)

    def test_a_failed_write_never_raises(self):
        pr = self.progress([Answer(0, json.dumps(SUMMARY))])
        with mock.patch.object(deploy, "write_atomic", side_effect=RuntimeError("anything")):
            self.assertEqual(pr.tick(), CLEAN)

    def test_a_malformed_reply_is_a_failed_poll_and_the_thread_survives(self):
        bad = [{"ready": "2"}, [], {**SUMMARY, "calls": -1}, {**SUMMARY, "actions": True}, "x" * 10]
        run = ScriptedRun([Answer(0, json.dumps(b)) for b in bad] + [Answer(0, json.dumps(SUMMARY))] * 50)
        pr = deploy.Progress(run, 2, interval=0.01, project=self.p, clock=self.clock)
        with mock.patch.object(deploy.Progress, "line", side_effect=[KeyError("boom")] + ["ok"] * 100), \
                mock.patch.object(deploy, "say"):
            pr.start()
            deadline = time.monotonic() + 5
            while len(run.commands) < 8 and time.monotonic() < deadline:
                time.sleep(0.01)
            pr.finish()
            pr.join(5)
        self.assertGreaterEqual(len(run.commands), 8, "the thread kept polling after a print raised")
        self.assertEqual(self.saved()["progress"], CLEAN)

    def test_reply_lists_and_names_are_capped_and_printable(self):
        p = deploy.clean_summary({**SUMMARY, "stalled": ["agent-\x1b[2J1", "a" * 500] + [f"agent-{n}" for n in
                                                                                       range(9)],
                                  "stalled_count": 3, "failed": "agent-1", "classes": {"acting": 1}, "world": "?"})
        self.assertEqual(p["stalled"][0], "agent-[2J1")
        self.assertEqual((len(p["stalled"]), len(p["stalled"][1]), p["stalled_count"]), (5, 80, 5))
        self.assertEqual((p["failed"], p["failed_count"]), ([], 0))
        self.assertNotIn("classes", p)
        self.assertNotIn("world", p)
        self.assertFalse(p["stall_check"])


class Freshness(unittest.TestCase):
    def test_stale_only_past_two_intervals_and_one_poll_timeout(self):
        self.assertEqual(deploy.STALE_AFTER_S, 2 * deploy.PROGRESS_POLL_S + deploy.PROGRESS_TIMEOUT_S)
        r = {"state": "running", "phase": "execute", "heartbeat_at": deploy.utc_stamp(T0)}
        slowest_ok = deploy.PROGRESS_POLL_S + deploy.PROGRESS_TIMEOUT_S
        self.assertFalse(deploy.freshness(r, T0 + slowest_ok)["stale"], "every poll answering is never stale")
        at = deploy.freshness(r, T0 + deploy.STALE_AFTER_S)
        self.assertEqual((at["heartbeat_age_s"], at["stale"], at["phase"]), (50, False, "execute"))
        self.assertTrue(deploy.freshness(r, T0 + deploy.STALE_AFTER_S + 1)["stale"])

    def test_before_the_first_heartbeat_the_phase_start_counts(self):
        r = {"state": "running", "phase_at": deploy.utc_stamp(T0)}
        self.assertEqual(deploy.freshness(r, T0 + 5)["heartbeat_age_s"], 5)
        self.assertTrue(deploy.freshness(r, T0 + 51)["stale"])

    def test_no_stamp_is_unknown_and_a_finished_run_has_none(self):
        self.assertEqual(deploy.freshness({"state": "running", "heartbeat_at": "yesterday"}, T0),
                         {"phase": None, "heartbeat_at": "yesterday", "heartbeat_age_s": None, "stale": None})
        self.assertEqual(deploy.freshness({"state": "exporting", "heartbeat_at": deploy.utc_stamp(T0)}, T0 + 999), {})


class Ps(unittest.TestCase):
    def setUp(self):
        self.p = Project(self).project

    def ps(self, now, json_out=False):
        out = io.StringIO()
        args = argparse.Namespace(project=str(self.p.dir), json=json_out)
        with mock.patch.object(deploy, "running", side_effect=lambda r: r["state"] == "running"), \
                contextlib.redirect_stdout(out):
            self.assertEqual(deploy.cmd_ps(args, now=now), 0)
        return out.getvalue()

    def heartbeat(self, run_id, **fields):
        path = deploy.progress_path(self.p, run_id)
        path.parent.mkdir(exist_ok=True)
        path.write_text(json.dumps(dict(fields, id=run_id)))

    def test_ps_shows_the_age_and_marks_a_stale_run(self):
        self.p.save_run({"id": "r1021-120000", "state": "running", "started_at": T0, "agents": 2})
        self.heartbeat("r1021-120000", phase="execute", heartbeat_at=deploy.utc_stamp(T0), failed_polls=0)
        self.p.save_run({"id": "r1021-110000", "state": "completed", "started_at": T0 - 3600, "agents": 2,
                         "results": {"calls": 7, "replay_match": True}})
        self.heartbeat("r1021-110000", heartbeat_at=deploy.utc_stamp(T0 - 3000))
        fresh = self.ps(T0 + 12)
        self.assertRegex(fresh, r"r1021-120000 .* running +.* 12s ago")
        self.assertNotIn("stale", fresh)
        stale = self.ps(T0 + 95)
        self.assertRegex(stale, r"r1021-120000 .* running \(stale\) .* 95s ago")
        self.assertIn("no heartbeat from the run host for over 50 s", stale)
        rows = {r["run"]: r for r in json.loads(self.ps(T0 + 95, json_out=True))["runs"]}
        self.assertEqual((rows["r1021-120000"]["stale"], rows["r1021-120000"]["heartbeat_age_s"]), (True, 95))
        self.assertEqual(rows["r1021-120000"]["phase"], "execute")
        self.assertNotIn("stale", rows["r1021-110000"], "a finished run has no freshness")
        self.assertEqual(rows["r1021-110000"]["state"], "completed")

    def test_a_stop_in_progress_reads_stopping_not_stale(self):
        self.p.save_run({"id": "r1021-120000", "state": "running", "started_at": T0, "agents": 2})
        self.heartbeat("r1021-120000", heartbeat_at=deploy.utc_stamp(T0))
        (self.p.state / "runs" / "r1021-120000.stop").write_text("")
        row = json.loads(self.ps(T0 + 300, json_out=True))["runs"][0]
        self.assertEqual((row["state"], row["stale"]), ("stopping", False))

    def test_ps_says_a_poll_is_catching_up(self):
        self.p.save_run({"id": "r1021-120000", "state": "running", "started_at": T0, "agents": 2})
        self.heartbeat("r1021-120000", heartbeat_at=deploy.utc_stamp(T0), progress=dict(SUMMARY, catching_up=True))
        self.assertIn("r1021-120000: catching up on the host's logs, no stall claimed (as of the last heartbeat)",
                      self.ps(T0 + 1))

    def test_an_unreadable_progress_file_is_no_heartbeat(self):
        self.p.save_run({"id": "r1021-120000", "state": "running", "started_at": T0, "agents": 2})
        path = deploy.progress_path(self.p, "r1021-120000")
        path.parent.mkdir()
        path.write_text("{torn")
        row = json.loads(self.ps(T0, json_out=True))["runs"][0]
        self.assertEqual((row["state"], row["heartbeat_age_s"], row["stale"]), ("running", None, None))

    def test_a_dead_controller_is_process_gone_not_stale(self):
        self.p.save_run({"id": "r1021-120000", "state": "running", "started_at": T0, "agents": 2, "pid": 1})
        self.heartbeat("r1021-120000", heartbeat_at=deploy.utc_stamp(T0))
        out = io.StringIO()
        args = argparse.Namespace(project=str(self.p.dir), json=True)
        with mock.patch.object(deploy, "running", return_value=False), contextlib.redirect_stdout(out):
            deploy.cmd_ps(args, now=T0 + 999)
        row = json.loads(out.getvalue())["runs"][0]
        self.assertEqual(row["state"], "running (process gone)")
        self.assertNotIn("stale", row)


NOW_MS = int(T0 * 1000)


def ms_ago(seconds: float) -> int:
    return NOW_MS - int(seconds * 1000)


class Probe(unittest.TestCase):
    """The PROGRESS script as the host runs it (`python3 -I -`), against a scratch tree shaped like
    `/var/lib/openswarm/<run>`: the helper's `public/lifecycle.jsonl` and `helper/event-*.json`, the Witness's
    `witness/inputs.jsonl` and `witness/events.jsonl`, the gateway's `gateway/spend.jsonl` and
    `public/calls.jsonl`, the edge's `public/access.jsonl`. The probes pass a 60 s threshold (the controller passes
    STALL_AFTER_S) and a scratch state directory in place of `/run/openswarm-progress`."""

    RUN = "r1021-120000"

    def setUp(self):
        top = Path(tempfile.mkdtemp(prefix="osw-probe-test-"))
        self.addCleanup(shutil.rmtree, top, True)
        self.root = top / "var-lib-openswarm"
        self.base = self.root / self.RUN
        for d in ("public", "helper", "witness", "gateway"):
            (self.base / d).mkdir(parents=True)

    @staticmethod
    def script(chunk: int = 0) -> str:
        """The probe, with a smaller read chunk when `chunk` is given."""
        if not chunk:
            return deploy.PROGRESS
        assert "LIST, CHUNK = 5, 32 << 20" in deploy.PROGRESS
        return deploy.PROGRESS.replace("LIST, CHUNK = 5, 32 << 20", f"LIST, CHUNK = 5, {chunk}")

    def write(self, rel: str, rows, tail: str = ""):
        (self.base / rel).write_text("".join(json.dumps(r) + "\n" for r in rows) + tail)

    def lifecycle(self, agents: dict):
        """`agents`: name -> [(state, seconds ago, failure)], in order; the world's own lines are mixed in."""
        rows = [{"seq": 0, "atMs": ms_ago(300), "participant": "world", "role": "live_world", "state": "running",
                 "failure": None, "fact": None}]
        for n, states in agents.items():
            for state, ago, failure in states:
                rows.append({"seq": len(rows), "atMs": ms_ago(ago), "participant": f"local/{n}", "role": "agent",
                             "state": state, "failure": failure, "fact": None})
        self.write("public/lifecycle.jsonl", rows)

    def probe(self, stall_s: float = 60, state=None, now_ms: int = NOW_MS, chunk: int = 0,
              episodes: int = 0) -> dict:
        """One poll. Without `state` a fresh state directory, so the whole tree is read from byte 0."""
        if state is None:
            state = Path(tempfile.mkdtemp(prefix="state-", dir=self.root.parent))
            self.addCleanup(shutil.rmtree, state, True)
        out = subprocess.run([sys.executable, "-I", "-", self.RUN, f"{stall_s:g}", str(self.root), str(now_ms),
                              str(state)] + ([str(episodes)] if episodes else []),
                             input=self.script(chunk).encode(), capture_output=True, timeout=30,
                             check=True)
        lines = out.stdout.decode().strip().splitlines()
        self.assertEqual(len(lines), 1, out.stderr.decode())
        return json.loads(lines[0])

    def running(self, since: float):
        return [("registered", since + 2, None), ("starting", since + 1, None), ("running", since, None)]

    def test_classifies_acting_waiting_stalled_failed_and_starting(self):
        self.lifecycle({
            "agent-1": self.running(250),  # acted 5 s ago
            "agent-2": self.running(250),  # acted 100 s ago: stalled
            "agent-3": self.running(10),  # running for 10 s, no input yet: waiting
            "agent-4": self.running(150),  # running 150 s, never acted: stalled
            "agent-5": self.running(250)[:2] + [("failed", 240, "unknown_outcome")],
            "agent-6": [("registered", 20, None), ("starting", 19, None)],
            "agent-7": self.running(250) + [("stopping", 3, None), ("stopped", 2, None)],
        })
        self.write("witness/inputs.jsonl", [
            {"seq": 1, "t": ms_ago(200), "k": "open"},
            {"seq": 2, "t": ms_ago(100), "k": "act", "agent": "agent-2", "body": {"a": "say", "text": "hi"}},
            {"seq": 3, "t": ms_ago(5), "k": "act", "agent": "agent-1", "body": {"a": "contribute", "amount": 1}},
        ], tail='{"seq":4,"t":')  # a torn last line while the Witness appends
        self.write("witness/events.jsonl", [
            {"n": 1, "seq": 1, "t": 0, "actor": "arena", "kind": "task.post", "data": {"type": "open"}},
            {"n": 2, "seq": 1, "t": 0, "actor": "agent-1", "kind": "score", "data": {"value": 0.0}},
            {"n": 3, "seq": 2, "t": 100000, "actor": "agent-2", "kind": "task.post", "data": {"text": "hi"}},
            {"n": 4, "seq": 3, "t": 195000, "actor": "agent-1", "kind": "task.contribute", "data": {}},
        ])
        self.write("gateway/spend.jsonl", [{"input_tokens": 100, "output_tokens": 7}, {"input_tokens": 50}])
        p = self.probe()
        self.assertEqual(p["classes"], {"starting": 1, "waiting": 1, "acting": 1, "finished": 0, "stalled": 2,
                                        "stopped": 1, "failed": 1})
        self.assertEqual((p["stalled"], p["stalled_count"]), (["agent-2", "agent-4"], 2))
        self.assertEqual((p["failed"], p["failed_count"]), (["agent-5 (unknown_outcome)"], 1))
        self.assertEqual((p["ready"], p["agents_seen"], p["world"], p["stall_check"]), (4, 7, "open", True))
        self.assertEqual((p["acting"], p["actions"], p["calls"], p["input_tokens"], p["output_tokens"]),
                         (2, 2, 2, 150, 7))
        line = deploy.Progress(None, 7).line(p)
        self.assertIn("agents ready 4/7, acting 1, waiting 1, finished 0, stalled 2, failed 1", line)
        self.assertEqual(deploy.Progress.trouble(p),
                         "stalled agent-2, agent-4 (no request, input or model call for over 60 s; a heuristic); "
                         "failed agent-5 (unknown_outcome)")

    def test_the_controllers_probe_line_at_open_is_read_from_its_log(self):
        """The controller prints its probe line once, before the world opens; the probe answers it from the log's
        tail, keeps it in its state, and still answers it after the log outgrew the 64 KiB tail."""
        self.lifecycle({"agent-1": self.running(10)})
        state = self.root.parent / "probe-state"
        state.mkdir()
        self.assertIsNone(self.probe(state=state)["probes"])
        log = self.base / "controller/evidence/controller-run.log"
        log.parent.mkdir(parents=True)
        line = "probes: 98 passed, 0 skipped, 0 failed, 0 missing"
        log.write_text("x" * 70000 + f"\nopenswarm run: {line}\n")
        p = self.probe(state=state)
        self.assertEqual(p["probes"], line)
        self.assertEqual(deploy.clean_summary(p)["probes"], line)
        with log.open("a") as f:
            f.write("y" * 70000 + "\nopenswarm run: completed (verdict: match); probes: 118 passed\n")
        self.assertEqual(self.probe(state=state)["probes"], line, "kept once found, past the tail")
        self.assertIsNone(self.probe()["probes"], "a fresh state reads only the tail")

    def test_the_open_line_is_checked_like_the_final_line(self):
        """The probe passes the controller's text as written; `clean_summary` keeps it only when `probe_line` (the
        final line's check) accepts it, so a no-break space is refused, never stripped into a different line."""
        self.lifecycle({"agent-1": self.running(10)})
        log = self.base / "controller/evidence/controller-run.log"
        log.parent.mkdir(parents=True)
        said = "probes: 0 passed, 1 skipped (1 no\u00a0kvm), 0 failed, 0 missing"
        log.write_text(f"openswarm run: {said}\n", encoding="utf-8")
        p = self.probe()
        self.assertEqual(p["probes"], said)
        self.assertNotIn("probes", deploy.clean_summary(p))
        self.assertIsNone(deploy.probe_line(said))

    def test_a_malformed_probe_line_is_dropped(self):
        for said in ("probes: 3 passed", "probes: 1 passed, 0 skipped, 0 failed\u202e", 7, "x" * 400):
            self.assertNotIn("probes", deploy.clean_summary(dict(SUMMARY, probes=said)), said)
        kept = "probes: 0 passed, 2 skipped (2 not here), 1 failed, 0 missing"
        self.assertEqual(deploy.clean_summary(dict(SUMMARY, probes=kept))["probes"], kept)

    def test_results_carry_the_controllers_final_probe_line_and_counts(self):
        export = self.root.parent / "export"
        self.assertEqual(deploy.controller_probes(export), {"probes": None, "probe_counts": None})
        evidence = export / f"tree/var/lib/openswarm/{self.RUN}/controller/evidence/{self.RUN}"
        line = "probes: 118 passed, 0 skipped, 0 failed, 0 missing"
        summary = {"passed": 118, "skipped": 0, "failed": 0, "missing": 0, "required": True, "skip_reasons": {},
                   "other_reasons": 0}
        for ms, doc in (("1792571208411", {"probes": {"line": "probes: 1 passed, 0 skipped, 0 failed",
                                                      "summary": dict(summary, passed=1)}}),
                        ("1792571208999", {"probes": {"line": line, "summary": summary}})):
            (evidence / ms).mkdir(parents=True)
            (evidence / ms / "controller.json").write_text(json.dumps(doc))
        self.assertEqual(deploy.controller_probes(export),
                         {"probes": line, "probe_counts": {"passed": 118, "skipped": 0, "failed": 0, "missing": 0}})
        self.assertEqual(deploy.results(mock.Mock(root=self.root.parent))["probes"], line)

    def test_agent_text_never_counts_as_an_action(self):
        """Only the Witness's sequenced inputs say when an agent acted: an agent's message that quotes an input
        line, and the world's narrative events, leave a silent agent stalled."""
        self.lifecycle({"agent-1": self.running(250), "agent-2": self.running(250)})
        quoted = '{"k":"act","agent":"agent-2","t":%d}' % ms_ago(1)
        self.write("witness/inputs.jsonl", [
            {"seq": 1, "t": ms_ago(200), "k": "open"},
            {"seq": 2, "t": ms_ago(1), "k": "act", "agent": "agent-1", "body": {"a": "say", "text": quoted}},
        ])
        self.write("witness/events.jsonl", [
            {"n": 2, "seq": 2, "t": 199000, "actor": "agent-1", "kind": "task.post",
             "data": {"text": "agent-2 is acting right now", "to": ["agent-2"]}},
        ])
        p = self.probe()
        self.assertEqual((p["stalled"], p["classes"]["acting"]), (["agent-2"], 1))

    def test_a_model_call_keeps_a_quiet_agent_waiting_not_stalled(self):
        """A client that keeps calling its model is alive though the world sequenced nothing from it (the chaos100
        runs: agents went minutes between inputs while calling every few seconds). Both the gateway's settled
        lines and its published dispatches count; a call of another agent does not."""
        self.lifecycle({"agent-1": self.running(250), "agent-2": self.running(250), "agent-3": self.running(250)})
        self.write("witness/inputs.jsonl", [{"seq": 1, "t": ms_ago(200), "k": "open"}])
        self.write("gateway/spend.jsonl", [{"at_ms": ms_ago(20), "agent": "local/agent-1", "input_tokens": 9}])
        self.write("public/calls.jsonl", [
            {"at_ms": ms_ago(3), "agent": "local/agent-2", "phase": "dispatched", "call": 1},
            {"at_ms": ms_ago(3), "agent": "", "phase": "refused", "route": "/v1/models"},
        ])
        p = self.probe()
        self.assertEqual((p["classes"]["waiting"], p["stalled"], p["calls"]), (2, ["agent-3"], 1))

    def test_the_worlds_close_event_ends_stall_detection(self):
        """A native Witness log can carry no close input; the world's own close event says the game ended."""
        self.lifecycle({"agent-1": self.running(250)})
        self.write("witness/inputs.jsonl", [{"seq": 1, "t": ms_ago(200), "k": "open"}])
        self.write("witness/events.jsonl", [
            {"n": 9, "seq": 1, "t": 100000, "actor": "agent-1", "kind": "task.post",
             "data": {"type": "close", "text": "an agent cannot close the world"}}])
        p = self.probe()
        self.assertEqual((p["world"], p["stalled"]), ("open", ["agent-1"]))
        self.write("witness/events.jsonl", [
            {"n": 9, "seq": 1, "t": 100000, "actor": "arena", "kind": "task.post",
             "data": {"type": "close", "move": "the game is closed: time limit"}}])
        p = self.probe()
        self.assertEqual((p["world"], p["stalled"]), ("closed", []))

    def done_rows(self, agents: dict):
        """`agents`: name -> (episodes init judged, all exit 0; the `done` reason, or None for no `done` yet)."""
        rows = [{"seq": 0, "atMs": ms_ago(300), "participant": "world", "role": "live_world", "state": "running",
                 "failure": None, "fact": None}]
        for n, (played, why) in agents.items():
            facts = [("registered", None), ("starting", None), ("running", None)]
            for e in range(1, played + 1):
                facts.append(("running", {"k": "episode", "n": e, "state": "exited", "exit_code": 0}))
                facts.append(("running", {"k": "runner", "n": e, "why": "Exited exit Some(0) signal None"}))
            if why is not None:
                facts += [("running", {"k": "done", "why": why}), ("running", {"k": "survivors", "n": 0})]
            for state, fact in facts:
                rows.append({"seq": len(rows), "atMs": ms_ago(250), "participant": f"local/{n}", "role": "agent",
                             "state": state, "failure": None, "fact": fact})
        self.write("public/lifecycle.jsonl", rows)

    def test_an_agent_that_spent_its_episodes_is_finished_not_stalled(self):
        """The guest's `done` fact ends its episode loop while the lifecycle state stays `running` (r1021-212747,
        2026-10-22, DigitalOcean g-32vcpu-128gb: agents 17, 25, 33, 39, 44 and 68 ran 12 of 12 episodes to
        `exited 0`, then `done` `runner exited 0`, and read as stalled for the rest of the game). Finished needs
        the allotment reached: the runner also exits 0 when its edge reads keep failing ("world gone"), and that
        agent, one whose `done` has another reason, and one mid-episode with no request all stay stalled."""
        self.done_rows({"agent-1": (12, "runner exited 0"),  # episodes spent
                        "agent-2": (4, "runner exited 0"),  # world gone mid-game: a clean exit, a dead path
                        "agent-3": (12, "runner exited 1"),
                        "agent-4": (3, None),  # mid-episode, silent
                        "agent-5": (5, None)})  # mid-episode, waiting on the world
        self.write("witness/inputs.jsonl", [{"seq": 1, "t": ms_ago(200), "k": "open"}])
        self.write("public/access.jsonl", [
            {"at_ms": ms_ago(10), "agent": "local/agent-5", "method": "GET", "path": "/world/wait", "status": 200}])
        p = self.probe(episodes=12)
        self.assertEqual(p["classes"], {"starting": 0, "waiting": 1, "acting": 0, "finished": 1, "stalled": 3,
                                        "stopped": 0, "failed": 0})
        self.assertEqual((p["finished"], p["finished_count"], p["stalled"]),
                         (["agent-1"], 1, ["agent-2", "agent-3", "agent-4"]))
        self.assertIn("waiting 1, finished 1, stalled 3", deploy.Progress(None, 5).line(p))
        self.assertNotIn("agent-1", deploy.Progress.trouble(p))
        self.assertEqual(deploy.clean_summary(p)["finished"], ["agent-1"])
        # without the allotment the probe claims no finish: the same agent is stalled
        p = self.probe()
        self.assertEqual((p["finished_count"], p["stalled"][0]), (0, "agent-1"))

    def test_a_malformed_allotment_finishes_no_agent(self):
        self.done_rows({"agent-1": (12, "runner exited 0")})
        self.write("witness/inputs.jsonl", [{"seq": 1, "t": ms_ago(200), "k": "open"}])
        for bad in ("x", "-3", "0", "1.5"):
            state = Path(tempfile.mkdtemp(prefix="state-", dir=self.root.parent))
            out = subprocess.run([sys.executable, "-I", "-", self.RUN, "60", str(self.root), str(NOW_MS), str(state), bad],
                                 input=deploy.PROGRESS.encode(), capture_output=True, timeout=30, check=True)
            p = json.loads(out.stdout.decode().strip().splitlines()[-1])
            self.assertEqual((p["finished_count"], p["stalled"]), (0, ["agent-1"]), bad)

    def test_a_finished_agent_reads_waiting_while_the_world_is_not_open(self):
        """Before the open and after the close no agent is stalled or finished: every running agent waits."""
        self.done_rows({"agent-1": (12, "runner exited 0"), "agent-2": (0, "runner exited 0")})
        p = self.probe(episodes=12)
        self.assertEqual((p["world"], p["classes"]["waiting"], p["finished_count"]), ("waiting", 2, 0))
        self.write("witness/inputs.jsonl", [{"seq": 1, "t": ms_ago(200), "k": "open"},
                                            {"seq": 2, "t": ms_ago(100), "k": "close"}])
        p = self.probe(episodes=12)
        self.assertEqual((p["world"], p["classes"]["waiting"], p["finished_count"]), ("closed", 2, 0))

    def test_a_version_1_probe_state_is_read_again_from_byte_0(self):
        """A state kept by the probe before it read `done` and `episode` facts has passed those lines: an upgrade
        mid-run reads every file again, so a finished agent is not left stalled."""
        self.done_rows({"agent-1": (12, "runner exited 0")})
        self.write("witness/inputs.jsonl", [{"seq": 1, "t": ms_ago(200), "k": "open"}])
        state = self.root.parent / "probe-state-v1"
        state.mkdir()
        lifecycle = (self.base / "public/lifecycle.jsonl").stat()
        old = {"v": 1, "files": {"public/lifecycle.jsonl": {"ino": lifecycle.st_ino, "off": lifecycle.st_size}},
               "agents": {"agent-1": {"state": "running", "since": ms_ago(250), "failure": None}}, "last": {},
               "seen": {}, "open_ms": ms_ago(200), "close_ms": None, "closed": False, "acting": [], "actions": 0,
               "calls": 0, "tin": 0, "tout": 0, "probes": None}
        (state / f"{self.RUN}.json").write_text(json.dumps(old))
        p = self.probe(state=state, episodes=12)
        self.assertEqual((p["finished"], p["stalled"]), (["agent-1"], []))
        self.assertEqual(json.loads((state / f"{self.RUN}.json").read_text())["v"], 2)

    def test_a_progress_file_from_before_the_finished_class_still_reads(self):
        old = dict(SUMMARY, classes={"starting": 0, "waiting": 1, "acting": 1, "stalled": 0, "stopped": 0,
                                     "failed": 0}, stall_check=True)
        p = deploy.clean_summary(old)
        self.assertEqual((p["classes"]["finished"], p["finished"], p["finished_count"], p["stall_check"]),
                         (0, [], 0, True))

    def test_an_agent_blocked_in_a_world_wait_is_not_stalled(self):
        """The world caps a `wait` at 25 s, so an agent waiting on the world makes an edge request at least that
        often; the edge's access lines count as activity, while an agent with none for over the threshold is
        stalled."""
        self.lifecycle({"agent-1": self.running(250), "agent-2": self.running(250)})
        self.write("witness/inputs.jsonl", [{"seq": 1, "t": ms_ago(200), "k": "open"}])
        self.write("public/access.jsonl", [
            {"at_ms": ms_ago(30), "agent": "local/agent-1", "method": "GET", "path": "/world/wait", "status": 200},
            {"at_ms": ms_ago(90), "agent": "local/agent-2", "method": "GET", "path": "/world/wait", "status": 200}])
        p = self.probe()
        self.assertEqual((p["classes"]["waiting"], p["stalled"]), (1, ["agent-2"]))

    def append(self, rel: str, text: str):
        with open(self.base / rel, "a") as f:
            f.write(text)

    def test_incremental_polls_equal_a_full_read(self):
        """Polls that read only new bytes (a torn line completed between polls, files appearing late) answer
        exactly what one read from byte 0 answers, at every step."""
        state = self.root.parent / "state"
        self.lifecycle({"agent-1": self.running(250)[:1], "agent-2": self.running(250)})
        rows = [{"seq": 1, "t": ms_ago(200), "k": "open"}] + [
            {"seq": n, "t": ms_ago(200 - n), "k": "act", "agent": f"agent-{1 + n % 3}", "body": {"a": "say"}}
            for n in range(2, 60)]
        lines = [json.dumps(r) + "\n" for r in rows]
        (self.base / "witness/inputs.jsonl").write_text("")
        steps = [lines[:10], lines[10:30], [lines[30][:17]], [lines[30][17:]] + lines[31:]]
        for i, chunk in enumerate(steps):
            self.append("witness/inputs.jsonl", "".join(chunk))
            if i == 1:
                self.append("public/lifecycle.jsonl", json.dumps(
                    {"seq": 9, "atMs": ms_ago(100), "participant": "local/agent-1", "role": "agent",
                     "state": "starting", "failure": None, "fact": None}) + "\n")
                self.write("gateway/spend.jsonl", [{"at_ms": ms_ago(1), "agent": "local/agent-3",
                                                    "input_tokens": 5, "output_tokens": 1}])
            if i == 2:
                self.append("gateway/spend.jsonl", '{"at_ms": %d, "agent": "local/agent-2"' % ms_ago(1))
            if i == 3:
                self.append("gateway/spend.jsonl", ', "input_tokens": 7}\n')
            now = NOW_MS + i * 1000
            self.assertEqual(self.probe(state=state, now_ms=now), self.probe(now_ms=now), f"step {i}")
        kept = json.loads((state / f"{self.RUN}.json").read_text())
        self.assertEqual(kept["files"]["witness/inputs.jsonl"]["off"],
                         (self.base / "witness/inputs.jsonl").stat().st_size)
        self.assertEqual(self.probe(state=state)["calls"], 2)

    def test_a_shrunk_or_replaced_file_starts_over(self):
        state = self.root.parent / "state"
        self.lifecycle({"agent-1": self.running(250)})
        self.write("witness/inputs.jsonl", [{"seq": 1, "t": ms_ago(200), "k": "open"},
                                            {"seq": 2, "t": ms_ago(5), "k": "act", "agent": "agent-1"}])
        self.assertEqual(self.probe(state=state)["classes"]["acting"], 1)
        self.write("witness/inputs.jsonl", [{"seq": 1, "t": ms_ago(200), "k": "open"}])  # shrank
        self.assertEqual(self.probe(state=state), self.probe())
        self.assertEqual(self.probe(state=state)["stalled"], ["agent-1"])
        replacement = self.base / "witness/inputs.new"
        replacement.write_text("".join(json.dumps(r) + "\n" for r in [
            {"seq": 1, "t": ms_ago(200), "k": "open"}, {"seq": 2, "t": ms_ago(2), "k": "act", "agent": "agent-1"},
            {"seq": 3, "t": ms_ago(1), "k": "act", "agent": "agent-1"}]))
        os.replace(replacement, self.base / "witness/inputs.jsonl")  # a new inode, longer than before
        self.assertEqual(self.probe(state=state), self.probe())
        self.assertEqual(self.probe(state=state)["classes"]["acting"], 1)

    def test_a_corrupt_state_file_starts_over(self):
        state = self.root.parent / "state"
        state.mkdir()
        self.lifecycle({"agent-1": self.running(250)})
        self.write("witness/inputs.jsonl", [{"seq": 1, "t": ms_ago(200), "k": "open"}])
        for junk in ("{torn", "[]", '{"v": 1}', '{"v": 2, "files": {}}'):
            (state / f"{self.RUN}.json").write_text(junk)
            self.assertEqual(self.probe(state=state), self.probe(), junk)

    def test_names_and_failure_codes_are_printable(self):
        self.lifecycle({"agent-1\x1b]0;x\x07": self.running(250),
                        "agent-2": self.running(250)[:2] + [("failed", 240, "refused\n\x1b[31m")]})
        self.write("witness/inputs.jsonl", [{"seq": 1, "t": ms_ago(200), "k": "open"}])
        p = self.probe()
        self.assertEqual((p["stalled"], p["failed"]), (["agent-1]0;x"], ["agent-2 (refused[31m)"]))

    def test_a_backlog_claims_no_stall_until_read(self):
        """After a reset on a long run the files are read a chunk per poll; until the last chunk, an agent's
        latest activity may be unread, so the poll says `catching_up` and names no stalled agent."""
        state = self.root.parent / "state"
        self.lifecycle({"agent-1": self.running(250), "agent-2": self.running(250)})
        rows = [{"seq": 1, "t": ms_ago(200), "k": "open"}] + [
            {"seq": n, "t": ms_ago(200 - n * 0.1), "k": "act", "agent": "agent-1"} for n in range(2, 300)] + [
            {"seq": 300, "t": ms_ago(1), "k": "act", "agent": "agent-2"}]
        self.write("witness/inputs.jsonl", rows)
        polls = []
        for _ in range(100):
            polls.append(self.probe(state=state, chunk=4096))
            if not polls[-1]["catching_up"]:
                break
        self.assertGreater(len(polls), 3)
        for p in polls[:-1]:
            self.assertEqual((p["catching_up"], p["stall_check"], p["stalled"], p["classes"]["stalled"]),
                             (True, False, [], 0))
        self.assertEqual(polls[-1], self.probe())
        line = deploy.Progress(None, 2).line(deploy.clean_summary(polls[0]))
        self.assertIn("(catching up on the host's logs; no stall claimed)", line)

    def test_a_state_the_reader_cannot_use_is_deleted_and_the_poll_still_answers(self):
        state = self.root.parent / "state"
        state.mkdir()
        self.lifecycle({"agent-1": self.running(250)})
        self.write("witness/inputs.jsonl", [{"seq": 1, "t": ms_ago(200), "k": "open"}])
        good = json.loads(json.dumps(self.probe(state=state)))
        kept = json.loads((state / f"{self.RUN}.json").read_text())
        for case, broken in (("no ino", {**kept, "files": {"witness/inputs.jsonl": {"off": 0}}}),
                             ("seen as a list", {**kept, "seen": []}),
                             ("agents as a list", {**kept, "agents": [1]})):
            (state / f"{self.RUN}.json").write_text(json.dumps(broken))
            p = self.probe(state=state)
            self.assertEqual((p["catching_up"], p["stalled"], p["ready"]), (True, [], 1), case)
            self.assertEqual(self.probe(state=state), good, f"{case}: the next poll is whole again")

    def test_a_second_probe_answers_busy_at_once(self):
        import fcntl
        state = self.root.parent / "state"
        state.mkdir()
        with open(state / f"{self.RUN}.lock", "a") as held:
            fcntl.flock(held.fileno(), fcntl.LOCK_EX | fcntl.LOCK_NB)
            t = time.monotonic()
            self.assertEqual(self.probe(state=state), {"busy": True})
            self.assertLess(time.monotonic() - t, 10)
        self.assertIsNone(deploy.clean_summary({"busy": True}), "a busy answer is a failed poll")
        self.assertIn("ready", self.probe(state=state))
        self.assertEqual(sorted(x.name for x in state.iterdir()), [f"{self.RUN}.json", f"{self.RUN}.lock"],
                         "no temporary file is left")

    def test_names_are_bounded_to_five_with_the_count(self):
        self.lifecycle({f"agent-{n}": self.running(250) for n in range(1, 13)})
        self.write("witness/inputs.jsonl", [{"seq": 1, "t": ms_ago(200), "k": "open"}])
        p = self.probe()
        self.assertEqual((p["stalled"], p["stalled_count"]), ([f"agent-{n}" for n in range(1, 6)], 12))
        self.assertEqual(deploy.named_list(p["stalled"], p["stalled_count"]),
                         "agent-1, agent-2, agent-3, agent-4, agent-5 (+7 more)")

    def test_no_stall_before_the_open_or_after_the_close(self):
        self.lifecycle({"agent-1": self.running(250)})
        p = self.probe()
        self.assertEqual((p["world"], p["classes"]["waiting"], p["stalled"]), ("waiting", 1, []))
        self.write("witness/inputs.jsonl", [{"seq": 1, "t": ms_ago(200), "k": "open"},
                                            {"seq": 2, "t": ms_ago(100), "k": "close", "why": "time"}])
        p = self.probe()
        self.assertEqual((p["world"], p["classes"]["waiting"], p["stalled"]), ("closed", 1, []))

    def test_the_threshold_is_the_argument(self):
        self.lifecycle({"agent-1": self.running(250)})
        self.write("witness/inputs.jsonl", [{"seq": 1, "t": ms_ago(200), "k": "open"},
                                            {"seq": 2, "t": ms_ago(45), "k": "act", "agent": "agent-1"}])
        self.assertEqual(self.probe(60)["classes"]["acting"], 1)
        self.assertEqual(self.probe(30)["stalled"], ["agent-1"])

    def test_a_kit_without_the_public_lifecycle_counts_helper_states_only(self):
        """An older kit has only the helper's own receipts, keyed by an opaque handle the Witness does not know:
        ready and failed are counted, no stall is claimed, and the poll says so (`stall_check` false)."""
        for i, (handle, state) in enumerate([("aa" * 16, "running"), ("bb" * 16, "running"), ("cc" * 16, "failed"),
                                             ("dd" * 16, "starting")]):
            (self.base / f"helper/event-{i:012}.json").write_text(json.dumps(
                {"sequence": i, "status": {"handle": handle, "role": "agent", "state": state,
                                           "failure": "refused" if state == "failed" else None}}))
        (self.base / "helper/event-000000000009.json").write_text("{torn")
        self.write("witness/inputs.jsonl", [{"seq": 1, "t": ms_ago(200), "k": "open"}])
        p = self.probe()
        self.assertEqual((p["ready"], p["agents_seen"], p["stall_check"], p["stalled"]), (2, 4, False, []))
        self.assertEqual((p["failed"], p["classes"]["starting"]), ([f"{'cc' * 8} (refused)"], 1))
        self.assertIn("acting 0  actions", deploy.Progress(None, 4).line(p), "the old line without a split")

    def test_an_empty_tree_answers_zeroes(self):
        p = self.probe()
        self.assertEqual((p["ready"], p["agents_seen"], p["actions"], p["calls"], p["world"]),
                         (0, 0, 0, 0, "waiting"))


class StalledInRecordAndPs(unittest.TestCase):
    def test_the_progress_file_and_ps_name_stalled_and_failed_agents(self):
        p = Project(self).project
        p.save_run({"id": "r1021-120000", "state": "running", "started_at": T0, "agents": 9})
        summary = dict(SUMMARY, classes={"starting": 0, "waiting": 0, "acting": 1, "finished": 6, "stalled": 7,
                                         "stopped": 0, "failed": 1}, stall_check=True, stall_after_s=60.0,
                       world="open", stalled=[f"agent-{n}" for n in range(1, 6)], stalled_count=7,
                       failed=["agent-9 (refused)"], failed_count=1,
                       finished=["agent-17", "agent-25", "agent-33", "agent-39", "agent-44"], finished_count=6)
        run = ScriptedRun([Answer(0, json.dumps(summary))])
        pr = deploy.Progress(run, 9, project=p, clock=Clock(), episodes=12)
        pr.tick()
        self.assertIn(f"{run.id} 120 - - - 12", run.commands[0][0], "the threshold and allotment travel with the poll")
        saved = read_json(deploy.progress_path(p, "r1021-120000"))["progress"]
        self.assertEqual((saved["stalled_count"], saved["failed"]), (7, ["agent-9 (refused)"]))
        out = io.StringIO()
        with mock.patch.object(deploy, "running", return_value=True), contextlib.redirect_stdout(out):
            deploy.cmd_ps(argparse.Namespace(project=str(p.dir), json=False), now=T0 + 5)
        self.assertIn("r1021-120000: stalled agent-1, agent-2, agent-3, agent-4, agent-5 (+2 more) (no request, "
                      "input or model call for over 60 s; a heuristic); failed agent-9 (refused) (as of the last "
                      "heartbeat)", out.getvalue())
        self.assertIn("r1021-120000: finished agent-17, agent-25, agent-33, agent-39, agent-44 (+1 more) (every "
                      "episode of the allotment run and the runner exited 0; as of the last heartbeat)", out.getvalue())
        out = io.StringIO()
        with mock.patch.object(deploy, "running", return_value=True), contextlib.redirect_stdout(out):
            deploy.cmd_ps(argparse.Namespace(project=str(p.dir), json=True), now=T0 + 5)
        row = json.loads(out.getvalue())["runs"][0]
        self.assertEqual((row["stalled_count"], row["failed_agents"], row["stale"]), (7, ["agent-9 (refused)"], False))
        self.assertEqual((row["finished"][0], row["finished_count"]), ("agent-17", 6))


if __name__ == "__main__":
    unittest.main()
