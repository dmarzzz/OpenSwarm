"""Host protocol bounds and failure contracts; real Linux receipts prove isolation."""
from dataclasses import replace
from pathlib import Path
import threading
import time
from unittest.mock import Mock, patch

import pytest

from openswarm.sandbox.firecracker import Artifact, Bootstrap, FirecrackerProvider, SandboxError, SandboxSpec
from openswarm.sandbox.runtime import EpisodeHandle, GuestRuntime, _invalid_constant, _unique_object


@pytest.fixture
def runtime(tmp_path):
    artifact = Artifact(Path("/opt/fixture"), "a" * 64)
    spec = SandboxSpec("runtime-test", artifact, artifact, 100000, 100000, 3)
    provider = FirecrackerProvider(artifact, artifact)
    handle = Bootstrap(spec, replace(provider.plan(spec), cgroup=tmp_path), 12345, "1")
    provider._active[spec.vm_id] = handle
    return provider.runtime_control(handle)


def state(episode, **fields):
    return {"episode_id": episode.episode_id, "state": "exited", "exit_code": 0, "signal": 0,
            "cohort_empty": True, "output_truncated": False, **fields}


@pytest.mark.parametrize("argv,env,seconds,cap", [
    (("/bin/sh",), {"OPENAI_API_KEY": "secret"}, 1, 1024),
    (("/bin/sh",), {"PATH": "/tmp"}, 1, 1024),
    (("/bin/sh",), {}, True, 1024),
    (("/bin/sh",), {}, 0, 1024),
    (("/bin/sh",), {}, 9000, 1024),
    (("/bin/sh",), {}, 1, 1048577),
    (("/bin/sh", "x\x00y"), {}, 1, 1024),
    (("/bin/sh", "x" * 32769), {}, 1, 1024),
    (("/tmp/agent",), {}, 1, 1024),
])
def test_launch_rejects_secrets_unpinned_programs_and_unbounded_input(argv, env, seconds, cap):
    with pytest.raises(SandboxError):
        GuestRuntime._launch_tokens(argv, env, seconds, cap)


def test_duplicate_nonfinite_evidence_rejected():
    with pytest.raises(ValueError, match="duplicate"):
        _unique_object([("ok", False), ("ok", True)])
    with pytest.raises(ValueError, match="nonfinite"):
        _invalid_constant("NaN")


def test_claimed_confinement_does_not_open_admission(runtime):
    runtime.proof = {"ok": True}
    with pytest.raises(SandboxError, match="observed compatibility"):
        runtime.start_episode(("/bin/sh",), {}, deadline_s=1, output_limit_bytes=1024)


def test_root_readiness_is_separate_from_confinement_and_admission(runtime):
    with patch.object(runtime, "_request", return_value={"kind": "runtime-ready", "cohort_empty": True}):
        runtime.wait_ready()
    assert runtime.proof is None
    assert runtime.handle.timings["root_control_ready_seconds"] >= 0
    with pytest.raises(SandboxError):
        runtime.start_episode(("/bin/sh",), {}, deadline_s=1, output_limit_bytes=1024)


def test_lost_start_reply_retains_active_ownership_for_stop(runtime):
    runtime.proof = {"ok": True}
    runtime.handle.paused_template_receipt = {"cohort_empty": True, "stale": True}
    with patch.object(runtime, "_request", side_effect=SandboxError("lost reply")):
        with pytest.raises(SandboxError, match="lost reply"):
            runtime.run_trusted_recipe("nanocodex-version")
    assert runtime._active is not None
    assert runtime.handle.paused_template_receipt is None
    with pytest.raises(SandboxError, match="empty previous cohort"):
        runtime.run_trusted_recipe("nanocodex-version")


def test_copied_episode_is_not_owned(runtime):
    episode = EpisodeHandle("episode-one", runtime.handle.spec.vm_id, 1024)
    runtime._episodes[episode.episode_id] = episode
    runtime._active = episode
    with pytest.raises(SandboxError, match="unknown"):
        runtime.poll_episode(replace(episode))


def test_missing_cohort_proof_never_reads_guest_output(runtime):
    episode = EpisodeHandle("episode-one", runtime.handle.spec.vm_id, 1024)
    runtime._episodes[episode.episode_id] = episode
    runtime._active = episode
    with patch.object(runtime, "_request", return_value=state(episode, cohort_empty=False)) as request:
        with pytest.raises(SandboxError, match="cohort empty"):
            runtime.finish_episode(episode)
    assert request.call_args.args == ("FINISH", episode.episode_id)
    assert runtime._active is episode


def test_binary_output_is_exact_and_combined_bounded(runtime):
    episode = EpisodeHandle("episode-one", runtime.handle.spec.vm_id, 1024)
    runtime._episodes[episode.episode_id] = episode
    runtime._active = episode
    def reply(op, *args, **kwargs):
        if op == "FINISH":
            return state(episode, output_truncated=True)
        assert op == "READ" and args[-1] == "512"
        return {"kind": "output-chunk", "episode_id": episode.episode_id,
                "offset": 0, "data_hex": (b"\xff" * 512).hex()}
    with patch.object(runtime, "_request", side_effect=reply):
        result = runtime.finish_episode(episode)
    assert result["stdout"] == result["stderr"] == b"\xff" * 512
    assert len(result["stdout"]) + len(result["stderr"]) == 1024


@pytest.mark.parametrize("path", ["/etc/passwd", "../secret", "a/../secret", "a//b", "a\x00b", "."])
def test_collection_rejects_paths_before_guest_request(runtime, path):
    with patch.object(runtime, "_request") as request:
        with pytest.raises(SandboxError, match="relative file path"):
            runtime.collect_file(path)
        request.assert_not_called()


