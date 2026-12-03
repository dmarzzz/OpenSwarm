"""Contract tests only. These tests are NOT evidence of running isolation."""

import dataclasses
import hashlib
import json
import os
import socket
import tempfile
import threading
from pathlib import Path
from unittest.mock import Mock, patch

import pytest

from openswarm.sandbox import Artifact, FirecrackerProvider, SandboxError, SandboxSpec, doctor
from openswarm.sandbox.firecracker import _api, _trusted_path


def artifact(name="kernel"):
    return Artifact(Path("/opt/openswarm") / name, "a" * 64)


def spec(**changes):
    return SandboxSpec(**dict(vm_id="agent-1", kernel=artifact(), rootfs=artifact("rootfs"),
                              uid=100001, gid=100001, guest_cid=3, **changes))


@pytest.mark.parametrize("identifier", ["", "..", "../other", "a/b", "a\nfoo", "a;id", "a" * 49, "1agent", "UPPER", "a\x00"])
def test_hostile_ids_rejected(identifier):
    with pytest.raises(SandboxError):
        dataclasses.replace(spec(), vm_id=identifier)


@pytest.mark.parametrize("field,value", [("uid", 0), ("gid", 0), ("uid", True), ("guest_cid", 2),
                                        ("vcpus", 0), ("memory_mib", -1), ("pids_max", 1),
                                        ("host_memory_mib", 256), ("vcpus", 1.0)])
def test_unbounded_or_privileged_specs_rejected(field, value):
    with pytest.raises(SandboxError):
        dataclasses.replace(spec(), **{field: value})


@pytest.mark.parametrize("path", ["relative", "/root/../etc/shadow", "/a\x00b"])
def test_hostile_artifact_paths_rejected(path):
    with pytest.raises(SandboxError):
        Artifact(Path(path), "a" * 64)


@pytest.mark.parametrize("digest", ["latest", "A" * 64, "a" * 63, "g" * 64, ""])
def test_artifact_digest_required(digest):
    with pytest.raises(SandboxError):
        Artifact(Path("/opt/kernel"), digest)


def test_mac_doctor_refuses_firecracker():
    with patch("platform.system", return_value="Darwin"), patch("platform.machine", return_value="arm64"):
        report = doctor()
    assert not report.ready
    assert any(c.name == "kvm" and not c.ok for c in report.checks)
    assert report.as_dict()["scope"] == "host-bootstrap-only"


def test_missing_kvm_is_observed_failure():
    with patch("platform.system", return_value="Linux"), patch("platform.machine", return_value="aarch64"), \
         patch("os.open", side_effect=PermissionError("KVM denied")):
        report = doctor()
    assert not report.ready
    assert next(c for c in report.checks if c.name == "kvm").detail == "KVM denied"


def test_plan_has_jailer_limits_default_seccomp_and_no_network():
    provider = FirecrackerProvider(artifact("firecracker"), artifact("jailer"))
    plan = provider.plan(spec())
    assert plan.command[0] == "/opt/openswarm/jailer"
    assert "--new-pid-ns" in plan.command
    assert "memory.max=402653184" in plan.command
    assert "memory.swap.max=0" in plan.command
    assert "pids.max=64" in plan.command
    assert "--no-seccomp" not in plan.command
    assert not any(endpoint.startswith("/network") for endpoint, _ in plan.api_requests)
    assert dict(plan.api_requests)["/drives/rootfs"]["is_read_only"]
    assert dict(plan.api_requests)["/vsock"]["guest_cid"] == 3


def test_plan_never_claims_readiness():
    provider = FirecrackerProvider(artifact("firecracker"), artifact("jailer"))
    with pytest.raises(SandboxError, match="agent admission closed"):
        provider.start_agent(None, attestation={"secure": True})


def test_bootstrap_fails_before_process_on_unsupported_host():
    provider = FirecrackerProvider(artifact("firecracker"), artifact("jailer"))
    with patch("platform.system", return_value="Darwin"), patch("subprocess.Popen") as popen:
        with pytest.raises(SandboxError, match="host preflight failed"):
            provider.bootstrap(spec())
        popen.assert_not_called()


