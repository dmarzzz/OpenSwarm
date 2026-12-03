"""Bounded trusted two-host transport proof; no guests, models, or provisioning.

Run server/client under preprovisioned distinct service UIDs. Launch specs and
private TLS material are prepared by the trusted supervisor, never by a guest.
Only the client role deliberately performs one scripted world action.
"""
from __future__ import annotations

import argparse
import asyncio
import hashlib
import os
from pathlib import Path
import platform
import ssl

from .journal import Journal, encode
from .mtls import BoxGrant, MTLSRemote, MTLSWorldService, TLSFiles
from .replay import _decode, check
from .replication import DurableReplica
from .sequencer import RunClosed, Sequencer

CONFIG = {"task": "market", "agents": ["alpha/a", "beta/b"], "durationS": 60,
          "seed": 42, "params": {"valueLow": 300, "valueHigh": 300, "costLow": 1, "costHigh": 1}}


def _files(spec, prefix=""):
    return TLSFiles(*(Path(spec[prefix + key]) for key in ("ca", "certificate", "private_key")))


def _write(path, value):
    fd = os.open(path, os.O_WRONLY | os.O_CREAT | os.O_EXCL | os.O_NOFOLLOW, 0o600)
    with os.fdopen(fd, "wb") as stream:
        stream.write(encode(value))
        stream.flush()
        os.fsync(stream.fileno())
    directory = os.open(Path(path).parent, os.O_RDONLY | os.O_DIRECTORY)
    try:
        os.fsync(directory)
    finally:
        os.close(directory)


def _identity():
    status = {}
    if platform.system() == "Linux":
        wanted = {"Uid", "Gid", "Groups", "CapInh", "CapPrm", "CapEff", "CapAmb", "NoNewPrivs"}
        for line in Path("/proc/self/status").read_text().splitlines():
            key, _, value = line.partition(":")
            if key in wanted:
                status[key] = value.strip()
    root = Path(__file__).parent
    sources = [root / name for name in ("mtls.py", "mtls_smoke.py", "services.py", "sequencer.py",
                                        "journal.py", "replication.py", "replay.py")]
    sources += sorted((root / "worlds").glob("*.py"))
    return {"pid": os.getpid(), "uid": os.geteuid(), "gid": os.getegid(),
            "hostname": platform.node(), "platform": platform.platform(), "python": platform.python_version(),
            "openssl": ssl.OPENSSL_VERSION, "process_status": status,
            "source_sha256": {str(p.relative_to(root)): hashlib.sha256(p.read_bytes()).hexdigest()
                              for p in sources}}


async def server(spec):
    root = Path(spec["root"])
    journal = Journal(root / "world", CONFIG, {"runtime": "two-host-scripted-mtls-proof", "modelCalls": 0})
    sequencer = Sequencer(CONFIG, journal)
    service = MTLSWorldService(sequencer, spec["game"], _files(spec),
        (BoxGrant("beta", spec["client_pin"], spec["peer"], frozenset(["beta/b"]), True),),
        required_boxes=frozenset(["beta"]), loss_seconds=spec["loss_seconds"],
        connection_limit=8, per_address_limit=8)
    try:
        await service.start(spec["host"], spec["port"])
        _write(root / "ready.json", {"port": service.port, "game": spec["game"], "identity": _identity()})
        async with asyncio.timeout(90):
            while "beta" not in service.seen:
                await asyncio.sleep(.05)
            service.arm_loss_policy()
            await sequencer.open()
            await service.loss_event.wait()
        # Keep the closed prefix readable for bounded offline recovery; no
        # renewed heartbeat can reopen the game or authorize another action.
        await asyncio.sleep(8)
        head = await sequencer.replication_head()
        await service.close()
        replay = check(root / "world")
        if not replay["ok"] or service.lost_box != "beta" or service.loss_error is not None:
            raise RuntimeError("two-host loss/replay proof failed")
        result = {"ok": True, "kind": "mtls-source-proof", "scope": "trusted scripted world; no VMs or models",
                  "identity": _identity(), "game": spec["game"], "host": spec["host"],
                  "peer": spec["peer"], "port": service.port, "client_pin": spec["client_pin"],
                  "loss": {"box": service.lost_box, "error": service.loss_error,
                           "seconds": spec["loss_seconds"], "world_closed": True, "promotion": False},
                  "head": head, "replay": replay, "listener_closed": service.socket.fileno() == -1}
        _write(root / "result.json", result)
        return result
    finally:
        await service.close()
        journal.close()


