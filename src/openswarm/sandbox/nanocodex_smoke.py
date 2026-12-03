"""No-spend native guest/MCP/Responses contract diagnostic, not a full P9 run.

The native agent executes inside the admitted guest. This test uses a fixed
in-process host mock response, never an external model or a provider credential.
World/edge live as root solely for this contract diagnostic; production service
UID separation and actual proxy accounting have independent acceptance gates.
"""
from __future__ import annotations

import argparse
import asyncio
from dataclasses import asdict
import hashlib
import json
from pathlib import Path
import secrets
import time
from types import SimpleNamespace

from aiohttp import web

from ..agents import nanocodex_episode
from ..edge import Edge, Identity
from ..guest_executor import GuestExecutor
from ..journal import Journal
from ..mcp import MCPWorld
from ..model_edge import ModelGateway
from ..models.policy import ModelPolicy
from ..models.service import ModelResponse
from ..sequencer import Sequencer
from .firecracker import Artifact, FirecrackerProvider, SandboxSpec
from .network import EgressGrant, HostEgress, HostNetwork


class DiagnosticMock:
    request_timeout, accounting_timeout = 30, 1
    # Diagnostic capture is independently bounded. Actual policy evaluation is
    # retained in the receipt; this is not a paid-proxy admission bypass.
    policy = SimpleNamespace(max_input_bytes=262144)

    def __init__(self):
        self.calls = []

    async def responses(self, agent, body):
        if len(self.calls) >= 3:
            raise ValueError("diagnostic permits only three model mock requests")
        call = {"agent": agent, "request": body}
        self.calls.append(call)
        actual_policy = ModelPolicy("gpt-6-luna", ("gpt-6-luna",))
        try:
            actual_policy.prepare(body)
            call["default_policy_accepted"] = True
        except ValueError as error:
            call["default_policy_accepted"] = False
            call["default_policy_error"] = str(error)
        item = {"id": "msg_diagnostic", "type": "message", "status": "completed", "role": "assistant",
                "content": [{"type": "output_text", "text": "Contract complete.", "annotations": []}]}
        # Use the native Responses wire types, not a harness status shortcut.
        # Round one forces deferred MCP discovery; round two executes its view
        # tool through the guest's actual JavaScript tool runtime.
        if len(self.calls) == 1:
            item = {"id": "tsc_diagnostic", "type": "tool_search_call", "status": "completed",
                    "call_id": "search_diagnostic", "execution": "client",
                    "arguments": {"query": "world world_view", "limit": 8}}
        elif len(self.calls) == 2:
            item = {"id": "ctc_diagnostic", "type": "custom_tool_call", "status": "completed",
                    "call_id": "view_diagnostic", "name": "exec",
                    "input": "const t = ALL_TOOLS.find(t => t.name.endsWith('world_view')); if (!t) throw Error('world view unavailable'); text(await tools[t.name]({}));"}
        response = {"id": "resp_diagnostic_" + str(len(self.calls)), "object": "response", "created_at": int(time.time()),
                    "status": "completed", "model": "gpt-6-luna", "output": [item], "error": None,
                    "usage": {"input_tokens": 10, "output_tokens": 4, "total_tokens": 14}, "parallel_tool_calls": False}
        events = [
            {"type": "response.created", "response": {**response, "status": "in_progress", "output": []}},
            {"type": "response.output_item.added", "output_index": 0, "item": {**item, "status": "in_progress", "content": []}},
            {"type": "response.content_part.added", "item_id": item["id"], "output_index": 0, "content_index": 0,
             "part": {"type": "output_text", "text": "", "annotations": []}},
            {"type": "response.output_text.delta", "item_id": item["id"], "output_index": 0, "content_index": 0, "delta": "Contract complete."},
            {"type": "response.output_text.done", "item_id": item["id"], "output_index": 0, "content_index": 0, "text": "Contract complete."},
            {"type": "response.output_item.done", "output_index": 0, "item": item},
            {"type": "response.completed", "response": response},
        ]
        if item["type"] != "message":
            events = [
                {"type": "response.created", "response": {**response, "status": "in_progress", "output": []}},
                {"type": "response.output_item.added", "output_index": 0, "item": {**item, "status": "in_progress"}},
                {"type": "response.output_item.done", "output_index": 0, "item": item},
                {"type": "response.completed", "response": response},
            ]
        result = ModelResponse("diagnostic-mock")
        result.status = 200
        result.content_type = "text/event-stream" if body.get("stream") else "application/json"
        if body.get("stream"):
            data = b"".join(("event: " + event["type"] + "\ndata: " + json.dumps({**event, "sequence_number": n}) + "\n\n").encode()
                            for n, event in enumerate(events))
        else:
            data = json.dumps(response).encode()
        await result.send(data)
        result.done.set()
        return result


