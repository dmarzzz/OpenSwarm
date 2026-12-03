"""Real PostgreSQL transaction tests; run with OPENSWARM_TEST_POSTGRES_DSN.

The native usage-log table here is a minimal synthetic fixture. These tests
prove the raw-usage broker contract, not the retired LiteLLM runtime.
"""

import asyncio
import copy
from contextlib import AsyncExitStack
import hashlib
import json
import os
import uuid

import pytest
import aiohttp
from aiohttp import web

from openswarm.agents import GUEST_PLACEHOLDER
from openswarm.edge import Edge, Identity
from openswarm.model_edge import ModelGateway
from openswarm.models import ModelPolicy
from openswarm.models.accounting import AccountingUnavailable, AdmissionExceeded, PostgresLedger, SCHEMA, usage_matches
from openswarm.models.service import ModelService, ModelTransportError


@pytest.fixture
async def database():
    dsn = os.environ.get("OPENSWARM_TEST_POSTGRES_DSN")
    if not dsn:
        pytest.skip("requires isolated PostgreSQL; see src/docs/MODELS.md")
    psycopg = pytest.importorskip("psycopg")
    from psycopg.conninfo import make_conninfo
    from psycopg.sql import Identifier, SQL

    admin = await psycopg.AsyncConnection.connect(dsn, autocommit=True)
    name = "model_test_" + uuid.uuid4().hex
    await admin.execute(SQL("CREATE DATABASE {}").format(Identifier(name)))
    isolated = make_conninfo(dsn, dbname=name)
    connection = await psycopg.AsyncConnection.connect(isolated, autocommit=True)
    await PostgresLedger.install_schema(isolated)
    await connection.execute('''CREATE TABLE "LiteLLM_SpendLogs" (
        request_id text PRIMARY KEY, litellm_call_id text, api_key text, prompt_tokens int, completion_tokens int, model text, status text)''')
    try:
        yield isolated, connection
    finally:
        await connection.close()
        await admin.execute(SQL("DROP DATABASE {} WITH (FORCE)").format(Identifier(name)))
        await admin.close()


async def ledger(dsn, max_attempts=1000, agent_limit=1000):
    return await PostgresLedger.open(dsn, "run", {"box/a": agent_limit, "box/b": agent_limit},
                                     policy_hash="policy", max_attempts=max_attempts)


async def admit(store, attempt, agent="box/a"):
    return await store.admit(attempt, agent, key_hash="hash", policy_hash="policy",
                               body_hash="body")


async def test_ledger_schema_is_outside_proxy_migrations(database):
    cursor = await database[1].execute(
        "SELECT to_regclass('public.openswarm_model_runs'), "
        "to_regclass('openswarm_usage_v2.openswarm_model_runs')")
    assert await cursor.fetchone() == (None, 'openswarm_usage_v2.openswarm_model_runs')
    store = await ledger(database[0])
    try:
        await admit(store, 'separate')
        assert (await store.evidence())['pending'] == 1
    finally:
        await store.close()


@pytest.mark.parametrize("namespace", ["public", "openswarm"])
async def test_legacy_run_cannot_be_reopened_clean_in_v2(database, namespace):
    import psycopg

    dsn, db = database
    await db.execute(f"CREATE SCHEMA IF NOT EXISTS {namespace}")
    await db.execute(f"CREATE TABLE {namespace}.openswarm_model_runs (run_id text, marker text)")
    await db.execute(f"INSERT INTO {namespace}.openswarm_model_runs VALUES ('run', 'unresolved')")
    await db.execute(f"CREATE TABLE {namespace}.openswarm_model_attempts (attempt_id text, state text)")
    await db.execute(f"INSERT INTO {namespace}.openswarm_model_attempts VALUES ('interrupted', 'forwarded')")
    with pytest.raises(ValueError, match="fresh model database"):
        await ledger(dsn)
    with pytest.raises(ValueError, match="historical runs were not migrated"):
        await PostgresLedger.install_schema(dsn)
    # Native bootstrap executes the exported schema through psql, not install_schema().
    with pytest.raises(psycopg.errors.RaiseException, match="fresh model database"):
        await db.execute(SCHEMA)
    cursor = await db.execute("SELECT count(*) FROM openswarm_usage_v2.openswarm_model_runs")
    assert await cursor.fetchone() == (0,)
    cursor = await db.execute(f"SELECT * FROM {namespace}.openswarm_model_runs")
    assert await cursor.fetchall() == [("run", "unresolved")]
    cursor = await db.execute(f"SELECT * FROM {namespace}.openswarm_model_attempts")
    assert await cursor.fetchall() == [("interrupted", "forwarded")]


