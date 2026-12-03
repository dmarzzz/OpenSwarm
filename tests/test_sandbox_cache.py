"""Cache file mechanics. Actual VMM-UID denial is in the Linux smoke receipt."""
import hashlib
import os
from pathlib import Path
from unittest.mock import patch

import pytest

from openswarm.sandbox.firecracker import Artifact, FirecrackerProvider, SandboxError


@pytest.fixture
def cache(tmp_path):
    if os.geteuid() != 0:
        pytest.skip("file ownership checks require Linux root; exercised on the dedicated worker")
    source = tmp_path / "source"
    source.write_bytes(b"pinned readonly input")
    source.chmod(0o400)
    artifact = Artifact(source, hashlib.sha256(source.read_bytes()).hexdigest())
    base = tmp_path / "jails"
    base.mkdir(mode=0o700)
    provider = FirecrackerProvider(Artifact(Path("/firecracker"), "a" * 64), Artifact(Path("/jailer"), "b" * 64), base)
    # Pytest temporary directories descend from /tmp; only ancestry is replaced
    # in this mechanics test. File ownership, digest and permissions remain real.
    with patch("openswarm.sandbox.firecracker._trusted_path"):
        yield provider, artifact, tmp_path


def test_input_copy_is_independent_and_vm_links_share_immutable_inode(cache):
    provider, artifact, root = cache
    one, two = root / "vm-one", root / "vm-two"
    provider._stage_readonly(artifact, one)
    provider._stage_readonly(artifact, two)
    assert one.stat().st_ino == two.stat().st_ino
    assert one.stat().st_ino != artifact.path.stat().st_ino
    assert one.stat().st_uid == 0 and one.stat().st_mode & 0o777 == 0o444
    artifact.path.chmod(0o600)
    artifact.path.write_bytes(b"later source replacement")
    assert one.read_bytes() == two.read_bytes() == b"pinned readonly input"


def test_existing_cache_poison_is_rejected(cache):
    provider, artifact, root = cache
    provider._stage_readonly(artifact, root / "vm-one")
    cached = provider.jail_base / "cache" / artifact.sha256
    cached.chmod(0o644)
    cached.write_bytes(b"corrupt")
    cached.chmod(0o444)
    with pytest.raises(SandboxError, match="digest mismatch"):
        provider._stage_readonly(artifact, root / "vm-two")
    assert not (root / "vm-two").exists()


def test_existing_destination_never_overwritten(cache):
    provider, artifact, root = cache
    destination = root / "vm-one"
    destination.write_bytes(b"preserved")
    with pytest.raises(FileExistsError):
        provider._stage_readonly(artifact, destination)
    assert destination.read_bytes() == b"preserved"
