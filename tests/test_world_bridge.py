import asyncio
import contextlib
import os
from pathlib import Path
import tempfile
import time

import pytest

from openswarm.distributed_contract import GameContract
from openswarm.journal import Journal
from openswarm.mtls import MTLSRemote, MTLSWorldService, TransportLost
from openswarm.mtls_test_pki import EphemeralAuthority
from openswarm.replication import DurableReplica
from openswarm.sequencer import RunClosed, Sequencer
from openswarm.services import Access, PROTOCOL, WorldRemote
from openswarm.world_bridge import BetaWorldBridge

from test_distributed_contract import contract_document


@contextlib.asynccontextmanager
async def pair(tmp_path, *, replica=False, start=True, alter_contract=None):
    with tempfile.TemporaryDirectory(prefix="osbridge-", dir="/tmp") as directory:
        root = Path(directory).resolve()
        pki = EphemeralAuthority(root / "pki")
        server, server_pin = pki.issue("test-game")
        client, client_pin = pki.issue("test-game", "beta")
        _, alpha_pin = pki.issue("test-game", "alpha")
        data = contract_document()
        data["source"]["certificate_sha256"] = server_pin
        data["boxes"][0]["certificate_sha256"] = alpha_pin
        data["boxes"][1]["certificate_sha256"] = client_pin
        journal = Journal(tmp_path / "source", data["world"], {})
        seq = Sequencer(data["world"], journal)
        data["source"]["source_id"] = journal.replication.identity["source_id"]
        preliminary = GameContract(data)
        source = MTLSWorldService(seq, preliminary.game, server, preliminary.grants(),
            required_boxes=frozenset(["beta"]), source_id=preliminary.source_id,
            loss_seconds=preliminary.loss_seconds)
        await source.start("127.0.0.1", 0)
        data["source"]["port"] = source.port
        if alter_contract:
            alter_contract(data)
        contract = GameContract(data)
        agent = Access(frozenset(["beta/b"]))
        replication = Access(frozenset(), replication=True)
        access = {os.geteuid(): replication if replica else agent,
                  os.geteuid() + 10000: agent if replica else replication}
        bridge = BetaWorldBridge(contract, "beta", client, root / "world.sock", access)
        local = WorldRemote(bridge.path, server_uid=os.geteuid(), agents=["beta/b"])
        try:
            if start:
                await bridge.start()
            yield bridge, local, source, seq, client
        finally:
            await bridge.close()
            await seq.finish("test cleanup")
            await source.close()
            journal.close()


async def opened(bridge, source, seq):
    source.arm_loss_policy()
    await seq.open()
    bridge.enable_actions(bridge.contract.digest)


async def test_actual_unix_to_tls_scope_and_explicit_admission(tmp_path):
    async with pair(tmp_path) as (bridge, local, source, seq, _):
        assert (await local.health())["state"] == "waiting"
        assert await local.rules() == await seq.rules()
        assert await local.describe() == await seq.describe()
        for call in (local.open, local.tick, local.finish, local.replication_head):
            with pytest.raises(PermissionError):
                await call()
        for call in (bridge.open, bridge.tick, bridge.finish):
            with pytest.raises(PermissionError):
                await call()
        with pytest.raises(RunClosed, match="not enabled"):
            await local.act("beta/b", {"a": "order", "price": 30})
        with pytest.raises(PermissionError, match="contract"):
            bridge.enable_actions("wrong")
        for agent in ["alpha/a", "beta/unknown"]:
            with pytest.raises(PermissionError):
                await local.act(agent, {"a": "order", "price": 30})
        await opened(bridge, source, seq)
        assert (await local.act("beta/b", {"a": "order", "price": 30}))["ok"]
        assert seq.engine.used == {"alpha/a": 0, "beta/b": 1}
        proof = bridge.evidence()
        assert proof["contract_sha256"] == bridge.contract.digest
        assert proof["source_id"] == seq.journal.replication.identity["source_id"]
        assert proof["verified_probes"] >= 1 and proof["actions_enabled"]
        with pytest.raises(TypeError):
            bridge.listener.access[os.geteuid()] = Access(frozenset(["alpha/a"]), True)


async def test_actual_local_replica_scope_and_exact_closed_replay(tmp_path):
    async with pair(tmp_path, replica=True) as (bridge, local, source, seq, _):
        await opened(bridge, source, seq)
        with pytest.raises(PermissionError):
            await local.act("beta/b", {"a": "order", "price": 30})
        await seq.act("alpha/a", {"a": "order", "price": 30})
        await seq.finish("verified local bridge test")
        with DurableReplica(tmp_path / "replica", bridge.contract.world()) as replica:
            checkpoint = await replica.sync(local)
            assert checkpoint["materialized"]["state"] == "closed"
            assert checkpoint["head"]["inputs"]["count"] == 3
            assert replica.replica.engine.used == {"alpha/a": 1, "beta/b": 0}
        with pytest.raises(PermissionError, match="foreign"):
            await local.replication_page(source_id="f" * 64, stream="inputs", offset=0, stop=1, limit=1)