@pytest.mark.parametrize("run_cap,agent_cap,second", [(1, 1000, "box/b"), (1000, 1, "box/a")])
async def test_atomic_run_and_agent_attempt_caps_with_concurrent_admission(database, run_cap, agent_cap, second):
    store = await ledger(database[0], max_attempts=run_cap, agent_limit=agent_cap)
    try:
        outcomes = await asyncio.gather(admit(store, "one"), admit(store, "two", agent=second),
                                        return_exceptions=True)
        assert sum(isinstance(o, AdmissionExceeded) for o in outcomes) == 1
        evidence = await store.evidence()
        assert evidence["pending"] == 1 and len(evidence["attempts"]) == 1
    finally:
        await store.close()


def usage_evidence(count=10):
    observation = {"status": 200, "complete": True, "bounded": True, "model": "mock",
                   "usage": {"input_tokens": count, "output_tokens": 5}}
    records = [{"request_id": "native-call", "status": "success", "model": "mock",
                "prompt_tokens": count, "completion_tokens": 5}]
    return observation, records


@pytest.mark.parametrize("count", [0, 10])
def test_native_usage_reconciles_known_zero_and_nonzero_counts(count):
    observation, records = usage_evidence(count)
    assert usage_matches(observation, records)


@pytest.mark.parametrize("change", [
    lambda observation, records: observation.update(complete=False),
    lambda observation, records: observation.update(bounded=False),
    lambda observation, records: observation.update(status=200.0),
    lambda observation, records: observation.update(status=500),
    lambda observation, records: observation.update(usage=None),
    lambda observation, records: observation["usage"].update(input_tokens="10"),
    lambda observation, records: records.clear(),
    lambda observation, records: records.append(copy.deepcopy(records[0])),
    lambda observation, records: records[0].update(model="different"),
    lambda observation, records: records[0].update(status="failure"),
    lambda observation, records: records[0].update(prompt_tokens=True),
    lambda observation, records: records[0].update(prompt_tokens="10"),
    lambda observation, records: records[0].update(prompt_tokens=-1),
    lambda observation, records: records[0].update(completion_tokens=6),
])
def test_native_usage_never_invents_missing_or_contradictory_completion(change):
    observation, records = usage_evidence()
    change(observation, records)
    assert not usage_matches(observation, records)


async def test_single_owner_restart_keeps_uncertain_dispatch_unknown(database):
    store = await ledger(database[0], 2000)
    await admit(store, "before")
    await admit(store, "during")
    await store.forwarded("during")
    with pytest.raises(AccountingUnavailable, match="another"):
        await ledger(database[0], 2000)
    await store.close()
    recovered = await ledger(database[0], 2000)
    try:
        evidence = await recovered.evidence()
        records = {r["attempt_id"]: r for r in evidence["attempts"]}
        assert records["before"]["kind"] == "not_forwarded"
        assert records["during"]["observation"] is None
        assert records["during"]["kind"] == "usage_unknown"
        assert evidence["pending"] == 0 and evidence["run"]["blocked"]
        assert not evidence["reconciled"]
        with pytest.raises(AdmissionExceeded):
            await admit(recovered, "later")
    finally:
        await recovered.close()


async def test_duplicate_settlement_is_exactly_once_and_conflict_fails(database):
    store = await ledger(database[0])
    try:
        await admit(store, "one")
        await store.forwarded("one")
        kwargs = dict(kind="usage_unknown", reason="missing_usage", proxy_records=[])
        await store.settle("one", **kwargs)
        await store.settle("one", **kwargs)
        with pytest.raises(ValueError, match="conflicting"):
            await store.settle("one", **{**kwargs, "reason": "different"})
        evidence = await store.evidence()
        assert evidence["pending"] == 0 and len(evidence["attempts"]) == 1
        assert evidence["run"]["blocked"]  # Unknown completion prevents future dispatch.
    finally:
        await store.close()


async def test_db_connection_loss_prevents_future_dispatch(database):
    store = await ledger(database[0])
    await store.connection.close()
    with pytest.raises(AccountingUnavailable):
        await admit(store, "no-call")


