"""Sealed recording transfer survives interruptions without trusting a sender's score."""
import base64
import hashlib
import json
import os

import pytest

from openswarm.journal import Journal, encode
from openswarm.recorder import FILES, record, verify_acknowledgement
from openswarm.recording_transfer import CHUNK_BYTES, RecordingSink, RecordingSource
from openswarm.sequencer import Sequencer, validate_config
from openswarm.replay import check


CONFIG = validate_config({"task": "market", "agents": ["alpha/a", "beta/b"], "durationS": 10})


@pytest.fixture(autouse=True)
def trusted_fixture_replay(monkeypatch):
    """Storage/codec tests use small trusted fixtures; native limits tested separately."""
    def verify(directory, expected):
        actual = json.loads((directory / "arena-config.json").read_bytes())
        if actual != validate_config(expected):
            raise ValueError("recording configuration differs from admitted contract")
        result = check(directory)
        result["files"] = {name: {"bytes": (directory / name).stat().st_size,
            "sha256": hashlib.sha256((directory / name).read_bytes()).hexdigest()} for name in FILES}
        return result
    monkeypatch.setattr("openswarm.recording_transfer.bounded_replay.verify", verify)


async def sealed(tmp_path):
    source = tmp_path / "world"
    config = {"task": "market", "agents": ["alpha/a", "beta/b"], "durationS": 10}
    journal = Journal(source, config, {"runtime": "transfer-test", "modelCalls": 0})
    seq = Sequencer(config, journal)
    try:
        await seq.open()
        await seq.act("alpha/a", {"a": "order", "price": 120})
        await seq.finish("transfer test complete")
    finally:
        journal.close()
    destination = tmp_path / "recorded"
    record(source, destination, timeout=1)
    return destination


def complete(source, sink):
    manifest = json.loads(source.manifest)["recording"]["files"]
    for name in FILES:
        while sink.offset(name) < manifest[name]["bytes"]:
            sink.accept(source.chunk(name, sink.offset(name)))
    return sink.finish()


async def test_transfer_resumes_exact_prefix_and_independently_replays(tmp_path):
    root = await sealed(tmp_path)
    target = tmp_path / "shipped"
    with RecordingSource(root, expected_config=CONFIG) as source:
        first = source.chunk(FILES[0], 0)
        with RecordingSink(target, source.manifest, expected_config=CONFIG) as sink:
            assert sink.accept(first) > 0
            assert sink.accept(first) == sink.offset(FILES[0])
            with pytest.raises(ValueError, match="digest or length"):
                sink.finish()
            assert not (target / "recorder.json").exists()
        with RecordingSink(target, source.manifest, expected_config=CONFIG) as resumed:
            receipt = complete(source, resumed)
            assert receipt["ok"] and receipt["manifest_sha256"] == source.digest
            assert complete(source, resumed) == receipt
    assert verify_acknowledgement(target) == verify_acknowledgement(root)
    assert all((target / name).read_bytes() == (root / name).read_bytes() for name in FILES)


async def test_large_object_streams_in_bounded_chunks(tmp_path):
    root = await sealed(tmp_path)
    # run metadata is not a score; a large trusted annotation exercises framing.
    (root / "run.json").write_bytes(encode({"annotation": "x" * (CHUNK_BYTES * 3 + 1)}))
    (root / "recorder.json").unlink()
    copied = tmp_path / "large-recorded"
    record(root, copied, timeout=1)
    with RecordingSource(copied, expected_config=CONFIG) as source, RecordingSink(tmp_path / "shipped", source.manifest, expected_config=CONFIG) as sink:
        offsets = []
        while sink.offset("run.json") < (copied / "run.json").stat().st_size:
            offset = sink.offset("run.json")
            frame = source.chunk("run.json", offset)
            assert len(base64.b64decode(json.loads(frame)["data"])) <= CHUNK_BYTES
            offsets.append(offset)
            sink.accept(frame)
        assert offsets == [0, CHUNK_BYTES, 2 * CHUNK_BYTES, 3 * CHUNK_BYTES]
        assert complete(source, sink)["ok"]


