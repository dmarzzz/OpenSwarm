"""Private evidence restoration checks bytes, bounds and destination ownership."""

import copy
import hashlib
import zipfile

import pytest
from archive_campaign import MAX_OBJECT_BYTES, sha, verify


def fixture(tmp_path, payload=b"recorded evidence\x00", extra=None):
    digest = hashlib.sha256(payload).hexdigest()
    part = tmp_path / "part.zip"
    with zipfile.ZipFile(part, "w") as stream:
        stream.writestr("objects/" + digest, payload)
        if extra:
            stream.writestr(extra, b"unindexed")
    return {
        "schema": "cooperbench-private-campaign-archive/1",
        "files": [
            {"path": "run/receipt.json", "sha256": digest, "size": len(payload), "mode": 0o644},
            {"path": "source/tool.py", "sha256": digest, "size": len(payload), "mode": 0o755},
        ],
        "parts": [
            {
                "id": "part",
                "file": "part.zip",
                "sha256": sha(part),
                "size": part.stat().st_size,
                "objects": [digest],
            }
        ],
    }


def test_roundtrip_deduplicated_bytes_and_owner_permissions(tmp_path):
    index = fixture(tmp_path)
    output = tmp_path / "restored"
    result = verify(index, tmp_path, output)
    assert result["files"] == 2 and result["unique_objects"] == 1 and result["restored"]
    assert (output / "run/receipt.json").read_bytes() == b"recorded evidence\x00"
    assert (output / "source/tool.py").read_bytes() == b"recorded evidence\x00"
    assert (output / "source/tool.py").stat().st_mode & 0o777 == 0o700
    assert (output / "run/receipt.json").stat().st_mode & 0o777 == 0o600


@pytest.mark.parametrize("path", ["../outside", "/outside", "run/../../outside", "run//file"])
def test_path_escape_is_refused_before_destination_creation(tmp_path, path):
    index = fixture(tmp_path)
    index["files"][0]["path"] = path
    with pytest.raises(ValueError, match="Unsafe archive path"):
        verify(index, tmp_path, tmp_path / "restored")
    assert not (tmp_path / "restored").exists()


def test_existing_destination_is_preserved(tmp_path):
    index = fixture(tmp_path)
    output = tmp_path / "restored"
    output.mkdir()
    (output / "owned.txt").write_text("keep")
    with pytest.raises(ValueError, match="destination must not exist"):
        verify(index, tmp_path, output)
    assert (output / "owned.txt").read_text() == "keep"


def test_corrupted_part_is_refused(tmp_path):
    index = fixture(tmp_path)
    with (tmp_path / "part.zip").open("ab") as stream:
        stream.write(b"altered")
    with pytest.raises(ValueError, match="failed its hash"):
        verify(index, tmp_path)


def test_rehashed_part_with_bad_object_is_refused(tmp_path):
    index = fixture(tmp_path)
    part = tmp_path / "part.zip"
    with zipfile.ZipFile(part, "w") as stream:
        stream.writestr("objects/" + index["files"][0]["sha256"], b"altered evidence!\x00")
    index["parts"][0].update(sha256=sha(part), size=part.stat().st_size)
    with pytest.raises(ValueError, match="content failed its hash"):
        verify(index, tmp_path)


def test_unindexed_zip_member_is_refused(tmp_path):
    index = fixture(tmp_path, extra="../outside")
    with pytest.raises(ValueError, match="Unexpected or duplicate ZIP members"):
        verify(index, tmp_path)


def test_missing_and_duplicate_object_coverage_is_refused(tmp_path):
    index = fixture(tmp_path)
    for members in ([], index["parts"][0]["objects"] * 2):
        changed = copy.deepcopy(index)
        changed["parts"][0]["objects"] = members
        with pytest.raises(ValueError, match="cover every unique object exactly once"):
            verify(changed, tmp_path)


def test_object_bound_is_checked_before_zip_read(tmp_path):
    index = fixture(tmp_path)
    index["files"][0]["size"] = MAX_OBJECT_BYTES + 1
    with pytest.raises(ValueError, match="extraction bound"):
        verify(index, tmp_path)


def test_file_directory_collision_is_refused(tmp_path):
    index = fixture(tmp_path)
    index["files"][1]["path"] = "run"
    with pytest.raises(ValueError, match="File and directory paths overlap"):
        verify(index, tmp_path)
