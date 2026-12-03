"""Offline mock upstream for integration tests. Never contains a provider key."""

import asyncio
from collections import OrderedDict
import hashlib
import json
import os
from pathlib import Path
import time
import uuid

from aiohttp import web
from mock_scenario import item_for
from mock_wake import CALL_LIMIT as WAKE_CALL_LIMIT, item_for as wake_item_for
from mock_direct import CALL_LIMIT as DIRECT_CALL_LIMIT, item_for as direct_item_for

CALLS = 0
LITE_CALLS = 0
SCENARIO_CALLS = OrderedDict()
# Capture the loaded fixture's bytes at startup. Reading the file on each health
# request could make a stale process look updated after a deployment copy.
SOURCE_HASHES = {name: hashlib.sha256(Path(__file__).with_name(name).read_bytes()).hexdigest()
                 for name in ('mock_provider.py', 'mock_scenario.py', 'mock_wake.py', 'mock_direct.py')}
SCENARIOS = {'market-v1': (item_for, 4), 'wake-notes-v1': (wake_item_for, WAKE_CALL_LIMIT),
             'direct-market-v1': (direct_item_for, DIRECT_CALL_LIMIT)}


async def responses(request):
    global CALLS, LITE_CALLS
    CALLS += 1
    body = await request.json()
    lite = request.headers.get('x-openai-internal-codex-responses-lite') == 'true'
    LITE_CALLS += int(lite)
    if os.environ.get('OPENSWARM_REQUIRE_RESPONSES_LITE') == '1' and not lite:
        return web.json_response({'error': {'type': 'missing_trusted_adapter_header'}}, status=400)
    prompt = body.get("input", "")
    mode = prompt if isinstance(prompt, str) else "normal"
    rid = "resp_mock_" + uuid.uuid4().hex
    value = {"id": rid, "object": "response", "created_at": int(time.time()),
             "status": "completed", "error": None, "incomplete_details": None,
             "instructions": None, "max_output_tokens": body.get("max_output_tokens"),
             "model": body["model"], "output": [{"id": "msg_" + uuid.uuid4().hex,
             "type": "message", "status": "completed", "role": "assistant", "content": [
                 {"type": "output_text", "text": "mock world ready", "annotations": []}]}],
             "parallel_tool_calls": False, "previous_response_id": None,
             "reasoning": {"effort": "low", "summary": None}, "store": False,
             "temperature": 1, "text": {"format": {"type": "text"}}, "tool_choice": "auto",
             "tools": [], "top_p": 1, "truncation": "disabled", "metadata": {}, "user": None,
             "usage": {"input_tokens": 10, "output_tokens": 5, "total_tokens": 15,
                       "input_tokens_details": {"cached_tokens": 0},
                       "output_tokens_details": {"reasoning_tokens": 0}}}
    scenario = os.environ.get('OPENSWARM_MOCK_SCENARIO')
    if scenario in SCENARIOS and isinstance(prompt, list):
        key = body.get('prompt_cache_key')
        if not isinstance(key, str) or len(key) != 64:
            return web.json_response({'error': {'type': 'missing_host_cache_identity'}}, status=400)
        # This local fixture keeps a bounded recent-conversation guard. The
        # edge ledger owns the real call/spend limits. Evict old identities so
        # successive worker runs don't require restarting the mock service.
        if key not in SCENARIO_CALLS and len(SCENARIO_CALLS) >= 64:
            SCENARIO_CALLS.popitem(last=False)
        SCENARIO_CALLS[key] = SCENARIO_CALLS.get(key, 0) + 1
        SCENARIO_CALLS.move_to_end(key)
        factory, limit = SCENARIOS[scenario]
        if SCENARIO_CALLS[key] > limit:
            return web.json_response({'error': {'type': 'mock_call_limit'}}, status=429)
        try:
            value['output'] = [factory(body)]
        except ValueError:
            return web.json_response({'error': {'type': 'invalid_mock_transcript'}}, status=400)
    if mode == "refused":
        return web.json_response({"error": {"message": "mock refusal", "type": "invalid_request_error",
                                           "param": None, "code": "mock_refused"}}, status=400)
    if not body.get("stream"):
        return web.json_response(value)
    response = web.StreamResponse(headers={"Content-Type": "text/event-stream"})
    await response.prepare(request)
    sequence = 0

    async def event(kind, **payload):
        nonlocal sequence
        payload.update(type=kind, sequence_number=sequence)
        sequence += 1
        await response.write((f"event: {kind}\ndata: " + json.dumps(payload) + "\n\n").encode())

    await event("response.created", response={**value, "status": "in_progress", "output": [],
                                              "usage": None})
    if value['output'][0]['type'] != 'message':
        item = value['output'][0]
        await event('response.output_item.added', output_index=0,
                    item={**item, 'status': 'in_progress', **({'arguments': ''} if item['type'] == 'function_call' else {})})
        if item['type'] == 'function_call':
            await event('response.function_call_arguments.delta', item_id=item['id'],
                        output_index=0, delta=item['arguments'])
            await event('response.function_call_arguments.done', item_id=item['id'],
                        output_index=0, arguments=item['arguments'])
        await event('response.output_item.done', output_index=0, item=item)
        await event('response.completed', response=value)
        await response.write_eof()
        return response
    await event("response.output_item.added", output_index=0,
                item={**value["output"][0], "status": "in_progress", "content": []})
    await event("response.content_part.added", item_id=value["output"][0]["id"],
                output_index=0, content_index=0,
                part={"type": "output_text", "text": "", "annotations": []})
    message = value['output'][0]['content'][0]['text']
    await event("response.output_text.delta", item_id=value["output"][0]["id"],
                output_index=0, content_index=0, delta=message)
    if mode == "delayed":
        await asyncio.sleep(0.4)
    if mode != "unknown":
        await event("response.output_text.done", item_id=value["output"][0]["id"],
                    output_index=0, content_index=0, text=message)
        await event("response.content_part.done", item_id=value["output"][0]["id"],
                    output_index=0, content_index=0, part=value["output"][0]["content"][0])
        await event("response.output_item.done", output_index=0, item=value["output"][0])
        await event("response.completed", response=value)
    await response.write_eof()
    return response


async def health(request):
    return web.json_response({
        "mock": True, "calls": CALLS, "responses_lite_calls": LITE_CALLS,
        "source_sha256": SOURCE_HASHES,
        "scenario": os.environ.get('OPENSWARM_MOCK_SCENARIO'),
        "scenario_conversations": len(SCENARIO_CALLS)})


app = web.Application(client_max_size=65536)
app.router.add_post("/v1/responses", responses)
app.router.add_get("/health", health)
if __name__ == '__main__':
    web.run_app(app, host=os.environ.get("OPENSWARM_MOCK_HOST", "0.0.0.0"), port=8000, access_log=None)