@pytest.mark.parametrize("mutation", ["path", "foreign", "gap", "negative", "bool", "empty", "oversize", "encoding", "extra"])
async def test_bad_frames_cannot_write_or_acknowledge(tmp_path, mutation):
    root = await sealed(tmp_path)
    target = tmp_path / "shipped"
    with RecordingSource(root, expected_config=CONFIG) as source, RecordingSink(target, source.manifest, expected_config=CONFIG) as sink:
        value = json.loads(source.chunk(FILES[0], 0))
        if mutation == "path":
            value["name"] = "../escaped"
        elif mutation == "foreign":
            value["manifest_sha256"] = "0" * 64
        elif mutation == "gap":
            value["offset"] = 1
        elif mutation == "negative":
            value["offset"] = -1
        elif mutation == "bool":
            value["offset"] = True
        elif mutation == "empty":
            value["data"] = ""
        elif mutation == "oversize":
            value["data"] = base64.b64encode(b"x" * (CHUNK_BYTES + 1)).decode()
        elif mutation == "encoding":
            value["data"] = "not base64!"
        else:
            value["extra"] = True
        with pytest.raises(ValueError):
            sink.accept(encode(value))
        assert sink.offset(FILES[0]) == 0
        assert not (target / "recorder.json").exists()
        assert not (tmp_path / "escaped").exists()


async def test_conflicting_prefix_and_manifest_refuse_resume(tmp_path):
    root = await sealed(tmp_path)
    target = tmp_path / "shipped"
    with RecordingSource(root, expected_config=CONFIG) as source:
        with RecordingSink(target, source.manifest, expected_config=CONFIG) as sink:
            frame = source.chunk(FILES[0], 0)
            sink.accept(frame)
            changed = json.loads(frame)
            raw = base64.b64decode(changed["data"])
            changed["data"] = base64.b64encode(b"!" + raw[1:]).decode()
            with pytest.raises(ValueError, match="conflicts"):
                sink.accept(encode(changed))
            with pytest.raises(BlockingIOError):
                RecordingSink(target, source.manifest, expected_config=CONFIG)
        manifest = json.loads(source.manifest)
        manifest["recording"]["events"] += 1
        with pytest.raises(ValueError, match="metadata differs"):
            RecordingSink(target, encode(manifest), expected_config=CONFIG)
        assert not (target / "recorder.json").exists()


async def test_valid_hashes_of_forged_score_still_fail_independent_replay(tmp_path):
    root = await sealed(tmp_path)
    target = tmp_path / "shipped"
    with RecordingSource(root, expected_config=CONFIG) as source:
        manifest = json.loads(source.manifest)
        corrupted = json.loads((root / "arena-final.json").read_bytes())
        corrupted["scores"]["alpha/a"] += 1
        raw = encode(corrupted)
        manifest["recording"]["files"]["arena-final.json"] = {
            "bytes": len(raw), "sha256": hashlib.sha256(raw).hexdigest()}
        with RecordingSink(target, encode(manifest), expected_config=CONFIG) as sink:
            for name in FILES:
                frame = json.loads(source.chunk(name, 0))
                frame["manifest_sha256"] = sink.digest
                if name == "arena-final.json":
                    frame["data"] = base64.b64encode(raw).decode()
                sink.accept(encode(frame))
            with pytest.raises(ValueError, match="replay failed"):
                sink.finish()
    assert not (target / "recorder.json").exists()


@pytest.mark.parametrize("kind", ["symlink", "fifo", "directory"])
async def test_unsafe_destination_objects_refused_without_blocking(tmp_path, kind):
    root = await sealed(tmp_path)
    target = tmp_path / "shipped"
    target.mkdir(mode=0o700)
    bad = target / FILES[0]
    if kind == "symlink":
        bad.symlink_to(root / FILES[0])
    elif kind == "fifo":
        os.mkfifo(bad)
    else:
        bad.mkdir()
    with RecordingSource(root, expected_config=CONFIG) as source, pytest.raises((ValueError, OSError)):
        RecordingSink(target, source.manifest, expected_config=CONFIG)
    assert not (target / "recorder.json").exists()


