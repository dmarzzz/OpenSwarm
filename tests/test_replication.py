import asyncio
import base64
import copy
import json
import os
from pathlib import Path
import sys
import tempfile

import pytest

from openswarm.journal import Journal, encode
from openswarm.replication import DurableReplica, PAGE_LIMIT, PROTOCOL, materialized
from openswarm.sequencer import RunClosed, Sequencer
from openswarm.services import Access, WorldRemote, WorldService
from openswarm.worlds import TASKS


CONFIG = {"task": "market", "agents": ["box/a", "box/b"], "seed": 42, "durationS": 2}


@pytest.fixture
def source(tmp_path):
    journal = Journal(tmp_path / "source", CONFIG, {"runtime": "replica-test"})
    seq = Sequencer(CONFIG, journal, clock=lambda: 0)
    yield seq
    journal.close()


async def test_checkpoint_resume_never_duplicates_accepted_action(source, tmp_path):
    await source.open()
    root = tmp_path / "replica"
    with DurableReplica(root, CONFIG) as follower:
        first = await follower.sync(source)
        assert first["head"]["inputs"]["count"] == 1
        assert follower.replica.engine.final() == source.engine.final()
    await source.act("box/a", {"a": "order", "price": 5})
    with DurableReplica(root, CONFIG, restore=True) as follower:
        assert len(follower.replica.inputs) == 1
        checkpoint = await follower.sync(source)
        assert checkpoint["head"]["inputs"]["count"] == 2
        assert follower.replica.engine.used["box/a"] == 1
        assert await follower.sync(source) == checkpoint
        assert len(list(root.glob("checkpoint-*.json"))) == 2
        await source.finish("test")
        await follower.sync(source)
    with DurableReplica(root, CONFIG, restore=True) as follower:
        assert follower.replica.engine.state == "closed"
        assert follower.replica.engine.final() == source.engine.final()
        assert follower.replica.engine.used["box/a"] == 1
    assert source.engine.seq == 3


@pytest.mark.parametrize("task", sorted(TASKS))
async def test_every_builtin_world_verifies_checkpoint_materialization(tmp_path, task):
    config = {**CONFIG, "task": task, "stubMoves": True}
    journal = Journal(tmp_path / "source", config, {})
    now = [0.0]
    source = Sequencer(config, journal, clock=lambda: now[0])
    try:
        await source.open()
        for step in range(3):
            now[0] = step * .3
            for agent in config["agents"]:
                view = await source.view(agent)
                if view.get("stubMove"):
                    await source.act(agent, view["stubMove"])
        root = tmp_path / "replica"
        with DurableReplica(root, config) as follower:
            await follower.sync(source)
            saved = materialized(follower.replica)
        with DurableReplica(root, config, restore=True) as follower:
            assert materialized(follower.replica) == saved
            now[0] = 2.1
            await source.tick()
            await source.finish("test")
            await follower.sync(source)
            assert follower.replica.engine.final() == source.engine.final()
        with DurableReplica(root, config, restore=True) as follower:
            assert follower.replica.engine.final() == source.engine.final()
    finally:
        journal.close()


async def test_interrupted_partial_append_discards_only_unpublished_tail(source, tmp_path, monkeypatch):
    await source.open()
    root = tmp_path / "replica"
    with DurableReplica(root, CONFIG) as follower:
        saved = await follower.sync(source)
        await source.act("box/a", {"a": "order", "price": 5})
        def partial(fd, raw):
            os.lseek(fd, 0, os.SEEK_END)
            os.write(fd, raw[:13])
            os.fsync(fd)
            raise OSError("interrupted append")
        monkeypatch.setattr(follower, "_append", partial)
        with pytest.raises(OSError, match="interrupted"):
            await follower.sync(source)
        assert follower.poisoned
        with pytest.raises(RunClosed):
            await follower.sync(source)
        assert len(list(root.glob("checkpoint-*.json"))) == 1
    with DurableReplica(root, CONFIG, restore=True) as follower:
        assert follower.checkpoint == saved
        assert (root / "replica-inputs.jsonl").stat().st_size == saved["head"]["inputs"]["offset"]
        await follower.sync(source)
        assert follower.replica.engine.used["box/a"] == 1
        assert len(follower.replica.inputs) == 2