async def test_restart_preserves_native_usage_without_inventing_a_response(database):
    store = await ledger(database[0], 2000)
    await admit(store, "during")
    await store.forwarded("during")
    await database[1].execute('INSERT INTO "LiteLLM_SpendLogs" VALUES '
                              "('native','during','hash',10,5,'mock','success')")
    await store.close()
    recovered = await ledger(database[0], 2000)
    try:
        evidence = await recovered.evidence()
        assert evidence["run"]["blocked"] and not evidence["reconciled"]
        assert evidence["attempts"][0]["proxy_records"][0]["prompt_tokens"] == 10
        assert evidence["attempts"][0]["observation"] is None
    finally:
        await recovered.close()


@pytest.mark.parametrize("mode", ["normal", "disconnect", "cancel_before_headers", "unknown", "zero_usage", "refused", "wrong_key", "duplicate"])
async def test_bounded_stream_drain_joins_native_usage_or_remains_unknown(database, mode):
    dsn, db = database
    store = await ledger(dsn)
    key = "sk-mock-only"
    reached = asyncio.Event()
    release = asyncio.Event()

    async def provider(request):
        reached.set()
        if mode == "refused":
            await db.execute('INSERT INTO "LiteLLM_SpendLogs" VALUES(%s,%s,%s,0,0,\'mock\',\'failure\')',
                             (str(uuid.uuid4()), request.headers["x-litellm-call-id"],
                              hashlib.sha256(key.encode()).hexdigest()))
            return web.json_response({"error": {"type": "provider_error"}}, status=500)
        if mode == "cancel_before_headers":
            await release.wait()
        response = web.StreamResponse(headers={"Content-Type": "text/event-stream"})
        await response.prepare(request)
        await response.write(b'data: {"type":"response.created"}\n\n')
        await asyncio.sleep(0.05)
        if mode != "unknown":
            payload = {"type": "response.completed", "response": {"model": "mock",
                       "usage": {"input_tokens": 0 if mode == "zero_usage" else 10, "output_tokens": 5}}}
            await response.write(("data: " + json.dumps(payload) + "\n\n").encode())
            await db.execute('INSERT INTO "LiteLLM_SpendLogs" VALUES(%s,%s,%s,%s,5,\'mock\',\'success\')',
                             (str(uuid.uuid4()), request.headers["x-litellm-call-id"],
                              "wrong" if mode == "wrong_key" else hashlib.sha256(key.encode()).hexdigest(),
                              0 if mode == "zero_usage" else 10))
            if mode == "duplicate":
                await db.execute('INSERT INTO "LiteLLM_SpendLogs" VALUES(%s,%s,%s,10,5,\'mock\',\'success\')',
                                 (str(uuid.uuid4()), request.headers["x-litellm-call-id"],
                                  hashlib.sha256(key.encode()).hexdigest()))
        await response.write_eof()
        return response

    app = web.Application()
    app.router.add_post("/v1/responses", provider)
    runner = web.AppRunner(app)
    await runner.setup()
    await web.TCPSite(runner, "127.0.0.1", 0).start()
    policy = ModelPolicy("mock", ("mock",), input_token_limit=2000, max_input_bytes=1000,
                         output_token_limit=100)
    service = ModelService(store, policy, f"http://127.0.0.1:{runner.addresses[0][1]}",
                           {"box/a": key}, accounting_timeout=0.2)
    try:
        if mode == "cancel_before_headers":
            consumer = asyncio.create_task(service.responses("box/a", {"input": "hi", "stream": True}))
            await reached.wait()
            consumer.cancel()
            with pytest.raises(asyncio.CancelledError):
                await consumer
            release.set()
        else:
            response = await service.responses("box/a", {"input": "hi", "stream": True})
            if mode == "disconnect":
                await response.aclose()
            elif mode == "unknown":
                with pytest.raises(ModelTransportError):
                    async for _ in response:
                        pass
            else:
                async for _ in response:
                    pass
        evidence = await service.close()
        attempt = evidence["attempts"][0]
        assert attempt["state"] == "terminal"
        if mode in ("unknown", "refused", "wrong_key", "duplicate"):
            assert attempt["kind"] == "usage_unknown"
            assert not evidence["reconciled"]
        else:
            assert attempt["kind"] == "usage_verified"
            expected = 0 if mode == "zero_usage" else 10
            assert attempt["observation"]["usage"] == {"input_tokens": expected, "output_tokens": 5}
            assert attempt["proxy_records"][0]["prompt_tokens"] == expected
            assert evidence["reconciled"]
    finally:
        await service.close()
        await store.close()
        await runner.cleanup()


