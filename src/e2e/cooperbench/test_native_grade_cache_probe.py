"""Cache preparation accepts only exact public wheels with verified bytes."""
import copy
import hashlib
import sys
from pathlib import Path

import pytest

sys.path.insert(0, str(Path(__file__).parent / "native"))
import grade_cache_probe as probe  # noqa: E402
import grade_cache_grader as wrapper  # noqa: E402


def metadata():
    return {"info": {"name": "pip", "version": "26.3"}, "urls": [{
        "filename": "pip-26.3-py3-none-any.whl", "url": "https://files.pythonhosted.org/packages/pip-26.3-py3-none-any.whl",
        "digests": {"sha256": hashlib.sha256(b"wheel").hexdigest()}, "size": 5,
        "packagetype": "bdist_wheel", "yanked": False}]}


def test_public_wheel_metadata_and_bytes_must_agree(tmp_path):
    entry = probe.artifact(metadata(), *probe.WHEELS[0])
    path = tmp_path / entry["filename"]
    path.write_bytes(b"wheel")
    probe.verify_file(path, entry)
    path.write_bytes(b"other")
    with pytest.raises(ValueError, match="wheel bytes differ"):
        probe.verify_file(path, entry)


@pytest.mark.parametrize("update", [
    {"url": "https://evil.example/pip-26.3-py3-none-any.whl"},
    {"url": "https://files.pythonhosted.org@evil.example/pip-26.3-py3-none-any.whl"},
    {"url": "https://files.pythonhosted.org/packages/wrong.whl"},
    {"packagetype": "sdist"}, {"yanked": True}, {"size": True},
    {"size": 33 * 1024**2}, {"digests": {"sha256": "invalid"}},
])
def test_untrusted_or_nonwheel_artifact_refused(update):
    value = metadata()
    value["urls"][0].update(update)
    with pytest.raises(ValueError, match="untrusted wheel metadata"):
        probe.artifact(value, *probe.WHEELS[0])


def test_duplicate_or_wrong_version_metadata_refused():
    value = metadata()
    value["urls"].append(copy.deepcopy(value["urls"][0]))
    with pytest.raises(ValueError, match="ambiguous"):
        probe.artifact(value, *probe.WHEELS[0])
    value = metadata()
    value["info"]["version"] = "26.4"
    with pytest.raises(ValueError, match="mismatch"):
        probe.artifact(value, *probe.WHEELS[0])


def test_symlink_wheel_cannot_enter_bundle(tmp_path):
    entry = probe.artifact(metadata(), *probe.WHEELS[0])
    target = tmp_path / "real"
    target.write_bytes(b"wheel")
    link = tmp_path / "link"
    link.symlink_to(target)
    with pytest.raises(ValueError, match="wheel bytes differ"):
        probe.verify_file(link, entry)


def test_preparation_cannot_overwrite_existing_evidence(tmp_path):
    (tmp_path / "receipt.json").write_text("keep")
    with pytest.raises(FileExistsError):
        probe.prepare(tmp_path, "/never-executed")
    assert (tmp_path / "receipt.json").read_text() == "keep"


def seed(tmp_path):
    import json

    base = tmp_path / "artifact-cache"
    entries, files = [], []
    for name, version, filename in (*probe.WHEELS, probe.BOOTSTRAP_PIP):
        entry = {"name": name, "version": version, "filename": filename,
                 "url": "https://files.pythonhosted.org/packages/" + filename,
                 "sha256": hashlib.sha256(b"wheel").hexdigest(), "size": 5}
        entries.append(entry)
        key = hashlib.sha224(entry["url"].encode()).hexdigest()
        head = base / "http-v2" / Path(*key[:5]) / key
        head.parent.mkdir(parents=True)
        head.write_bytes(b"metadata")
        body = head.with_name(key + ".body")
        body.write_bytes(b"wheel")
        files.extend((head, body))
    receipt = {"schema": "cooperbench-wheel-http-cache-probe/1", "passed": True,
               "artifacts": entries, "cache_files": {
                   str(p.relative_to(base)): hashlib.sha256(p.read_bytes()).hexdigest() for p in files}}
    path = tmp_path / "receipt.json"
    path.write_text(json.dumps(receipt))
    return path, head, body


@pytest.mark.parametrize("tamper", [None, "metadata", "body", "symlink"])
def test_wrapper_verifies_all_seed_bytes_before_guest_copy(tmp_path, tamper):
    path, head, body = seed(tmp_path)
    if tamper == "metadata":
        head.write_bytes(b"changed")
    elif tamper == "body":
        body.write_bytes(b"other")
    elif tamper == "symlink":
        target = tmp_path / "other"
        body.rename(target)
        body.symlink_to(target)
    if tamper:
        with pytest.raises(ValueError):
            wrapper.validate_seed(path)
    else:
        _, files = wrapper.validate_seed(path)
        assert len(files) == 8


def test_wrapper_refuses_unexpected_cache_artifacts(tmp_path):
    import json

    path, _, _ = seed(tmp_path)
    receipt = json.loads(path.read_text())
    receipt["artifacts"][0]["version"] = "999"
    path.write_text(json.dumps(receipt))
    with pytest.raises(ValueError, match="unexpected artifacts"):
        wrapper.validate_seed(path)


def test_failed_grader_status_propagates_while_slot_is_held(tmp_path, monkeypatch):
    import contextlib
    import json

    seed_path, _, _ = seed(tmp_path)
    source = Path(wrapper.campaign_grader.__file__)
    reference = tmp_path / "reference.json"
    reference.write_text(json.dumps({"passed": True, "errors": [],
                                    "producer_sha256": wrapper.digest(source),
                                    "backend_source_sha256": wrapper.digest(source.with_name("verify.py"))}))
    state = {"held": False}

    @contextlib.contextmanager
    def slot():
        state["held"] = True
        try:
            yield
        finally:
            state["held"] = False

    def failed_grade():
        assert state["held"]
        return 7

    monkeypatch.setattr(wrapper.cb, "grade_slot", slot)
    monkeypatch.setattr(wrapper.campaign_grader, "main", failed_grade)
    monkeypatch.setattr(sys, "argv", ["probe", "--cache-receipt", str(seed_path), "--reference", str(reference)])
    assert wrapper.main() == 7
    assert state["held"] is False
