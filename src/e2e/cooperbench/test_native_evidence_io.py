"""Lossless compressed storage preserves evidence and never hides corruption."""
import gzip
import hashlib
import json
import sys
from pathlib import Path

import pytest

sys.path.insert(0, str(Path(__file__).parent / "native"))
import evidence_io  # noqa: E402
import tool_resource_audit  # noqa: E402


def compress(path):
    target = path.with_name(path.name + ".gz")
    target.write_bytes(gzip.compress(path.read_bytes(), mtime=0))
    path.unlink()
    return target


def test_compressed_digest_matches_original_bytes_and_never_rewrites(tmp_path):
    path = tmp_path / "bodies.jsonl"
    raw = ('{"utf8":"Ω😀"}\n' * 1000).encode()
    path.write_bytes(raw)
    expected = evidence_io.digest(path)
    compressed = compress(path)
    before = compressed.read_bytes()
    assert evidence_io.digest(path, allow_gzip=True) == expected == hashlib.sha256(raw).hexdigest()
    with evidence_io.open_text(path, allow_gzip=True) as stream:
        assert stream.read() == raw.decode()
    assert not path.exists() and compressed.read_bytes() == before


@pytest.mark.parametrize("damage", ["truncated", "checksum", "not_gzip"])
def test_corrupt_gzip_refuses_a_digest(tmp_path, damage):
    path = tmp_path / "bodies.jsonl"
    path.write_bytes(b"some original evidence\n" * 1000)
    compressed = compress(path)
    raw = compressed.read_bytes()
    if damage == "truncated":
        broken = raw[:-4]
    elif damage == "checksum":
        broken = raw[:-8] + bytes([raw[-8] ^ 1]) + raw[-7:]
    else:
        broken = b"not a gzip stream"
    compressed.write_bytes(broken)
    with pytest.raises(evidence_io.EvidenceError, match="corrupt gzip"):
        evidence_io.digest(path, allow_gzip=True)


def test_ambiguous_or_indirect_compressed_storage_is_refused(tmp_path):
    path = tmp_path / "bodies.jsonl"
    path.write_bytes(b"original")
    compressed = path.with_name(path.name + ".gz")
    compressed.write_bytes(gzip.compress(b"different"))
    with pytest.raises(evidence_io.EvidenceError, match="ambiguous"):
        evidence_io.digest(path, allow_gzip=True)
    path.unlink()
    elsewhere = tmp_path / "elsewhere"
    compressed.rename(elsewhere)
    compressed.symlink_to(elsewhere)
    with pytest.raises(evidence_io.EvidenceError, match="indirect"):
        evidence_io.digest(path, allow_gzip=True)


def test_resource_audit_is_identical_for_plain_and_compressed_capture(tmp_path):
    run = tmp_path / "run-1"
    body = run / "export/tree/var/lib/openswarm/run-1/gateway/bodies.jsonl"
    body.parent.mkdir(parents=True)
    (run / "run.json").write_text(json.dumps({"state": "completed", "agents": 0, "results": {"calls": 1}}))
    tool = {"type": "function_call", "call_id": "tool1", "arguments": '{"command":"write file"}'}
    output = {"output": "No space left on device", "exit_code": 1, "timed_out": False, "truncated": False}
    body.write_text(json.dumps({"call": 1, "agent": "agent-1", "truncated": {"request": False, "response": False},
        "requestBody": {"input": [{"type": "function_call_output", "call_id": "tool1", "output": json.dumps(output)}]},
        "responseBody": {"output": [tool]}}) + "\n")
    plain = tool_resource_audit.audit_run(run)
    assert len(plain["resource_signal_candidates"]) == 1
    compressed = compress(body)
    assert tool_resource_audit.audit_run(run) == plain
    compressed.write_bytes(compressed.read_bytes()[:-8])
    with pytest.raises(evidence_io.EvidenceError, match="corrupt gzip"):
        tool_resource_audit.audit_run(run)