async def client(spec):
    root = Path(spec["root"])
    args = (spec["host"], spec["port"], spec["game"], "beta")
    remote = MTLSRemote(*args, _files(spec), spec["server_pin"], agents=["beta/b"])
    negatives = []
    for name, candidate in (
            ("wrong_server_pin", MTLSRemote(*args, _files(spec), "0" * 64)),
            ("same_ca_ungranted_leaf", MTLSRemote(*args, _files(spec, "intruder_"), spec["server_pin"]))):
        try:
            await candidate.health()
        except (PermissionError, RunClosed):
            negatives.append(name)
        else:
            raise RuntimeError("invalid certificate identity was admitted")
    async with asyncio.timeout(10):
        while (await remote.health())["state"] == "waiting":
            await asyncio.sleep(.05)
    for name, call in (("foreign_agent", lambda: remote.view("alpha/a")),
                       ("world_open", remote.open), ("world_finish", remote.finish)):
        try:
            await call()
        except PermissionError:
            negatives.append(name)
        else:
            raise RuntimeError("box scope or administrative boundary failed")
    action = await remote.act("beta/b", {"a": "order", "price": 30})
    if not action["ok"]:
        raise RuntimeError("proof action was not accepted")
    with DurableReplica(root / "replica", CONFIG) as replica:
        first = await replica.sync(remote)
        if first["head"]["inputs"]["count"] != 2 or replica.replica.engine.used["beta/b"] != 1:
            raise RuntimeError("initial replica prefix differs")
    # Explicit interrupted append in the replica's own staging file. Restore
    # must trim it to the verified checkpoint, then append each new input once.
    with (root / "replica/replica-inputs.jsonl").open("ab") as stream:
        stream.write(b'{"partial":')
        stream.flush()
        os.fsync(stream.fileno())
    await asyncio.sleep(spec["loss_seconds"] + 1)
    with DurableReplica(root / "replica", CONFIG, restore=True) as replica:
        recovered = await replica.sync(remote)
        if recovered["materialized"]["state"] != "closed" \
                or recovered["head"]["inputs"]["count"] != 3 \
                or replica.replica.engine.used != {"alpha/a": 0, "beta/b": 1}:
            raise RuntimeError("restored replica changed accepted actions or missed closure")
        final = replica.replica.engine.final()
    try:
        await remote.act("beta/b", {"a": "order", "price": 30})
    except RunClosed:
        negatives.append("mutation_after_box_loss")
    else:
        raise RuntimeError("lost box could mutate a closed game")
    result = {"ok": True, "kind": "mtls-replica-proof", "scope": "trusted scripted world; no VMs or models",
              "identity": _identity(), "game": spec["game"], "host": spec["host"], "port": spec["port"],
              "server_pin": spec["server_pin"], "transport": "TLSv1.3", "denied": negatives,
              "accepted_action": action, "actions_sent_before_loss": 1,
              "first_head": first["head"], "recovered_head": recovered["head"],
              "interrupted_append_recovered": True, "verified_final": final,
              "accepted_actions": {"alpha/a": 0, "beta/b": 1}, "promotion": False}
    _write(root / "result.json", result)
    return result


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("role", choices=["server", "client"])
    parser.add_argument("--spec", type=Path, required=True)
    args = parser.parse_args()
    with args.spec.open("rb") as stream:
        raw = stream.read(16385)
    if len(raw) > 16384:
        raise ValueError("proof specification exceeds bound")
    result = asyncio.run((server if args.role == "server" else client)(_decode(raw)))
    print(encode(result).decode(), end="", flush=True)


if __name__ == "__main__":
    main()
