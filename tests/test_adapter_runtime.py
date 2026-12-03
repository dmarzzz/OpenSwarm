import asyncio
import copy
from dataclasses import asdict
import json
from pathlib import Path
import threading
from types import SimpleNamespace

import pytest

from openswarm.adapter_runtime import BoundAdapterRuntime, adapter_image, check_native_evidence, participant_episode
from openswarm.adapters import CODEX, PI
from openswarm.agents import nanocodex_episode
from openswarm.guest_executor import GuestExecutor
from openswarm.runner_worker import validate_spec
from openswarm.runtime_broker import BrokerLost
from openswarm.sandbox.firecracker import Artifact, SandboxError
from openswarm.sandbox.runtime import GuestRuntime
from test_runner_worker import spec as runner_spec
from test_runtime_broker import Runtime, pair


def manifest():
    return {"adapter_build": {"pins": [asdict(CODEX), asdict(PI)]},
            "artifacts": {"rootfs": {"path": "/opt/adapter/rootfs", "sha256": "a" * 64}}}


def prepared(runtime):
    runtime.handle = SimpleNamespace(spec=SimpleNamespace(rootfs=adapter_image(manifest(), "codex")),
        network_lease=SimpleNamespace(host_ip="172.30.0.1", edge_port=8000))
    return runtime


class AdapterRuntime(Runtime):
    def start_adapter_diagnostic(self, *args, **kwargs):
        return super().start_episode(*args, **kwargs)


def episode(kind="codex", **kwargs):
    return participant_episode(kind, "172.30.0.1", 8000, "Inspect and act.", **kwargs)


def params(recipe):
    return {"argv": recipe.argv, "environment": dict(recipe.environment),
            "deadline_s": recipe.timeout_seconds, "output_limit_bytes": recipe.output_bytes}


def test_default_recipe_and_worker_schema_are_unchanged(tmp_path):
    assert participant_episode("nanocodex", "172.30.0.1", 8000, "prompt") == \
        nanocodex_episode("172.30.0.1", 8000, "prompt")
    original = runner_spec(tmp_path)
    assert validate_spec(original) == validate_spec({**original, "participant_adapter": "nanocodex"})


@pytest.mark.parametrize("selector", ["claude", "python", "/bin/sh", {}, True, None])
def test_no_unbounded_or_messages_selector_in_worker(tmp_path, selector):
    with pytest.raises(ValueError):
        validate_spec(runner_spec(tmp_path, participant_adapter=selector))


@pytest.mark.parametrize("kind", ["codex", "pi"])
def test_worker_accepts_only_explicit_responses_selector(tmp_path, kind):
    assert validate_spec(runner_spec(tmp_path, participant_adapter=kind))[1] == frozenset({"box/a"})


def test_binding_requires_selected_pin_and_exact_booted_image():
    runtime = prepared(AdapterRuntime())
    bad = manifest()
    bad["adapter_build"]["pins"][0]["archive_integrity"] = "sha256:" + "b" * 64
    with pytest.raises(ValueError, match="exact selected"):
        BoundAdapterRuntime(runtime, "codex", bad)
    bad = manifest()
    bad["adapter_build"]["pins"].append(asdict(CODEX))
    with pytest.raises(ValueError, match="exact selected"):
        BoundAdapterRuntime(runtime, "codex", bad)
    runtime.handle.spec.rootfs = Artifact(Path("/opt/foreign/rootfs"), "a" * 64)
    with pytest.raises(SandboxError, match="owned guest image"):
        BoundAdapterRuntime(runtime, "codex", manifest())


def test_binding_cannot_substitute_for_real_runtime_admission():
    runtime = prepared(GuestRuntime(None, SimpleNamespace()))
    bound = BoundAdapterRuntime(runtime, "codex", manifest())
    runtime._verified_recipes = {"nanocodex-version", "nanocodex-help", "pi-version", "pi-help"}
    with pytest.raises(SandboxError, match="own observed CLI"):
        bound.start_episode(**params(episode()))
    runtime._verified_recipes |= {"codex-version", "codex-help"}
    with pytest.raises(SandboxError, match="observed compatibility"):
        bound.start_episode(**params(episode()))
    assert runtime._active is None


