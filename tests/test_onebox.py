import asyncio
import copy
from pathlib import Path
from types import SimpleNamespace

import pytest

from openswarm.onebox import acquire, operator_credentials, retained_teardown, scorer_read_access, verified_participants
from openswarm.service_process import read_status


@pytest.mark.asyncio
async def test_cancelled_acquisition_retains_late_resource_before_cleanup():
    dispatched, complete = asyncio.Event(), asyncio.Event()
    resources = []

    async def create():
        dispatched.set()
        await complete.wait()
        return object()

    task = asyncio.create_task(acquire(create(), resources.append))
    await dispatched.wait()
    task.cancel()
    await asyncio.sleep(0)
    task.cancel()  # Repeated signals cannot skip the ownership handoff.
    complete.set()
    with pytest.raises(asyncio.CancelledError):
        await task
    assert len(resources) == 1


def test_retained_host_death_does_not_become_guest_cohort_proof():
    handle = SimpleNamespace(spec=SimpleNamespace(vm_id="owned"))
    value = {"vm_id": "owned", "vmm_gone": True, "cgroup_empty": True,
             "guest_cohort_proof": False}
    provider = SimpleNamespace(teardown_proof=lambda actual: dict(value) if actual is handle else None)
    assert retained_teardown(provider, handle) == value
    for key, bad in (("vm_id", "foreign"), ("vmm_gone", False), ("cgroup_empty", False)):
        saved = value[key]
        value[key] = bad
        with pytest.raises(RuntimeError, match="retained host teardown"):
            retained_teardown(provider, handle)
        value[key] = saved


def test_service_status_rejects_wrong_group_capability_or_privilege_gain(monkeypatch):
    values = {"Uid": "65010 65010 65010 65010", "Gid": "65010 65010 65010 65010",
              "Groups": "65013", "NoNewPrivs": "1", "Seccomp": "0",
              "CapInh": "0", "CapPrm": "0", "CapEff": "0", "CapAmb": "0"}
    monkeypatch.setattr(Path, "read_text", lambda _: "\n".join(f"{k}: {v}" for k, v in values.items()))
    assert read_status(12, 65010, [65013])["Groups"] == "65013"
    for key, bad in (("Uid", "0 0 0 0"), ("Groups", "65013 0"), ("NoNewPrivs", "0"), ("CapEff", "1")):
        saved = values[key]
        values[key] = bad
        with pytest.raises(RuntimeError):
            read_status(12, 65010, [65013])
        values[key] = saved


def test_secret_loader_refuses_exposed_file_before_decoding(tmp_path, monkeypatch):
    path = tmp_path / "operator.json"
    path.write_text("do not decode this")
    path.chmod(0o644)
    monkeypatch.setattr("openswarm.onebox._trusted_path", lambda _: None)
    with pytest.raises(ValueError, match="private root-owned"):
        operator_credentials(path)


def test_scorer_handoff_refuses_foreign_record_owner(tmp_path):
    with pytest.raises(RuntimeError, match="ownership"):
        scorer_read_access(tmp_path)


def test_runner_cannot_claim_an_episode_without_root_retained_completion():
    terminal = {"kind": "runner-service-terminal", "ok": True, "uid": 65015,
                "participants": [{"agent": "box/a0", "ok": True, "episodes": 1}]}
    proof = {"box/a0": {"started": 1, "completed": 1, "failed": False, "busy": False,
             "active": None, "stopped": False, "last": {"cohort_empty": True,
             "output_truncated": False, "outcome": {"state": "exited", "exit_code": 0}}}}
    assert verified_participants(terminal, proof, ["box/a0"]) == terminal["participants"]
    for key, value in (("completed", 0), ("failed", True), ("active", "episode-pending"),
                       ("last", None), ("stopped", True)):
        bad = copy.deepcopy(proof)
        bad["box/a0"][key] = value
        with pytest.raises(RuntimeError, match="root-retained"):
            verified_participants(terminal, bad, ["box/a0"])
    bad = copy.deepcopy(proof)
    bad["box/a0"]["last"]["outcome"]["exit_code"] = 1
    with pytest.raises(RuntimeError, match="root-retained"):
        verified_participants(terminal, bad, ["box/a0"])
    terminal["participants"].append(terminal["participants"][0])
    with pytest.raises(RuntimeError, match="identities"):
        verified_participants(terminal, proof, ["box/a0"])
