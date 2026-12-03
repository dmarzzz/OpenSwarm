"""Public data caches preserve hashes and refuse unsafe archive members."""

import hashlib
import json
import zipfile

import pytest

import prepare_llama_cache as cache


def inputs(tmp_path, monkeypatch, member="stopwords/english", content=b"a\nthe\n"):
    source = tmp_path / "source"
    source.mkdir()
    rows = []
    commit = "a" * 40
    for name, category in [("stopwords", "corpora"), ("punkt_tab", "tokenizers")]:
        path = source / cache.FILES[name]
        with zipfile.ZipFile(path, "w", compression=zipfile.ZIP_DEFLATED) as archive:
            archive.writestr(member if name == "stopwords" else "punkt_tab/english/model.txt", content)
        data = path.read_bytes()
        rows.append({"name": name, "bytes": len(data), "sha256": hashlib.sha256(data).hexdigest(),
                     "source": f"https://raw.githubusercontent.com/nltk/nltk_data/{commit}/packages/{category}/{name}.zip"})
    data = b"synthetic tokenizer bytes"
    digest = hashlib.sha256(data).hexdigest()
    tokenizers = {name: (url, digest) for name, (url, _) in cache.TOKENIZERS.items()}
    monkeypatch.setattr(cache, "TOKENIZERS", tokenizers)
    for name, (url, _) in tokenizers.items():
        (source / cache.FILES[name]).write_bytes(data)
        rows.append({"name": name, "bytes": len(data), "sha256": digest, "source": url})
    (source / "receipt.json").write_text(json.dumps({"nltk_commit": commit, "inputs": rows}))
    return source


def test_cache_materializes_pinned_bytes(tmp_path, monkeypatch):
    source = inputs(tmp_path, monkeypatch)
    target = tmp_path / "cache"
    cache.prepare(source, target)
    assert (target / "nltk/corpora/stopwords/english").read_bytes() == b"a\nthe\n"
    token = target / "tiktoken" / hashlib.sha1(cache.BPE_URL.encode()).hexdigest()
    assert token.read_bytes() == b"synthetic tokenizer bytes"
    hashes = (target / "sha256.txt").read_text().splitlines()
    assert len(hashes) == 5
    for row in hashes:
        digest, name = row.split("  ", 1)
        assert hashlib.sha256((target / name).read_bytes()).hexdigest() == digest


@pytest.mark.parametrize("member", ["../escape", "/tmp/escape", "stopwords/../../escape", "wrong/file", "stopwords\\escape"])
def test_cache_refuses_archive_escape_before_writing(tmp_path, monkeypatch, member):
    source = inputs(tmp_path, monkeypatch, member=member)
    target = tmp_path / "cache"
    with pytest.raises(ValueError, match="unsafe"):
        cache.prepare(source, target)
    assert not target.exists()


def test_cache_refuses_corruption_and_expansion(tmp_path, monkeypatch):
    source = inputs(tmp_path, monkeypatch, content=b"a" * 4096)
    monkeypatch.setattr(cache, "LIMIT", 2048)
    with pytest.raises(ValueError, match="expanded"):
        cache.validate(source)
    monkeypatch.setattr(cache, "LIMIT", 64 << 20)
    (source / "stopwords.zip").write_bytes(b"corrupt")
    with pytest.raises(ValueError, match="hash or length mismatch"):
        cache.validate(source)