@pytest.mark.parametrize("mutation", ["key", "program", "model", "edge", "file", "selector"])
def test_runner_cannot_change_root_bound_recipe(mutation):
    runtime = prepared(AdapterRuntime())
    bound = BoundAdapterRuntime(runtime, "codex", manifest())
    value = params(episode())
    payload = json.loads("".join(value["argv"][2:]))
    if mutation == "key":
        payload["env"]["OPENAI_API_KEY"] = "forged-credential"
    elif mutation == "program":
        payload["argv"][0] = "/bin/sh"
    elif mutation == "model":
        value = params(episode(model="gpt-foreign"))
    elif mutation == "edge":
        value = params(participant_episode("codex", "172.30.4.1", 8000, "Inspect and act."))
    elif mutation == "file":
        payload["files"][0]["path"] = "/work/foreign.json"
    else:
        value = params(episode("pi"))
    if mutation in {"key", "program", "file"}:
        value["argv"] = (*value["argv"][:2], json.dumps(payload))
    with pytest.raises((ValueError, SandboxError)):
        bound.start_episode(**value)
    assert runtime.log == []


@pytest.mark.parametrize("kind", ["codex", "pi"])
async def test_selected_adapter_uses_existing_socket_retention_and_cleanup(tmp_path, monkeypatch, kind):
    native = prepared(AdapterRuntime())
    bound = BoundAdapterRuntime(native, kind, manifest())
    async with pair(tmp_path, monkeypatch, bound) as (broker, remote, _, evidence):
        result = await GuestExecutor(remote, lambda _: None)(episode(kind))
        assert result.exit_code == 0 and (evidence.root / (result.episode_id + ".stdout")).read_bytes() == native.output
        assert broker.summary()["box/a"]["completed"] == 1
    assert native.log[-1] == "stop"


async def test_socket_cannot_override_root_selected_adapter(tmp_path, monkeypatch):
    native = prepared(AdapterRuntime())
    async with pair(tmp_path, monkeypatch, BoundAdapterRuntime(native, "codex", manifest())) as (broker, remote, _, _):
        with pytest.raises(BrokerLost):
            await asyncio.to_thread(remote.start_episode, **params(episode("pi")))
        assert "start" not in native.log
        assert broker.summary()["box/a"]["failed"]


async def test_cancelled_adapter_start_is_drained_before_owned_stop(tmp_path, monkeypatch):
    entered, release = threading.Event(), threading.Event()
    class Delayed(AdapterRuntime):
        def start_adapter_diagnostic(self, *args, **kwargs):
            entered.set()
            assert release.wait(3)
            return super().start_adapter_diagnostic(*args, **kwargs)
    native = prepared(Delayed())
    async with pair(tmp_path, monkeypatch, BoundAdapterRuntime(native, "pi", manifest())) as (broker, remote, _, _):
        execute = GuestExecutor(remote, lambda _: None)
        task = asyncio.create_task(execute(episode("pi")))
        try:
            async with asyncio.timeout(1):
                while not entered.is_set():
                    await asyncio.sleep(.005)
            task.cancel()
            await asyncio.sleep(.01)
            assert native.log == []
            release.set()
            with pytest.raises(asyncio.CancelledError):
                await task
            assert native.log == ["start", "stop"]
            assert broker.summary()["box/a"]["completed"] == 0
            assert execute.failed
        finally:
            release.set()
            task.cancel()
            await asyncio.gather(task, return_exceptions=True)


