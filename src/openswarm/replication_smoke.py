"""Bounded Linux UID65010 -> UID65014 replication and crash-recovery proof.

Requires preprovisioned service accounts. No HTTP, models, guests, or privilege
setup; the root supervisor starts and reaps only its own probe processes.
"""
from __future__ import annotations

import argparse
import asyncio
import hashlib
import json
import os
from pathlib import Path
import platform
import signal
import subprocess
import sys
import uuid

from .journal import encode
from .replication import DurableReplica, PROTOCOL
from .service_smoke import (Child, UIDS, _child_ready, _directory, _spec,
                            process_status, verify_process_status)
from .services import PROTOCOL as WORLD_PROTOCOL, WorldRemote

CONFIG = {"task": "market", "agents": ["box/a", "box/b"], "seed": 42, "durationS": 60}


async def _client(spec):
    remote = WorldRemote(Path(spec["socket"]), server_uid=UIDS["world"], agents=CONFIG["agents"])
    operation = spec["operation"]
    if operation == "open":
        await remote.open()
        return {"ok": True}
    if operation == "act":
        result = await remote.act("box/a", {"a": "order", "price": 5})
        if not result["ok"]:
            raise RuntimeError("proof action was not accepted")
        return result
    if operation == "finish":
        return await remote.finish("replica UID proof completed")
    calls = {"replication-denied": [remote.replication_head],
             "replica-scope": [remote.open, remote.finish,
                               lambda: remote.act("box/a", {"a": "order", "price": 5})]}
    if operation not in calls:
        raise ValueError("unknown replication proof operation")
    for call in calls[operation]:
        try:
            await call()
        except PermissionError:
            pass
        else:
            raise RuntimeError("unexpected replication capability")
    if operation == "replica-scope":
        try:
            (Path(spec["run_dir"]) / "arena-inputs.jsonl").read_bytes()
        except PermissionError:
            pass
        else:
            raise RuntimeError("replica UID could read the source journal directly")
    return {"ok": True, "denied": len(calls[operation]),
            "source_file_read_denied": operation == "replica-scope"}


def child(role):
    _child_ready(role)
    if role == "world":
        from .service_worker import main
        return main()
    if role == "replica":
        from .replica_worker import main
        return main()
    spec = _spec()
    if role == "append-crash":
        # Explicit fault injection in the follower's own staging stream. Kill
        # this real process after fsync; no checkpoint is produced by this tail.
        fd = os.open(Path(spec["replica_dir"]) / "replica-inputs.jsonl", os.O_WRONLY | os.O_APPEND)
        try:
            os.write(fd, b'{"seq":2,"t":')
            os.fsync(fd)
        finally:
            os.close(fd)
        print(encode({"kind": "replica-partial-tail-synced"}).decode(), end="", flush=True)
        os.kill(os.getpid(), signal.SIGKILL)
    if role == "inspect":
        with DurableReplica(Path(spec["replica_dir"]), CONFIG, restore=True) as follower:
            result = {"ok": True, "final": follower.replica.engine.final(),
                      "head": follower.checkpoint["head"]}
    else:
        result = asyncio.run(_client(spec))
    print(encode(result).decode(), end="", flush=True)
    return 0


class Probe(Child):
    def __init__(self, role, uid, directory):
        self.process = subprocess.Popen(
            [sys.executable, "-m", "openswarm.replication_smoke", "--child", role],
            user=uid, group=uid, extra_groups=[], cwd=directory, start_new_session=True,
            stdin=subprocess.PIPE, stdout=subprocess.PIPE, stderr=subprocess.PIPE,
            env={"PATH": "/usr/bin:/bin", "PYTHONPATH": str(Path(__file__).resolve().parents[1]),
                 "PYTHONDONTWRITEBYTECODE": "1", "LANG": "C.UTF-8"})
        self.buffer, self.stderr = b"", ""
        try:
            if self.line() != {"kind": "service-probe-ready", "role": role, "pid": self.process.pid}:
                raise RuntimeError("wrong replica probe startup")
            self.status = verify_process_status(process_status(self.process.pid), uid)
        except BaseException:
            self.stop()
            raise

    def finish_code(self, code=0):
        stdout, stderr = self.process.communicate(timeout=10)
        if self.process.returncode != code or stderr or self.buffer + stdout:
            raise RuntimeError(f"unexpected replication probe termination ({self.process.returncode})")


