import asyncio
import contextlib
from concurrent.futures import ThreadPoolExecutor
import json
import os
from pathlib import Path
import secrets
import tempfile
import threading
from types import SimpleNamespace

import pytest

from openswarm.agents import nanocodex_episode
from openswarm.evidence import RunEvidence
from openswarm.guest_executor import GuestExecutor
from openswarm.journal import encode
from openswarm.runner import Policy
from openswarm import runtime_broker as module
from openswarm.runtime_broker import BrokerLost, PROTOCOL, RuntimeBroker, RuntimeRemote


class Runtime:
    def __init__(self, output=b'\xff{"ok":true,"cohort_empty":true}'):
        self.log, self.output = [], output
        self.handle = object()
        self.provider = SimpleNamespace(emergency_stop=self.kill)
        self.episode = None

    def kill(self, handle):
        assert handle is self.handle
        self.log.append("vmm-kill")
        return {"vmm_gone": True, "cgroup_empty": True, "guest_cohort_proof": False}

    def start_episode(self, argv, environment, *, deadline_s, output_limit_bytes):
        self.log.append("start")
        self.episode = SimpleNamespace(episode_id="episode-" + secrets.token_hex(8),
                                       output_limit_bytes=output_limit_bytes)
        return self.episode

    def poll_episode(self, episode):
        assert episode is self.episode
        self.log.append("poll")
        return {"episode_id": episode.episode_id, "state": "exited", "exit_code": 0, "signal": 0}

    def finish_episode(self, episode):
        self.log.append("finish")
        return {"cohort_empty": True, "outcome": self.poll_episode(episode),
                "stdout": self.output, "stderr": b"", "output_truncated": False}

    def stop(self):
        self.log.append("stop")
        return {"cohort_empty": True}


@contextlib.asynccontextmanager
async def pair(tmp_path, monkeypatch, runtime=None, *, policy=Policy(), connection_limit=128):
    # Socket behavior runs on macOS too; production roles remain fixed constants.
    monkeypatch.setattr(module, "ROOT_UID", os.geteuid())
    monkeypatch.setattr(module, "RUNNER_UID", os.geteuid())
    with tempfile.TemporaryDirectory(prefix="osb-", dir="/tmp") as directory:
        path = Path(directory).resolve() / "broker.sock"
        evidence = RunEvidence(tmp_path / "root-evidence")
        runtime = runtime or Runtime()
        broker = RuntimeBroker(path, {"box/a": runtime}, evidence, policy=policy,
                               connection_limit=connection_limit)
        await broker.start()
        try:
            yield broker, RuntimeRemote(path, "box/a"), runtime, evidence
        finally:
            await broker.close()
            evidence.close()


async def call(function, *args, **kwargs):
    return await asyncio.to_thread(function, *args, **kwargs)


def start_params():
    recipe = nanocodex_episode("172.30.0.1", 8000, "inspect")
    return {"argv": list(recipe.argv), "environment": dict(recipe.environment),
            "deadline_s": recipe.timeout_seconds, "output_limit_bytes": recipe.output_bytes}


async def test_actual_socket_output_retained_by_root_before_client_success(tmp_path, monkeypatch):
    async with pair(tmp_path, monkeypatch) as (broker, remote, runtime, evidence):
        retained = []
        result = await GuestExecutor(remote, retained.append)(nanocodex_episode("172.30.0.1", 8000, "prompt"))
        assert result.stdout == runtime.output and retained == [result]
        assert (evidence.root / (result.episode_id + ".stdout")).read_bytes() == runtime.output
        events = [json.loads(line)["event"] for line in (evidence.root / "host-events.jsonl").read_text().splitlines()]
        assert [e["kind"] for e in events] == ["broker.start", "broker.finish"]
        assert events[1]["cohort_empty"] is True
        assert "ok" not in events[1]  # Guest fake proof remains opaque bytes.
        assert broker.owned["box/a"].active is None
        proof = broker.summary()["box/a"]
        assert proof["started"] == proof["completed"] == 1
        assert not proof["failed"] and not proof["busy"] and proof["active"] is None
        assert proof["last"]["outcome"]["exit_code"] == 0
        proof["last"]["outcome"]["exit_code"] = 42
        assert broker.summary()["box/a"]["last"]["outcome"]["exit_code"] == 0


