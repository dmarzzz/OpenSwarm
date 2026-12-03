"""Patch bytes are private until independently graded; replay binds exact submissions."""

from __future__ import annotations

import hashlib
import random

import pytest
from openswarm.testing import FakeEngine, Program
from openswarm.world import merge_patch


def new(**params):
    eng = FakeEngine(
        "cooperbench", {"agents": 2, "durationS": 60, "params": params, "state": {"every": 4, "maxBytes": 262144}}
    )
    eng.open()
    return eng


def append(eng, index, text, agent="agent-1"):
    return eng.act(1, agent, {"a": "append", "index": index, "text": text})


def seal(eng, text, agent="agent-1"):
    return eng.act(2, agent, {"a": "submit", "sha256": hashlib.sha256(text.encode()).hexdigest()})


def test_private_submission_bound_to_recorded_bytes_and_not_a_score():
    eng = new()
    initial_peer = eng.view("agent-2")["submission"]
    text = "diff --git a/x b/x\n+private Ω content\n"
    assert append(eng, 0, text)["ok"]
    assert eng.view("agent-2")["submission"] == initial_peer
    assert text not in str(eng.view("agent-2"))
    wrong = eng.act(2, "agent-1", {"a": "submit", "sha256": "0" * 64})
    assert wrong == {"ok": False, "error": "submission digest does not match recorded bytes"}
    assert seal(eng, text)["ok"]
    assert eng.scores() == {"agent-1": 0, "agent-2": 0}
    events = [e for e in eng.events if e["kind"].startswith("task.patch.")]
    assert [e["kind"] for e in events] == ["task.patch.append", "task.patch.submit"]
    assert all(e["actor"] == "agent-1" for e in events)
    assert events[0]["data"]["text"] == text
    assert events[1]["data"]["sha256"] == hashlib.sha256(text.encode()).hexdigest()
    assert eng.final()["world_final"]["grading"] == "external-required"


def test_exact_retry_is_idempotent_and_sealed_patch_is_immutable():
    eng = new()
    assert append(eng, 0, "a")["ok"]
    assert append(eng, 0, "a")["duplicate"]
    assert append(eng, 0, "b") == {"ok": False, "error": "chunk index already contains different bytes"}
    assert append(eng, 2, "b") == {"ok": False, "error": "chunk index is out of order"}
    assert seal(eng, "a")["ok"]
    assert seal(eng, "a")["duplicate"]
    assert append(eng, 1, "b") == {"ok": False, "error": "submission is sealed"}
    assert len([e for e in eng.events if e["kind"].startswith("task.patch.")]) == 2


@pytest.mark.parametrize("index", [-1, True, 0.0, "0", None])
def test_bad_indices_cannot_mutate_submission(index):
    eng = new()
    before = eng.view("agent-1")["submission"]
    assert append(eng, index, "x") == {"ok": False, "error": "index must be a nonnegative integer"}
    assert eng.view("agent-1")["submission"] == before


@pytest.mark.parametrize("text", ["", "x\x00y", 123, None, "\ud800"])
def test_invalid_text_is_refused_without_changing_bytes(text):
    eng = new()
    assert append(eng, 0, text) == {"ok": False, "error": "text must be nonempty UTF-8 without NUL"}
    assert eng.view("agent-1")["submission"]["bytes"] == 0


def test_byte_limits_are_utf8_bytes_and_count_limit_is_independent():
    eng = new(chunkBytes=4, maxPatchBytes=6)
    assert append(eng, 0, "😀")["ok"]
    assert append(eng, 1, "😀") == {"ok": False, "error": "patch byte limit exceeded"}
    assert append(eng, 1, "😀x") == {"ok": False, "error": "chunk byte limit exceeded"}
    assert append(eng, 1, "é")["ok"]
    assert seal(eng, "😀é")["submission"]["bytes"] == 6
    count = new(maxChunks=1)
    assert append(count, 0, "a")["ok"]
    assert append(count, 1, "b") == {"ok": False, "error": "chunk count limit exceeded"}