def test_unknown_teardown_handle_is_rejected():
    provider = FirecrackerProvider(artifact("firecracker"), artifact("jailer"))
    from openswarm.sandbox.firecracker import Bootstrap
    forged = Bootstrap(spec(), provider.plan(spec()), os.getpid(), "0")
    with pytest.raises(SandboxError, match="unknown"):
        provider.stop(forged)


def test_missing_cgroup_does_not_skip_exact_process_kill_or_launcher_reap(tmp_path):
    from openswarm.sandbox.firecracker import Bootstrap
    provider = FirecrackerProvider(artifact("firecracker"), artifact("jailer"))
    plan = dataclasses.replace(provider.plan(spec()), cgroup=tmp_path / "missing-cgroup")
    launcher = Mock()
    launcher.poll.return_value = None
    handle = Bootstrap(spec(), plan, 12345, "1", pidfd=42, launcher=launcher)
    provider._active[handle.spec.vm_id] = handle
    with patch("signal.pidfd_send_signal", create=True) as kill:
        with pytest.raises(SandboxError, match="teardown not proven"):
            provider.stop(handle)
    kill.assert_called_once()
    assert kill.call_args.args[0] == 42
    launcher.kill.assert_called_once()
    launcher.wait.assert_called_once()
    # Keep failed identity for recovery; never manufacture a successful receipt.
    assert provider._active[handle.spec.vm_id] is handle


def test_unix_socket_path_length_is_bounded():
    provider = FirecrackerProvider(artifact("firecracker"), artifact("jailer"), Path("/" + "a" * 90))
    with pytest.raises(SandboxError, match="too long"):
        provider.plan(spec())


def test_trusted_path_rejects_symlink(tmp_path):
    target = tmp_path / "target"
    target.write_bytes(b"data")
    link = tmp_path / "link"
    link.symlink_to(target)
    # The actual fixture may already fail an ancestor ownership check, which is
    # still safe. Check the final component independently with a synthetic root.
    with pytest.raises(SandboxError):
        _trusted_path(link)


def test_digest_mismatch_even_with_trusted_path(tmp_path):
    target = tmp_path / "kernel"
    target.write_bytes(b"untrusted content")
    item = Artifact(target, hashlib.sha256(b"expected content").hexdigest())
    # Ownership policy is tested separately. Only simulate stat ownership here,
    # leaving real file contents/read/digest code under test.
    original_fstat = os.fstat
    def root_stat(fd):
        result = list(original_fstat(fd))
        result[4] = 0
        result[0] &= ~0o022
        return os.stat_result(result)
    with patch("openswarm.sandbox.firecracker._trusted_path"), patch("os.fstat", side_effect=root_stat):
        with pytest.raises(SandboxError, match="digest mismatch"):
            item.verify()


def test_unix_api_transmits_json_and_surfaces_failures():
    # A real local Unix socket proves transport behavior, not a Firecracker VM.
    path = Path(tempfile.mkdtemp(prefix="osw-", dir="/tmp")) / "api.sock"
    received = []
    server = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
    server.bind(str(path))
    server.listen(1)
    def serve():
        conn, _ = server.accept()
        with conn:
            data = b""
            while b"\r\n\r\n" not in data:
                data += conn.recv(4096)
            header, body = data.split(b"\r\n\r\n", 1)
            length = int(next(line.split(b":", 1)[1] for line in header.split(b"\r\n") if line.lower().startswith(b"content-length:")))
            while len(body) < length:
                body += conn.recv(4096)
            received.append((header.splitlines()[0], json.loads(body)))
            conn.sendall(b"HTTP/1.1 400 Bad Request\r\nContent-Length: 3\r\n\r\nbad")
        server.close()
    thread = threading.Thread(target=serve)
    thread.start()
    try:
        with pytest.raises(SandboxError, match="HTTP 400"):
            _api(path, "/actions", {"action_type": "InstanceStart"})
    finally:
        thread.join(timeout=5)
        path.unlink(missing_ok=True)
        path.parent.rmdir()
    assert received == [(b"PUT /actions HTTP/1.1", {"action_type": "InstanceStart"})]
