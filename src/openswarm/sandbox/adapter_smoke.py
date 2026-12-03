"""Actual guest CLI compatibility and scripted Responses/MCP wire diagnostic.

No provider keys or external model calls. Host services share root solely for
this bounded diagnostic; it does not certify production service separation or
proxy accounting. Guest confinement and TAP/host policy are real and read back.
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

from ..adapter_episode import diagnostic_episode
from ..adapters import CLAUDE, CODEX, PI
from ..edge import Edge, Identity
from ..guest_executor import GuestExecutor
from ..journal import Journal
from ..mcp import MCPWorld
from ..model_edge import ModelGateway
from ..models.policy import ModelPolicy
from ..models.service import ModelResponse
from ..replay import check
from ..sequencer import Sequencer
from .firecracker import Artifact, FirecrackerProvider, SandboxSpec
from .network import EgressGrant, HostEgress, HostNetwork


def find_tool(tools, suffix, namespace=None):
    for tool in tools:
        if tool.get("type") == "namespace":
            found = find_tool(tool.get("tools", []), suffix, tool["name"])
            if found:
                return found
        elif tool.get("type") == "function" and tool.get("name", "").endswith(suffix):
            return {"name": tool["name"], **({"namespace": namespace} if namespace else {})}
    return None


class AdapterMock:
    request_timeout, accounting_timeout = 30, 1
    policy = SimpleNamespace(max_input_bytes=262144)

    def __init__(self):
        self.calls = []
        self.request_count = 0

    async def responses(self, agent, body):
        self.request_count += 1
        if len(self.calls) >= 3:
            raise ValueError("adapter diagnostic permits at most three mock responses")
        call = {"agent": agent, "request": body}
        self.calls.append(call)
        try:
            ModelPolicy("gpt-6-luna", ("gpt-6-luna",)).prepare(body)
            call["default_policy_accepted"] = True
        except ValueError as error:
            call.update(default_policy_accepted=False, default_policy_error=str(error))
        number = len(self.calls)
        if number < 3:
            tools = list(body.get("tools", []))
            # Pinned Codex declares inline tool sets as developer input items.
            if isinstance(body.get("input"), list):
                for item in body["input"]:
                    if item.get("type") == "additional_tools":
                        tools.extend(item.get("tools", []))
            tool = find_tool(tools, "world_view" if number == 1 else "world_act")
            if tool is None:
                raise ValueError("CLI request did not expose the required direct world function")
            arguments = "{}" if number == 1 else json.dumps({"action": {"a": "order", "price": 30}})
            item = {"id": f"fc_adapter_{number}", "call_id": f"call_adapter_{number}", "type": "function_call",
                    "status": "completed", **tool, "arguments": arguments}
        else:
            item = {"id": "msg_adapter", "type": "message", "status": "completed", "role": "assistant",
                    "content": [{"type": "output_text", "text": "Contract complete.", "annotations": []}]}
        response = {"id": f"resp_adapter_{number}", "object": "response", "created_at": int(time.time()),
                    "status": "completed", "model": "gpt-6-luna", "output": [item], "error": None,
                    "usage": {"input_tokens": 10, "output_tokens": 4, "total_tokens": 14}, "parallel_tool_calls": False}
        events = [{"type": "response.created", "response": {**response, "status": "in_progress", "output": []}},
                  {"type": "response.output_item.added", "output_index": 0,
                   "item": {**item, "status": "in_progress", **({"arguments": ""} if number < 3 else {"content": []})}}]
        if number < 3:
            events += [{"type": "response.function_call_arguments.delta", "item_id": item["id"],
                        "output_index": 0, "delta": item["arguments"]},
                       {"type": "response.function_call_arguments.done", "item_id": item["id"],
                        "output_index": 0, "arguments": item["arguments"]}]
        else:
            events += [{"type": "response.content_part.added", "item_id": item["id"], "output_index": 0, "content_index": 0,
                        "part": {"type": "output_text", "text": "", "annotations": []}},
                       {"type": "response.output_text.delta", "item_id": item["id"], "output_index": 0,
                        "content_index": 0, "delta": "Contract complete."},
                       {"type": "response.output_text.done", "item_id": item["id"], "output_index": 0,
                        "content_index": 0, "text": "Contract complete."}]
        events += [{"type": "response.output_item.done", "output_index": 0, "item": item},
                   {"type": "response.completed", "response": response}]
        result = ModelResponse("adapter-diagnostic-mock")
        result.status = 200
        result.content_type = "text/event-stream" if body.get("stream") else "application/json"
        raw = b"".join(("event: " + event["type"] + "\ndata: " + json.dumps({**event, "sequence_number": n}) + "\n\n").encode()
                       for n, event in enumerate(events)) if body.get("stream") else json.dumps(response).encode()
        call.update(response=response, wire=raw.decode(), wire_sha256=hashlib.sha256(raw).hexdigest(),
                    content_type=result.content_type)
        await result.send(raw)
        result.done.set()
        return result


def capture_mcp(events, *, drop_action_reply=False, model_events=None):
    @web.middleware
    async def capture(request, handler):
        if request.path == "/v1/responses" and model_events is not None:
            result = await handler(request)
            entry = {"status": result.status, "content_type": result.content_type}
            body = getattr(result, "body", None)
            if isinstance(body, bytes):
                entry.update(body=body[:8192].decode(errors="replace"), truncated=len(body) > 8192)
            model_events.append(entry)
            return result
        if request.path != "/mcp":
            return await handler(request)
        value = json.loads(await request.read()) if request.can_read_body else {}
        entry = {"http_method": request.method, "method": value.get("method"), "params": value.get("params")}
        events.append(entry)
        result = await handler(request)
        entry["status"] = result.status
        if drop_action_reply and entry["method"] == "tools/call" and \
                (entry["params"] or {}).get("name") == "world_act" and result.status == 200:
            # Handler has committed the action; discard its response without
            # forging a protocol rejection that could suggest retry safety.
            entry["reply_discarded"] = True
            request.transport.abort()
        return result
    return capture


async def run(manifest_path, output_root, adapter, *, probes_only=False, drop_action_reply=False):
    if adapter not in {"codex", "pi"}:
        raise ValueError("Messages wire diagnostics are not implemented")
    manifest = json.loads(Path(manifest_path).read_text())
    if {pin["name"]: pin["archive_integrity"] for pin in manifest.get("adapter_build", {}).get("pins", [])} \
            != {pin.name: pin.archive_integrity for pin in (CODEX, PI, CLAUDE)}:
        raise ValueError("image does not declare the exact adapter distribution pins")
    artifacts = {key: Artifact(Path(value["path"]), value["sha256"]) for key, value in manifest["artifacts"].items()}
    token = secrets.token_hex(5)
    root = Path(output_root) / (adapter + "-" + token)
    root.mkdir(mode=0o700, parents=True)
    receipt = {"schema": "openswarm.adapter-diagnostic.v1", "adapter": adapter, "probes_only": probes_only,
               "drop_action_reply": drop_action_reply,
               "scope": "actual confined guest; root-owned diagnostic services; no proxy accounting claim",
               "provider_credentials": False, "external_model_calls": 0, "manifest": manifest,
               "errors": [], "preflight": [], "mcp": [], "model_http": []}
    sources = Path(__file__).parents[1]
    receipt["sources_sha256"] = {str(path.relative_to(sources)): hashlib.sha256(path.read_bytes()).hexdigest()
                                  for path in sorted(sources.rglob("*.py"))}
    provider = FirecrackerProvider(artifacts["firecracker"], artifacts["jailer"])
    network = HostNetwork()
    egress = HostEgress(tuple(EgressGrant(uid, "127.0.0.1", port) for uid, port in
                              ((65011, 4000), (65011, 5432), (65012, 8000), (65012, 5432))))
    lease = handle = edge = journal = sequencer = None
    mock = AdapterMock()
    try:
        spec = SandboxSpec("adapter-" + token, artifacts["kernel"], artifacts["rootfs"],
                           uid=240100, gid=240100, guest_cid=240, memory_mib=512, host_memory_mib=768)
        lease = network.provision(spec.vm_id, spec.uid, 240, 18784)
        config = {"task": "market", "agents": ["box/a"], "durationS": 300, "seed": "adapter-proof",
                  "params": {"valueLow": 300, "valueHigh": 300, "costLow": 1, "costHigh": 1}}
        journal = Journal(root / "world", config, {"runtime": "firecracker", "scope": receipt["scope"]})
        sequencer = Sequencer(config, journal)
        identity = Identity({lease.guest_ip: "box/a"})
        edge = Edge(sequencer, identity)
        edge.app.middlewares.insert(0, capture_mcp(receipt["mcp"], drop_action_reply=drop_action_reply,
                                                  model_events=receipt["model_http"]))
        MCPWorld(sequencer, identity, allowed_hosts=[f"{lease.host_ip}:*"]).mount(edge)
        ModelGateway(mock).mount(edge)
        await sequencer.open()
        await edge.start(lease.host_ip, lease.edge_port)
        handle = await asyncio.to_thread(provider.bootstrap, spec, network_owner=network, network_lease=lease, host_egress=egress)
        runtime = provider.runtime_control(handle)
        receipt["confinement"] = await asyncio.to_thread(runtime.prepare)
        receipt["network"] = await asyncio.to_thread(runtime.configure_network)
        probes = ("nanocodex-version", "nanocodex-help", "python-compat", "adversarial", "deadline", "output-limit")
        selected_kinds = ("codex", "pi", "claude") if probes_only else (adapter,)
        probes += tuple(f"{kind}-{op}" for kind in selected_kinds for op in ("version", "help"))
        for recipe in probes:
            episode = await asyncio.to_thread(runtime.run_trusted_recipe, recipe, deadline_s=2 if recipe == "deadline" else 20)
            while (await asyncio.to_thread(runtime.poll_episode, episode))["state"] == "running":
                await asyncio.sleep(.05)
            result = await asyncio.to_thread(runtime.finish_episode, episode)
            result = {**result, "recipe": recipe, "stdout": result["stdout"].decode(errors="replace"),
                      "stderr": result["stderr"].decode(errors="replace")}
            receipt["preflight"].append(result)
            expected = "deadline" if recipe == "deadline" else "output-limit" if recipe == "output-limit" else "exited"
            if result["outcome"]["state"] != expected or expected == "exited" and result["outcome"]["exit_code"] != 0:
                receipt["errors"].append(recipe + " failed its bounded runtime outcome")
        for pin in (CODEX, PI, CLAUDE):
            kind = "claude" if pin == CLAUDE else pin.name
            if kind not in selected_kinds:
                continue
            for op in ("version", "help"):
                result = next(item for item in receipt["preflight"] if item["recipe"] == f"{kind}-{op}")
                if result["outcome"]["state"] != "exited" or result["outcome"]["exit_code"] != 0 \
                        or op == "version" and pin.version not in result["stdout"]:
                    receipt["errors"].append(f"{kind}-{op} failed final-profile compatibility")
        if mock.calls or receipt["mcp"]:
            receipt["errors"].append("version/help preflight unexpectedly used model or MCP transport")
        if not probes_only:
            selected = [item for item in receipt["errors"] if item.startswith(adapter + "-")]
            if selected:
                raise RuntimeError("selected CLI failed compatibility")
            receipt["wipe"] = await asyncio.to_thread(runtime.wipe_scratch)
            receipt["egress"] = egress.seal()
            def retain(result):
                receipt["episode"] = {**asdict(result), "stdout": result.stdout.decode(errors="replace"),
                                      "stderr": result.stderr.decode(errors="replace"),
                                      "stdout_hex": result.stdout.hex(), "stderr_hex": result.stderr.hex()}
            # This explicit host-only entry point requires this CLI's own
            # receipts; the production broker exposes only start_episode.
            diagnostic_runtime = SimpleNamespace(start_episode=runtime.start_adapter_diagnostic,
                poll_episode=runtime.poll_episode, finish_episode=runtime.finish_episode,
                stop=runtime.stop, provider=provider, handle=handle)
            execute = GuestExecutor(diagnostic_runtime, retain)
            episode = diagnostic_episode(adapter, lease.host_ip, lease.edge_port,
                "Read the world view, make the instructed world order, then reply Contract complete.", timeout_seconds=45)
            result = await execute(episode)
            if result.exit_code != 0 or mock.request_count != 3:
                raise RuntimeError("CLI did not finish the three-response contract")
            if not all(call["default_policy_accepted"] for call in mock.calls):
                raise RuntimeError("actual CLI request does not satisfy the default model policy")
            calls = [item for item in receipt["mcp"] if item.get("method") == "tools/call"]
            if [item["params"]["name"] for item in calls] != ["world_view", "world_act"] \
                    or any(item.get("status") != 200 for item in calls):
                raise RuntimeError("expected exactly one view and one action through guest MCP")
            if drop_action_reply and sum(item.get("reply_discarded", False) for item in calls) != 1:
                raise RuntimeError("lost-action-response fault was not exercised exactly once")
    except Exception as error:
        receipt["errors"].append(f"{type(error).__name__}: {error}")
    finally:
        receipt["model_mock_calls"] = mock.calls
        receipt["model_request_count"] = mock.request_count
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
            await sequencer.finish("adapter diagnostic complete")
            receipt["replay"] = check(root / "world")
            if not receipt["replay"]["ok"]:
                receipt["errors"].append("world replay differs")
            if not probes_only and receipt["replay"].get("final", {}).get("actionsUsed") != {"box/a": 1}:
                receipt["errors"].append("world did not accept exactly one scripted action")
        if journal is not None:
            journal.close()
    receipt["ok"] = not receipt["errors"]
    (root / "receipt.json").write_text(json.dumps(receipt, indent=2, sort_keys=True) + "\n")
    return receipt


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--manifest", type=Path, required=True)
    parser.add_argument("--output-root", type=Path, required=True)
    parser.add_argument("--adapter", choices=["codex", "pi"], required=True)
    parser.add_argument("--probes-only", action="store_true")
    parser.add_argument("--drop-action-reply", action="store_true")
    args = parser.parse_args()
    result = asyncio.run(run(args.manifest, args.output_root, args.adapter,
                            probes_only=args.probes_only, drop_action_reply=args.drop_action_reply))
    print(json.dumps(result, sort_keys=True))
    return 0 if result["ok"] else 1


if __name__ == "__main__":
    raise SystemExit(main())
