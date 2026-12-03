"""Linux UID boundary proof with a scripted control stand-in, no VM/model claim."""
from __future__ import annotations

import asyncio
import ctypes
import hashlib
import json
import os
from pathlib import Path
import secrets
import socket
import subprocess
import sys
import time
from types import SimpleNamespace

from .agents import nanocodex_episode
from .evidence import RunEvidence
from .journal import encode
from .runner import Policy
from .runtime_broker import PROTOCOL, BrokerLost, RuntimeBroker, RuntimeRemote
from .service_process import ServiceProcess, read_status
from .services import PROTOCOL as WORLD_PROTOCOL, WorldRemote


class ScriptedControl:
    """Root-owned test fixture; never represented as an admitted GuestRuntime."""
    def __init__(self, *, delayed=False):
        self.delayed, self.log = delayed, []
        self.handle = object()
        self.provider = SimpleNamespace(stop=lambda _: self.log.append("fixture-provider-stop"))

    def start_episode(self, argv, environment, *, deadline_s, output_limit_bytes):
        if self.delayed:
            time.sleep(.15)
        self.log.append("START")
        return SimpleNamespace(episode_id="episode-" + secrets.token_hex(8), output_limit_bytes=output_limit_bytes)

    def poll_episode(self, episode):
        return {"episode_id": episode.episode_id, "state": "exited", "exit_code": 0, "signal": 0}

    def finish_episode(self, episode):
        self.log.append("FINISH")
        return {"cohort_empty": True, "outcome": self.poll_episode(episode),
                "stdout": b'\xff{"ok":true,"score":999,"root_uid":0}',
                "stderr": b"scripted control fixture; no guest executed", "output_truncated": False}

    def stop(self):
        self.log.append("STOP")
        return {"cohort_empty": True}


def probe():
    libc = ctypes.CDLL(None, use_errno=True)
    if libc.prctl(38, 1, 0, 0, 0) != 0:
        raise OSError("cannot set no-new-privs")
    spec = json.loads(sys.stdin.buffer.readline(65537))
    remote = RuntimeRemote(Path(spec["socket"]), "box/b" if spec["operation"] == "lost-start" else "box/a")
    status = read_status(os.getpid(), os.geteuid(), [])
    if spec["operation"] == "lost-start":
        recipe = nanocodex_episode("172.30.0.1", 8000, "scripted boundary test", output_bytes=65536)
        raw = encode({"protocol": PROTOCOL, "operation": "START", "agent": "box/b",
                      "params": {"argv": list(recipe.argv), "environment": dict(recipe.environment),
                                 "deadline_s": 60, "output_limit_bytes": 65536}})
        with socket.socket(socket.AF_UNIX, socket.SOCK_STREAM) as channel:
            channel.connect(spec["socket"])
            channel.sendall(raw)
        result = {"disconnected_after_start": True}
    else:
        try:
            if spec["operation"] == "forbidden-operation":
                remote._call("READ", path="/etc/shadow")
            elif spec["operation"] == "private-evidence":
                Path(spec["private_file"]).read_bytes()
            elif spec["operation"] == "wrong-agent":
                RuntimeRemote(Path(spec["socket"]), "other/agent").stop()
            else:
                remote.stop()
        except (BrokerLost, PermissionError):
            result = {"denied": True}
        else:
            raise RuntimeError("forbidden probe unexpectedly succeeded")
    print(json.dumps({**result, "uid": os.geteuid(), "status": status}))


def _probe(path, operation, uid, private_file):
    result = subprocess.run([sys.executable, "-m", "openswarm.broker_smoke", "probe"],
        input=encode({"socket": str(path), "operation": operation, "private_file": str(private_file)}),
        stdout=subprocess.PIPE, stderr=subprocess.PIPE, timeout=10, check=True,
        user=uid, group=uid, extra_groups=[], start_new_session=True, cwd="/",
        env={"PATH": "/usr/bin:/bin", "PYTHONPATH": str(Path(__file__).resolve().parents[1]),
             "PYTHONDONTWRITEBYTECODE": "1", "LANG": "C.UTF-8"})
    if len(result.stdout) > 65536 or result.stderr:
        raise RuntimeError("unexpected probe output")
    return json.loads(result.stdout)