async def test_full_mebibyte_roundtrip_has_explicit_base64_budget(tmp_path, monkeypatch):
    async with pair(tmp_path, monkeypatch, Runtime(b"x" * (1 << 20))) as (_, remote, _, _):
        episode = await call(remote.start_episode, **start_params())
        value = await call(remote.finish_episode, episode)
        assert len(value["stdout"]) == 1 << 20


async def test_lost_finish_reply_can_only_reuse_already_retained_output(tmp_path, monkeypatch):
    async with pair(tmp_path, monkeypatch) as (_, remote, runtime, evidence):
        episode = await call(remote.start_episode, **start_params())
        first = await call(remote._call, "FINISH", episode_id=episode.episode_id)
        second = await call(remote._call, "FINISH", episode_id=episode.episode_id)
        assert first == second and runtime.log.count("finish") == 1
        assert evidence.seq == 2


@pytest.mark.parametrize("operation,params", [("READ", {"path": "/etc/shadow"}),
    ("__getattribute__", {"name": "provider"}), ("STOP", {"vm_id": "other"}),
    ("POLL", {"episode_id": "episode-" + "f" * 16}),
    ("START", {**start_params(), "argv": ["/bin/cat", "/etc/shadow"]}),
    ("START", {**start_params(), "environment": {"OPENAI_API_KEY": "secret"}}),
    ("START", {**start_params(), "deadline_s": 61})])
async def test_only_fixed_scoped_operations(tmp_path, monkeypatch, operation, params):
    async with pair(tmp_path, monkeypatch) as (_, remote, runtime, _):
        with pytest.raises(BrokerLost):
            await call(remote._call, operation, **params)
        assert runtime.log == []


async def test_foreign_agent_and_kernel_uid_are_denied(tmp_path, monkeypatch):
    async with pair(tmp_path, monkeypatch) as (broker, remote, runtime, _):
        with pytest.raises(BrokerLost):
            await call(RuntimeRemote(broker.path, "box/b").stop)
        monkeypatch.setattr(module, "RUNNER_UID", os.geteuid() + 1)
        with pytest.raises(BrokerLost):
            await call(remote.stop)
        assert runtime.log == []


async def test_client_refuses_wrong_owner_and_writable_parent(tmp_path, monkeypatch):
    async with pair(tmp_path, monkeypatch) as (broker, remote, _, _):
        monkeypatch.setattr(module, "ROOT_UID", os.geteuid() + 1)
        with pytest.raises(PermissionError):
            await call(remote.stop)
        monkeypatch.setattr(module, "ROOT_UID", os.geteuid())
        broker.path.parent.chmod(0o777)
        try:
            with pytest.raises(PermissionError):
                await call(remote.stop)
        finally:
            broker.path.parent.chmod(0o700)


async def test_lost_start_reply_is_drained_then_owned_cohort_stopped(tmp_path, monkeypatch):
    entered, release = threading.Event(), threading.Event()
    class Delayed(Runtime):
        def start_episode(self, *args, **kwargs):
            entered.set()
            assert release.wait(3)
            return super().start_episode(*args, **kwargs)
    async with pair(tmp_path, monkeypatch, Delayed()) as (broker, _, runtime, _):
        _, writer = await asyncio.open_unix_connection(broker.path)
        writer.write(encode({"protocol": PROTOCOL, "operation": "START", "agent": "box/a", "params": start_params()}))
        await writer.drain()
        async with asyncio.timeout(1):
            while not entered.is_set():
                await asyncio.sleep(.005)
        writer.close()
        await writer.wait_closed()
        await asyncio.sleep(.02)
        assert runtime.log == []
        release.set()
        async with asyncio.timeout(1):
            while broker.tasks:
                await asyncio.sleep(.005)
        assert runtime.log == ["start", "stop"] and broker.owned["box/a"].failed


async def test_operation_timeout_kills_owned_vmm_and_drains_thread(tmp_path, monkeypatch):
    release = threading.Event()
    class Blocked(Runtime):
        def start_episode(self, *args, **kwargs):
            assert release.wait(3)
            self.log.append("dispatched-call-ended")
            raise RuntimeError("guest killed")
        def kill(self, handle):
            result = super().kill(handle)
            release.set()
            return result
    async with pair(tmp_path, monkeypatch, Blocked()) as (broker, remote, runtime, _):
        monkeypatch.setattr(module, "OPERATION_SECONDS", .03)
        with pytest.raises(BrokerLost):
            await call(remote.start_episode, **start_params())
        assert runtime.log == ["vmm-kill", "dispatched-call-ended"]
        assert broker.owned["box/a"].failed
        assert broker.summary()["box/a"]["emergency_host_teardown"]["guest_cohort_proof"] is False
        with pytest.raises(BrokerLost):
            await call(remote.stop)
        assert runtime.log == ["vmm-kill", "dispatched-call-ended"]


