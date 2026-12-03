"""Archive readback: a run's pushed bundle equals the stored object and the record on disk.

Same checks as the campaign's `campaign_archive_check_v1.py`, written out one
statement per line. The gate protects the claim that the archive holds the exact
recorded inputs, events, bodies, final state and manifest of a run, with only
the observer address and temporary facts socket paths redacted.
"""

from pathlib import Path
import hashlib
import io
import json
import re
import subprocess
import tarfile

OBSERVER = re.compile(r"127\.0\.0\.1:[0-9]+")
FACTS_SOCKET = re.compile(r"/(?:private/)?tmp/os-[a-z0-9]+/facts/agent-[1-9][0-9]*/facts\.sock: removed")
RAW_FILES = {
    "inputs.jsonl": "record/inputs.jsonl",
    "events.jsonl": "record/events.jsonl",
    "bodies.jsonl": "calls/bodies.jsonl",
    "final.json": "record/final.json",
    "world/state.jsonl": "state.jsonl",
}


def verify_archive(run: Path, store: Path) -> dict:
    manifest = json.loads((run / "manifest.json").read_text())
    push = json.loads((run / "archive/push.json").read_text())
    bundle = run / "archive/bundle.tar.zst"
    stored = store / push["object_key"]
    data = bundle.read_bytes()
    assert data == stored.read_bytes()
    assert "sha256:" + hashlib.sha256(data).hexdigest() == push["digest"]
    decompressed = subprocess.check_output(["zstd", "-dc", str(bundle)])
    with tarfile.open(fileobj=io.BytesIO(decompressed)) as archive:
        members = archive.getmembers()
        assert all(member.isfile() for member in members)
        assert len({member.name for member in members}) == len(members)

        def raw(name):
            stream = archive.extractfile(name)
            assert stream is not None
            return stream.read()

        index = json.loads(raw("bundle.json"))
        assert index["rid"] == manifest["rid"]
        assert not index["partial"] and index["failure"] is None
        assert {member.name for member in members} == {m["name"] for m in index["members"]} | {"bundle.json"}
        for member in index["members"]:
            content = raw(member["name"])
            assert len(content) == member["size"]
            assert "sha256:" + hashlib.sha256(content).hexdigest() == member["sha256"]
        for original, archived in RAW_FILES.items():
            assert raw(archived) == (run / original).read_bytes(), original
        expected = json.loads((run / "manifest.json").read_text())
        assert OBSERVER.fullmatch(expected["observer"])
        expected["observer"] = "<redacted:path>"
        for stop in expected["stops"]:
            assert len(stop["checks"]) == 4
            assert FACTS_SOCKET.fullmatch(stop["checks"][3])
            stop["checks"][3] = "<redacted:path>: removed"
        assert json.loads(raw("record/manifest.json")) == expected
        coverage = json.loads(raw("coverage.json"))
        assert coverage["sealed"] and not coverage["partial"] and not coverage["missing"]
        assert coverage["failure"] is None
    return {
        "archive_equal": True,
        "archive_members_verified": len(index["members"]),
        "critical_raw_files_equal": RAW_FILES,
        "manifest_redactions": "Only observed loopback observer and temporary facts socket paths",
        "archive_object_key": push["object_key"],
    }
