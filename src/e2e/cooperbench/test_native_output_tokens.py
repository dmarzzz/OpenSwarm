"""Exercise output limits through real cell parsing and spec generation, without launching."""

import json
import sys
import tomllib
from pathlib import Path

import pytest

sys.path.insert(0, str(Path(__file__).parent / "native"))
import cb  # noqa: E402


class BeforeLaunch(Exception):
    """The fake process boundary stops the run after its spec is written."""


@pytest.fixture
def project(tmp_path, monkeypatch):
    monkeypatch.setattr(cb, "P", tmp_path)
    (tmp_path / "bin").mkdir()
    (tmp_path / "bin/tasks.json").write_text(json.dumps({
        "client_python": "/usr/bin/python3",
        "tasks": {"demo-1": {"features": [1, 2]}},
    }))

    def no_process(*args, **kwargs):
        raise BeforeLaunch

    monkeypatch.setattr(cb, "launch_attempt", no_process)
    return tmp_path


@pytest.mark.parametrize("option, expected", [
    ("", 16384),
    ("output_tokens=32768", 32768),
    ("output_tokens=65536", 65536),
])
def test_cell_limit_reaches_guest_and_gateway(project, option, expected):
    cell = cb.parse(f"demo-1 1,2 solo tag=captest {option}")
    with pytest.raises(BeforeLaunch):
        cb.run(cell, "fixture")
    spec = tomllib.loads((project / "lanes/fixture/openswarm.toml").read_text())
    command = spec["agents"]["command"]
    assert command[command.index("--max-output-tokens") + 1] == str(expected)
    assert spec["gateway"]["max_output_tokens"] == expected
    assert spec["agents"]["model"] == cell["model"]


@pytest.mark.parametrize("value", [0, -1, True, 1.5, "65536", 1 << 63])
def test_invalid_limit_stops_before_spec_or_process(project, value):
    cell = cb.parse("demo-1 1,2 solo tag=badcap")
    cell["output_tokens"] = value
    with pytest.raises(ValueError, match="output_tokens must be a positive integer"):
        cb.run(cell, "fixture")
    assert not (project / "lanes").exists()