async def test_leaf_and_directory_replacement_refused_at_completion(tmp_path):
    root = await sealed(tmp_path)
    target = tmp_path / "shipped"
    with RecordingSource(root, expected_config=CONFIG) as source, RecordingSink(target, source.manifest, expected_config=CONFIG) as sink:
        for name in FILES:
            sink.accept(source.chunk(name, 0))
        original = target / FILES[0]
        content = original.read_bytes()
        original.unlink()
        original.write_bytes(content)
        with pytest.raises(ValueError, match="object identity"):
            sink.finish()
        target.rename(tmp_path / "moved")
        target.mkdir(mode=0o700)
        with pytest.raises(ValueError, match="destination identity"):
            sink.finish()


async def test_sync_failure_never_returns_or_leaves_new_ack(tmp_path, monkeypatch):
    root = await sealed(tmp_path)
    target = tmp_path / "shipped"
    with RecordingSource(root, expected_config=CONFIG) as source, RecordingSink(target, source.manifest, expected_config=CONFIG) as sink:
        for name in FILES:
            sink.accept(source.chunk(name, 0))
        real = os.fsync

        def fail(fd):
            if fd == sink.directory:
                raise OSError("injected directory sync failure")
            real(fd)

        monkeypatch.setattr("openswarm.recording_transfer.os.fsync", fail)
        with pytest.raises(OSError, match="sync failure"):
            sink.finish()
        assert not (target / "recorder.json").exists()
        monkeypatch.setattr("openswarm.recording_transfer.os.fsync", real)
        assert sink.finish()["ok"]


async def test_partial_metadata_publication_resumes_and_changed_source_fails(tmp_path):
    root = await sealed(tmp_path)
    target = tmp_path / "shipped"
    target.mkdir(mode=0o700)
    with RecordingSource(root, expected_config=CONFIG) as source:
        pending = target / ".transfer-manifest.json.pending"
        pending.write_bytes(source.manifest[:20])
        pending.chmod(0o600)
        with RecordingSink(target, source.manifest, expected_config=CONFIG) as sink:
            assert complete(source, sink)["ok"]
        with (root / FILES[0]).open("ab") as stream:
            stream.write(b"!")
        with pytest.raises(ValueError, match="size changed"):
            source.chunk(FILES[0], 0)


async def test_inplace_source_mutation_cannot_earn_receiver_ack(tmp_path):
    root = await sealed(tmp_path)
    target = tmp_path / "shipped"
    with RecordingSource(root, expected_config=CONFIG) as source, RecordingSink(target, source.manifest, expected_config=CONFIG) as sink:
        metadata = root / "run.json"
        before = metadata.read_bytes()
        after = before.replace(b"transfer-test", b"tampered-test")
        assert after != before and len(after) == len(before)
        metadata.write_bytes(after)
        for name in FILES:
            sink.accept(source.chunk(name, 0))
        with pytest.raises(ValueError, match="digest or length"):
            sink.finish()
    assert not (target / "recorder.json").exists()


async def test_destination_parent_is_synced_before_manifest_publication(tmp_path, monkeypatch):
    root = await sealed(tmp_path)
    target = tmp_path / "shipped"
    parent = tmp_path.stat()
    calls = []
    original = os.fsync

    def observe(fd):
        info = os.fstat(fd)
        if (info.st_dev, info.st_ino) == (parent.st_dev, parent.st_ino):
            calls.append((target.exists(), (target / ".transfer-manifest.json").exists()))
        original(fd)

    with RecordingSource(root, expected_config=CONFIG) as source:
        monkeypatch.setattr("openswarm.recording_transfer.os.fsync", observe)
        with RecordingSink(target, source.manifest, expected_config=CONFIG) as sink:
            assert complete(source, sink)["ok"]
    assert calls == [(True, False)]


