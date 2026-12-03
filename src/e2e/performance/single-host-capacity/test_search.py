"""The exploratory search cannot advance past unverified cleanup or change a fixture."""

import importlib.util
import json
from pathlib import Path

import pytest

spec = importlib.util.spec_from_file_location("capacity_search", Path(__file__).with_name("search.py"))
search = importlib.util.module_from_spec(spec)
spec.loader.exec_module(search)


@pytest.mark.parametrize("bad", ["closed", "cleanup", "host_cleanup_ok", "service_stop_exit"])
def test_failed_work_requires_clean_teardown_before_advancing(tmp_path, bad):
    trial = tmp_path / "trials/captest"
    export = tmp_path / "host/captest/export"
    trial.mkdir(parents=True)
    export.mkdir(parents=True)
    result = {"ok": False, "closed": bad != "closed"}
    cleanup = {"ok": bad != "cleanup"}
    manifest = {"host_cleanup_ok": bad != "host_cleanup_ok",
                "service_stop_exit": 1 if bad == "service_stop_exit" else 0}
    for path, value in ((trial / "result.json", result),
                        (export / "host-cleanup.json", cleanup),
                        (export / "manifest.json", manifest)):
        path.write_text(json.dumps(value))
    with pytest.raises(RuntimeError, match="cleanup and close must pass"):
        search.completed(tmp_path, "captest")


def test_existing_fixture_is_not_rewritten(tmp_path):
    inputs = tmp_path / "inputs"
    inputs.mkdir()
    (inputs / "pixels-200.toml").write_text("count = 200\nduration = 300\n")
    changed = inputs / "pixels-320.toml"
    changed.write_text("count = 320\nduration = 600\n")
    before = changed.read_bytes()
    with pytest.raises(ValueError, match="differs from count-only fixture"):
        search.spec_for(tmp_path, 320)
    assert changed.read_bytes() == before


@pytest.mark.parametrize("code,message", [
    ("lease-short", "not enough time"),
    ("run-failed", "controller interrupted"),
    ("run-failed", "controller lease deadline"),
    ("ssh-failed", "connection lost"),
    ("run-failed", "controller: not started: the start lock could not be opened"),
])
def test_censored_attempt_cannot_move_capacity_bracket(code, message):
    with pytest.raises(RuntimeError):
        search.classify({"ok": False}, {"ok": False,
                                       "error": {"code": code, "message": message}})


def test_operator_failure_after_execution_is_not_capacity():
    with pytest.raises(RuntimeError, match="operator error"):
        search.classify({"ok": False, "operator_error": {"kind": "ValueError"}}, {"ok": True})


def test_start_failure_is_a_retained_capacity_observation():
    search.classify({"ok": False}, {"ok": False,
                    "error": {"code": "run-failed",
                              "message": "controller outcome failed: agent-422: START returned state Failed"}})
