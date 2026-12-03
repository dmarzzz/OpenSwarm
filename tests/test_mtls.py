import asyncio
import contextlib
import json
from pathlib import Path
import socket
import ssl
import tempfile

import pytest

from openswarm.journal import Journal
from openswarm.mtls import BoxGrant, MTLSRemote, MTLSWorldService, TLSFiles
from openswarm.mtls_test_pki import EphemeralAuthority
from openswarm.replication import DurableReplica
from openswarm.sequencer import RunClosed, Sequencer


@contextlib.asynccontextmanager
async def pair(tmp_path, *, replication=False, loss_seconds=2, connection_limit=8,
               client_game="game", client_box="beta", peer_address="127.0.0.1"):
    with tempfile.TemporaryDirectory(prefix="ostls-", dir="/tmp") as directory:
        pki = EphemeralAuthority(Path(directory).resolve() / "pki")
        server, server_pin = pki.issue("game")
        client, client_pin = pki.issue(client_game, client_box)
        config = {"task": "market", "agents": ["alpha/a", "beta/b"], "durationS": 30,
                  "params": {"valueLow": 300, "valueHigh": 300, "costLow": 1, "costHigh": 1}}
        journal = Journal(tmp_path / "world", config, {})
        sequencer = Sequencer(config, journal)
        service = MTLSWorldService(sequencer, "game", server,
            (BoxGrant("beta", client_pin, peer_address, frozenset(["beta/b"]), replication),),
            required_boxes=frozenset(["beta"]), loss_seconds=loss_seconds,
            connection_limit=connection_limit, per_address_limit=connection_limit)
        await service.start("127.0.0.1", 0)
        remote = MTLSRemote("127.0.0.1", service.port, "game", "beta", client, server_pin,
                            agents=["beta/b"])
        try:
            yield service, remote, sequencer, pki, client, server_pin, config
        finally:
            await service.close()
            journal.close()


async def test_real_tls_identity_scopes_and_no_administrative_inheritance(tmp_path):
    async with pair(tmp_path) as (service, remote, seq, *_):
        assert (await remote.health())["state"] == "waiting"
        service.arm_loss_policy()
        await seq.open()
        assert (await remote.act("beta/b", {"a": "order", "price": 30}))["ok"]
        for op in [remote.open, remote.finish, remote.replication_head]:
            with pytest.raises(PermissionError):
                await op()
        with pytest.raises(PermissionError):
            await remote.view("alpha/a")
        with pytest.raises(PermissionError):
            await remote.act("alpha/a", {"a": "order", "price": 30})
        with pytest.raises(ValueError, match="unknown operation"):
            await remote._call("host_exec")
        assert seq.engine.used == {"alpha/a": 0, "beta/b": 1}


async def test_replication_checkpoint_recovery_over_tls_keeps_original_order(tmp_path):
    async with pair(tmp_path, replication=True) as (service, remote, seq, _, _, _, config):
        await remote.health()
        service.arm_loss_policy()
        await seq.open()
        await remote.act("beta/b", {"a": "order", "price": 30})
        with DurableReplica(tmp_path / "replica", config) as replica:
            first = await replica.sync(remote)
            assert first["head"]["inputs"]["count"] == 2
        # Crash-like unpublished append must be discarded at verified restore.
        with (tmp_path / "replica/replica-inputs.jsonl").open("ab") as stream:
            stream.write(b'{"partial":')
        await seq.finish("test-complete")
        with DurableReplica(tmp_path / "replica", config, restore=True) as replica:
            final = await replica.sync(remote)
            assert final["materialized"]["state"] == "closed"
            assert final["head"]["inputs"]["count"] == 3
            assert replica.replica.engine.used == {"alpha/a": 0, "beta/b": 1}


@pytest.mark.parametrize("which", ["wrong-pin", "wrong-game", "unknown-leaf", "expired", "wrong-ca"])
async def test_invalid_identity_never_gets_world_access(tmp_path, which):
    async with pair(tmp_path) as (service, remote, seq, pki, client, pin, _):
        if which == "wrong-pin":
            remote.server_pin = "0" * 64
        elif which == "wrong-game":
            remote.game = "foreign"
        elif which == "unknown-leaf":
            files, _ = pki.issue("game", "beta", name="other-leaf")
            remote.context = files.context(server=False)
        elif which == "expired":
            files, _ = pki.issue("game", "beta", expired=True, name="expired")
            remote.context = files.context(server=False)
        else:
            other = EphemeralAuthority(pki.root.parent / "foreign-ca")
            files, _ = other.issue("game", "beta")
            remote.context = TLSFiles(client.ca, files.certificate, files.private_key).context(server=False)
        with pytest.raises((PermissionError, RunClosed)):
            await remote.health()
        assert not service.seen and seq.engine.seq == 0