def native_evidence():
    """Synthetic validator input, never a receipt of actual native execution."""
    agents = ["box/a", "box/b"]
    final = {"state": "closed", "task": "market", "actionsUsed": dict.fromkeys(agents, 1),
             "actionsRefused": dict.fromkeys(agents, 0), "events": 9, "inputs": 4}
    participants = [{"agent": agent, "ok": True, "episodes": 1} for agent in agents]
    receipt = {"ok": True, "errors": [], "manifest": manifest(), "agents": agents, "run_id": "fixture-run",
        "experimental_adapter": {"pin": asdict(CODEX)}, "external_model_calls": 0,
        "runner": {"kind": "runner-service-terminal", "ok": True, "uid": 65015, "participants": participants},
        "broker": {agent: {"started": 1, "completed": 1, "failed": False, "busy": False, "active": None,
            "stopped": False, "last": {"cohort_empty": True, "output_truncated": False,
                                     "outcome": {"state": "exited", "exit_code": 0}}} for agent in agents},
        "final": final, "scorer": {"ok": True, "final": copy.deepcopy(final), "eventMismatches": 0,
            "scoreMismatches": 0, "finalMismatch": False, "firstMismatch": None,
            "events": 9, "recordedEvents": 9, "inputs": 4},
        "teardown": [{"agent": agent, "vmm_gone": True, "cgroup_empty": True, "guest_cohort_proof": True,
            "network_release": {"tap_absent": True, "rules_absent": True}} for agent in agents],
        "egress_release": {"host_policy_absent": True}, "virtual_keys_revoked": True,
        "models": {"uid": 65011, "ok": True, "accountingReconciled": True, "pending": 0,
                   "attempts": 6, "usage_schema": "openswarm.model-usage.v2"}}
    attempts = [{"agent": agent, "run_id": "fixture-run", "attempt_id": f"{n}-{i}",
        "state": "terminal", "kind": "usage_verified", "key_hash": str(n) * 64,
        "proxy_records": [{"status": "success", "model": "mock", "prompt_tokens": 10, "completion_tokens": 5}],
        "observation": {"status": 200, "complete": True, "bounded": True, "client_gone": False,
                        "model": "mock", "usage": {"input_tokens": 10, "output_tokens": 5}}}
        for n, agent in enumerate(agents) for i in range(3)]
    accounting = {"schema": "openswarm.model-usage.v2", "reconciled": True, "pending": 0,
                  "run": {"run_id": "fixture-run", "blocked": False}, "attempts": attempts}
    return receipt, accounting


def test_native_evidence_requires_per_agent_actual_calls_and_independent_replay():
    receipt, accounting = native_evidence()
    result = check_native_evidence(receipt, accounting, "codex")
    assert result["attempts"] == 6 and result["usage_schema"] == "openswarm.model-usage.v2"
    assert result["pending"] == 0 and result["agents"] == 2


@pytest.mark.parametrize("failure", ["no-action", "replay", "live-vmm", "unrevoked", "pending",
    "unknown-usage", "refused", "incomplete", "duplicate-attempt", "shared-key", "missing-call", "usage"])
def test_native_gate_rejects_partial_or_conservative_evidence(failure):
    receipt, accounting = native_evidence()
    first = accounting["attempts"][0]
    if failure == "no-action":
        receipt["final"]["actionsUsed"]["box/a"] = 0
    elif failure == "replay":
        receipt["scorer"]["recordedEvents"] -= 1
    elif failure == "live-vmm":
        receipt["teardown"][0]["vmm_gone"] = False
    elif failure == "unrevoked":
        receipt["virtual_keys_revoked"] = False
    elif failure == "pending":
        accounting["pending"] = 1
    elif failure == "unknown-usage":
        first["kind"] = "usage_unknown"
    elif failure == "refused":
        first["observation"]["status"] = 429
    elif failure == "incomplete":
        first["observation"]["complete"] = False
    elif failure == "duplicate-attempt":
        accounting["attempts"][1]["attempt_id"] = first["attempt_id"]
    elif failure == "shared-key":
        for row in accounting["attempts"]:
            row["key_hash"] = first["key_hash"]
    elif failure == "missing-call":
        accounting["attempts"].pop()
    else:
        first["proxy_records"][0]["prompt_tokens"] -= 1
    with pytest.raises(ValueError):
        check_native_evidence(receipt, accounting, "codex")
