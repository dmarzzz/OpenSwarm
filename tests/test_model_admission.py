"""Real local HTTP transport with a delayed synthetic accounting contract."""
import asyncio
from types import SimpleNamespace

from aiohttp import web
import pytest

from openswarm.models.accounting import AccountingUnavailable, AdmissionExceeded, PostgresLedger
from openswarm.models.policy import ModelPolicy
from openswarm.models.service import ModelService


def service(agents=1, *, parallel=1, timeout=2, url="http://127.0.0.1:1", ledger=None):
    return ModelService(ledger or SimpleNamespace(run_id="admission", failed=False),
                        ModelPolicy("mock", ("mock",)), url,
                        {f"box/a{i}": f"sk-local-{i}" for i in range(agents)},
                        max_parallel=parallel, per_agent_parallel=min(2, parallel),
                        request_timeout=timeout, accounting_timeout=timeout)


async def wait_until(predicate):
    async with asyncio.timeout(3):
        while not predicate():
            await asyncio.sleep(.001)


async def test_fifty_sequential_clients_wait_for_prior_accounting_without_false_refusal():
    release = asyncio.Event()

    class Ledger:
        run_id, failed = "fifty", False

        def __init__(self):
            self.admitted, self.settled = set(), set()

        async def admit(self, attempt, *args, **kwargs):
            self.admitted.add(attempt)

        async def forwarded(self, attempt):
            pass

        async def response(self, attempt, observation):
            pass

        async def proxy_usage(self, attempt, key_hash):
            await release.wait()
            return [{"status": "success", "model": "mock", "prompt_tokens": 10, "completion_tokens": 5}]

        async def settle(self, attempt, **kwargs):
            assert kwargs["kind"] == "usage_verified"
            self.settled.add(attempt)

        async def evidence(self):
            return {"reconciled": self.admitted == self.settled}

    async def provider(request):
        return web.Response(content_type="text/event-stream", body=(
            b'data: {"type":"response.completed","response":{"model":"mock",'
            b'"usage":{"input_tokens":10,"output_tokens":5}}}\n\n'))

    app = web.Application()
    app.router.add_post("/v1/responses", provider)
    runner = web.AppRunner(app)
    await runner.setup()
    await web.TCPSite(runner, "127.0.0.1", 0).start()
    ledger = Ledger()
    gateway = service(50, parallel=50, url=f"http://127.0.0.1:{runner.addresses[0][1]}", ledger=ledger)

    async def participant(i):
        for _ in range(3):
            response = await gateway.responses(f"box/a{i}", {"input": "hi", "stream": True})
            async for chunk in response:
                if b'"response.completed"' in chunk:
                    break  # Real clients can stop before the accounting task ends.
            await response.aclose()

    clients = [asyncio.create_task(participant(i)) for i in range(50)]
    try:
        await wait_until(lambda: len(gateway._waiting) == 50)
        assert len(ledger.admitted) == 50  # Queued requests have no admission/dispatch.
        release.set()
        await asyncio.gather(*clients)
        assert (await gateway.close())["reconciled"]
        assert len(ledger.admitted) == len(ledger.settled) == 150
        assert gateway.admission["peak_active"] == 50
        assert gateway.admission["queued"] >= 50
        assert gateway.admission["queue_refused"] == gateway.admission["queue_timeout"] == 0
        assert not gateway._slots and not gateway._waiting
    finally:
        release.set()
        await asyncio.gather(*clients, return_exceptions=True)
        await gateway.close()
        await runner.cleanup()


@pytest.mark.parametrize("mode", ["cancel", "grant_cancel", "close", "timeout"])
async def test_queued_call_cannot_leak_a_slot_or_dispatch_after_shutdown(mode):
    gateway = service(2, timeout=.02 if mode == "timeout" else 2)
    await gateway._acquire("box/a0")
    waiting = asyncio.create_task(gateway._acquire("box/a1"))
    try:
        await wait_until(lambda: len(gateway._waiting) == 1)
        with pytest.raises(AdmissionExceeded, match="queue limit"):
            await gateway._acquire("box/a1")
        if mode in {"cancel", "grant_cancel"}:
            if mode == "grant_cancel":
                gateway._release("box/a0")
            waiting.cancel()
            with pytest.raises(asyncio.CancelledError):
                await waiting
        elif mode == "close":
            gateway.closed = True
            gateway._wake_waiters()
            with pytest.raises(AccountingUnavailable):
                await waiting
        else:
            with pytest.raises(AdmissionExceeded, match="deadline"):
                await waiting
        assert not gateway._waiting
        if mode != "grant_cancel":
            gateway._release("box/a0")
        assert not gateway._slots
    finally:
        await gateway.session.close()


async def test_cancelled_close_drains_owned_pump_and_reuses_final_evidence():
    release = asyncio.Event()

    async def evidence():
        return {"reconciled": True}

    gateway = service(ledger=SimpleNamespace(run_id="close", failed=False, evidence=evidence))
    pump = asyncio.create_task(release.wait())
    gateway._grant("box/a0")
    gateway.tasks[pump] = ("box/a0", None)
    pump.add_done_callback(gateway._finished)
    closing = asyncio.create_task(gateway.close())
    try:
        await wait_until(lambda: gateway.closed)
        closing.cancel()
        await asyncio.sleep(.01)
        closing.cancel()
        await asyncio.sleep(.01)
        assert not pump.cancelled() and not closing.done() and not gateway.session.closed
        release.set()
        with pytest.raises(asyncio.CancelledError):
            await closing
        assert pump.done() and not pump.cancelled() and gateway.session.closed
        assert await gateway.close() == {"reconciled": True}
    finally:
        release.set()
        await asyncio.gather(closing, return_exceptions=True)
        await gateway.close()


async def test_accounting_deadline_includes_wait_for_shared_connection(monkeypatch):
    monkeypatch.setattr("openswarm.models.accounting.TRANSACTION_SECONDS", .02)
    ledger = PostgresLedger(SimpleNamespace(closed=False), "blocked")
    await ledger.lock.acquire()
    try:
        with pytest.raises(TimeoutError):
            async with ledger._transaction():
                pytest.fail("connection lock was not acquired")
        assert ledger.failed and ledger.lock.locked()
    finally:
        ledger.lock.release()