async def test_missing_client_certificate_and_raw_handshakes_are_bounded(tmp_path):
    async with pair(tmp_path, connection_limit=2) as (service, remote, _, _, client, _, _):
        context = ssl.SSLContext(ssl.PROTOCOL_TLS_CLIENT)
        context.load_verify_locations(client.ca)
        writer = None
        try:
            reader, writer = await asyncio.open_connection("127.0.0.1", service.port,
                ssl=context, server_hostname="openswarm-game.internal")
            writer.write(b"{}\n")
            await writer.drain()
            assert await reader.read() == b""
        except OSError:
            pass
        finally:
            if writer:
                writer.close()
                try:
                    await writer.wait_closed()
                except OSError:
                    pass
        sockets = []
        try:
            for _ in range(8):
                channel = socket.socket()
                channel.setblocking(False)
                await asyncio.get_running_loop().sock_connect(channel, ("127.0.0.1", service.port))
                sockets.append(channel)
            await asyncio.sleep(.05)
            assert len(service.tasks) <= 2 and service.counts["127.0.0.1"] <= 2
        finally:
            for channel in sockets:
                channel.close()
        await asyncio.sleep(.05)
        assert (await remote.health())["ok"]


@pytest.mark.parametrize("identity", [{"client_game": "foreign"}, {"client_box": "alpha"}])
async def test_pinned_leaf_must_also_match_game_and_box_uri(tmp_path, identity):
    async with pair(tmp_path, **identity) as (service, remote, seq, *_):
        with pytest.raises(RunClosed):
            await remote.health()
        assert not service.seen and seq.engine.seq == 0


async def test_ungranted_source_address_is_closed_before_handshake(tmp_path):
    async with pair(tmp_path, peer_address="127.0.0.2") as (service, remote, seq, *_):
        with pytest.raises(RunClosed):
            await remote.health()
        assert not service.seen and not service.tasks and seq.engine.seq == 0


async def test_authenticated_partial_frame_has_initial_deadline(tmp_path):
    async with pair(tmp_path) as (service, remote, seq, *_):
        reader, writer = await asyncio.open_connection("127.0.0.1", service.port, ssl=remote.context,
                                                       server_hostname="openswarm-game.internal")
        try:
            writer.write(b'{"protocol":')
            await writer.drain()
            async with asyncio.timeout(3):
                assert await reader.read() == b""
            assert not service.seen and seq.engine.seq == 0
        finally:
            writer.close()
            await writer.wait_closed()


async def test_private_key_permissions_symlinks_and_box_namespace_fail_closed(tmp_path):
    async with pair(tmp_path) as (_, _, _, _, client, _, _):
        client.private_key.chmod(0o644)
        with pytest.raises(PermissionError):
            client.context(server=False)
        client.private_key.chmod(0o600)
        link = client.private_key.with_suffix(".link")
        link.symlink_to(client.private_key)
        with pytest.raises(OSError):
            TLSFiles(client.ca, client.certificate, link).context(server=False)
        with pytest.raises(ValueError, match="namespace"):
            BoxGrant("alpha", "1" * 64, "127.0.0.1", frozenset(["beta/b"]))


async def test_encrypted_key_cannot_prompt_a_headless_service(tmp_path):
    from cryptography.hazmat.primitives import serialization
    async with pair(tmp_path) as (_, _, _, _, client, _, _):
        key = serialization.load_pem_private_key(client.private_key.read_bytes(), password=None)
        client.private_key.write_bytes(key.private_bytes(serialization.Encoding.PEM,
            serialization.PrivateFormat.PKCS8, serialization.BestAvailableEncryption(b"test-only")))
        with pytest.raises(ValueError, match="secret loader"):
            client.context(server=False)


async def test_lost_action_reply_is_never_retried(tmp_path, monkeypatch):
    async with pair(tmp_path) as (service, remote, seq, *_):
        await remote.health()
        service.arm_loss_policy()
        await seq.open()
        original = service._send
        async def lose_reply(writer, value):
            if value.get("result", {}).get("ok"):
                return
            await original(writer, value)
        monkeypatch.setattr(service, "_send", lose_reply)
        with pytest.raises(RunClosed, match="outcome may be unknown"):
            await remote.act("beta/b", {"a": "order", "price": 30})
        assert seq.engine.used == {"alpha/a": 0, "beta/b": 1}
        assert seq.engine.seq == 2


