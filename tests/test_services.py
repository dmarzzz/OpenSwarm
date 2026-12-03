import asyncio
import contextlib
import json
import os
from pathlib import Path
import tempfile
import sys

import aiohttp
import pytest

from openswarm.edge import Edge, Identity
from openswarm.journal import Journal
from openswarm.mcp import MCPWorld
from openswarm.services import Access, WorldRemote, WorldService
from openswarm.sequencer import RunClosed, Sequencer
from openswarm.replay import check


def test_journal_read_group_is_explicit_and_never_writable(tmp_path):
    config = {"task": "market", "agents": ["box/a", "box/b"]}
    group = os.getegid()
    if group == 0:
        pytest.skip("requires an unprivileged primary group")
    journal = Journal(tmp_path / "read-group", config, {}, read_gid=group)
    try:
        assert journal.root.stat().st_mode & 0o777 == 0o750
        for name in ("arena-config.json", "run.json", "arena-inputs.jsonl", "arena-events.jsonl"):
            info = (journal.root / name).stat()
            assert info.st_gid == group and info.st_mode & 0o777 == 0o640
        with pytest.raises(ValueError):
            Journal(tmp_path / "invalid-group", config, {}, read_gid=max(os.getgroups() + [group]) + 10000)
    finally:
        journal.close()


@contextlib.asynccontextmanager
async def pair(tmp_path, *, administrative=True, uid=None, limit=256):
    config = {"task": "market", "agents": ["box/a", "box/b"], "durationS": 10}
    journal = Journal(tmp_path / "world", config, {"runtime": "local-rpc-test"})
    seq = Sequencer(config, journal)
    with tempfile.TemporaryDirectory(prefix="osw-", dir="/tmp") as directory:
        path = Path(directory).resolve() / "world.sock"
        access = {os.geteuid() if uid is None else uid: Access(frozenset(["box/a"]), administrative)}
        service = WorldService(seq, path, access, connection_limit=limit)
        await service.start()
        remote = WorldRemote(path, server_uid=os.geteuid(), agents=config["agents"])
        try:
            yield seq, service, remote
        finally:
            await service.close()
            journal.close()


async def test_real_socket_actions_and_private_scope(tmp_path):
    async with pair(tmp_path) as (seq, service, remote):
        assert (await remote.health())["state"] == "waiting"
        assert await remote.describe() == await seq.describe()
        await remote.open()
        view = await remote.view("box/a")
        assert view == await seq.view("box/a")
        result = await remote.act("box/a", {"a": "order", "price": 30})
        assert result["ok"]
        assert await remote.messages("box/a") == await seq.messages("box/a")
        with pytest.raises(PermissionError, match="scope"):
            await remote.view("box/b")
        with pytest.raises(PermissionError, match="scope"):
            await remote.act("box/b", {"a": "order", "price": 30})
        assert seq.engine.used.get("box/b", 0) == 0
        final = await remote.finish()
        assert final == seq.engine.final()


async def test_service_administration_is_a_separate_capability(tmp_path):
    async with pair(tmp_path, administrative=False) as (_, _, remote):
        for method in (remote.open, remote.tick, remote.finish):
            with pytest.raises(PermissionError, match="administration"):
                await method()
        with pytest.raises(ValueError, match="operation"):
            await remote._call("__getattribute__", name="engine")


async def test_wrong_kernel_uid_is_refused_before_reading(tmp_path):
    async with pair(tmp_path, uid=os.geteuid() + 1) as (_, _, remote):
        with pytest.raises(RunClosed, match="lost|failed"):
            await remote.health()


async def test_world_server_uid_must_match(tmp_path):
    async with pair(tmp_path) as (_, _, remote):
        remote.server_uid += 1
        with pytest.raises(PermissionError):
            await remote.health()


async def test_disconnect_cancels_parked_wait(tmp_path):
    async with pair(tmp_path) as (seq, service, remote):
        await remote.open()
        cursor = (await remote.view("box/a"))["cursor"]
        task = asyncio.create_task(remote.wait("box/a", cursor, ["mine"], 25))
        try:
            async with asyncio.timeout(1):
                while seq.waiters.get("box/a", 0) != 1:
                    await asyncio.sleep(.005)
            task.cancel()
            with pytest.raises(asyncio.CancelledError):
                await task
            async with asyncio.timeout(1):
                while seq.waiters.get("box/a", 0) or service.tasks:
                    await asyncio.sleep(.005)
        finally:
            task.cancel()
            await asyncio.gather(task, return_exceptions=True)