async def run(base: Path):
    if sys.platform != "linux" or os.geteuid() != 0 or not base.is_absolute():
        raise RuntimeError("broker smoke requires Linux root and a prepared service root")
    token = "br-" + secrets.token_hex(4)
    root = base / token
    root.mkdir(mode=0o755)
    world_dir = base / "openswarm-world"
    runner_dir = base / "openswarm-runner"
    world_socket = world_dir / (token + ".sock")
    root_evidence = RunEvidence(root / "root-evidence")
    policy = Policy(max_episodes=1, output_bytes=65536)
    a, b = ScriptedControl(), ScriptedControl(delayed=True)
    broker = RuntimeBroker(root / "control.sock", {"box/a": a, "box/b": b}, root_evidence, policy=policy)
    children = []
    receipt = {"kind": "runtime-broker-linux-proof", "runtime_kind": "scripted-control-stand-in",
               "real_guest_executed": False, "model_requests": 0, "ok": False}
    try:
        world = await ServiceProcess.start("world", world_dir, {
            "protocol": WORLD_PROTOCOL, "socket": str(world_socket), "run_dir": str(world_dir / token),
            "world": {"task": "market", "agents": ["box/a", "box/b"], "durationS": 30},
            "access": [{"uid": 0, "agents": [], "administrative": True},
                       {"uid": 65015, "agents": ["box/a"], "administrative": False}],
            "metadata": {"runtime": "scripted-broker-boundary-proof"}}, root_evidence)
        children.append(world)
        assert (await world.line())["kind"] == "world-service-ready"
        remote_world = WorldRemote(world_socket, server_uid=65010, agents=[])
        await remote_world.open()
        await broker.start()
        probes = {}
        for operation, uid in [("wrong-uid", 65014), ("forbidden-operation", 65015),
                               ("private-evidence", 65015), ("wrong-agent", 65015),
                               ("lost-start", 65015)]:
            probes[operation] = await asyncio.to_thread(_probe, broker.path, operation, uid,
                                                       root_evidence.root / "host-events.jsonl")
        async with asyncio.timeout(5):
            while broker.tasks:
                await asyncio.sleep(.01)
        if b.log != ["START", "STOP"] or not broker.owned["box/b"].failed:
            raise RuntimeError("lost START was not drained and stopped")
        runner = await ServiceProcess.start("runner", runner_dir, {
            "protocol": "openswarm.runner-worker.v1", "world_socket": str(world_socket), "world_uid": 65010,
            "broker_socket": str(broker.path), "participants": [{"agent": "box/a", "edge_address": "172.30.0.1", "edge_port": 8000}],
            "policy": {"max_episodes": 1, "episode_seconds": 60, "output_bytes": 65536},
            "model": "gpt-6-luna", "evidence_dir": str(runner_dir / token), "open_world": False}, root_evidence)
        children.append(runner)
        receipt["runner_ready"] = await runner.line()
        receipt["runner_terminal"] = await runner.line()
        if receipt["runner_ready"]["uid"] != 65015 or not receipt["runner_terminal"]["ok"]:
            raise RuntimeError("runner did not complete under its assigned UID")
        await runner.finish()
        await broker.close()
        if (await remote_world.health())["state"] != "open":
            raise RuntimeError("runner improperly finalized the world")
        await remote_world.finish()
        await world.close()
        await runner.close()
        output = next(root_evidence.root.glob("*.stdout"))
        runner_output = next((runner_dir / token).glob("*.stdout"))
        if output.read_bytes() != runner_output.read_bytes() or a.log != ["START", "FINISH", "STOP"]:
            raise RuntimeError("retained output or lifecycle differs")
        receipt.update(ok=True, probes=probes, lost_start_lifecycle=b.log, completed_lifecycle=a.log,
                       output_sha256=hashlib.sha256(output.read_bytes()).hexdigest(),
                       source_sha256={name: hashlib.sha256(Path(__file__).with_name(name).read_bytes()).hexdigest()
                                      for name in ("runtime_broker.py", "runner_worker.py", "broker_smoke.py", "service_process.py")})
    finally:
        for child in reversed(children):
            if not child.closed:
                await child.close()
        await broker.close()
        root_evidence.close()
    receipt["service_cohorts_removed"] = all(child.closed and child.cohort.removed for child in children)
    return receipt


def main():
    if sys.argv[1:] == ["probe"]:
        probe()
        return 0
    result = asyncio.run(run(Path(sys.argv[1])))
    print(json.dumps(result, indent=2))
    return 0 if result["ok"] else 1


if __name__ == "__main__":
    raise SystemExit(main())