async def test_authenticated_closed_action_refusal_preserves_exact_final_replication(tmp_path):
    async with pair(tmp_path) as (bridge, local, source, seq, _):
        await opened(bridge, source, seq)
        await seq.act("alpha/a", {"a": "order", "price": 30})
        await seq.finish("normal deadline")
        with pytest.raises(RunClosed) as refusal:
            await local.act("beta/b", {"a": "order", "price": 30})
        assert not isinstance(refusal.value, TransportLost)
        assert not bridge.actions_enabled and not bridge.loss_event.is_set()
        with pytest.raises(RunClosed, match="cannot reopen"):
            bridge.enable_actions(bridge.contract.digest)
        assert (await local.health())["state"] == "closed"
        # The replica service uses this same facade after its separate UID
        # grant (the real Unix replica scope is tested above).
        with DurableReplica(tmp_path / "final-replica", bridge.contract.world()) as replica:
            checkpoint = await replica.sync(bridge)
            assert checkpoint["materialized"]["state"] == "closed"
            assert checkpoint["head"]["inputs"]["count"] == 3
            assert replica.replica.engine.used == {"alpha/a": 1, "beta/b": 0}
        assert not bridge.loss_event.is_set()


@pytest.mark.parametrize("grant", [
    Access(frozenset(["beta/b"]), administrative=True),
    Access(frozenset(["alpha/a"])),
    Access(frozenset(["beta/b"]), replication=True),
    Access({"beta/b"}),
])
async def test_bridge_rejects_authority_widening_before_any_listener(tmp_path, grant):
    async with pair(tmp_path, start=False) as (bridge, _, _, _, client):
        with pytest.raises(ValueError):
            BetaWorldBridge(bridge.contract, "beta", client, bridge.path, {os.geteuid(): grant})
        with pytest.raises(ValueError, match="source box"):
            BetaWorldBridge(bridge.contract, "alpha", client, bridge.path, {os.geteuid(): grant})
        assert not bridge.path.exists()


@pytest.mark.parametrize("change", [
    lambda data: data["source"].update(source_id="f" * 64),
    lambda data: data["source"].update(certificate_sha256="f" * 64),
    lambda data: data["world"]["params"].update(costLow=2),
])
async def test_wrong_source_or_config_never_opens_local_listener(tmp_path, change):
    async with pair(tmp_path, start=False, alter_contract=change) as (bridge, _, _, seq, _):
        with pytest.raises((RunClosed, PermissionError, ValueError)):
            await bridge.start()
        assert bridge.closed and bridge.loss_event.is_set()
        assert not bridge.path.exists() and seq.engine.seq == 0
        with pytest.raises(RuntimeError, match="only once"):
            await bridge.start()


async def test_wrong_client_leaf_and_unauthorized_kernel_uid(tmp_path):
    async with pair(tmp_path, start=False) as (bridge, _, _, _, client):
        document = bridge.contract.document()
        document["boxes"][1]["certificate_sha256"] = "f" * 64
        with pytest.raises(PermissionError, match="client leaf"):
            BetaWorldBridge(GameContract(document), "beta", client, bridge.path,
                            {os.geteuid(): Access(frozenset(["beta/b"]))})
        alien = BetaWorldBridge(bridge.contract, "beta", client, bridge.path,
                               {os.geteuid() + 10000: Access(frozenset(["beta/b"]))})
        try:
            await alien.start()
            local = WorldRemote(alien.path, server_uid=os.geteuid(), agents=["beta/b"])
            with pytest.raises(RunClosed):
                await local.health()
        finally:
            await alien.close()


async def test_lost_action_reply_is_once_only_and_seals_admission(tmp_path, monkeypatch):
    async with pair(tmp_path) as (bridge, local, source, seq, _):
        await opened(bridge, source, seq)
        send = source._send
        async def lose_action(writer, reply):
            if reply.get("result", {}).get("ok") is True and "protocol" not in reply["result"]:
                return
            await send(writer, reply)
        monkeypatch.setattr(source, "_send", lose_action)
        for _ in range(2):
            with pytest.raises(RunClosed, match="unknown"):
                await local.act("beta/b", {"a": "order", "price": 30})
        assert seq.engine.used["beta/b"] == 1 and seq.engine.seq == 2
        assert bridge.loss_event.is_set() and not bridge.actions_enabled
        with pytest.raises(RunClosed):
            bridge.enable_actions(bridge.contract.digest)


