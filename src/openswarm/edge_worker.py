"""Independent edge process; launch configuration arrives over its private stdin."""
from __future__ import annotations

import asyncio
import ipaddress
import os
from pathlib import Path
import re
import signal
import sys

from .edge import Edge, Identity
from .evidence import RunEvidence
from .journal import encode
from .mcp import MCPWorld
from .replay import _decode
from .services import WorldRemote


async def serve(spec):
    required = {"protocol", "world_socket", "world_uid", "peers", "listen_host", "port", "evidence_dir", "models"}
    if type(spec) is not dict or set(spec) != required or spec["protocol"] != "openswarm.edge-worker.v1":
        raise ValueError("invalid edge service launch record")
    peers = spec["peers"]
    if type(peers) is not dict or not 1 <= len(peers) <= 1000:
        raise ValueError("edge requires bounded infrastructure peer mappings")
    for address, agent in peers.items():
        ip = ipaddress.IPv4Address(address)
        if str(ip) != address or ip.is_multicast or ip.is_unspecified or type(agent) is not str \
                or not re.fullmatch(r"[a-z0-9-]{1,40}/[a-z0-9-]{1,40}", agent):
            raise ValueError("invalid guest peer mapping")
    if len(set(peers.values())) != len(peers):
        raise ValueError("each guest must have one infrastructure address")
    host = str(ipaddress.IPv4Address(spec["listen_host"]))
    if type(spec["port"]) is not int or not 0 <= spec["port"] <= 65535:
        raise ValueError("invalid edge listening port")
    world = WorldRemote(Path(spec["world_socket"]), server_uid=spec["world_uid"], agents=peers.values())
    if not (await world.health())["ok"]:
        raise RuntimeError("world service is not healthy")
    evidence = RunEvidence(Path(spec["evidence_dir"]))
    edge = Edge(world, Identity(peers))
    # Hostnames are fixed host/TAP addresses, never guest supplied forward headers.
    allowed_hosts = [host + ":*", "127.0.0.1:*"]
    # Every guest uses the host address adjacent to its allocated /30 address.
    for address in peers:
        network = ipaddress.IPv4Network(address + "/30", strict=False)
        allowed_hosts.append(str(network.network_address + 1) + ":*")
    MCPWorld(world, edge.identity, allowed_hosts=allowed_hosts).mount(edge)
    ledger = service = None
    started = False
    stopped = asyncio.Event()
    loop = asyncio.get_running_loop()
    accounting = None
    for signum in (signal.SIGTERM, signal.SIGINT):
        loop.add_signal_handler(signum, stopped.set)
    try:
        if spec["models"] is not None:
            from .model_edge import ModelGateway
            from .models.accounting import PostgresLedger
            from .models.policy import ModelPolicy
            from .models.service import ModelService
            config = spec["models"]
            if type(config) is not dict or set(config) != {"dsn", "run_id", "max_attempts", "agents", "policy", "proxy_url", "virtual_keys"} \
                    or set(config["agents"]) != world.agent_set or set(config["virtual_keys"]) != world.agent_set:
                raise ValueError("invalid edge model configuration")
            policy = ModelPolicy(**config["policy"])
            ledger = await PostgresLedger.open(config["dsn"], config["run_id"], config["agents"],
                                               policy_hash=policy.digest, max_attempts=config["max_attempts"])
            # Admit one in-flight call per configured participant up to the
            # service's hard global ceiling. A fifty-agent world must not fail
            # its first synchronized wake against the eight-client default.
            parallel = min(128, max(8, len(peers)))
            service = ModelService(ledger, policy, config["proxy_url"], config["virtual_keys"],
                                   max_parallel=parallel)
            ModelGateway(service).mount(edge)
            evidence.event({"kind": "model-policy", "sha256": policy.digest, "run_id": config["run_id"],
                            "max_attempts": config["max_attempts"], "agents": config["agents"],
                            "max_parallel": parallel})
        await edge.start(host, spec["port"])
        started = True
        ready = {"kind": "edge-service-ready", "uid": os.geteuid(), "pid": os.getpid(),
                 "port": edge.runner.addresses[0][1], "models": service is not None}
        evidence.event(ready)
        print(encode(ready).decode(), end="", flush=True)
        await stopped.wait()
    finally:
        try:
            if started:
                await edge.stop()
            if service is not None:
                accounting = await service.close()
                accounting["admission"] = dict(service.admission)
                evidence.document("model-accounting.json", accounting)
        finally:
            if ledger is not None:
                await ledger.close()
            for signum in (signal.SIGTERM, signal.SIGINT):
                loop.remove_signal_handler(signum)
            evidence.close()
    ok = accounting is None or accounting["reconciled"]
    terminal = {"kind": "edge-service-terminal", "ok": ok, "uid": os.geteuid(), "pid": os.getpid(),
                "models": service is not None, "accountingReconciled": accounting["reconciled"] if accounting else None}
    if accounting is not None:
        terminal.update(attempts=len(accounting["attempts"]), pending=accounting["pending"],
                        usage_schema=accounting["schema"])
    return terminal


def main():
    try:
        raw = sys.stdin.buffer.readline((1 << 20) + 1)
        if len(raw) > 1 << 20 or not raw.endswith(b"\n"):
            raise ValueError("incomplete or oversized edge service launch record")
        result = asyncio.run(serve(_decode(raw.decode())))
        print(encode(result).decode(), end="", flush=True)
        return 0 if result["ok"] else 1
    except Exception as error:
        # Launch data can contain virtual keys and a scoped DB password; never
        # echo it or upstream exception messages into the supervisor's log.
        print(encode({"kind": "edge-service-terminal", "ok": False,
                      "error": type(error).__name__}).decode(), end="", flush=True)
        return 1


if __name__ == "__main__":
    raise SystemExit(main())