async def test_connection_cap_covers_incomplete_frames(tmp_path):
    async with pair(tmp_path, limit=1) as (_, service, remote):
        reader, writer = await asyncio.open_unix_connection(remote.path)
        try:
            async with asyncio.timeout(1):
                while not service.tasks:
                    await asyncio.sleep(.005)
            with pytest.raises(RunClosed):
                await remote.health()
            await service.close()
            assert await reader.read() == b""
        finally:
            writer.close()
            await writer.wait_closed()


@pytest.mark.parametrize("raw", [
    b'{"protocol":"bad","protocol":"duplicate"}\n',
    b'{"protocol":NaN}\n',
    b'x' * 20000 + b'\n',
])
async def test_invalid_or_oversized_frames_do_not_mutate(tmp_path, raw):
    async with pair(tmp_path) as (seq, _, remote):
        reader, writer = await asyncio.open_unix_connection(remote.path)
        try:
            writer.write(raw)
            await writer.drain()
            response = json.loads(await asyncio.wait_for(reader.readline(), 1))
            assert response["ok"] is False
            assert seq.engine.state == "waiting"
        finally:
            writer.close()
            await writer.wait_closed()


async def test_edge_works_without_engine_in_its_process(tmp_path):
    async with pair(tmp_path) as (_, _, remote):
        identity = Identity({}, rehearsal_agents=["box/a"])
        edge = Edge(remote, identity)
        MCPWorld(remote, identity).mount(edge)
        await edge.start()
        try:
            await remote.open()
            token = next(iter(identity.tokens))
            async with aiohttp.ClientSession(headers={"Authorization": "Bearer " + token}) as client:
                async with client.get(edge.url + "/view") as response:
                    assert response.status == 200 and (await response.json())["state"] == "open"
                async with client.get(edge.url + "/rules") as response:
                    assert await response.json() == await remote.rules()
                async with client.get(edge.url + "/health") as response:
                    assert (await response.json())["ok"]
        finally:
            await edge.stop()


async def test_existing_socket_is_not_replaced(tmp_path):
    async with pair(tmp_path) as (seq, service, remote):
        other = WorldService(seq, service.path, service.access)
        with pytest.raises(FileExistsError):
            await other.start()
        assert (await remote.health())["ok"]


async def test_loss_never_retries_an_action(tmp_path):
    async with pair(tmp_path) as (seq, service, remote):
        await remote.open()
        await service.close()
        with pytest.raises((RunClosed, FileNotFoundError)):
            await remote.act("box/a", {"a": "order", "price": 30})
        assert seq.engine.used.get("box/a", 0) == 0


@pytest.mark.parametrize("finish", [True, False])
async def test_real_world_subprocess_and_shutdown_evidence(tmp_path, finish):
    with tempfile.TemporaryDirectory(prefix="osw-", dir="/tmp") as directory:
        path = Path(directory).resolve() / "world.sock"
        root = tmp_path / "process-world"
        spec = {"protocol": "openswarm.world-rpc.v1", "socket": str(path), "run_dir": str(root),
                "world": {"task": "market", "agents": ["box/a", "box/b"], "durationS": 10},
                "access": [{"uid": os.geteuid(), "agents": ["box/a", "box/b"], "administrative": True}],
                "metadata": {"runtime": "local-process-rpc-test"}}
        process = await asyncio.create_subprocess_exec(
            sys.executable, "-m", "openswarm.service_worker", stdin=asyncio.subprocess.PIPE,
            stdout=asyncio.subprocess.PIPE, stderr=asyncio.subprocess.PIPE)
        try:
            process.stdin.write((json.dumps(spec) + "\n").encode())
            await process.stdin.drain()
            process.stdin.close()
            ready = json.loads(await asyncio.wait_for(process.stdout.readline(), 5))
            assert ready["pid"] == process.pid and ready["pid"] != os.getpid()
            remote = WorldRemote(path, server_uid=os.geteuid(), agents=spec["world"]["agents"])
            await remote.open()
            await remote.act("box/a", {"a": "order", "price": 30})
            if finish:
                await remote.finish("process test completed")
            process.terminate()
            stdout, stderr = await asyncio.wait_for(process.communicate(), 5)
            assert not stderr
            terminal = json.loads(stdout)
            assert terminal["ok"] is finish and terminal["worldClosed"] is finish
            assert process.returncode == (0 if finish else 1)
            assert check(root)["ok"] is finish
        finally:
            if process.returncode is None:
                process.kill()
                await process.wait()
