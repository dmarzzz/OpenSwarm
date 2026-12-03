"""Local protocol tests; actual guest execution is a separate acceptance run."""

from contextlib import asynccontextmanager
import importlib.util
import hashlib
import json
from pathlib import Path

import aiohttp
from aiohttp import web

from openswarm.models import ModelPolicy
from openswarm.models.service import _ResponseUsage

RUNTIME = Path(__file__).parents[1] / 'src/runtime/litellm'


@asynccontextmanager
async def mock_server(monkeypatch):
    monkeypatch.syspath_prepend(str(RUNTIME))
    spec = importlib.util.spec_from_file_location('test_mock_provider', RUNTIME / 'mock_provider.py')
    module = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(module)
    runner = web.AppRunner(module.app)
    await runner.setup()
    await web.TCPSite(runner, '127.0.0.1', 0).start()
    try:
        async with aiohttp.ClientSession() as client:
            yield client, f'http://127.0.0.1:{runner.addresses[0][1]}'
    finally:
        await runner.cleanup()


async def test_mock_default_contract_stays_text_and_header_gate_is_explicit(monkeypatch):
    monkeypatch.delenv('OPENSWARM_MOCK_SCENARIO', raising=False)
    monkeypatch.delenv('OPENSWARM_REQUIRE_RESPONSES_LITE', raising=False)
    async with mock_server(monkeypatch) as (client, url):
        async with client.get(url + '/health') as response:
            health = await response.json()
            assert health['source_sha256'] == {
                name: hashlib.sha256((RUNTIME / name).read_bytes()).hexdigest()
                for name in ('mock_provider.py', 'mock_scenario.py', 'mock_wake.py', 'mock_direct.py')}
        async with client.post(url + '/v1/responses', json={'model': 'gpt-6-luna', 'input': 'normal'}) as response:
            value = await response.json()
            assert value['output'][0]['content'][0]['text'] == 'mock world ready'
        monkeypatch.setenv('OPENSWARM_REQUIRE_RESPONSES_LITE', '1')
        async with client.post(url + '/v1/responses', json={'model': 'gpt-6-luna', 'input': 'normal'}) as response:
            assert response.status == 400
            assert (await response.json())['error']['type'] == 'missing_trusted_adapter_header'


async def test_mock_market_three_rounds_use_native_wire_and_remain_bounded(monkeypatch):
    monkeypatch.setenv('OPENSWARM_MOCK_SCENARIO', 'market-v1')
    monkeypatch.setenv('OPENSWARM_REQUIRE_RESPONSES_LITE', '1')
    body = json.loads((Path(__file__).parent / 'fixtures/nanocodex-0.6.7-request.json').read_text())
    policy = ModelPolicy('gpt-6-luna', ('gpt-6-luna',))
    body = policy.prepare(body)
    body['prompt_cache_key'] = 'a' * 64
    headers = {'x-openai-internal-codex-responses-lite': 'true'}
    async with mock_server(monkeypatch) as (client, url):
        for expected in ('tool_search_call', 'custom_tool_call', 'message'):
            parser = _ResponseUsage(True)
            async with client.post(url + '/v1/responses', json=body, headers=headers) as response:
                assert response.status == 200
                async for chunk in response.content.iter_chunked(177):
                    parser.feed(chunk)
            result = parser.finish()
            assert policy.usage(result, body['max_output_tokens'])[1]
            item = result['output'][0]
            assert item['type'] == expected
            if expected == 'tool_search_call':
                body['input'].extend([item, {'type': 'tool_search_output', 'execution': 'client',
                                            'call_id': item['call_id'], 'status': 'completed', 'tools': []}])
            elif expected == 'custom_tool_call':
                assert "find('world_view')" in item['input'] and "find('world_act')" in item['input']
                body['input'].extend([item, {'type': 'custom_tool_call_output',
                                            'call_id': item['call_id'], 'output': 'protocol-test-only'}])
            policy.prepare(body)
        # A fourth delivery may be retried, but a fifth cannot create an endless model loop.
        async with client.post(url + '/v1/responses', json=body, headers=headers) as response:
            await response.read()
            assert response.status == 200
        async with client.post(url + '/v1/responses', json=body, headers=headers) as response:
            assert response.status == 429
        async with client.get(url + '/health') as response:
            health = await response.json()
            assert health['responses_lite_calls'] == 5 and health['scenario_conversations'] == 1


async def test_mock_accepts_successive_fifty_agent_runs_without_restart(monkeypatch):
    monkeypatch.setenv('OPENSWARM_MOCK_SCENARIO', 'market-v1')
    monkeypatch.delenv('OPENSWARM_REQUIRE_RESPONSES_LITE', raising=False)
    async with mock_server(monkeypatch) as (client, url):
        for agent in range(100):
            body = {'model': 'gpt-6-luna', 'input': [], 'prompt_cache_key': f'{agent:064x}'}
            async with client.post(url + '/v1/responses', json=body) as response:
                assert response.status == 200
                await response.read()
        # The retained current identity still has its loop guard, and memory
        # remains bounded across runs. It is not the accounting authority.
        for expected in (200, 200, 200, 429):
            async with client.post(url + '/v1/responses', json=body) as response:
                assert response.status == expected
                await response.read()
        async with client.get(url + '/health') as response:
            assert (await response.json())['scenario_conversations'] == 64


async def test_wake_fixture_repeats_three_rounds_for_fresh_episode_with_separate_guard(monkeypatch):
    monkeypatch.setenv('OPENSWARM_MOCK_SCENARIO', 'wake-notes-v1')
    monkeypatch.setenv('OPENSWARM_REQUIRE_RESPONSES_LITE', '1')
    original = (Path(__file__).parent / 'fixtures/nanocodex-0.6.7-request.json').read_text()
    policy = ModelPolicy('gpt-6-luna', ('gpt-6-luna',))
    async with mock_server(monkeypatch) as (client, url):
        for _ in range(2):
            # Same infrastructure cache identity; fresh native transcript.
            body = policy.prepare(json.loads(original))
            body['prompt_cache_key'] = 'b' * 64
            for expected in ('tool_search_call', 'custom_tool_call', 'message'):
                parser = _ResponseUsage(True)
                async with client.post(url + '/v1/responses', json=body,
                    headers={'x-openai-internal-codex-responses-lite': 'true'}) as response:
                    assert response.status == 200
                    async for chunk in response.content.iter_chunked(177):
                        parser.feed(chunk)
                result = parser.finish()
                assert policy.usage(result, body['max_output_tokens'])[1]
                item = result['output'][0]
                assert item['type'] == expected
                if expected == 'tool_search_call':
                    body['input'].extend([item, {'type': 'tool_search_output', 'execution': 'client',
                        'call_id': item['call_id'], 'status': 'completed', 'tools': []}])
                elif expected == 'custom_tool_call':
                    assert 'tools.exec_command' in item['input'] and 'world_act' not in item['input']
                    body['input'].extend([item, {'type': 'custom_tool_call_output',
                                                'call_id': item['call_id'], 'output': 'test-only'}])
                policy.prepare(body)
        for status in (200, 200, 429):
            async with client.post(url + '/v1/responses', json=body,
                headers={'x-openai-internal-codex-responses-lite': 'true'}) as response:
                assert response.status == status
                await response.read()
        async with client.get(url + '/health') as response:
            health = await response.json()
            assert health['scenario'] == 'wake-notes-v1' and health['responses_lite_calls'] == 9