def test_collection_aggregate_cap_and_short_reads_fail_closed(runtime):
    reply = {"kind": "collection-file", "regular_nofollow": True, "size": 1, "offset": 0, "data_hex": "61"}
    runtime._collection_bytes = 4194304
    with patch.object(runtime, "_request", return_value=reply):
        with pytest.raises(SandboxError, match="aggregate"):
            runtime.collect_file("note")
    reply["data_hex"] = ""
    with patch.object(runtime, "_request", return_value=reply):
        with pytest.raises(SandboxError, match="before declared size"):
            runtime.collect_file("note")


@pytest.mark.parametrize("failure", [SandboxError("lost root control"), FileNotFoundError("VMM disappeared")])
def test_unknown_runtime_stop_does_not_skip_exact_host_cleanup(runtime, failure):
    handle = runtime.handle
    handle.launcher = Mock()
    handle.launcher.poll.return_value = 0
    for name, value in {"cgroup.kill": "", "cgroup.procs": "", "cgroup.events": "populated 0\n"}.items():
        (handle.plan.cgroup / name).write_text(value)
    with patch.object(runtime, "stop", side_effect=failure), \
         patch("openswarm.sandbox.firecracker._process_start_time", side_effect=FileNotFoundError):
        with pytest.raises(SandboxError, match="guest control failed"):
            runtime.provider.stop(handle)
    assert (handle.plan.cgroup / "cgroup.kill").read_text() == "1"
    handle.launcher.wait.assert_called_once()


@pytest.mark.parametrize("emergency", [False, True])
def test_host_kill_does_not_wait_for_stalled_runtime_lock(runtime, emergency):
    handle = runtime.handle
    for name, value in {"cgroup.kill": "0", "cgroup.procs": "", "cgroup.events": "populated 0\n"}.items():
        (handle.plan.cgroup / name).write_text(value)
    entered, release = threading.Event(), threading.Event()

    def stalled_rpc():
        with runtime._lock:
            entered.set()
            release.wait(5)

    holder = threading.Thread(target=stalled_rpc)
    holder.start()
    assert entered.wait(1)
    try:
        started = time.monotonic()
        with patch.object(runtime, "_request") as request, \
             patch("openswarm.sandbox.firecracker._process_start_time", side_effect=FileNotFoundError):
            if emergency:
                result = runtime.provider.emergency_stop(handle, timeout_s=.1)
                assert result["vmm_gone"] and result["cgroup_empty"]
                assert result["guest_cohort_proof"] is False and result["guest_receipt"] is None
                assert result["mode"] == "emergency-host-only"
                assert runtime.provider.teardown_proof(handle) == result
            else:
                with pytest.raises(SandboxError, match="lock deadline exceeded"):
                    runtime.provider.stop(handle, timeout_s=.1)
                assert runtime.provider.teardown_proof(handle) is None
            request.assert_not_called()
        assert time.monotonic() - started < .5
        assert holder.is_alive() and not release.is_set()
        assert (handle.plan.cgroup / "cgroup.kill").read_text() == "1"
    finally:
        release.set()
        holder.join(1)


def test_emergency_receipt_ignores_old_guest_proof_and_is_owned_and_immutable(runtime):
    handle = runtime.handle
    handle.paused_template_receipt = {"cohort_empty": True, "stale": True}
    for name, value in {"cgroup.kill": "0", "cgroup.procs": "", "cgroup.events": "populated 0\n"}.items():
        (handle.plan.cgroup / name).write_text(value)
    with patch.object(runtime, "stop") as guest_stop, \
         patch("openswarm.sandbox.firecracker._process_start_time", side_effect=FileNotFoundError):
        result = runtime.provider.emergency_stop(handle)
        guest_stop.assert_not_called()
    assert result["guest_cohort_proof"] is False and result["guest_receipt"] is None
    result["vmm_gone"] = False
    assert runtime.provider.teardown_proof(handle)["vmm_gone"] is True
    with pytest.raises(SandboxError, match="unknown"):
        runtime.provider.teardown_proof(replace(handle))
    with pytest.raises(SandboxError, match="unknown"):
        runtime.provider.emergency_stop(replace(handle))
    with pytest.raises(SandboxError, match="already stopped"):
        runtime.provider.stop(handle)


@pytest.mark.parametrize("timeout", [True, 0, -1, float("nan"), float("inf"), 61, "5"])
def test_stop_timeout_is_a_finite_bounded_number(runtime, timeout):
    with pytest.raises(SandboxError, match="timeout"):
        runtime.stop(timeout_s=timeout)
    with pytest.raises(SandboxError, match="timeout"):
        runtime.provider.emergency_stop(runtime.handle, timeout_s=timeout)


def test_successful_guest_stop_has_bounded_request_and_retains_current_cohort_proof(runtime):
    with patch.object(runtime, "_request", return_value={"cohort_empty": True}) as request:
        assert runtime.stop(timeout_s=.5)["cohort_empty"]
    assert request.call_args.args == ("STOP",)
    assert 0 < request.call_args.kwargs["timeout_s"] <= .5


def test_request_does_not_retry_pre_dispatch_socket_failure_after_host_death(runtime):
    channel = Mock()

    def lost_handshake(*args):
        del runtime.provider._active[runtime.handle.spec.vm_id]
        return b""

    channel.makefile.return_value.readline.side_effect = lost_handshake
    with patch.object(runtime.provider, "_verify_host_process"), \
         patch("openswarm.sandbox.runtime.socket.socket", return_value=channel) as connect, \
         patch("openswarm.sandbox.runtime.time.sleep") as sleep:
        with pytest.raises(SandboxError, match="not listening"):
            runtime._request("POLL", "episode-test")
        connect.assert_called_once()
        sleep.assert_not_called()
        channel.close.assert_called_once()
