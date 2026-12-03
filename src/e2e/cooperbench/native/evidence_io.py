"""Read original evidence bytes from a regular file or its lossless gzip copy.

Compression changes storage only. Callers verifying a seal must compare the
decompressed digest with the original manifest, never rewrite that manifest.
"""
import contextlib
import gzip
import hashlib
import io
import zlib
from pathlib import Path


class EvidenceError(ValueError):
    """Evidence storage is ambiguous, indirect or corrupt."""


def stored_path(path, *, allow_gzip=False):
    path = Path(path)
    compressed = path.with_name(path.name + ".gz")
    plain_exists = path.exists() or path.is_symlink()
    gzip_exists = allow_gzip and (compressed.exists() or compressed.is_symlink())
    if plain_exists and gzip_exists:
        raise EvidenceError(f"ambiguous plain and gzip evidence: {path}")
    selected = compressed if gzip_exists else path
    if any(parent.is_symlink() for parent in (selected, *selected.parents)):
        raise EvidenceError(f"indirect evidence path: {selected}")
    if not selected.is_file():
        raise FileNotFoundError(f"missing regular evidence file: {selected}")
    return selected


@contextlib.contextmanager
def open_bytes(path, *, allow_gzip=False):
    path = Path(path)
    selected = stored_path(path, allow_gzip=allow_gzip)
    try:
        with (gzip.open(selected, "rb") if selected != path else selected.open("rb")) as stream:
            yield stream
    except (gzip.BadGzipFile, EOFError, zlib.error) as error:
        raise EvidenceError(f"corrupt gzip evidence: {selected}") from error


@contextlib.contextmanager
def open_text(path, *, allow_gzip=False):
    with open_bytes(path, allow_gzip=allow_gzip) as stream:
        with io.TextIOWrapper(stream, encoding="utf-8") as text:
            yield text


def digest(path, *, allow_gzip=False):
    result = hashlib.sha256()
    with open_bytes(path, allow_gzip=allow_gzip) as stream:
        for block in iter(lambda: stream.read(1024 * 1024), b""):
            result.update(block)
    return result.hexdigest()