async def test_failed_chunk_sync_poisoned_until_reopen_resyncs(tmp_path, monkeypatch):
    root = await sealed(tmp_path)
    target = tmp_path / "shipped"
    original = os.fsync
    with RecordingSource(root, expected_config=CONFIG) as source:
        with RecordingSink(target, source.manifest, expected_config=CONFIG) as sink:
            fd = sink.files[FILES[0]]

            def fail(current):
                if current == fd:
                    raise OSError("injected chunk sync failure")
                original(current)

            monkeypatch.setattr("openswarm.recording_transfer.os.fsync", fail)
            with pytest.raises(OSError, match="chunk sync failure"):
                sink.accept(source.chunk(FILES[0], 0))
            with pytest.raises(ValueError):
                sink.offset(FILES[0])
            with pytest.raises(ValueError):
                sink.finish()
        synced = []

        def observe(current):
            synced.append(os.fstat(current).st_ino)
            original(current)

        monkeypatch.setattr("openswarm.recording_transfer.os.fsync", observe)
        with RecordingSink(target, source.manifest, expected_config=CONFIG) as sink:
            assert (target / FILES[0]).stat().st_ino in synced
            assert sink.offset(FILES[0]) > 0
            assert complete(source, sink)["ok"]


@pytest.mark.parametrize("name", ["run.json", ".transfer.lock", ".transfer-manifest.json.pending"])
async def test_writable_hardlinks_never_modify_outside_files(tmp_path, name):
    root = await sealed(tmp_path)
    target = tmp_path / "shipped"
    target.mkdir(mode=0o700)
    outside = tmp_path / "outside"
    outside.touch(mode=0o600)
    os.link(outside, target / name)
    with RecordingSource(root, expected_config=CONFIG) as source, pytest.raises(ValueError, match="hardlink"):
        RecordingSink(target, source.manifest, expected_config=CONFIG)
    assert outside.read_bytes() == b""
    assert not (target / "recorder.json").exists()


async def test_nonprivate_targets_refuse_and_published_metadata_link_can_recover(tmp_path):
    root = await sealed(tmp_path)
    target = tmp_path / "shipped"
    target.mkdir(mode=0o700)
    unsafe = target / "run.json"
    unsafe.touch(mode=0o644)
    unsafe.chmod(0o644)
    with RecordingSource(root, expected_config=CONFIG) as source:
        with pytest.raises(ValueError, match="private files"):
            RecordingSink(target, source.manifest, expected_config=CONFIG)
        unsafe.chmod(0o600)
        # A crash can occur after the metadata link but before staging unlink.
        # Recovery reads the published bytes and never writes that alias again.
        os.link(target / ".transfer-manifest.json", target / ".transfer-manifest.json.pending")
        with RecordingSink(target, source.manifest, expected_config=CONFIG) as sink:
            assert complete(source, sink)["ok"]


@pytest.mark.parametrize("mutation", ["traversal", "unknown", "aggregate", "negative", "bool", "hash", "duplicate", "noncanonical"])
async def test_manifest_parser_refuses_ambiguous_or_unbounded_input(tmp_path, mutation):
    root = await sealed(tmp_path)
    with RecordingSource(root, expected_config=CONFIG) as source:
        value = json.loads(source.manifest)
        files = value["recording"]["files"]
        if mutation == "traversal":
            files["../x"] = files.pop(FILES[0])
        elif mutation == "unknown":
            value["extra"] = True
        elif mutation == "aggregate":
            for item in files.values():
                item["bytes"] = 64 * 1024 * 1024
        elif mutation == "negative":
            files[FILES[0]]["bytes"] = -1
        elif mutation == "bool":
            value["recording"]["inputs"] = True
        elif mutation == "hash":
            files[FILES[0]]["sha256"] = "X" * 64
        raw = encode(value)
        if mutation == "duplicate":
            raw = raw.replace(b'"schema":', b'"schema":"duplicate","schema":', 1)
        elif mutation == "noncanonical":
            raw = json.dumps(value, indent=2).encode()
        with pytest.raises(ValueError):
            RecordingSink(tmp_path / "shipped", raw, expected_config=CONFIG)
        assert not (tmp_path / "shipped").exists()
