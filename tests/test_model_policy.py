import pytest
import json
from pathlib import Path

from openswarm.models import ModelPolicy
from openswarm.models.service import _ResponseUsage


def policy():
    return ModelPolicy("gpt-6-luna", ("gpt-6-luna",))


def test_historical_monetary_policy_is_not_reinterpreted():
    with pytest.raises(TypeError, match="input_nusd_per_token"):
        ModelPolicy("gpt-6-luna", ("gpt-6-luna",), input_nusd_per_token=1000)


@pytest.mark.parametrize("extra", [
    {"api_base": "http://169.254.169.254"},
    {"metadata": {"agent_id": "other/agent"}},
    {"previous_response_id": "other-agent-response"},
    {"store": True}, {"background": True}, {"max_output_tokens": True},
    {"max_output_tokens": float("inf")}, {"tools": [{"type": "web_search"}]},
    {"input": [{"role": "user", "content": [{"type": "input_image", "image_url": "http://host"}]}]},
    {"input": [{"type": "item_reference", "id": "other-agent-item"}]},
    {"model": "unsupported"},
])
def test_guest_cannot_change_routing_identity_or_fetch_remote_content(extra):
    with pytest.raises(ValueError):
        policy().prepare({"input": "hello", **extra})


def test_bounded_inline_function_conversation_and_detached_snapshot():
    body = {"input": [{"type": "function_call_output", "call_id": "call", "output": "untrusted"}],
            "tools": [{"type": "function", "name": "world_view", "parameters": {"type": "object"}}]}
    prepared = policy().prepare(body)
    body["input"][0]["output"] = "changed"
    assert prepared["input"][0]["output"] == "untrusted"
    assert prepared["store"] is False
    assert prepared["max_output_tokens"] == policy().output_token_limit


def test_captured_native_nanocodex_request_and_client_discovery():
    path = Path(__file__).parent / 'fixtures/nanocodex-0.6.7-request.json'
    body = json.loads(path.read_text())
    prepared = policy().prepare(body)
    assert prepared['input'] == body['input']
    assert 'client_metadata' not in prepared and 'prompt_cache_key' not in prepared
    body['input'] += [
        {'type': 'tool_search_call', 'id': 'tsc_1', 'call_id': 'search_1',
         'execution': 'client', 'status': 'completed', 'arguments': {'query': 'world'}},
        {'type': 'tool_search_output', 'call_id': 'search_1', 'execution': 'client',
         'status': 'completed', 'tools': [{'type': 'function', 'name': 'world_view',
                                         'parameters': {}, 'defer_loading': True}]},
        {'type': 'custom_tool_call_output', 'call_id': 'exec_1',
         'output': [{'type': 'input_text', 'text': 'untrusted guest tool output'}]},
    ]
    policy().prepare(body)
    body['input'][-2]['tools'] = [{'type': 'web_search'}]
    with pytest.raises(ValueError):
        policy().prepare(body)


@pytest.mark.parametrize('execution', ['server', None])
def test_hosted_or_unspecified_tool_discovery_is_refused(execution):
    with pytest.raises(ValueError):
        policy().prepare({'input': 'hi', 'tools': [
            {'type': 'tool_search', 'execution': execution, 'parameters': {}}]})


def test_usage_parser_handles_split_sse_and_rejects_duplicate_or_truncated_terminal():
    parser = _ResponseUsage(True)
    for chunk in (b'event: response.completed\r\n', b'data: {"type":"response.completed",',
                  b'"response":{"usage":{}}}\r\n\r\n'):
        parser.feed(chunk)
    assert parser.finish() == {"usage": {}}
    with pytest.raises(ValueError, match="duplicate"):
        parser.feed(b'data: {"type":"response.completed","response":{}}\n\n')
    parser = _ResponseUsage(True)
    parser.feed(b'data: {"type":"response.completed","response":{}}')
    with pytest.raises(ValueError, match="truncated"):
        parser.finish()


def test_nanocodex_inline_tools_and_opaque_reasoning_do_not_convey_identity():
    body = {"model": "gpt-6-luna", "stream": True, "parallel_tool_calls": False,
            "reasoning": {"effort": "low", "context": "all_turns"},
            "include": ["reasoning.encrypted_content"], "text": {"verbosity": "low"},
            "prompt_cache_key": "another-agent", "client_metadata": {"session_id": "claimed"},
            "input": [{"type": "additional_tools", "role": "developer", "tools": [
                {"type": "namespace", "name": "functions", "tools": [
                    {"type": "custom", "name": "execute", "description": "Guest code tool",
                     "format": {"type": "grammar", "syntax": "lark", "definition": "start: /.+/"}}
                ]}]}, {"type": "reasoning", "id": "rs_1", "summary": [],
                       "encrypted_content": "opaque-untrusted-data", "status": "completed"}]}
    prepared = policy().prepare(body)
    assert "client_metadata" not in prepared and "prompt_cache_key" not in prepared
    assert prepared["input"][1]["encrypted_content"] == "opaque-untrusted-data"
    body["input"][0]["tools"][0]["tools"] = [{"type": "web_search"}]
    with pytest.raises(ValueError):
        policy().prepare(body)


def test_upstream_sse_error_diagnostics_are_redacted_before_delivery():
    parser = _ResponseUsage(True)
    events = parser.feed(b'data: {"type":"error","message":"credential=secret-sentinel"}\n\n')
    assert len(events) == 1 and b"secret-sentinel" not in events[0]
    events = parser.feed(b'data: {"type":"response.failed","response":'
                         b'{"error":{"message":"secret-sentinel"}}}\n\n')
    assert b"secret-sentinel" not in events[0]
