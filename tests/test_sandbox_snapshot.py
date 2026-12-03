"""Fail-closed template ownership and restore configuration, never VM proof."""
from dataclasses import replace
from pathlib import Path
from types import SimpleNamespace
from threading import RLock

import pytest

from openswarm.sandbox.firecracker import Artifact, FirecrackerProvider, SandboxError, SandboxSpec
from openswarm.sandbox.snapshot import WarmSnapshot, create_template, restore_template


def spec():
    return SandboxSpec("template-test", Artifact(Path("/kernel"), "a" * 64), Artifact(Path("/rootfs"), "b" * 64),
                       230000, 230000, 400, memory_mib=512, host_memory_mib=768, snapshot_capable=True)


def snapshot():
    return WarmSnapshot("opaque", spec(), Artifact(Path("/state"), "c" * 64),
                        Artifact(Path("/memory"), "d" * 64), {}, {}, 1.0)


@pytest.mark.parametrize("changed", [
    {"vm_id": "template-test"}, {"uid": 230000}, {"gid": 230000}, {"snapshot_capable": True},
    {"guest_cid": 401}, {"memory_mib": 256}, {"vcpus": 2},
    {"kernel": Artifact(Path("/other-kernel"), "a" * 64)},
    {"rootfs": Artifact(Path("/other-root"), "b" * 64)},
])
def test_restore_rejects_reused_identity_or_different_configuration(changed):
    clone = replace(spec(), vm_id="clone-test", uid=230001, gid=230001, snapshot_capable=False)
    with pytest.raises(SandboxError):
        snapshot().validate_restore(replace(clone, **changed), object())


def test_same_cid_is_explicitly_an_inherited_device_address():
    clone = replace(spec(), vm_id="clone-test", uid=230001, gid=230001, snapshot_capable=False)
    snapshot().validate_restore(clone, object())
    with pytest.raises(SandboxError, match="network"):
        snapshot().validate_restore(clone, None)


def test_snapshot_capability_is_explicit_and_bounded():
    for value in (1, "true", None):
        with pytest.raises(SandboxError):
            replace(spec(), snapshot_capable=value)
    with pytest.raises(SandboxError):
        replace(spec(), memory_mib=2048, host_memory_mib=2200)


def test_foreign_and_copied_handles_cannot_restore():
    provider = FirecrackerProvider(Artifact(Path("/firecracker"), "e" * 64), Artifact(Path("/jailer"), "f" * 64))
    original = snapshot()
    provider._snapshots[original.snapshot_id] = original
    for claimed in (replace(original), SimpleNamespace(snapshot_id="opaque")):
        with pytest.raises(SandboxError, match="unowned"):
            restore_template(provider, claimed, spec(), network_owner=None, network_lease=None, host_egress=None)


def test_unowned_runtime_cannot_become_pristine_template():
    provider = SimpleNamespace(_active={})
    handle = SimpleNamespace(spec=spec())
    with pytest.raises(SandboxError, match="owned"):
        create_template(provider, handle)


@pytest.mark.parametrize("episodes,network_proof", [({"old": object()}, None), ({}, {"claimed": True})])
def test_used_or_networked_runtime_cannot_become_template(episodes, network_proof):
    handle = SimpleNamespace(spec=spec())
    runtime = SimpleNamespace(_lock=RLock(), proof={"observed": True}, _episodes=episodes, _network_proof=network_proof)
    provider = SimpleNamespace(_active={handle.spec.vm_id: handle}, runtime_control=lambda h: runtime)
    with pytest.raises(SandboxError, match="no prior episodes"):
        create_template(provider, handle)