@pytest.mark.parametrize("file", ["replica-inputs.jsonl", "replica-events.jsonl", "checkpoint"])
async def test_corruption_is_refused_without_repair(source, tmp_path, file):
    await source.open()
    root = tmp_path / "replica"
    with DurableReplica(root, CONFIG) as follower:
        await follower.sync(source)
    path = next(root.glob("checkpoint-*.json")) if file == "checkpoint" else root / file
    original = path.read_bytes()
    if file == "checkpoint":
        value = json.loads(original)
        value["materialized"]["seq"] += 1
        path.write_bytes(encode(value))
    else:
        path.write_bytes(original[:-2] + b"x\n")
    corrupted = path.read_bytes()
    with pytest.raises(ValueError):
        DurableReplica(root, CONFIG, restore=True)
    assert path.read_bytes() == corrupted


async def test_foreign_config_and_source_are_refused(source, tmp_path):
    await source.open()
    root = tmp_path / "replica"
    with DurableReplica(root, CONFIG) as follower:
        await follower.sync(source)
    with pytest.raises(ValueError, match="configuration"):
        DurableReplica(root, {**CONFIG, "seed": "other"}, restore=True)
    journal = Journal(tmp_path / "other-source", CONFIG, {})
    other = Sequencer(CONFIG, journal)
    try:
        await other.open()
        with DurableReplica(root, CONFIG, restore=True) as follower:
            with pytest.raises(ValueError, match="foreign replication source"):
                await follower.sync(other)
    finally:
        journal.close()


async def test_uncommitted_source_input_not_advertised_after_event_fsync_failure(source, monkeypatch):
    await source.open()
    before = await source.replication_head()
    real_sync = os.fsync
    def fail_events(fd):
        if fd == source.journal.events.fileno():
            raise OSError("failed event barrier")
        return real_sync(fd)
    monkeypatch.setattr(os, "fsync", fail_events)
    with pytest.raises(OSError):
        await source.act("box/a", {"a": "order", "price": 5})
    assert source.journal.replication.head["inputs"] == before["inputs"]
    assert (source.journal.root / "arena-inputs.jsonl").stat().st_size > before["inputs"]["offset"]
    with pytest.raises(RunClosed):
        await source.replication_head()
    with pytest.raises(RunClosed):
        await source.replication_page(source_id=before["source_id"], stream="inputs", offset=0,
                                      stop=before["inputs"]["offset"], limit=PAGE_LIMIT)


@pytest.mark.parametrize("attack", ["gap", "digest", "event", "materialized"])
async def test_mismatched_source_never_publishes_checkpoint(source, tmp_path, attack):
    await source.open()
    class BrokenSource:
        async def replication_head(self):
            head = await source.replication_head()
            if attack == "digest":
                head["inputs"]["sha256"] = "0" * 64
            if attack == "materialized":
                head["materialized_sha256"] = "0" * 64
            return head
        async def replication_page(self, **params):
            page = await source.replication_page(**params)
            if attack == "gap":
                page["next"] += 1
            if attack == "event" and params["stream"] == "events":
                raw = base64.b64decode(page["data"]).replace(b'"arena"', b'"other"')
                page["data"] = base64.b64encode(raw).decode()
            return page
    root = tmp_path / "replica"
    with DurableReplica(root, CONFIG) as follower:
        with pytest.raises(ValueError):
            await follower.sync(BrokenSource())
        assert follower.poisoned
    assert not list(root.glob("checkpoint-*.json"))
    with DurableReplica(root, CONFIG, restore=True) as follower:
        assert not follower.replica.inputs
        await follower.sync(source)


async def test_pages_are_bounded_complete_frames_from_fixed_streams(source):
    await source.open()
    head = await source.replication_head()
    params = {"source_id": head["source_id"], "stream": "inputs", "offset": 0,
              "stop": head["inputs"]["offset"], "limit": PAGE_LIMIT}
    page = await source.replication_page(**params)
    assert base64.b64decode(page["data"]).endswith(b"\n")
    for changes in ({"stream": "../../run.json"}, {"offset": 1}, {"stop": params["stop"] + 1},
                    {"limit": PAGE_LIMIT + 1}, {"source_id": "0" * 64}):
        with pytest.raises(ValueError):
            await source.replication_page(**{**params, **changes})
    with pytest.raises(OverflowError):
        await source.replication_page(**{**params, "limit": 1})
    # The journal's existing FD remains authoritative if a pathname is replaced.
    original = source.journal.root / "arena-inputs.jsonl"
    original.rename(original.with_suffix(".saved"))
    original.write_bytes(b'{"forged":true}\n')
    assert await source.replication_page(**params) == page


