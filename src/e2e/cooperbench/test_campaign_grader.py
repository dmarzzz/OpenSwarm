"""Baseline export refuses paths that could cross the guest build boundary."""

import io
import tarfile
from types import SimpleNamespace

import pytest
from campaign_grader import CampaignBackend, CampaignSandbox, oom_kills, unpack_baseline


def archive(path, name, kind=tarfile.REGTYPE):
    with tarfile.open(path, "w") as target:
        member = tarfile.TarInfo(name)
        member.type = kind
        member.mode = 0o755
        member.linkname = "/outside"
        data = b"tracked bytes\x00"
        member.size = len(data) if kind == tarfile.REGTYPE else 0
        target.addfile(member, io.BytesIO(data) if member.size else None)


def test_regular_export_retains_bytes_and_executable_bit(tmp_path):
    source = tmp_path / "baseline.tar"
    archive(source, "nested/file")
    unpack_baseline(source, tmp_path / "baseline")
    assert (tmp_path / "baseline/nested/file").read_bytes() == b"tracked bytes\x00"
    assert (tmp_path / "baseline/nested/file").stat().st_mode & 0o777 == 0o755


@pytest.mark.parametrize(
    "name,kind",
    [
        ("../outside", tarfile.REGTYPE),
        ("/outside", tarfile.REGTYPE),
        (".git/config", tarfile.REGTYPE),
        ("link", tarfile.SYMTYPE),
        ("hardlink", tarfile.LNKTYPE),
        ("device", tarfile.CHRTYPE),
    ],
)
def test_unsafe_archive_is_rejected_before_writing_files(tmp_path, name, kind):
    source = tmp_path / "baseline.tar"
    archive(source, name, kind)
    with pytest.raises(ValueError):
        unpack_baseline(source, tmp_path / "baseline")
    assert list((tmp_path / "baseline").iterdir()) == []


def test_explicit_export_bound_is_enforced_before_any_file_write(tmp_path):
    source = tmp_path / "baseline.tar"
    archive(source, "file")
    with pytest.raises(ValueError, match="exceeds 13 bytes"):
        unpack_baseline(source, tmp_path / "too-small", 13)
    assert list((tmp_path / "too-small").iterdir()) == []
    unpack_baseline(source, tmp_path / "exact", 14)
    assert (tmp_path / "exact/file").read_bytes() == b"tracked bytes\x00"


@pytest.mark.parametrize("limit", [0, -1, True, 1024**3 + 1])
def test_unbounded_export_allowance_is_refused(tmp_path, limit):
    with pytest.raises(ValueError, match="at most 1 GiB"):
        unpack_baseline(tmp_path / "unread.tar", tmp_path / "target", limit)
    assert not (tmp_path / "target").exists()


def test_kernel_oom_counter_is_exact():
    assert oom_kills("nr_free_pages 25\noom_kill 0\npgfault 345\n") == 0
    assert oom_kills("oom_kill 3\n") == 3


@pytest.mark.parametrize("text", ["", "oom_kill -1\n", "oom_kill 1\noom_kill 2\n", "oom_kill 1 extra\n"])
def test_missing_or_ambiguous_oom_observation_is_refused(text):
    with pytest.raises(ValueError, match="OOM counter"):
        oom_kills(text)


@pytest.mark.parametrize("memory", [0, -1, True, 2049, 16384])
def test_grader_resource_envelope_is_bounded(memory):
    with pytest.raises(ValueError, match="grader memory"):
        CampaignBackend({}, lambda: None, "runner", "image", "pin", "base", memory)


@pytest.mark.parametrize("counter,invalid", [(0, False), (2, True)])
def test_guest_oom_invalidates_processing_and_still_cleans_up(counter, invalid):
    removed = []
    backend = SimpleNamespace(
        receipt={"errors": [], "memory_observations": []},
        save=lambda: None,
        remove=removed.append,
    )
    sandbox = CampaignSandbox(backend, "owned-fixture", 60)
    sandbox.initial_oom_kills = 0
    sandbox.exec = lambda *args: SimpleNamespace(returncode=0, stdout="")
    sandbox.require = lambda *args: SimpleNamespace(stdout=f"oom_kill {counter}\n")
    sandbox.terminate()
    assert bool(backend.receipt["errors"]) == invalid
    assert removed == ["owned-fixture"]
    assert backend.receipt["memory_observations"][0]["oom_kills"] == counter


def test_missing_terminal_memory_evidence_does_not_skip_cleanup():
    removed = []
    backend = SimpleNamespace(receipt={"errors": [], "memory_observations": []}, save=lambda: None, remove=removed.append)
    sandbox = CampaignSandbox(backend, "owned-fixture", 60)
    sandbox.initial_oom_kills = 0
    sandbox.exec = lambda *args: SimpleNamespace(returncode=0, stdout="")
    sandbox.require = lambda *args: SimpleNamespace(stdout="")
    with pytest.raises(ValueError, match="OOM counter"):
        sandbox.terminate()
    assert removed == ["owned-fixture"]