async def test_readonly_watch_has_independent_deadline_and_loss_precedes_tls_drain(tmp_path, monkeypatch):
    async with pair(tmp_path) as (bridge, local, source, seq, _):
        await opened(bridge, source, seq)
        blocked = asyncio.Event()
        release = asyncio.Event()
        async def slow_health():
            blocked.set()
            await release.wait()
            return {"ok": True, "protocol": "openswarm-http-v0", "state": "open"}
        monkeypatch.setattr(seq, "health", slow_health)
        try:
            await asyncio.wait_for(blocked.wait(), 1)
            began = time.monotonic()
            await asyncio.wait_for(bridge.loss_event.wait(), .8)
            assert time.monotonic() - began < .8
            assert bridge.loss_reason == "source-probe-deadline"
            assert seq.engine.state == "open"  # bridge cannot close/promote authority
            with pytest.raises(RunClosed):
                await local.act("beta/b", {"a": "order", "price": 30})
            assert seq.engine.used["beta/b"] == 0
        finally:
            release.set()


async def test_source_replacement_between_health_and_dispatch_refuses_action(tmp_path):
    async with pair(tmp_path) as (bridge, local, source, seq, _):
        await opened(bridge, source, seq)
        assert (await local.health())["ok"]
        # The same game/leaf now exposes a different committed journal ID.
        # The action is refused at the authenticated envelope, even before the
        # next periodic read-only probe can observe this replacement.
        replacement_journal = Journal(tmp_path / "replacement", seq.config, {})
        replacement = Sequencer(seq.config, replacement_journal)
        await replacement.open()
        source.sequencer = source.dispatcher.sequencer = replacement
        source.source_id = replacement_journal.replication.identity["source_id"]
        try:
            with pytest.raises(RunClosed):
                await local.act("beta/b", {"a": "order", "price": 30})
            assert replacement.engine.used["beta/b"] == seq.engine.used["beta/b"] == 0
            assert replacement.engine.seq == seq.engine.seq == 1
            assert bridge.loss_event.is_set()
        finally:
            await replacement.finish("test cleanup")
            replacement_journal.close()


async def test_binding_is_rechecked_after_awaiting_loss_policy_before_dispatch(tmp_path, monkeypatch):
    async with pair(tmp_path) as (bridge, local, source, seq, _):
        await opened(bridge, source, seq)
        entered, release = asyncio.Event(), asyncio.Event()
        expire = source._expire
        async def paused_expire():
            if asyncio.current_task() is not source.watcher:
                entered.set()
                await release.wait()
            await expire()
        monkeypatch.setattr(source, "_expire", paused_expire)
        action = asyncio.create_task(local.act("beta/b", {"a": "order", "price": 30}))
        try:
            await asyncio.wait_for(entered.wait(), 1)
            seq.journal.replication.identity["source_id"] = "f" * 64
            release.set()
            with pytest.raises(RunClosed):
                await action
            assert seq.engine.used["beta/b"] == 0 and seq.engine.seq == 1
        finally:
            release.set()
            await asyncio.gather(action, return_exceptions=True)


@pytest.mark.parametrize("omit", [False, True])
async def test_response_source_binding_cannot_be_omitted_or_replaced(tmp_path, monkeypatch, omit):
    async with pair(tmp_path) as (bridge, local, source, _, _):
        send = source._send
        async def changed_binding(writer, reply):
            if omit:
                del reply["source_id"]
            else:
                reply["source_id"] = "f" * 64
            await send(writer, reply)
        monkeypatch.setattr(source, "_send", changed_binding)
        with pytest.raises(RunClosed):
            await local.health()
        assert bridge.loss_event.is_set()


async def test_bound_source_refuses_unbound_legacy_client(tmp_path):
    async with pair(tmp_path) as (bridge, _, source, seq, client):
        legacy = MTLSRemote("127.0.0.1", source.port, bridge.contract.game, "beta", client,
                            bridge.contract.source_pin, agents=["beta/b"])
        with pytest.raises(RunClosed):
            await legacy.health()
        assert seq.engine.seq == 0


async def test_maximum_lifetime_never_refreshes_from_successful_heartbeats(tmp_path):
    # Source world must remain exactly the original config, so use a short
    # elapsed baseline after the real startup/config authentication instead.
    async with pair(tmp_path) as (bridge, local, _, seq, _):
        bridge._epoch -= bridge.contract.max_lifetime_seconds - .1
        await asyncio.wait_for(bridge.loss_event.wait(), 1)
        assert bridge.loss_reason == "lifetime-expired"
        with pytest.raises(RunClosed):
            await local.view("beta/b")
        assert seq.engine.seq == 0


