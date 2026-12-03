"""Guest protocol contract tests. Only real VM receipts prove enforcement."""

from pathlib import Path
from unittest.mock import Mock, patch

import pytest

from openswarm.sandbox import Artifact, FirecrackerProvider, SandboxError, SandboxSpec
from openswarm.sandbox.firecracker import Bootstrap


@pytest.fixture
def prepared(tmp_path):
    import dataclasses
    artifact = Artifact(Path("/opt/fixture"), "a" * 64)
    spec = SandboxSpec("guest-1", artifact, artifact, 100000, 100000, 3)
    provider = FirecrackerProvider(artifact, artifact)
    plan = dataclasses.replace(provider.plan(spec), cgroup=tmp_path)
    handle = Bootstrap(spec, plan, 12345, "1")
    provider._active[spec.vm_id] = handle
    return provider, handle


def valid_proof():
    return {"kind": "confined-probe", "ok": True, "proc_status_verified": True,
            "profile": "probe-allowlist-v1", "agent_uid": 1000, "agent_pid": 2,
            "canary_bits": 2047, "required_bits": 2047, "memory_max": 67108864,
            "pids_max": 16, "forked": 15}


@pytest.mark.parametrize("key,value", [("ok", 1), ("canary_bits", 2046),
                                      ("required_bits", True), ("proc_status_verified", False),
                                      ("agent_uid", 0), ("agent_pid", True), ("forked", 0),
                                      ("memory_max", 0), ("profile", "arbitrary-code")])
def test_incomplete_confinement_proof_rejected(prepared, key, value):
    provider, handle = prepared
    reply = {**valid_proof(), key: value}
    with patch.object(provider, "_guest_request", return_value=reply):
        with pytest.raises(SandboxError, match="confinement probe failed"):
            provider.probe_confinement(handle)
    assert handle.guest_protocol  # Even failed/lost PROBE requires cohort cleanup.
    assert handle.confinement_proof is None


def test_successful_canaries_never_open_arbitrary_agent_admission(prepared):
    provider, handle = prepared
    with patch.object(provider, "_guest_request", return_value=valid_proof()):
        result = provider.probe_confinement(handle)
    assert result["scope"] == "trusted-canaries-only"
    assert result["agent_admission"] == "closed"
    with pytest.raises(SandboxError, match="agent admission closed"):
        provider.start_agent(handle, attestation=result)
    with pytest.raises(SandboxError, match="already attempted"):
        provider.probe_confinement(handle)


def test_unknown_guest_reply_still_attempts_host_cleanup(prepared):
    provider, handle = prepared
    handle.guest_protocol = True
    handle.launcher = Mock()
    handle.launcher.poll.return_value = 0
    (handle.plan.cgroup / "cgroup.kill").write_text("")
    (handle.plan.cgroup / "cgroup.procs").write_text("")
    (handle.plan.cgroup / "cgroup.events").write_text("populated 0\nfrozen 0\n")
    with patch.object(provider, "_guest_request", side_effect=SandboxError("lost root reply")), \
         patch("openswarm.sandbox.firecracker._process_start_time", side_effect=FileNotFoundError):
        with pytest.raises(SandboxError, match="lost root reply"):
            provider.stop(handle)
    assert (handle.plan.cgroup / "cgroup.kill").read_text() == "1"
    handle.launcher.wait.assert_called_once()
    assert provider._active[handle.spec.vm_id] is handle