def test_emergency_kill_does_not_queue_behind_saturated_control_pool(tmp_path, monkeypatch):
    release = threading.Event()

    class Blocked(Runtime):
        def start_episode(self, *args, **kwargs):
            assert release.wait(3)
            self.log.append("dispatched-call-ended")
            raise RuntimeError("guest killed")

        def kill(self, handle):
            result = super().kill(handle)
            release.set()
            return result

    async def prove():
        asyncio.get_running_loop().set_default_executor(ThreadPoolExecutor(max_workers=1))
        runtime = Blocked()
        evidence = RunEvidence(tmp_path / "evidence")
        broker = RuntimeBroker(tmp_path / "unused.sock", {"box/a": runtime}, evidence)
        monkeypatch.setattr(module, "OPERATION_SECONDS", .03)
        try:
            # This call occupies the only ordinary worker until the separate
            # emergency worker kills its VM; no free ordinary thread exists.
            async with asyncio.timeout(1):
                with pytest.raises(TimeoutError):
                    await broker._invoke(broker.owned["box/a"], runtime.start_episode)
            assert runtime.log == ["vmm-kill", "dispatched-call-ended"]
            assert broker.owned["box/a"].failed
        finally:
            release.set()
            await broker.close()
            evidence.close()

    asyncio.run(prove())


async def test_retention_failure_never_returns_success_or_allows_next_start(tmp_path, monkeypatch):
    async with pair(tmp_path, monkeypatch) as (broker, remote, runtime, evidence):
        def fail(_):
            raise OSError("full disk")
        monkeypatch.setattr(evidence, "retain_episode", fail)
        episode = await call(remote.start_episode, **start_params())
        with pytest.raises(BrokerLost):
            await call(remote.finish_episode, episode)
        assert broker.owned["box/a"].failed and runtime.log[-1] == "stop"
        with pytest.raises(BrokerLost):
            await call(RuntimeRemote(broker.path, "box/a").start_episode, **start_params())


async def test_episode_cap_and_concurrent_start_cannot_create_extra_cohort(tmp_path, monkeypatch):
    async with pair(tmp_path, monkeypatch, policy=Policy(max_episodes=1)) as (_, remote, runtime, _):
        episode = await call(remote.start_episode, **start_params())
        with pytest.raises(BrokerLost):
            await call(remote._call, "START", **start_params())
        await call(remote.finish_episode, episode)
        with pytest.raises(BrokerLost):
            await call(remote.start_episode, **start_params())
        assert runtime.log.count("start") == 1


async def test_partial_frames_do_not_exceed_connection_cap(tmp_path, monkeypatch):
    async with pair(tmp_path, monkeypatch, connection_limit=1) as (broker, _, runtime, _):
        r1, w1 = await asyncio.open_unix_connection(broker.path)
        w1.write(b'{"protocol":')
        await w1.drain()
        await asyncio.sleep(.01)
        r2, w2 = await asyncio.open_unix_connection(broker.path)
        try:
            assert await asyncio.wait_for(r2.read(1), 1) == b""
            assert len(broker.tasks) == 1 and runtime.log == []
        finally:
            w1.close()
            w2.close()
            await w1.wait_closed()
            await w2.wait_closed()


async def test_nonreading_client_cannot_hold_broker_close_forever(tmp_path, monkeypatch):
    async with pair(tmp_path, monkeypatch, Runtime(b"x" * (1 << 20))) as (broker, remote, _, _):
        episode = await call(remote.start_episode, **start_params())
        _, writer = await asyncio.open_unix_connection(broker.path, limit=1024)
        writer.write(encode({"protocol": PROTOCOL, "operation": "FINISH", "agent": "box/a",
                             "params": {"episode_id": episode.episode_id}}))
        await writer.drain()
        try:
            async with asyncio.timeout(6):
                while broker.summary()["box/a"]["completed"] != 1:
                    await asyncio.sleep(.01)
                while broker.tasks:
                    await asyncio.sleep(.01)
            assert broker.summary()["box/a"]["completed"] == 1
        finally:
            writer.transport.abort()