async def test_designated_box_loss_closes_game_no_promotion_and_final_replica_available(tmp_path):
    async with pair(tmp_path, replication=True, loss_seconds=.15) as (service, remote, seq, _, _, _, config):
        with pytest.raises(RuntimeError, match="authenticate"):
            service.arm_loss_policy()
        await remote.health()
        service.arm_loss_policy()
        await seq.open()
        await asyncio.wait_for(service.loss_event.wait(), 1)
        assert service.lost_box == "beta" and service.loss_error is None
        assert (await seq.health())["state"] == "closed"
        with pytest.raises(RunClosed):
            await remote.act("beta/b", {"a": "order", "price": 30})
        with DurableReplica(tmp_path / "replica", config) as replica:
            checkpoint = await replica.sync(remote)
            assert checkpoint["materialized"]["state"] == "closed"
        frames = [json.loads(x) for x in (tmp_path / "world/arena-inputs.jsonl").read_text().splitlines()]
        assert len(frames) == 2 and "box-loss:beta" in json.dumps(frames[-1])


async def test_source_loss_preserves_only_verified_replica_prefix(tmp_path):
    async with pair(tmp_path, replication=True) as (service, remote, seq, _, _, _, config):
        await remote.health()
        service.arm_loss_policy()
        await seq.open()
        assert (await remote.act("beta/b", {"a": "order", "price": 30}))["ok"]
        with DurableReplica(tmp_path / "replica", config) as replica:
            checkpoint = await replica.sync(remote)
            await service.close()
            with pytest.raises(RunClosed):
                await replica.sync(remote)
        with DurableReplica(tmp_path / "replica", config, restore=True) as replica:
            assert replica.replica.engine.seq == checkpoint["head"]["inputs"]["count"] == 2
            assert replica.replica.engine.used["beta/b"] == 1


async def test_failed_world_health_does_not_leak_listener(tmp_path, monkeypatch):
    async with pair(tmp_path) as (service, remote, seq, *_):
        await remote.health()
        service.arm_loss_policy()
        async def failed():
            raise RunClosed("source unavailable")
        monkeypatch.setattr(seq, "health", failed)
        await service.close()
        assert service.socket.fileno() == -1 and all(task.done() for task in service.tasks)
        assert service.loss_event.is_set()


async def test_actions_require_armed_box_loss_policy(tmp_path):
    async with pair(tmp_path) as (_, remote, seq, *_):
        await seq.open()
        with pytest.raises(RunClosed, match="not armed"):
            await remote.act("beta/b", {"a": "order", "price": 30})
        assert seq.engine.seq == 1


async def test_two_host_smoke_roles_locally(tmp_path):
    from openswarm.mtls_smoke import client as prove_client, server as prove_server
    with tempfile.TemporaryDirectory(prefix="ostls-smoke-", dir="/tmp") as directory:
        root = Path(directory).resolve()
        pki = EphemeralAuthority(root / "pki")
        server_files, server_pin = pki.issue("proof")
        client_files, client_pin = pki.issue("proof", "beta")
        intruder, _ = pki.issue("proof", "beta", name="ungranted")
        for role in ("source", "replica"):
            (root / role).mkdir(mode=0o700)
        def files(value, prefix=""):
            return {prefix + key: str(getattr(value, key)) for key in ("ca", "certificate", "private_key")}
        shared = {"host": "127.0.0.1", "game": "proof", "loss_seconds": .3}
        task = asyncio.create_task(prove_server({**shared, **files(server_files), "root": str(root / "source"),
            "port": 0, "peer": "127.0.0.1", "client_pin": client_pin}))
        try:
            async with asyncio.timeout(5):
                while not (root / "source/ready.json").exists():
                    await asyncio.sleep(.01)
            port = json.loads((root / "source/ready.json").read_text())["port"]
            result = await prove_client({**shared, **files(client_files), **files(intruder, "intruder_"),
                "root": str(root / "replica"), "port": port, "server_pin": server_pin})
            source = await task
            assert result["ok"] and source["ok"] and len(result["denied"]) == 6
            assert source["head"] == result["recovered_head"]
            assert source["identity"]["source_sha256"] == result["identity"]["source_sha256"]
        finally:
            if not task.done():
                task.cancel()
                await asyncio.gather(task, return_exceptions=True)