async def test_close_drains_parked_calls_and_ignores_repeated_cancellation(tmp_path):
    async with pair(tmp_path) as (bridge, local, source, seq, _):
        await opened(bridge, source, seq)
        cursor = (await local.view("beta/b"))["cursor"]
        waiter = asyncio.create_task(local.wait("beta/b", cursor, ["mine"], 25))
        async with asyncio.timeout(1):
            while seq.waiters.get("beta/b") != 1:
                await asyncio.sleep(.005)
        closing = asyncio.create_task(bridge.close())
        # Cancellation of the owner cannot abandon its separately retained
        # close task or leave a local client holding shutdown indefinitely.
        await asyncio.sleep(0)
        closing.cancel()
        await asyncio.sleep(0)
        closing.cancel()
        with pytest.raises(asyncio.CancelledError):
            await asyncio.wait_for(closing, 2)
        assert bridge.closed and not bridge.listener.tasks and not bridge._calls
        assert bridge._watcher.done()
        with pytest.raises(RunClosed):
            await waiter
        assert seq.engine.state == "open"


async def test_cancelled_action_is_unknown_once_and_cannot_be_retried(tmp_path, monkeypatch):
    async with pair(tmp_path) as (bridge, _, source, seq, _):
        await opened(bridge, source, seq)
        committed, release = asyncio.Event(), asyncio.Event()
        original = seq.act
        async def delayed_action(agent, body):
            result = await original(agent, body)
            committed.set()
            await release.wait()
            return result
        monkeypatch.setattr(seq, "act", delayed_action)
        call = asyncio.create_task(bridge.act("beta/b", {"a": "order", "price": 30}))
        try:
            await asyncio.wait_for(committed.wait(), 1)
            call.cancel()
            with pytest.raises(RunClosed, match="unknown"):
                await call
            assert bridge.loss_reason == "action-cancelled-unknown"
            with pytest.raises(RunClosed):
                await bridge.act("beta/b", {"a": "order", "price": 30})
            assert seq.engine.used["beta/b"] == 1
        finally:
            release.set()


async def test_startup_cancellation_keeps_no_listener_or_owned_probe(tmp_path, monkeypatch):
    async with pair(tmp_path, start=False) as (bridge, _, _, seq, _):
        entered, release = asyncio.Event(), asyncio.Event()
        async def slow_health():
            entered.set()
            await release.wait()
            return {"ok": True, "protocol": "openswarm-http-v0", "state": "waiting"}
        monkeypatch.setattr(seq, "health", slow_health)
        start = asyncio.create_task(bridge.start())
        try:
            await asyncio.wait_for(entered.wait(), 1)
            start.cancel()
            await asyncio.sleep(0)
            start.cancel()
            with pytest.raises(asyncio.CancelledError):
                await asyncio.wait_for(start, 2)
            assert bridge.closed and not bridge.path.exists()
            assert bridge._watcher is None and not bridge.listener.tasks
        finally:
            release.set()


async def test_stalled_local_reader_cannot_hold_bridge_shutdown(tmp_path, monkeypatch):
    async with pair(tmp_path) as (bridge, _, _, seq, _):
        async def large_description():
            return {"blob": "x" * 750000}
        monkeypatch.setattr(seq, "describe", large_description)
        _, writer = await asyncio.open_unix_connection(bridge.path, limit=1024)
        try:
            writer.write(b'{"protocol":"openswarm.world-rpc.v1","operation":"describe",'
                         b'"agent":null,"params":{}}\n')
            await writer.drain()
            async with asyncio.timeout(2):
                while not any(w.transport.get_write_buffer_size() > 0 for w in bridge.listener.writers):
                    await asyncio.sleep(.005)
            await asyncio.wait_for(bridge.close(), 2)
            assert bridge.closed and not bridge.listener.tasks and not bridge.listener.writers
        finally:
            writer.transport.abort()


async def test_unknown_operation_and_extra_parameters_never_cross_bridge(tmp_path):
    async with pair(tmp_path) as (bridge, _, _, seq, _):
        for operation, params in [("host_exec", {}), ("health", {"source_id": "f" * 64})]:
            request = {"protocol": PROTOCOL, "operation": operation, "agent": None, "params": params}
            with pytest.raises(ValueError):
                await bridge.listener.dispatch(request, os.geteuid())
        assert not bridge.loss_event.is_set() and seq.engine.seq == 0
