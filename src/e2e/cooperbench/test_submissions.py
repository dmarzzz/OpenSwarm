"""Negative controls for grader inputs; no agent-reported correctness is trusted."""

import copy

import pytest
from submissions import digest, reconstruct


def fixture():
    text = "diff --git a/x b/x\n+Ω\n"
    sha = digest(text.encode())
    summary = {"status": "submitted", "chunks": 1, "bytes": len(text.encode()), "sha256": sha}
    events = [
        {"n": 1, "seq": 1, "actor": "arena", "kind": "task.post", "data": {}},
        {
            "n": 2,
            "seq": 2,
            "actor": "agent-1",
            "kind": "task.patch.append",
            "data": {"index": 0, "text": text, "bytes": len(text.encode())},
        },
        {"n": 3, "seq": 3, "actor": "agent-1", "kind": "task.patch.submit", "data": summary},
    ]
    inputs = [
        {"seq": 1, "k": "open"},
        {
            "seq": 2,
            "k": "act",
            "agent": "agent-1",
            "req": "local/agent-1-4",
            "body": {"a": "append", "index": 0, "text": text},
        },
        {
            "seq": 3,
            "k": "act",
            "agent": "agent-1",
            "req": "local/agent-1-5",
            "body": {"a": "submit", "sha256": sha},
        },
    ]
    accesses = [
        {
            "request": f"local/agent-1-{i}",
            "agent": "local/agent-1",
            "method": "POST",
            "path": "/world/act",
            "status": 200,
        }
        for i in (4, 5)
    ]
    return events, inputs, accesses, ["agent-1", "agent-2"]


def test_exact_bytes_bound_to_identity_and_missing_submission_stays_missing():
    result = reconstruct(*fixture())
    assert result["agent-1"]["patch"] == "diff --git a/x b/x\n+Ω\n".encode()
    assert result["agent-1"]["seal_input"] == 3
    assert result["agent-2"] == {"status": "missing", "draft_bytes": 0}


@pytest.mark.parametrize(
    "which,row,key,value",
    [
        (0, 1, "actor", "agent-2"),
        (0, 1, "seq", 99),
        (0, 1, "n", 3),
        (1, 1, "agent", "agent-2"),
        (1, 1, "req", "invented"),
        (2, 0, "agent", "local/agent-2"),
        (2, 0, "status", 403),
        (2, 0, "path", "/v1/chat/completions"),
        (2, 0, "method", "GET"),
    ],
)
def test_mismatched_provenance_is_rejected(which, row, key, value):
    records = fixture()
    records[which][row][key] = value
    with pytest.raises(ValueError):
        reconstruct(*records)


@pytest.mark.parametrize(
    "tamper", ["content", "size", "order", "digest", "input", "after-seal", "duplicate-request"]
)
def test_tampered_content_or_ambiguous_sequence_is_rejected(tamper):
    records = fixture()
    events, inputs, accesses, _ = records
    if tamper == "content":
        events[1]["data"]["text"] = "a different patch"
    elif tamper == "size":
        events[1]["data"]["bytes"] -= 1
    elif tamper == "order":
        events[1]["data"]["index"] = 1
    elif tamper == "digest":
        events[2]["data"]["sha256"] = "0" * 64
    elif tamper == "input":
        inputs[1]["body"]["text"] = "changed"
    elif tamper == "after-seal":
        events.append({**copy.deepcopy(events[1]), "n": 4})
    elif tamper == "duplicate-request":
        accesses.append(copy.deepcopy(accesses[0]))
    with pytest.raises(ValueError):
        reconstruct(*records)


def test_interrupted_patch_is_never_treated_as_a_sealed_submission():
    events, inputs, accesses, agents = fixture()
    result = reconstruct(events[:-1], inputs, accesses, agents)
    assert result["agent-1"] == {
        "status": "missing",
        "draft_bytes": len("diff --git a/x b/x\n+Ω\n".encode()),
    }