@pytest.mark.parametrize("mode", ["complete", "missing_usage"])
async def test_http_edge_broker_composes_identity_raw_usage_and_unknown_completion(database, mode):
    """Real TCP edge/service/PostgreSQL; synthetic proxy logs, not LiteLLM or VM isolation."""
    dsn, db = database
    key = "sk-local-edge-a"
    key_hash = hashlib.sha256(key.encode()).hexdigest()
    native_calls = []

    async def provider(request):
        body = await request.json()
        attempt = request.headers["x-litellm-call-id"]
        assert request.headers["Authorization"] == "Bearer " + key
        assert "x-agent-id" not in request.headers and "client_metadata" not in body
        assert body["prompt_cache_key"] == hashlib.sha256(b"edge-run/box/a").hexdigest()
        native_calls.append(attempt)
        await db.execute(
            'INSERT INTO "LiteLLM_SpendLogs" VALUES(%s,%s,%s,10,5,\'mock\',\'success\')',
            (str(uuid.uuid4()), attempt, key_hash),
        )
        value = {"model": "mock", "output": []}
        if mode == "complete":
            value["usage"] = {"input_tokens": 10, "output_tokens": 5}
        return web.json_response(value)

    async with AsyncExitStack() as cleanup:
        app = web.Application()
        app.router.add_post("/v1/responses", provider)
        runner = web.AppRunner(app, access_log=None)
        await runner.setup()
        cleanup.push_async_callback(runner.cleanup)
        await web.TCPSite(runner, "127.0.0.1", 0).start()
        policy = ModelPolicy("mock", ("mock",))
        store = await PostgresLedger.open(dsn, "edge-run", {"box/a": 4, "box/b": 4},
                                           policy_hash=policy.digest)
        cleanup.push_async_callback(store.close)
        service = ModelService(store, policy, f"http://127.0.0.1:{runner.addresses[0][1]}",
                               {"box/a": key, "box/b": "sk-local-edge-b"},
                               request_timeout=2, accounting_timeout=0.5)
        cleanup.push_async_callback(service.close)
        edge = Edge(None, Identity({"127.0.0.1": "box/a"}))
        ModelGateway(service).mount(edge)
        await edge.start()
        cleanup.push_async_callback(edge.stop)
        client = await cleanup.enter_async_context(aiohttp.ClientSession(
            timeout=aiohttp.ClientTimeout(total=5), trust_env=False))
        url = edge.url + "/v1/responses"

        for headers, body, status in (
            ({"x-agent-id": "box/b"}, {"input": "hello"}, 403),
            ({"Authorization": "Bearer sk-local-edge-b"}, {"input": "hello"}, 403),
            ({}, {"input": "hello", "agent": "box/b"}, 400),
        ):
            async with client.post(url, json=body, headers=headers) as response:
                assert response.status == status
                await response.read()
        assert native_calls == [] and (await store.evidence())["attempts"] == []

        async with client.post(url, json={"input": "hello", "client_metadata": {"agent": "box/b"},
                                         "prompt_cache_key": "forged-shared-cache"},
                               headers={"Authorization": "Bearer " + GUEST_PLACEHOLDER}) as response:
            assert response.status == 200
            if mode == "complete":
                assert (await response.json())["usage"] == {"input_tokens": 10, "output_tokens": 5}
            else:
                # Headers were sent before the invalid response was parsed. The edge must abort
                # the incomplete body, never append an invented successful response.
                with pytest.raises(aiohttp.ClientPayloadError):
                    await response.read()
        async with asyncio.timeout(5):
            while service.tasks:
                await asyncio.sleep(0.001)
        evidence = await store.evidence()
        assert evidence["schema"] == "openswarm.model-usage.v2" and evidence["pending"] == 0
        assert len(native_calls) == len(evidence["attempts"]) == 1
        attempt = evidence["attempts"][0]
        assert attempt["agent"] == "box/a" and attempt["key_hash"] == key_hash
        assert attempt["attempt_id"] == native_calls[0] and attempt["state"] == "terminal"
        assert attempt["proxy_records"][0]["prompt_tokens"] == 10
        assert attempt["proxy_records"][0]["completion_tokens"] == 5
        if mode == "complete":
            assert attempt["kind"] == "usage_verified" and evidence["reconciled"]
            assert attempt["observation"]["usage"] == {"input_tokens": 10, "output_tokens": 5}
            assert not evidence["run"]["blocked"]
        else:
            assert attempt["kind"] == "usage_unknown" and not evidence["reconciled"]
            assert attempt["observation"]["usage"] is None and evidence["run"]["blocked"]
            async with client.post(url, json={"input": "must not dispatch"}) as response:
                assert response.status == 503
                await response.read()
            assert len(native_calls) == 1 and len((await store.evidence())["attempts"]) == 1
