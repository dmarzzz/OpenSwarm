"""Exercise the import's file boundary and immutable provenance on real Git blobs."""

from __future__ import annotations

import importlib.util
import json
from pathlib import Path
import subprocess

import pytest


SCRIPT = Path(__file__).resolve().parents[1] / "src/migration/import_claude.py"
spec = importlib.util.spec_from_file_location("rust_import", SCRIPT)
assert spec and spec.loader
importer = importlib.util.module_from_spec(spec)
spec.loader.exec_module(importer)


def commit(source):
    def git(*args):
        return subprocess.check_output(["git", "-C", str(source), *args], text=True).strip()

    git("init", "-q")
    git("add", ".")
    git("-c", "user.name=Fixture", "-c", "user.email=fixture@example.invalid",
        "commit", "-qm", "fixture")
    return git("rev-parse", "HEAD")


def test_import_uses_committed_bytes_and_preserves_modes_without_repo_policy(tmp_path, monkeypatch):
    source = tmp_path / "source"
    source.mkdir()
    script = source / "scripts/build-guest.sh"
    script.parent.mkdir()
    script.write_text("#!/bin/sh\nexit 0\n")
    script.chmod(0o755)
    (source / "Cargo.toml").write_text("[workspace]\n")
    (source / "AGENTS.md").write_text("upstream instructions must remain inactive\n")
    revision = commit(source)
    monkeypatch.setattr(importer, "PIN", revision)
    (source / "Cargo.toml").write_text("uncommitted work\n")
    destination = tmp_path / "destination"
    importer.run(source, destination)
    assert (destination / "src/rust/Cargo.toml").read_text() == "[workspace]\n"
    assert (destination / "src/rust/scripts/build-guest.sh").stat().st_mode & 0o777 == 0o755
    assert not (destination / "src/rust/AGENTS.md").exists()
    manifest = destination / "src/docs/imports/claude.json"
    assert json.loads(manifest.read_text())["commit"] == revision
    before = manifest.read_bytes()
    with pytest.raises(FileExistsError, match="refusing to overwrite"):
        importer.run(source, destination)
    assert manifest.read_bytes() == before


def test_selected_symlink_is_refused_before_destination_creation(tmp_path, monkeypatch):
    source = tmp_path / "source"
    source.mkdir()
    (source / "Cargo.toml").symlink_to("/etc/passwd")
    monkeypatch.setattr(importer, "PIN", commit(source))
    destination = tmp_path / "destination"
    with pytest.raises(ValueError, match="not a regular file"):
        importer.run(source, destination)
    assert not (destination / "src/rust").exists()


def test_unreviewed_revision_is_refused(tmp_path):
    source = tmp_path / "source"
    source.mkdir()
    (source / "Cargo.toml").write_text("[workspace]\n")
    revision = commit(source)
    with pytest.raises(ValueError, match="reviewed full donor commit"):
        importer.snapshot(source, revision)