def test_empty_is_recorded_as_empty_and_claimed_identity_fields_are_refused():
    eng = new()
    assert eng.act(1, "agent-1", {"a": "append", "index": 0, "text": "x", "agent": "agent-2"}) == {
        "ok": False,
        "error": "append requires exactly a, index and text",
    }
    assert seal(eng, "")["submission"]["bytes"] == 0
    assert eng.view("agent-2")["submission"]["status"] == "draft"


def test_json_expansion_is_refused_before_mutation_and_world_remains_usable():
    eng = new(chunkBytes=4096)
    before = eng.view("agent-1")["submission"]
    assert append(eng, 0, "\x01" * 2048) == {"ok": False, "error": "encoded chunk event limit exceeded"}
    assert eng.view("agent-1")["submission"] == before
    assert append(eng, 0, "valid\n")["ok"]
    assert seal(eng, "valid\n")["ok"]


def test_chunking_property_and_state_diffs_survive_protocol_replay():
    rng = random.Random(20261026)
    text = "".join(rng.choice('abé😀\n\\"') for _ in range(3000))
    # Several different chunkings must bind the same bytes and produce replayable events.
    for width in (1, 59, 97, 256):
        sample = text[:100] if width == 1 else text
        chunks = [sample[i : i + width] for i in range(0, len(sample), width)]
        config = {"agents": 2, "durationS": 60, "state": {"every": 4, "maxBytes": 262144}}
        ours = FakeEngine("cooperbench", config)
        ours.open()
        with Program("cooperbench") as program:
            replay = FakeEngine(program, config)
            replay.open()
            state = ours.world_state()["state"]
            moves = [{"a": "append", "index": i, "text": chunk} for i, chunk in enumerate(chunks)]
            moves.append({"a": "submit", "sha256": hashlib.sha256(sample.encode()).hexdigest()})
            for t, move in enumerate(moves, 1):
                assert ours.act(t, "agent-1", move) == replay.act(t, "agent-1", move)
                state = merge_patch(state, ours.last_diff)
                assert state == ours.world_state()["state"] == replay.world_state()["state"]
            assert ours.events == replay.events
            assert ours.final() == replay.final()


def test_shared_drafts_are_readable_only_when_sharing_is_on_and_never_touch_submissions():
    off = new()
    assert off.act(1, "agent-1", {"a": "share", "index": 0, "text": "x"}) == {
        "ok": False, "error": "sharing is off in this game"
    }
    assert "shared" not in off.view("agent-2")
    eng = new(sharing=1)
    assert eng.act(1, "agent-1", {"a": "share", "index": 0, "text": "first "})["ok"]
    assert eng.act(2, "agent-1", {"a": "share", "index": 1, "text": "draft"})["ok"]
    assert eng.view("agent-2")["shared"]["agent-1"] == {"rev": 1, "chunks": 2, "bytes": 11, "handedIn": False}
    got = eng.act(3, "agent-2", {"a": "peek", "agent": "agent-1", "index": 1})
    assert got["ok"] and got["text"] == "draft"
    assert eng.act(4, "agent-1", {"a": "share", "index": 0, "text": "second"})["ok"]  # replaces the draft
    assert eng.view("agent-2")["shared"]["agent-1"] == {"rev": 2, "chunks": 1, "bytes": 6, "handedIn": False}
    assert eng.act(5, "agent-2", {"a": "peek", "agent": "agent-1", "index": 1}) == {
        "ok": False, "error": "no such chunk"
    }
    assert eng.act(6, "agent-1", {"a": "share", "index": 0, "text": ""})["ok"]  # an empty draft
    assert eng.view("agent-2")["shared"]["agent-1"] == {"rev": 3, "chunks": 0, "bytes": 0, "handedIn": False}
    assert eng.view("agent-1")["submission"]["chunks"] == 0
    assert not [e for e in eng.events if e["kind"].startswith("task.patch.")]
    assert seal(eng, "")["ok"]  # handing in shows up beside the draft
    assert eng.view("agent-2")["shared"]["agent-1"]["handedIn"] is True