async def test_replication_is_not_inherited_from_agent_or_admin_scope(source):
    with tempfile.TemporaryDirectory(prefix="osw-repl-", dir="/tmp") as directory:
        path = Path(directory).resolve() / "world.sock"
        service = WorldService(source, path, {os.geteuid(): Access(frozenset(CONFIG["agents"]), True)})
        await service.start()
        remote = WorldRemote(path, server_uid=os.geteuid(), agents=CONFIG["agents"])
        try:
            await remote.open()
            with pytest.raises(PermissionError, match="replication"):
                await remote.replication_head()
            service.access[os.geteuid()] = Access(frozenset(), False, replication=True)
            assert (await remote.replication_head())["inputs"]["count"] == 1
            with pytest.raises(PermissionError, match="administration"):
                await remote.finish()
            with pytest.raises(PermissionError, match="scope"):
                await remote.act("box/a", {"a": "order", "price": 5})
        finally:
            await service.close()


async def test_separate_replica_worker_restarts_and_fails_closed_on_source_loss(source, tmp_path):
    with tempfile.TemporaryDirectory(prefix="osw-repl-", dir="/tmp") as directory:
        path = Path(directory).resolve() / "world.sock"
        service = WorldService(source, path, {os.geteuid(): Access(frozenset(), replication=True)})
        await service.start()
        spec = {"protocol": PROTOCOL, "socket": str(path), "source_uid": os.geteuid(),
                "replica_dir": str(tmp_path / "replica"), "world": CONFIG,
                "restore": False, "follow": False, "max_seconds": 10}
        async def worker():
            child = await asyncio.create_subprocess_exec(sys.executable, "-m", "openswarm.replica_worker",
                        stdin=asyncio.subprocess.PIPE, stdout=asyncio.subprocess.PIPE, stderr=asyncio.subprocess.PIPE)
            try:
                out, err = await asyncio.wait_for(child.communicate(encode(spec)), 15)
                assert not err, err
                return child.returncode, [json.loads(line) for line in out.splitlines()]
            finally:
                if child.returncode is None:
                    child.kill()
                    await child.wait()
        try:
            await source.open()
            code, records = await worker()
            assert code == 0 and records[-1]["inputs"] == 1
            assert records[0]["pid"] != os.getpid()
            await source.act("box/a", {"a": "order", "price": 5})
            await source.finish("test")
            spec["restore"] = True
            code, records = await worker()
            assert code == 0 and records[-1]["state"] == "closed"
            await service.close()
            path.unlink(missing_ok=True)
            code, records = await worker()
            assert code == 1 and records[-1]["ok"] is False and records[-1]["error"] == "RunClosed"
            with DurableReplica(Path(spec["replica_dir"]), CONFIG, restore=True) as follower:
                assert follower.replica.engine.used["box/a"] == 1
        finally:
            await service.close()


async def test_checkpoint_publication_failure_and_exclusive_owner(source, tmp_path, monkeypatch):
    import openswarm.replication as module
    await source.open()
    root = tmp_path / "replica"
    with DurableReplica(root, CONFIG) as follower:
        with pytest.raises(BlockingIOError):
            DurableReplica(root, CONFIG, restore=True)
        sync = module._directory_sync
        monkeypatch.setattr(module, "_directory_sync", lambda _: (_ for _ in ()).throw(OSError("directory")))
        with pytest.raises(OSError, match="directory"):
            await follower.sync(source)
        assert not list(root.glob("checkpoint-*.json"))
        monkeypatch.setattr(module, "_directory_sync", sync)
    with DurableReplica(root, CONFIG, restore=True) as follower:
        await follower.sync(source)
        before = copy.deepcopy(follower.checkpoint)
        with pytest.raises(FileExistsError):
            module._publish(root, follower._name(before["head"]), {"forged": True})
        assert json.loads(next(root.glob("checkpoint-*.json")).read_bytes()) == before


