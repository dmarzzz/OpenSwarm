"""Manual reference check against an externally prepared legacy proxy.

The bundled LiteLLM runtime is retired because upstream calculates token costs.
This script does not establish a supported deployment without cost calculation.

Uses the real LiteLLM server, real PostgreSQL, and official OpenAI Python SDK.
The small local HTTP adapter is only a test consumer of ModelService; it does
not claim guest identity enforcement (the production edge owns that boundary).
"""

import asyncio
import hashlib
import json
import os
import time
import uuid

import aiohttp
from aiohttp import web
from openai import AsyncOpenAI

from openswarm.models import ModelPolicy
from openswarm.models.accounting import AdmissionExceeded, PostgresLedger
from openswarm.models.service import ModelService, ModelTransportError
from openswarm.models.proxy import ProxyControl


async def main():
    proxy = os.environ["OPENSWARM_PROXY_URL"]
    admin_headers = {"Authorization": "Bearer " + os.environ["LITELLM_MASTER_KEY"]}
    run_id = "mock-" + uuid.uuid4().hex
    keys = {}
    async with aiohttp.ClientSession(timeout=aiohttp.ClientTimeout(total=5)) as http:
        deadline = time.monotonic() + 60
        while True:
            try:
                async with http.get(proxy + "/health/readiness", headers=admin_headers) as r:
                    if r.status == 200:
                        break
            except (aiohttp.ClientError, TimeoutError):
                pass
            if time.monotonic() > deadline:
                raise RuntimeError("real LiteLLM did not become ready")
            await asyncio.sleep(0.5)
        control = ProxyControl(proxy, os.environ["LITELLM_MASTER_KEY"])
        keys = await control.provision(run_id, ["box/a", "box/b"],
                                       "gpt-6-luna")
        assert keys["box/a"] != keys["box/b"]
        async with http.post(proxy + "/key/generate", headers={
            "Authorization": "Bearer " + keys["box/a"]}, json={}) as r:
            assert r.status in (401, 403), "agent virtual key accessed the management plane"

    policy = ModelPolicy("gpt-6-luna", ("gpt-6-luna",),
                         input_token_limit=32768, max_input_bytes=16384, output_token_limit=100)
    ledger_dsn = os.environ.get("EDGE_DATABASE_URL", os.environ["DATABASE_URL"])
    if "EDGE_DATABASE_URL" not in os.environ:
        await PostgresLedger.install_schema(os.environ["DATABASE_URL"])
    ledger = await PostgresLedger.open(ledger_dsn, run_id, {a: 10000 for a in keys}, policy_hash=policy.digest)
    service = ModelService(ledger, policy, proxy, keys, accounting_timeout=15)

    async def response_handler(request):
        assert request.headers.get("Authorization") == "Bearer openswarm-no-credential"
        call = await service.responses("box/a", await request.json())
        response = web.StreamResponse(status=call.status, headers={"Content-Type": call.content_type})
        try:
            await response.prepare(request)
            async for chunk in call:
                await response.write(chunk)
            await response.write_eof()
            return response
        finally:
            await call.aclose()

    app = web.Application()
    app.router.add_post("/v1/responses", response_handler)
    runner = web.AppRunner(app, handler_cancellation=True, access_log=None)
    await runner.setup()
    await web.TCPSite(runner, "127.0.0.1", 0).start()
    try:
        async with AsyncOpenAI(api_key="openswarm-no-credential", max_retries=0,
                               base_url=f"http://127.0.0.1:{runner.addresses[0][1]}/v1") as client:
            result = await client.responses.create(model="gpt-6-luna", input="normal",
                                                    max_output_tokens=100)
            assert result.output_text == "mock world ready"
            stream = await client.responses.create(model="gpt-6-luna", input="normal",
                                                    stream=True, max_output_tokens=100)
            events = [event async for event in stream]
            assert any(e.type == "response.completed" for e in events)
            stream = await client.responses.create(model="gpt-6-luna", input="delayed",
                                                    stream=True, max_output_tokens=100)
            async for _ in stream:
                break
            await stream.close()
        sibling = await service.responses("box/b", {"input": "normal", "max_output_tokens": 100})
        async for _ in sibling:
            pass
        evidence = await service.close()
        assert evidence["reconciled"], "real proxy usage failed reconciliation"
        assert len(evidence["attempts"]) == 4
        for attempt in evidence["attempts"]:
            assert attempt["kind"] == "usage_verified"
            assert attempt["observation"]["usage"] == {"input_tokens": 10, "output_tokens": 5}
            assert attempt["key_hash"] == hashlib.sha256(keys[attempt["agent"]].encode()).hexdigest()
        print(json.dumps({"ok": True, "run_id": run_id, "calls": len(evidence["attempts"]),
                          "pending": evidence["pending"], "reconciled": True,
                          "transport": "official OpenAI SDK, JSON + SSE + disconnect",
                          "proxy": "LiteLLM core 1.105.0", "provider": "offline mock"}))
    finally:
        await service.close()
        await ledger.close()
        await runner.cleanup()
        await control.revoke(keys)

    # A missing terminal event/usage must leave a forwarded request unknown.
    run_id = "unknown-" + uuid.uuid4().hex
    keys = await control.provision(run_id, ["box/a"], "gpt-6-luna")
    ledger = await PostgresLedger.open(ledger_dsn, run_id, {"box/a": 10000}, policy_hash=policy.digest)
    service = ModelService(ledger, policy, proxy, keys, accounting_timeout=15)
    try:
        response = await service.responses("box/a", {"input": "unknown", "stream": True})
        try:
            async for _ in response:
                pass
        except ModelTransportError:
            pass
        unknown = await service.close()
        attempt = unknown["attempts"][0]
        assert not unknown["reconciled"]
        assert attempt["kind"] == "usage_unknown"
        print(json.dumps({"ok": True, "case": "missing_usage", "reconciled": False,
                          "usage_status": attempt["kind"], "pending": unknown["pending"]}))
    finally:
        await service.close()
        await ledger.close()
        await control.revoke(keys)

    # The durable attempt cap refuses before a second dispatch, with no monetary policy.
    run_id = "cap-" + uuid.uuid4().hex
    keys = await control.provision(run_id, ["box/a"], "gpt-6-luna")
    ledger = await PostgresLedger.open(ledger_dsn, run_id, {"box/a": 1},
                                       policy_hash=policy.digest, max_attempts=1)
    service = ModelService(ledger, policy, proxy, keys, accounting_timeout=15)
    try:
        response = await service.responses("box/a", {"input": "normal", "max_output_tokens": 100})
        async for _ in response:
            pass
        try:
            await service.responses("box/a", {"input": "normal", "max_output_tokens": 100})
        except AdmissionExceeded:
            pass
        else:
            raise AssertionError("attempt cap did not refuse a second dispatch")
        evidence = await service.close()
        assert evidence["reconciled"] and len(evidence["attempts"]) == 1
        print(json.dumps({"ok": True, "case": "durable_attempt_cap"}))
    finally:
        await service.close()
        await ledger.close()
        await control.revoke(keys)


asyncio.run(main())