async def run(manifest_path: Path, output_root: Path):
    manifest = json.loads(manifest_path.read_text())
    artifacts = {key: Artifact(Path(value["path"]), value["sha256"]) for key, value in manifest["artifacts"].items()}
    token = secrets.token_hex(5)
    receipt = {"schema": "openswarm.native-contract.v1", "scope": "root-owned host diagnostic, guest isolation real; P9 separation not exercised",
               "external_model_calls": 0, "provider_credentials": False, "manifest": manifest, "errors": [], "mcp": [], "preflight": []}
    source_root = Path(__file__).parents[1]
    receipt["sources_sha256"] = {str(path.relative_to(source_root)): hashlib.sha256(path.read_bytes()).hexdigest()
                                  for path in sorted(source_root.rglob("*.py"))}
    provider = FirecrackerProvider(artifacts["firecracker"], artifacts["jailer"])
    network, egress = HostNetwork(), HostEgress(tuple(
        EgressGrant(uid, "127.0.0.1", port) for uid, port in
        ((65011, 4000), (65011, 5432), (65012, 8000), (65012, 5432))))
    lease = handle = edge = journal = sequencer = None
    mock = DiagnosticMock()
    try:
        spec = SandboxSpec("native-" + token, artifacts["kernel"], artifacts["rootfs"], uid=210100, gid=210100,
                           guest_cid=210, memory_mib=512, host_memory_mib=768)
        lease = network.provision(spec.vm_id, spec.uid, 212, 18782)
        config = {"task": "market", "agents": ["box/a"], "seed": "native-contract", "durationS": 180}
        journal = Journal(output_root / ("world-" + token), config, {"runtime": "firecracker", "scope": receipt["scope"]})
        sequencer = Sequencer(config, journal)
        identity = Identity({lease.guest_ip: "box/a"})
        edge = Edge(sequencer, identity)

        @web.middleware
        async def capture_mcp(request, handler):
            if request.path == "/mcp":
                value = json.loads(await request.read()) if request.can_read_body else {}
                entry = {"http_method": request.method, "method": value.get("method"),
                         "params": value.get("params"), "protocol_header": request.headers.get("MCP-Protocol-Version")}
                receipt["mcp"].append(entry)
                result = await handler(request)
                entry["status"] = result.status
                return result
            return await handler(request)

        edge.app.middlewares.insert(0, capture_mcp)
        MCPWorld(sequencer, identity, allowed_hosts=[f"{lease.host_ip}:*"]).mount(edge)
        ModelGateway(mock).mount(edge)
        await sequencer.open()
        await edge.start(lease.host_ip, lease.edge_port)
        handle = await asyncio.to_thread(provider.bootstrap, spec, network_owner=network, network_lease=lease, host_egress=egress)
        runtime = provider.runtime_control(handle)
        receipt["confinement"] = await asyncio.to_thread(runtime.prepare)
        receipt["network"] = await asyncio.to_thread(runtime.configure_network)
        for recipe in ("nanocodex-version", "nanocodex-help", "python-compat", "adversarial", "deadline", "output-limit"):
            episode = await asyncio.to_thread(runtime.run_trusted_recipe, recipe, deadline_s=2 if recipe == "deadline" else 15)
            while (await asyncio.to_thread(runtime.poll_episode, episode))["state"] == "running":
                await asyncio.sleep(.05)
            result = await asyncio.to_thread(runtime.finish_episode, episode)
            receipt["preflight"].append({"recipe": recipe, "outcome": result["outcome"], "cohort_empty": result["cohort_empty"]})
        receipt["wipe"] = await asyncio.to_thread(runtime.wipe_scratch)
        receipt["egress"] = egress.seal()
        def retain(result):
            receipt["episode"] = {**asdict(result), "stdout": result.stdout.decode(errors="replace"),
                                  "stderr": result.stderr.decode(errors="replace"),
                                  "stdout_hex": result.stdout.hex(), "stderr_hex": result.stderr.hex()}
        execute = GuestExecutor(runtime, retain)
        recipe = nanocodex_episode(lease.host_ip, lease.edge_port, "Discover the world tools, read the world view once, then reply Contract complete.", timeout_seconds=45)
        result = await execute(recipe)
        if result.exit_code != 0 or result.timed_out or result.output_limited:
            raise RuntimeError("native agent episode did not exit successfully")
        if len(mock.calls) != 3:
            raise RuntimeError("expected three observed native Responses mock requests")
        methods = {entry["method"] for entry in receipt["mcp"] if entry["status"] == 200}
        if not {"initialize", "tools/list", "tools/call"} <= methods:
            raise RuntimeError("native MCP discovery was not observed")
        if not all(call["default_policy_accepted"] for call in mock.calls):
            raise RuntimeError("actual native request is refused by the default model policy")
    except Exception as error:
        receipt["errors"].append(f"{type(error).__name__}: {error}")
    finally:
        receipt["model_mock_calls"] = mock.calls
        if handle is not None:
            try:
                receipt["teardown"] = await asyncio.to_thread(provider.stop, handle)
            except Exception as error:
                receipt["errors"].append("teardown: " + str(error))
        elif lease is not None:
            try:
                network.release(lease)
            except Exception as error:
                receipt["errors"].append("unbooted network release: " + str(error))
        if egress._active:
            try:
                receipt["egress_release"] = egress.release()
            except Exception as error:
                receipt["errors"].append("egress release: " + str(error))
        if edge is not None and hasattr(edge, "runner"):
            await edge.stop()
        if sequencer is not None:
            await sequencer.finish("native contract diagnostic complete")
        if journal is not None:
            journal.close()
    receipt["ok"] = not receipt["errors"]
    return receipt


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("manifest", type=Path)
    parser.add_argument("output_root", type=Path)
    args = parser.parse_args()
    receipt = asyncio.run(run(args.manifest, args.output_root))
    print(json.dumps(receipt, indent=2))
    return 0 if receipt["ok"] else 1


if __name__ == "__main__":
    raise SystemExit(main())
