"""Validate pinned public NLP data; unpack it only inside the image builder."""

import hashlib
import json
import re
import shutil
import stat
import sys
import zipfile
from pathlib import Path, PurePosixPath


FILES = {"stopwords": "stopwords.zip", "punkt_tab": "punkt_tab.zip", "cl100k_base": "cl100k_base.tiktoken", "gpt2_vocab": "vocab.bpe", "gpt2_encoder": "encoder.json"}
BPE_URL = "https://openaipublic.blob.core.windows.net/encodings/cl100k_base.tiktoken"
BPE_SHA = "223921b76ee99bde995b7ff738513eef100fb51d18c93597a113bcffe865b2a7"
TOKENIZERS = {
    "cl100k_base": (BPE_URL, BPE_SHA),
    "gpt2_vocab": ("https://openaipublic.blob.core.windows.net/gpt-2/encodings/main/vocab.bpe", "1ce1664773c50f3e0cc8842619a93edc4624525b728b188a9e0be33b7726adc5"),
    "gpt2_encoder": ("https://openaipublic.blob.core.windows.net/gpt-2/encodings/main/encoder.json", "196139668be63f3b5d6574427317ae82f612a97c5d1cdaf36ed2256dbf636783"),
}
LIMIT = 64 << 20


def validate(source):
    """Return the exact input roster after checking hashes and archive paths."""
    if not source or not (source / "receipt.json").is_file():
        raise ValueError("Llama profile requires public cache inputs and a receipt")
    if (source / "receipt.json").stat().st_size > 65536:
        raise ValueError("cache receipt exceeds its bound")
    receipt = json.loads((source / "receipt.json").read_text())
    commit = receipt.get("nltk_commit", "")
    rows = receipt.get("inputs", [])
    if not re.fullmatch(r"[0-9a-f]{40}", commit) or len(rows) != len(FILES) or {x.get("name") for x in rows} != set(FILES):
        raise ValueError("cache requires five named inputs and a pinned NLTK revision")
    total = 0
    for row in rows:
        name = row["name"]
        path = source / FILES[name]
        if path.is_symlink() or not path.is_file() or path.stat().st_size > LIMIT:
            raise ValueError("cache input must be a bounded regular file")
        data = path.read_bytes()
        if len(data) != row.get("bytes") or hashlib.sha256(data).hexdigest() != row.get("sha256"):
            raise ValueError("cache input hash or length mismatch")
        if name in TOKENIZERS:
            url, expected_hash = TOKENIZERS[name]
            if row["sha256"] != expected_hash or row.get("source") != url:
                raise ValueError("unexpected tokenizer input")
            continue
        category = "corpora" if name == "stopwords" else "tokenizers"
        expected = f"https://raw.githubusercontent.com/nltk/nltk_data/{commit}/packages/{category}/{name}.zip"
        if row.get("source") != expected:
            raise ValueError("NLTK input must name its pinned public source")
        seen = set()
        with zipfile.ZipFile(path) as archive:
            for member in archive.infolist():
                parts = PurePosixPath(member.filename)
                mode = stat.S_IFMT(member.external_attr >> 16)
                if (parts.is_absolute() or ".." in parts.parts or "\\" in member.filename
                    or not parts.parts or parts.parts[0] != name or member.filename in seen
                    or mode not in (0, stat.S_IFREG, stat.S_IFDIR)):
                    raise ValueError("unsafe or duplicate corpus archive member")
                seen.add(member.filename)
                total += member.file_size
                if total > LIMIT:
                    raise ValueError("expanded corpus data exceeds its bound")
    return rows


def prepare(source, target):
    """Materialize the validated inputs in a new, read-only-at-runtime cache."""
    rows = validate(source)
    target.mkdir()
    for row in rows:
        name = row["name"]
        if name in TOKENIZERS:
            directory = target / "tiktoken"
            directory.mkdir(exist_ok=True)
            shutil.copyfile(source / FILES[name], directory / hashlib.sha1(row["source"].encode()).hexdigest())
        else:
            directory = target / "nltk" / ("corpora" if name == "stopwords" else "tokenizers")
            directory.mkdir(parents=True, exist_ok=True)
            with zipfile.ZipFile(source / FILES[name]) as archive:
                archive.extractall(directory)
    hashes = [f"{hashlib.sha256(p.read_bytes()).hexdigest()}  {p.relative_to(target)}" for p in sorted(target.rglob("*")) if p.is_file()]
    (target / "sha256.txt").write_text("\n".join(hashes) + "\n")


if __name__ == "__main__":
    prepare(Path(sys.argv[1]), Path(sys.argv[2]))