def prove(base):
    if platform.system() != "Linux" or os.geteuid() != 0:
        raise RuntimeError("replication proof requires Linux root and provisioned service UIDs")
    tag = "rp-" + uuid.uuid4().hex[:8]
    directories = {role: _directory(base, role, tag) for role in UIDS}
    socket_path = directories["world"] / "world.sock"
    run_dir, replica_dir = directories["world"] / "world", directories["scorer"] / "replica"
    processes, statuses = [], {}
    def start(role, identity):
        process = Probe(role, UIDS[identity], directories[identity])
        processes.append(process)
        statuses[f"{identity}:{process.process.pid}"] = process.status
        return process
    def client(identity, operation):
        process = start("client", identity)
        process.send({"socket": str(socket_path), "operation": operation, "run_dir": str(run_dir)})
        result = process.line()
        process.finish_code()
        return result
    def replicate(restore, *, lost=False):
        process = start("replica", "scorer")
        process.send({"protocol": PROTOCOL, "socket": str(socket_path), "source_uid": UIDS["world"],
                      "replica_dir": str(replica_dir), "world": CONFIG, "restore": restore,
                      "follow": False, "max_seconds": 15})
        ready = process.line()
        if ready.get("kind") != "replica-ready" or ready.get("uid") != UIDS["scorer"]:
            raise RuntimeError("replica failed to start")
        records = []
        while True:
            item = process.line()
            records.append(item)
            if item.get("kind") == "replica-terminal":
                break
        if lost:
            if records[-1].get("ok") is not False or records[-1].get("error") != "RunClosed":
                raise RuntimeError("replica did not fail closed after source loss")
        elif records[-1].get("ok") is not True:
            raise RuntimeError("replica failed to checkpoint")
        process.finish_code(1 if lost else 0)
        return records
    try:
        world = start("world", "world")
        world.send({"protocol": WORLD_PROTOCOL, "socket": str(socket_path), "run_dir": str(run_dir),
                    "world": CONFIG, "access": [
                        {"uid": UIDS["runner"], "agents": CONFIG["agents"], "administrative": True},
                        {"uid": UIDS["edge"], "agents": ["box/a"], "administrative": False},
                        {"uid": UIDS["scorer"], "agents": [], "administrative": False, "replication": True}],
                    "metadata": {"runtime": "distinct-uid-replication-proof", "modelCalls": 0}})
        if world.line().get("kind") != "world-service-ready":
            raise RuntimeError("world failed to start")
        client("runner", "open")
        checks = {"admin_does_not_inherit_replication": client("runner", "replication-denied"),
                  "agent_does_not_inherit_replication": client("edge", "replication-denied"),
                  "replica_scope": client("scorer", "replica-scope")}
        checks["first_checkpoint"] = replicate(False)
        checks["accepted_action"] = client("runner", "act")
        crash = start("append-crash", "scorer")
        crash.send({"replica_dir": str(replica_dir)})
        if crash.line() != {"kind": "replica-partial-tail-synced"}:
            raise RuntimeError("partial append was not fsynced")
        crash.finish_code(-signal.SIGKILL)
        checks["crash_signal"] = "SIGKILL after follower partial-frame fsync"
        checks["recovered_checkpoint"] = replicate(True)
        final = client("runner", "finish")
        checks["closed_checkpoint"] = replicate(True)
        source_before_loss = (run_dir / "arena-inputs.jsonl").read_bytes()
        world.process.terminate()
        if world.line().get("ok") is not True:
            raise RuntimeError("world did not close cleanly")
        world.finish_code()
        socket_path.unlink(missing_ok=True)
        checks["source_loss"] = replicate(True, lost=True)
        inspector = start("inspect", "scorer")
        inspector.send({"replica_dir": str(replica_dir)})
        restored = inspector.line()
        inspector.finish_code()
        if restored["final"] != final or final["actionsUsed"]["box/a"] != 1:
            raise RuntimeError("recovered replica skipped or duplicated an accepted action")
        if (run_dir / "arena-inputs.jsonl").read_bytes() != source_before_loss:
            raise RuntimeError("read-only replication altered the sequencer input log")
        for process in processes:
            if process.process.poll() is None:
                raise RuntimeError("replication proof leaked a child process")
        paths = [Path(__file__), *(Path(__file__).with_name(name) for name in (
            "replication.py", "replica_worker.py", "journal.py", "sequencer.py", "services.py",
            "service_worker.py", "service_smoke.py"))]
        return {"schema": "openswarm.replication-proof.v1", "ok": True, "kernel": platform.release(),
                "source_uid": UIDS["world"], "replica_uid": UIDS["scorer"],
                "run_dir": str(run_dir), "replica_dir": str(replica_dir), "processes": statuses,
                "checks": checks, "offline_recovery": restored, "all_children_exited": True,
                "http_calls": 0, "model_calls": 0, "guests": False,
                "host_seccomp_isolation_claim": False,
                "source_sha256": {path.name: hashlib.sha256(path.read_bytes()).hexdigest() for path in paths},
                "input_sha256": hashlib.sha256(source_before_loss).hexdigest()}
    finally:
        for process in reversed(processes):
            process.stop()


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--base", type=Path, default=Path("/opt/openswarm/service-tests"))
    parser.add_argument("--child", choices=("world", "replica", "client", "append-crash", "inspect"))
    args = parser.parse_args()
    if args.child:
        return child(args.child)
    try:
        print(json.dumps(prove(args.base), sort_keys=True))
        return 0
    except (ValueError, OSError, RuntimeError) as error:
        print(json.dumps({"ok": False, "error": str(error), "kind": type(error).__name__}))
        return 1


if __name__ == "__main__":
    raise SystemExit(main())
