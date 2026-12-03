"""Long feature sets and same-name settings must not reuse different experiments."""
import json
import sys
import tomllib
from pathlib import Path

import pytest

sys.path.insert(0, str(Path(__file__).parent / "native"))
import cb  # noqa: E402


class BeforeLaunch(Exception):
    pass


@pytest.fixture
def project(tmp_path, monkeypatch):
    monkeypatch.setattr(cb, "P", tmp_path)
    monkeypatch.delenv("CB_BIN_DIR", raising=False)
    (tmp_path / "bin").mkdir()
    (tmp_path / "bin/tasks.json").write_text(json.dumps({
        "client_python": "/usr/bin/python3", "tasks": {
            "pallets_jinja-1621": {"features": list(range(1, 11))},
            "huggingface_datasets-3997": {"features": list(range(1, 6))},
        },
    }))

    def before_launch(*args, **kwargs):
        raise BeforeLaunch

    monkeypatch.setattr(cb, "launch_attempt", before_launch)
    return tmp_path


def cell(features="1,2,3,4,5,6,7,8,10"):
    return cb.parse(f"pallets_jinja-1621 {features} no-comm tag=longer deadline=300")


def prepare(project, value, lane):
    with pytest.raises(BeforeLaunch):
        cb.run(value, lane)
    return tomllib.loads((project / f"lanes/{lane}/openswarm.toml").read_text())


def save(project, value, name):
    run = project / "runs/existing"
    run.mkdir(parents=True)
    (run / "cell.json").write_text(json.dumps({**value, "name": name, "agents": len(value["features"]),
        "lane": "old", "binary": "oldpin", "kit_build_s": 10, "run_s": 20}))


def test_different_noncontiguous_feature_sets_have_distinct_bounded_names(project):
    first = cell()
    second = cell("1,2,3,4,5,6,7,9,10")
    one = prepare(project, first, "first")
    save(project, first, one["name"])
    two = prepare(project, second, "second")
    assert one["name"] != two["name"]
    assert len(one["name"]) <= 48 and len(two["name"]) <= 48
    command = two["agents"]["command"]
    assert command[command.index("--features") + 1] == "1,2,3,4,5,6,7,9,10"


def test_compact_name_still_fits_long_project_and_four_digit_deadline(project):
    value = cb.parse("huggingface_datasets-3997 1,2,3,4,5 no-comm tag=longer deadline=3600")
    spec = prepare(project, value, "long")
    assert len(spec["name"]) <= 48
    assert spec["agents"]["command"][spec["agents"]["command"].index("--deadline") + 1] == "3600"


@pytest.mark.parametrize("changed", [{"output_tokens": 65536}, {"model": "gpt-5.4-mini-2026-03-17"}])
def test_same_display_name_different_settings_cannot_reuse_run(project, changed):
    original = cell()
    spec = prepare(project, original, "original")
    save(project, original, spec["name"])
    later = prepare(project, {**original, **changed}, "later")
    assert later["name"] == spec["name"]  # settings are deliberately absent from the display name


def test_exact_cell_reuses_legacy_compact_name_without_launch(project):
    original = cell()
    save(project, original, "cb-jinja-1621-f1-10x9-no-comm-longer-d300")
    assert cb.run(original, "new") == "existing"
    assert not (project / "lanes").exists()


def test_explicit_again_does_not_reuse_exact_cell(project):
    original = cell()
    save(project, original, "legacy-name")
    prepare(project, {**original, "again": 1}, "again")
