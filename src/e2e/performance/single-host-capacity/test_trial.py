"""Capacity acceptance must not hide unfinished agents behind aggregate work."""

import importlib.util
import json
from pathlib import Path

import pytest

spec = importlib.util.spec_from_file_location("capacity_trial", Path(__file__).with_name("trial.py"))
trial = importlib.util.module_from_spec(spec)
spec.loader.exec_module(trial)


def evidence(base, *, actions=None, execution=True, cleanup=True):
    export = base / "host/captest/export"
    export.mkdir(parents=True)
    accepted = {
        "export_acceptance_passed": True, "agents": 2, "agent_clean_episodes": 24,
        "actions": 24, "actions_by_agent": actions or {"a": 12, "b": 12},
        "ledger_calls": 72, "world_replay_match": True, "all_root_stop_readbacks": True,
    }
    for name, data in {
        "acceptance.json": accepted,
        "host-cleanup.json": {"ok": cleanup},
        "manifest.json": {"host_cleanup_ok": cleanup, "service_stop_exit": 0,
                          "execution": {"ok": execution}, "missing_paths": []},
    }.items():
        (export / name).write_text(json.dumps(data))


def test_complete_work(tmp_path):
    evidence(tmp_path)
    assert trial.audit(tmp_path, "captest", 2)["ok"]


@pytest.mark.parametrize("actions", [{"a": 24}, {"a": 13, "b": 11}])
def test_total_work_cannot_replace_every_agents_work(tmp_path, actions):
    evidence(tmp_path, actions=actions)
    result = trial.audit(tmp_path, "captest", 2)
    assert result["checks"]["all_actions"]
    assert not result["checks"]["per_agent_actions"]
    assert not result["ok"]


@pytest.mark.parametrize("failure", ["execution", "cleanup"])
def test_completed_work_does_not_erase_failure(tmp_path, failure):
    evidence(tmp_path, **{failure: False})
    assert not trial.audit(tmp_path, "captest", 2)["ok"]
