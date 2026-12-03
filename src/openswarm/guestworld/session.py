"""Root ownership for two world guests and three fixed host service roles."""
from __future__ import annotations

import asyncio
import hashlib
import os
from pathlib import Path
import stat

from ..guest_executor import _drain, _rpc
from ..onebox import acquire, retained_teardown
from ..sandbox.firecracker import Artifact, SandboxSpec, _trusted_path
from ..sandbox.world import WorldTransport
from ..service_process import UIDS
from .bundle import MAX_BUNDLE, decode, validate
from .host_worker import PROTOCOL
from .roles import WorldBroker


def read_bundle(path):
    _trusted_path(path)
    fd = os.open(path, os.O_RDONLY | os.O_NOFOLLOW | os.O_NONBLOCK)
    with os.fdopen(fd, "rb") as stream:
        info = os.fstat(stream.fileno())
        if not stat.S_ISREG(info.st_mode) or info.st_nlink != 1 or info.st_size > MAX_BUNDLE:
            raise ValueError("world bundle must be one bounded regular file")
        raw = stream.read(MAX_BUNDLE + 1)
        if len(raw) != info.st_size:
            raise ValueError("world bundle changed while reading")
    return raw, validate(raw)


class WorldSession:
    def __init__(self, provider, artifacts, fence, bundle, config, root, directories, evidence, start):
        self.provider, self.artifacts, self.fence = provider, artifacts, fence
        self.bundle, self.config = bundle, config
        self.root, self.directories, self.evidence, self.start_child = root, directories, evidence, start
        self.handles, self.transports, self.children = [], [], []
        self.broker = None
        self.guests_dead = True
        self.receipt = {"bundle_sha256": hashlib.sha256(bundle).hexdigest(), "guests": [], "terminals": {},
                        "errors": [], "record_root": str(directories["recorder"] / "world-record")}
        self._closing = None

    async def start(self):
        for index in range(2):
            spec = SandboxSpec(f"world-{index}-{self.root.name}", self.artifacts["kernel"], self.artifacts["rootfs"],
                               uid=246000 + index, gid=246000 + index, guest_cid=620 + index,
                               memory_mib=512, host_memory_mib=768)
            try:
                handle = await acquire(asyncio.to_thread(self.provider.bootstrap, spec, host_egress=self.fence),
                                       self.handles.append)
            except BaseException as error:
                if any("Cleanup not fully proven" in note for note in getattr(error, "__notes__", [])):
                    self.guests_dead = False
                raise
            item = {"vm_id": spec.vm_id}
            self.receipt["guests"].append(item)
            runtime = self.provider.runtime_control(handle)
            item["confinement"] = await _rpc(runtime.prepare)
            transport = WorldTransport(runtime)
            self.transports.append(transport)
        broker_path = self.root / "world-runtime.sock"
        self.broker = WorldBroker(broker_path, *self.transports, self.evidence)
        await self.broker.start()
        spec = {"protocol": PROTOCOL, "bundle": decode(self.bundle), "config": self.config,
                "live_guest": self.transports[0].identity, "replay_guest": self.transports[1].identity,
                "broker_socket": str(broker_path), "world_socket": str(self.directories["world"] / "world.sock"),
                "recorder_socket": str(self.directories["recorder"] / "record.sock"),
                "scorer_socket": str(self.directories["scorer"] / "score.sock"),
                "record_root": self.receipt["record_root"],
                "access": [{"uid": uid, "agents": self.config["agents"], "administrative": uid == 0}
                           for uid in (0, UIDS["edge"], UIDS["runner"])]}
        for role in ("recorder", "scorer", "world"):
            child = await self.start_child(role, spec, worker_kind="guest-world")
            self.children.append(child)
            ready = await child.line()
            if ready.get("kind") != "guest-world-" + role + "-ready" or ready.get("uid") != UIDS[role] \
                    or ready.get("pid") != child.process.pid:
                raise RuntimeError("guest-world role readiness differs")

    async def activate(self, *, deadline_s):
        # The edge can answer health probes while the world is waiting. Start
        # its fixed guest lifetime only after all participant preflights finish.
        for transport, item in zip(self.transports, self.receipt["guests"], strict=True):
            item["admission"] = await _rpc(transport.start, self.bundle, deadline_s=deadline_s)

    async def finish_roles(self):
        for child in reversed(self.children):
            child.signal()
            terminal = await child.line(timeout=30)
            self.receipt["terminals"][child.role] = terminal
            if terminal.get("kind") != "guest-world-" + child.role + "-terminal" \
                    or terminal.get("uid") != UIDS[child.role] or terminal.get("pid") != child.process.pid \
                    or terminal.get("ok") is not True:
                raise RuntimeError("guest-world role terminal is unverified")
            await child.finish()
        acks = [terminal.get("ack") for terminal in self.receipt["terminals"].values()]
        if len(acks) != 3 or type(acks[0]) is not dict or any(ack != acks[0] for ack in acks):
            raise RuntimeError("world, recorder and scorer acknowledgments differ")
        self.receipt["ack"] = acks[0]
        return self.receipt

    async def close(self):
        if self._closing is None:
            self._closing = asyncio.create_task(self._close())
        return await _drain(self._closing)

    async def _close(self):
        for child in reversed(self.children):
            try:
                await child.close()
            except Exception as error:
                self.receipt["errors"].append("service:" + type(error).__name__)
        if self.broker is not None:
            try:
                await self.broker.close()
            except Exception as error:
                self.receipt["errors"].append("broker:" + type(error).__name__)
            self.receipt["broker"] = self.broker.summary()
        for index, handle in enumerate(self.handles):
            # Bootstrap ownership is retained before cancellation can escape,
            # including when the receipt item or transport was never created.
            if index == len(self.receipt["guests"]):
                self.receipt["guests"].append({"vm_id": handle.spec.vm_id})
            item = self.receipt["guests"][index]
            try:
                previous = retained_teardown(self.provider, handle)
                if previous is not None:
                    item["teardown"] = previous
                    if previous.get("guest_cohort_proof") is not True:
                        self.receipt["errors"].append("guest-cohort:emergency-host-only")
                    continue
                if index < len(self.transports):
                    result = await _drain(asyncio.create_task(self.transports[index].close()))
                else:
                    result = await _rpc(self.provider.runtime_control(handle).stop)
                item["cohort"] = {key: value for key, value in result.items() if key not in {"stdout", "stderr"}}
                item["wipe"] = await _rpc(self.provider.runtime_control(handle).wipe_scratch)
                item["teardown"] = await _rpc(self.provider.stop, handle)
            except Exception as error:
                self.receipt["errors"].append("guest-cleanup:" + type(error).__name__)
                try:
                    item["teardown"] = retained_teardown(self.provider, handle) or await _rpc(
                        self.provider.emergency_stop, handle)
                except Exception as kill_error:
                    self.guests_dead = False
                    self.receipt["errors"].append("guest-kill:" + type(kill_error).__name__)
        self.receipt["host_death_proven"] = self.guests_dead
        return self.receipt


def world_artifacts(manifest):
    return {key: Artifact(Path(value["path"]), value["sha256"]) for key, value in manifest["artifacts"].items()}