async def test_crash_after_checkpoint_link_keeps_verified_prefix(source, tmp_path):
    await source.open()
    root = tmp_path / "replica"
    with DurableReplica(root, CONFIG) as follower:
        checkpoint = await follower.sync(source)
    final = next(root.glob("checkpoint-*.json"))
    pending = final.with_name("." + final.name + ".pending")
    os.link(final, pending)
    with DurableReplica(root, CONFIG, restore=True) as follower:
        assert follower.checkpoint == checkpoint
        assert not pending.exists()
        assert final.stat().st_nlink == 1


async def test_source_state_without_logged_input_is_refused(source, tmp_path):
    await source.finish("never opened")
    with DurableReplica(tmp_path / "replica", CONFIG) as follower:
        with pytest.raises(ValueError, match="materialized"):
            await follower.sync(source)


async def test_source_appends_during_fetch_do_not_change_anchored_head(source, tmp_path):
    await source.open()
    class AdvancingSource:
        advanced = False
        async def replication_head(self):
            return await source.replication_head()
        async def replication_page(self, **params):
            if not self.advanced:
                self.advanced = True
                await source.act("box/a", {"a": "order", "price": 5})
            return await source.replication_page(**params)
    with DurableReplica(tmp_path / "replica", CONFIG) as follower:
        first = await follower.sync(AdvancingSource())
        assert first["head"]["inputs"]["count"] == 1
        assert follower.replica.engine.used["box/a"] == 0
        second = await follower.sync(source)
        assert second["head"]["inputs"]["count"] == 2
        assert follower.replica.engine.used["box/a"] == 1


async def test_cancelled_download_requires_recovery_and_preserves_checkpoint(source, tmp_path):
    await source.open()
    root = tmp_path / "replica"
    entered = asyncio.Event()
    class PausedSource:
        async def replication_head(self):
            return await source.replication_head()
        async def replication_page(self, **params):
            if params["stream"] == "events":
                entered.set()
                await asyncio.Future()
            return await source.replication_page(**params)
    with DurableReplica(root, CONFIG) as follower:
        first = await follower.sync(source)
        assert (await source.act("box/a", {"a": "order", "price": 5}))["ok"]
        task = asyncio.create_task(follower.sync(PausedSource()))
        await asyncio.wait_for(entered.wait(), 1)
        task.cancel()
        with pytest.raises(asyncio.CancelledError):
            await task
        assert follower.poisoned and follower.checkpoint == first
    with DurableReplica(root, CONFIG, restore=True) as follower:
        await follower.sync(source)
        assert follower.replica.engine.used["box/a"] == 1


async def test_multiple_bounded_pages_reproduce_exact_input_offsets(source, tmp_path):
    await source.open()
    for _ in range(32):
        await source.act("box/a", {"a": "order", "price": 5, "padding": "x" * 7000})
    pages = []
    class CountedSource:
        async def replication_head(self):
            return await source.replication_head()
        async def replication_page(self, **params):
            page = await source.replication_page(**params)
            pages.append(page)
            return page
    with DurableReplica(tmp_path / "replica", CONFIG) as follower:
        checkpoint = await follower.sync(CountedSource())
        assert checkpoint["head"]["inputs"]["count"] == 33
        input_pages = [page for page in pages if page["stream"] == "inputs"]
        assert len(input_pages) >= 2
        assert all(len(base64.b64decode(page["data"])) <= PAGE_LIMIT for page in pages)
        assert [page["offset"] for page in input_pages[1:]] == [page["next"] for page in input_pages[:-1]]
        assert input_pages[-1]["next"] == checkpoint["head"]["inputs"]["offset"]


def test_linux_replication_proof_requires_privileged_explicit_host(monkeypatch, tmp_path):
    import openswarm.replication_smoke as smoke
    monkeypatch.setattr(smoke.platform, "system", lambda: "Darwin")
    with pytest.raises(RuntimeError, match="Linux root"):
        smoke.prove(tmp_path)


async def test_malformed_checkpoint_name_does_not_discard_recorded_prefix(source, tmp_path):
    await source.open()
    root = tmp_path / "replica"
    with DurableReplica(root, CONFIG) as follower:
        await follower.sync(source)
    path = next(root.glob("checkpoint-*.json"))
    path.rename(root / "checkpoint-damaged.json")
    before = (root / "replica-inputs.jsonl").read_bytes()
    with pytest.raises(ValueError, match="filename"):
        DurableReplica(root, CONFIG, restore=True)
    assert (root / "replica-inputs.jsonl").read_bytes() == before
