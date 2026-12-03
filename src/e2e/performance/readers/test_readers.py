"""Real HTTP/SSE exercises, finite shared budgets and observable socket cancellation."""

import asyncio
from dataclasses import replace
import json
import os
from pathlib import Path
import sys
import tempfile
import time
import unittest
from unittest import mock

sys.path.insert(0, str(Path(__file__).resolve().parents[2]))
from performance.readers import BodyReader, Settings, endpoint, run_readers
from performance.readers.fixture import Fixture
from performance.readers.protocol import Refused, Stream
from performance.readers.provider_journey import stop_provider


class ReaderTests(unittest.IsolatedAsyncioTestCase):
    async def asyncSetUp(self):
        evidence = os.environ.get("PERF_READER_TEST_ROOT")
        if evidence:
            self.root = Path(evidence).resolve()
            self.root.mkdir(parents=True, exist_ok=True)
            self.root = Path(tempfile.mkdtemp(prefix=self._testMethodName + "-", dir=self.root))
        else:
            self.temp = tempfile.TemporaryDirectory(prefix="openswarm-readers-")
            self.addCleanup(self.temp.cleanup)
            self.root = Path(self.temp.name)
        self.settings = replace(Settings(), duration_s=0.55, connection_timeout_s=2,
                                idle_timeout_s=0.3, reconnect_s=0.12,
                                slow_read_delay_s=0.01, read_bytes=512)
        self.fixture = None

    async def asyncTearDown(self):
        if self.fixture:
            await self.fixture.stop()
            self.assertEqual(self.fixture.active, 0)
            self.assertFalse(self.fixture.tasks)

    async def execute(self, mode="normal", **changes):
        self.fixture = await Fixture(mode).start()
        settings = replace(self.settings, **changes)
        result = await run_readers(self.fixture.url, self.fixture.rid, self.root / "attempt", settings)
        self.assertEqual(result, json.loads((self.root / "attempt/result.json").read_text()))
        self.assertEqual(result["connections_remaining"], 0)
        self.assertFalse(result["native_acceptance"])
        self.assertFalse(result["scored_evidence"])
        self.assertEqual(result["requests"], sum(s["requests"] for s in result["readers"]))
        self.assertEqual(result["offered"], result["requests"] + result["refused"])
        self.assertEqual(result["finished_requests"], result["requests"])
        self.assertEqual(result["body_bytes"], sum(s["body_bytes"] for s in result["readers"]))
        self.assertLessEqual(result["body_bytes"], settings.max_body_bytes)
        self.assertLessEqual(result["peak_connections"], 4)
        rows = [json.loads(line) for line in (self.root / "attempt/requests.jsonl").read_text().splitlines()]
        self.assertEqual([row["seq"] for row in rows], list(range(1, len(rows) + 1)))
        self.assertEqual(len([row for row in rows if row["event"] == "request_admitted"]), result["requests"])
        self.assertEqual(len([row for row in rows if row["event"] == "request_finished"]), result["requests"])
        return result

    async def wait_for(self, condition, timeout=1):
        async def check():
            while not condition():
                await asyncio.sleep(0.005)
        await asyncio.wait_for(check(), timeout)

    async def test_four_readers_resume_exact_cursor_and_close_observably(self):
        result = await self.execute()
        self.assertTrue(result["load_complete"], result)
        self.assertEqual(result["peak_connections"], 4)
        self.assertEqual(result["settings_sha256"], self.settings.digest())
        reconnect = next(state for state in result["readers"] if state["reader"] == "reconnect")
        self.assertGreater(reconnect["reconnects"], 0)
        # A final planned cut can finish just before the global deadline,
        # without enough duration to admit its successor connection.
        self.assertIn(reconnect["requests"] - reconnect["reconnects"], (0, 1))
        self.assertEqual(reconnect["reconnects"], reconnect["terminals"].get("planned_reconnect", 0))
        requested = [r["cursor"] for r in self.fixture.requests if r["role"] == "reconnect"]
        self.assertEqual(requested[0], 0)
        self.assertTrue(all(a < b for a, b in zip(requested, requested[1:])))
        for state in result["readers"]:
            self.assertEqual(state["cursor"], state["events"])
            self.assertGreater(state["hellos"], 0)
        await self.wait_for(lambda: self.fixture.active == 0)
        self.assertEqual(self.fixture.closed, result["requests"])

    async def test_explicit_gap_requires_snapshot_and_preserves_missing_count(self):
        result = await self.execute("gap")
        self.assertTrue(result["load_complete"], result)
        for state in result["readers"]:
            self.assertEqual(state["gaps"], 1)
            self.assertEqual(state["snapshots"], 1)
            self.assertEqual(state["skipped_events"], 4)
            self.assertEqual(state["cursor"], state["events"] + state["skipped_events"])

    async def test_reconnect_admission_is_counted_and_budget_refusal_retained(self):
        result = await self.execute(max_requests=4)
        self.assertFalse(result["load_complete"])
        self.assertEqual(result["failure"], "REQUEST_BUDGET")
        self.assertEqual(result["requests"], 4)
        self.assertEqual(result["offered"], 5)
        self.assertEqual(result["refused"], 1)

    async def test_global_byte_cap_is_atomic_across_all_four_consumers(self):
        result = await self.execute(max_body_bytes=1500, read_bytes=1024)
        self.assertFalse(result["load_complete"])
        self.assertEqual(result["failure"], "GLOBAL_BODY_LIMIT")
        self.assertLessEqual(result["body_bytes"], 1500)

    async def test_response_cap_includes_hello_snapshot_and_data(self):
        result = await self.execute("gap", max_response_bytes=600, read_bytes=64)
        self.assertFalse(result["load_complete"])
        self.assertEqual(result["failure"], "RESPONSE_BODY_LIMIT")
        rows = [json.loads(line) for line in (self.root / "attempt/requests.jsonl").read_text().splitlines()]
        self.assertTrue(all(row["response_body_bytes"] <= 600 for row in rows if row["event"] == "request_finished"))

    async def test_duplicate_cursor_is_not_silently_counted_twice(self):
        result = await self.execute("duplicate")
        self.assertEqual(result["failure"], "EVENT_SEQUENCE")
        self.assertFalse(result["load_complete"])

    async def test_truncated_stream_keeps_failure_without_recording_body_content(self):
        result = await self.execute("partial")
        self.assertEqual(result["failure"], "TRUNCATED_SSE")
        self.assertFalse(result["load_complete"])
        for path in (self.root / "attempt").iterdir():
            self.assertNotIn("must-not-retain", path.read_text())

    async def test_oversized_frame_fails_before_unbounded_decode(self):
        result = await self.execute("oversized", max_frame_bytes=1024)
        self.assertEqual(result["failure"], "SSE_FRAME_LIMIT")
        self.assertFalse(result["load_complete"])

    async def test_deep_json_is_a_typed_parse_failure(self):
        result = await self.execute("bad_json")
        self.assertEqual(result["failure"], "BAD_JSON")

    async def test_header_timeout_cancels_every_open_socket(self):
        result = await self.execute("stall_headers", idle_timeout_s=0.05)
        self.assertEqual(result["failure"], "HEADER_TIMEOUT")
        self.assertFalse(result["load_complete"])
        await self.wait_for(lambda: self.fixture.active == 0)

    async def test_body_idle_timeout_is_not_a_successful_planned_reconnect(self):
        result = await self.execute("stall_body", idle_timeout_s=0.04)
        self.assertEqual(result["failure"], "IDLE_TIMEOUT")
        self.assertFalse(result["load_complete"])
        self.assertEqual(sum(s["reconnects"] for s in result["readers"]), 0)

    async def test_connection_deadline_is_not_reset_by_continuous_bytes(self):
        result = await self.execute(connection_timeout_s=0.08, reconnect_s=0.3)
        self.assertEqual(result["failure"], "CONNECTION_TIMEOUT")
        self.assertFalse(result["load_complete"])

    async def test_early_eof_retains_incomplete_duration_not_lighter_success(self):
        result = await self.execute("early_eof")
        self.assertEqual(result["failure"], "PEER_EOF")
        self.assertFalse(result["load_complete"])
        self.assertFalse(result["duration_elapsed"])

    async def test_slow_reader_applies_observed_socket_backpressure(self):
        result = await self.execute("flood", read_bytes=64, slow_read_delay_s=0.03,
                                    receive_buffer_bytes=1024)
        self.assertTrue(result["load_complete"], result)
        self.assertGreater(self.fixture.blocked_writes, 0)
        slow = next(s for s in result["readers"] if s["reader"] == "slow")
        self.assertGreater(slow["partial_frames_discarded"], 0)
        await self.wait_for(lambda: self.fixture.active == 0)

    async def test_external_cancellation_persists_incomplete_receipt_and_closes(self):
        self.fixture = await Fixture().start()
        task = asyncio.create_task(run_readers(self.fixture.url, self.fixture.rid,
                                               self.root / "attempt", self.settings))
        await self.wait_for(lambda: len(self.fixture.requests) == 4)
        task.cancel()
        with self.assertRaises(asyncio.CancelledError):
            await task
        result = json.loads((self.root / "attempt/result.json").read_text())
        self.assertEqual(result["failure"], "EXTERNAL_CANCELLED")
        self.assertFalse(result["load_complete"])
        self.assertEqual(result["connections_remaining"], 0)
        await self.wait_for(lambda: self.fixture.active == 0)

    async def test_equal_duration_and_connection_deadlines_end_as_planned(self):
        result = await self.execute(duration_s=0.4, connection_timeout_s=0.4)
        self.assertTrue(result["load_complete"], result)
        self.assertIsNone(result["failure"])

    async def test_connect_completion_after_deadline_never_dispatches_get(self):
        original = asyncio.open_connection
        stalled = False

        async def late_connect(*args, **kwargs):
            nonlocal stalled
            connection = await original(*args, **kwargs)
            if not stalled:
                stalled = True
                time.sleep(0.12)  # Connection completion and deadline become ready together.
            return connection

        with mock.patch("performance.readers.asyncio.open_connection", new=late_connect):
            result = await self.execute(duration_s=0.05)
        self.assertEqual(result["dispatched"], 0)
        self.assertEqual(result["unsent"], result["requests"])
        self.assertFalse(self.fixture.requests)
        self.assertFalse(result["load_complete"])

    async def test_bytes_returned_after_deadline_are_charged_without_advancing_cursor(self):
        original = BodyReader.read
        stalled = False

        async def late_read(reader, size):
            nonlocal stalled
            data = await original(reader, size)
            if data and not stalled:
                stalled = True
                time.sleep(0.12)
            return data

        with mock.patch.object(BodyReader, "read", new=late_read):
            result = await self.execute(duration_s=0.08)
        self.assertGreater(result["body_bytes"], 0)
        self.assertEqual(sum(s["cursor"] for s in result["readers"]), 0)
        self.assertFalse(result["load_complete"])

    async def test_cancellation_during_writer_close_preserves_every_terminal_receipt(self):
        self.fixture = await Fixture().start()
        entered, release = asyncio.Event(), asyncio.Event()
        original = asyncio.StreamWriter.wait_closed
        port = endpoint(self.fixture.url)[1]

        async def close_barrier(writer):
            if writer.get_extra_info("peername")[1] == port:
                entered.set()
                await release.wait()
            await original(writer)

        with mock.patch("asyncio.StreamWriter.wait_closed", new=close_barrier):
            task = asyncio.create_task(run_readers(self.fixture.url, self.fixture.rid,
                                                   self.root / "attempt",
                                                   replace(self.settings, reconnect_s=2)))
            try:
                await asyncio.wait_for(entered.wait(), 2)
                task.cancel()
                await asyncio.sleep(0)
            finally:
                release.set()
            with self.assertRaises(asyncio.CancelledError):
                await asyncio.wait_for(task, 2)
        result = json.loads((self.root / "attempt/result.json").read_text())
        self.assertFalse(result["load_complete"])
        self.assertEqual(result["failure"], "EXTERNAL_CANCELLED")
        self.assertEqual(result["connections_remaining"], 0)
        self.assertEqual(result["finished_requests"], result["requests"])
        await self.wait_for(lambda: self.fixture.active == 0)

    async def test_closing_reconnect_cannot_satisfy_four_reader_readiness(self):
        self.fixture = await Fixture().start()
        entered, release, slow_hello, ready = (asyncio.Event() for _ in range(4))
        close = asyncio.StreamWriter.wait_closed
        parse = Stream.frame
        port = endpoint(self.fixture.url)[1]

        async def close_barrier(writer):
            if writer.get_extra_info("peername")[1] == port and not entered.is_set():
                entered.set()
                await release.wait()
            await close(writer)

        def frame(stream):
            parse(stream)
            if stream.hello and stream.state["reader"] == "slow":
                slow_hello.set()

        with mock.patch("asyncio.StreamWriter.wait_closed", new=close_barrier), \
                mock.patch.object(Stream, "frame", new=frame):
            task = asyncio.create_task(run_readers(self.fixture.url, self.fixture.rid,
                                                   self.root / "attempt",
                                                   replace(self.settings, duration_s=0.8,
                                                           slow_read_delay_s=0.2, reconnect_s=0.05),
                                                   ready=ready))
            try:
                await asyncio.wait_for(entered.wait(), 1)
                await asyncio.wait_for(slow_hello.wait(), 1)
                self.assertFalse(ready.is_set())
                release.set()
                await asyncio.wait_for(ready.wait(), 0.5)
            finally:
                release.set()
                result = await asyncio.wait_for(task, 2)
        self.assertTrue(result["load_complete"], result)
        self.assertGreater(result["all_readers_established_ns"], 0)

    async def test_provider_fixture_forced_reap_is_also_bounded(self):
        class Unreaped:
            returncode = None
            terminated = killed = False

            def terminate(process):
                process.terminated = True

            def kill(process):
                process.killed = True

            async def wait(process):
                await asyncio.sleep(60)

        process = Unreaped()
        self.assertEqual(await asyncio.wait_for(stop_provider(process, 0.01), 0.2), "REAP_UNCONFIRMED")
        self.assertTrue(process.terminated and process.killed)

    async def test_provider_fixture_exit_race_is_reaped(self):
        class AlreadyExiting:
            returncode = None

            def terminate(process):
                raise ProcessLookupError

            async def wait(process):
                process.returncode = 0
                return 0

        process = AlreadyExiting()
        self.assertIsNone(await stop_provider(process, 0.01))
        self.assertEqual(process.returncode, 0)

    def test_settings_and_endpoints_refuse_unbounded_or_authenticated_inputs(self):
        for changes in ({"duration_s": float("nan")}, {"max_requests": True},
                        {"read_bytes": 100000}, {"max_body_bytes": 0}, {"duration_s": 601}):
            with self.assertRaisesRegex(Refused, "INVALID_SETTINGS"):
                replace(self.settings, **changes)
        self.assertNotEqual(self.settings.digest(), replace(self.settings, slow_read_delay_s=0.02).digest())
        for url in ("http://user:password@127.0.0.1:1234", "https://127.0.0.1:1234",
                    "http://example.com:1234", "http://192.0.2.1:1234", "http://127.0.0.1:1234?token=x"):
            with self.assertRaisesRegex(Refused, "INVALID_LOOPBACK_ENDPOINT"):
                endpoint(url)


if __name__ == "__main__":
    unittest.main()
