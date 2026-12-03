"""Submission refusal is bounded and happens before any partial patch is sent."""

import hashlib

import pytest

import guest_client


def transport(monkeypatch, limits):
    sent = []

    def request(path, body=None):
        assert path == "/world/view" and body is None
        return {"submissionLimits": limits}

    def action(body):
        sent.append(body)
        return {"ok": True}

    monkeypatch.setattr(guest_client, "request", request)
    monkeypatch.setattr(guest_client, "action", action)
    monkeypatch.setattr(guest_client.time, "sleep", lambda _: None)
    return sent


@pytest.mark.parametrize("text", ["x" * 33, "😀" * 9])
def test_oversized_ascii_or_utf8_is_rejected_before_chunking(monkeypatch, text):
    sent = transport(monkeypatch, {"maxPatchBytes": 32, "chunkBytes": 8, "maxChunks": 8})

    def unexpected_chunking(*args):
        pytest.fail("an oversized patch reached the chunker")

    monkeypatch.setattr(guest_client, "patch_chunks", unexpected_chunking)
    with pytest.raises(ValueError, match="^patch exceeds declared submission limits$"):
        guest_client.submit(text)
    assert sent == []


def test_chunk_overflow_stops_a_lazy_stream_before_sending(monkeypatch):
    maximum = 3
    sent = transport(monkeypatch, {"maxPatchBytes": 32, "chunkBytes": 8, "maxChunks": maximum})
    consumed = 0

    def endless_chunks(*args):
        nonlocal consumed
        while True:
            consumed += 1
            # Fail promptly on overconsumption instead of hanging the test if
            # the caller regresses to materializing the entire lazy stream.
            assert consumed <= maximum + 1
            yield "x"

    monkeypatch.setattr(guest_client, "patch_chunks", endless_chunks)
    with pytest.raises(ValueError, match="^patch exceeds declared submission limits$"):
        guest_client.submit("bounded input")
    assert consumed == maximum + 1
    assert sent == []


@pytest.mark.parametrize("text,chunk_bytes,max_chunks", [("", 8, 0), ("é😀\n", 4, 3)])
def test_valid_patch_round_trips_at_declared_bounds(monkeypatch, text, chunk_bytes, max_chunks):
    encoded = text.encode()
    sent = transport(monkeypatch, {
        "maxPatchBytes": len(encoded), "chunkBytes": chunk_bytes, "maxChunks": max_chunks,
    })
    assert guest_client.submit(text) == {"ok": True}
    appends = sent[:-1]
    assert "".join(row["text"] for row in appends) == text
    assert [row["index"] for row in appends] == list(range(len(appends)))
    assert all(row["a"] == "append" for row in appends)
    assert all(len(row["text"].encode()) <= chunk_bytes for row in appends)
    assert sent[-1] == {"a": "submit", "sha256": hashlib.sha256(encoded).hexdigest()}
