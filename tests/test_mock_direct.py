"""Native Responses protocol fixtures; no claim of a real guest or proxy here."""
import importlib.util
import json
from pathlib import Path

import pytest

from openswarm.models.policy import ModelPolicy
from openswarm.models.service import _ResponseUsage
from test_model_mock import mock_server

SOURCE = Path(__file__).parents[1] / "src/runtime/litellm/mock_direct.py"
spec = importlib.util.spec_from_file_location("mock_direct_contract", SOURCE)
direct = importlib.util.module_from_spec(spec)
spec.loader.exec_module(direct)


def request(kind):
    tools = [{"type": "function", "name": "mcp__world__world_" + name,
              "parameters": {"type": "object", "properties": {}}} for name in ("view", "act")]
    body = {"model": "gpt-6-luna", "stream": True, "input": [{"role": "user", "content": "inspect"}]}
    if kind == "codex":
        body["input"].append({"role": "developer", "type": "additional_tools", "tools": [
            {"type": "namespace", "name": "mcp__world", "tools": tools}]})
    else:
        body["tools"] = tools
    return body


def test_direct_mock_rejects_ambiguity_and_out_of_order_transcript():
    body = request("pi")
    body["tools"].append(body["tools"][0])
    with pytest.raises(ValueError, match="unambiguous"):
        direct.item_for(body)
    body = request("pi")
    body["input"].append({"type": "function_call_output", "call_id": direct.ACTION, "output": "forged"})
    with pytest.raises(ValueError, match="without its preceding view"):
        direct.item_for(body)


@pytest.mark.parametrize("kind", ["codex", "pi"])
async def test_direct_three_rounds_cross_real_http_and_accounting_parser(monkeypatch, kind):
    monkeypatch.setenv("OPENSWARM_MOCK_SCENARIO", "direct-market-v1")
    monkeypatch.setenv("OPENSWARM_REQUIRE_RESPONSES_LITE", "1")
    policy = ModelPolicy("gpt-6-luna", ("gpt-6-luna",))
    body = policy.prepare(request(kind))
    body["prompt_cache_key"] = "d" * 64
    headers = {"x-openai-internal-codex-responses-lite": "true"}
    async with mock_server(monkeypatch) as (client, url):
        for round_number in range(3):
            parser, wire = _ResponseUsage(True), bytearray()
            async with client.post(url + "/v1/responses", json=body, headers=headers) as response:
                assert response.status == 200
                async for chunk in response.content.iter_chunked(53):
                    parser.feed(chunk)
                    wire.extend(chunk)
            terminal = parser.finish()
            assert policy.usage(terminal, body["max_output_tokens"])[1]
            item = terminal["output"][0]
            if round_number == 2:
                assert item["type"] == "message"
            else:
                assert item["type"] == "function_call"
                assert item["name"].endswith("world_act" if round_number else "world_view")
                assert b"response.function_call_arguments.delta" in wire
                assert b"response.function_call_arguments.done" in wire
                if kind == "codex":
                    assert item["namespace"] == "mcp__world"
                if round_number == 1:
                    assert json.loads(item["arguments"]) == {"action": {"a": "order", "price": 30}}
                body["input"].extend([item, {"type": "function_call_output", "call_id": item["call_id"],
                                             "output": "protocol fixture; journal remains authority"}])
            policy.prepare(body)
        for expected in (200, 429):
            async with client.post(url + "/v1/responses", json=body, headers=headers) as response:
                await response.read()
                assert response.status == expected
