"""Cancellation-safe, bounded Responses transport to an actual LiteLLM proxy."""

from __future__ import annotations

import asyncio
import hashlib
import ipaddress
import math
import re
import time
import uuid
from urllib.parse import urlsplit

import aiohttp

from ..guest_executor import _drain
from ..journal import encode
from ..replay import _decode
from .accounting import AccountingUnavailable, AdmissionExceeded, usage_matches
from .policy import ModelPolicy


class ModelTransportError(RuntimeError):
    pass


class ModelResponse:
    """Consumer must call aclose() on disconnect; the owned pump keeps draining."""

    def __init__(self, attempt_id):
        self.attempt_id = attempt_id
        self.status = None
        self.content_type = None
        self.ready = asyncio.get_running_loop().create_future()
        self.queue = asyncio.Queue(maxsize=8)
        self.gone = asyncio.Event()
        self.done = asyncio.Event()
        self.error = None

    def __aiter__(self):
        return self

    async def __anext__(self):
        if self.gone.is_set():
            raise StopAsyncIteration
        while True:
            if not self.queue.empty():
                return self.queue.get_nowait()
            if self.done.is_set():
                if self.error:
                    raise ModelTransportError(self.error)
                raise StopAsyncIteration
            getter = asyncio.create_task(self.queue.get())
            finished = asyncio.create_task(self.done.wait())
            try:
                await asyncio.wait((getter, finished), return_when=asyncio.FIRST_COMPLETED)
                if getter.done():
                    return getter.result()
            finally:
                getter.cancel()
                finished.cancel()
                await asyncio.gather(getter, finished, return_exceptions=True)

    async def aclose(self):
        self.gone.set()
        while not self.queue.empty():
            self.queue.get_nowait()

    async def send(self, chunk):
        if self.gone.is_set():
            return
        # A stalled consumer cannot block usage collection or hold unbounded RAM.
        try:
            async with asyncio.timeout(1):
                await self.queue.put(chunk)
        except TimeoutError:
            await self.aclose()


class _ResponseUsage:
    def __init__(self, streaming):
        self.streaming = streaming
        self.buffer = bytearray()
        self.data = []
        self.response = None

    def feed(self, chunk):
        events = []
        self.buffer.extend(chunk)
        if not self.streaming:
            return events
        while b"\n" in self.buffer:
            line, _, remaining = self.buffer.partition(b"\n")
            self.buffer = bytearray(remaining)
            line = line.rstrip(b"\r")
            if not line:
                event = self._event()
                if event is not None:
                    events.append(event)
            elif line.startswith(b"data:"):
                self.data.append(line[5:].lstrip(b" "))
            if sum(map(len, self.data)) > 1 << 20:
                raise ValueError("SSE event exceeds its bound")
        if len(self.buffer) > 1 << 20:
            raise ValueError("SSE line exceeds its bound")
        return events

    def _event(self):
        if self.data:
            raw = b"\n".join(self.data)
            self.data.clear()
            if raw != b"[DONE]":
                event = _decode(raw.decode())
                if not isinstance(event, dict):
                    raise ValueError("invalid response event")
                kind = event.get("type")
                if not isinstance(kind, str) or not re.fullmatch(r"[a-z0-9_.]{1,128}", kind):
                    raise ValueError("invalid response event type")
                if event.get("type") in ("response.completed", "response.incomplete", "response.failed"):
                    if self.response is not None:
                        raise ValueError("duplicate terminal response")
                    self.response = event.get("response")
                # Error diagnostics may contain upstream credentials or routing
                # details. They are not model text and never cross to a guest.
                if event.get("type") == "error":
                    event = {"type": "error", "message": "model upstream failed",
                             "code": "upstream_error"}
                elif event.get("error") is not None:
                    event["error"] = {"message": "model upstream failed", "code": "upstream_error"}
                response = event.get("response")
                if isinstance(response, dict) and response.get("error") is not None:
                    response["error"] = {"message": "model upstream failed", "code": "upstream_error"}
                return (b"event: " + kind.encode() + b"\ndata: "
                        + encode(event).rstrip(b"\n") + b"\n\n")
            return b"data: [DONE]\n\n"

    def finish(self):
        if self.streaming:
            if self.buffer or self.data:
                raise ValueError("truncated SSE event")
        else:
            self.response = _decode(self.buffer.decode())
        if not isinstance(self.response, dict):
            raise ValueError("terminal response is missing")
        return self.response


class ModelService:
    def __init__(self, ledger, policy: ModelPolicy, proxy_url: str, virtual_keys: dict[str, str], *,
                 request_timeout: float = 60, accounting_timeout: float = 10,
                 max_parallel: int = 8, per_agent_parallel: int = 2):
        parsed = urlsplit(proxy_url)
        if (parsed.scheme != "http" or not parsed.hostname or parsed.username or parsed.password
                or parsed.query or parsed.fragment or parsed.path not in ("", "/")):
            raise ValueError("proxy must be a private, explicit HTTP origin")
        try:
            address = ipaddress.ip_address(parsed.hostname)
        except ValueError:
            raise ValueError("use a pinned proxy IP, not guest-controlled DNS") from None
        if (address.is_link_local or address.is_multicast or address.is_unspecified
                or not (address.is_loopback or address.is_private)):
            raise ValueError("proxy must be on a private service network")
        for value in (request_timeout, accounting_timeout):
            if not math.isfinite(value) or not 0 < value <= 120:
                raise ValueError("invalid model timeout")
        if not 1 <= per_agent_parallel <= max_parallel <= 128:
            raise ValueError("invalid parallel model limit")
        if (not virtual_keys or len(virtual_keys) > 1000
                or any(not isinstance(k, str) or not k.startswith("sk-")
                       for k in virtual_keys.values())
                or len(set(virtual_keys.values())) != len(virtual_keys)):
            raise ValueError("provide provisioned, host-only virtual keys")
        self.ledger, self.policy = ledger, policy
        self.proxy_url = proxy_url.rstrip("/")
        self._virtual_keys = dict(virtual_keys)
        self.request_timeout, self.accounting_timeout = request_timeout, accounting_timeout
        self.max_parallel, self.per_agent_parallel = max_parallel, per_agent_parallel
        self.tasks = {}
        self._slots = {}
        self._waiting = []
        self.admission = {"queued": 0, "peak_waiting": 0, "peak_active": 0,
                          "queue_refused": 0, "queue_timeout": 0, "admission_refused": 0}
        self.failed = False
        self.closed = False
        self._close_task = None
        self.session = aiohttp.ClientSession(
            timeout=aiohttp.ClientTimeout(total=request_timeout, connect=5),
            connector=aiohttp.TCPConnector(limit=max_parallel),
            trust_env=False, auto_decompress=False,
        )

    async def responses(self, agent: str, body: dict) -> ModelResponse:
        if self.closed or self.failed or self.ledger.failed:
            raise AccountingUnavailable("model service is closed or held")
        if agent not in self._virtual_keys:
            raise PermissionError("unknown model agent")
        prepared = self.policy.prepare(body)
        prepared["prompt_cache_key"] = hashlib.sha256(
            f"{self.ledger.run_id}/{agent}".encode()).hexdigest()
        await self._acquire(agent)
        if self.closed or self.failed or self.ledger.failed:
            self._release(agent)
            raise AccountingUnavailable("model service is closed or held")
        response = ModelResponse(str(uuid.uuid4()))
        task = asyncio.create_task(self._pump(agent, prepared, response))
        self.tasks[task] = (agent, response)
        task.add_done_callback(self._finished)
        try:
            await asyncio.shield(response.ready)
            return response
        except BaseException:
            await response.aclose()
            # Retrieve a future failure even if the consumer left before headers.
            response.ready.add_done_callback(lambda f: f.exception() if not f.cancelled() else None)
            raise

    def _finished(self, task):
        agent, _ = self.tasks.pop(task)
        if task.cancelled() or task.exception() is not None:
            self.failed = True
        self._release(agent)

    def _available(self, agent):
        return sum(self._slots.values()) < self.max_parallel \
            and self._slots.get(agent, 0) < self.per_agent_parallel

    def _grant(self, agent):
        self._slots[agent] = self._slots.get(agent, 0) + 1
        self.admission["peak_active"] = max(self.admission["peak_active"], sum(self._slots.values()))

    def _release(self, agent):
        self._slots[agent] -= 1
        if not self._slots[agent]:
            del self._slots[agent]
        self._wake_waiters()

    def _wake_waiters(self):
        for agent, ready in tuple(self._waiting):
            if ready.done():
                self._waiting.remove((agent, ready))
            elif self.closed or self.failed or self.ledger.failed:
                self._waiting.remove((agent, ready))
                ready.set_exception(AccountingUnavailable("model service is closed or held"))
            elif self._available(agent):
                self._waiting.remove((agent, ready))
                self._grant(agent)
                ready.set_result(None)

    async def _acquire(self, agent):
        # Clients can start the next turn as soon as they receive a terminal SSE
        # event, before the preceding request's usage log has settled. Retain
        # those accounting tasks, and bound waiting before any new reservation
        # or upstream dispatch. One queued call per agent prevents queue capture.
        if not self._waiting and self._available(agent):
            self._grant(agent)
            return
        if len(self._waiting) >= 128 or any(owner == agent for owner, _ in self._waiting):
            self.admission["queue_refused"] += 1
            raise AdmissionExceeded("model admission queue limit exceeded")
        ready = asyncio.get_running_loop().create_future()
        self._waiting.append((agent, ready))
        self.admission["queued"] += 1
        self.admission["peak_waiting"] = max(self.admission["peak_waiting"], len(self._waiting))
        self._wake_waiters()
        try:
            async with asyncio.timeout(self.request_timeout + self.accounting_timeout):
                await asyncio.shield(ready)
        except BaseException as error:
            if ready.done() and not ready.cancelled() and ready.exception() is None:
                self._release(agent)  # Cancellation raced an already granted slot.
            if isinstance(error, TimeoutError):
                self.admission["queue_timeout"] += 1
                raise AdmissionExceeded("model admission wait exceeded its deadline") from error
            raise
        finally:
            if (agent, ready) in self._waiting:
                self._waiting.remove((agent, ready))
            if not ready.done():
                ready.cancel()

    async def _pump(self, agent, body, output):
        attempt = output.attempt_id
        key = self._virtual_keys[agent]
        key_hash = hashlib.sha256(key.encode()).hexdigest()
        admitted = False
        forwarded = False
        status = None
        observation = {"status": None, "usage": None, "bounded": False, "complete": False}
        parser = _ResponseUsage(body.get("stream", False))
        failure = None
        try:
            await self.ledger.admit(attempt, agent, key_hash=key_hash,
                                      policy_hash=self.policy.digest,
                                      body_hash=hashlib.sha256(encode(body)).hexdigest())
            admitted = True
            # No awaits that can cause guest cancellation to propagate enter this
            # task: it is owned by the service, not by the HTTP handler.
            await self.ledger.forwarded(attempt)
            forwarded = True
            async with self.session.post(
                self.proxy_url + "/v1/responses", data=encode(body), allow_redirects=False,
                headers={"Authorization": f"Bearer {key}", "Content-Type": "application/json",
                         "Accept-Encoding": "identity", "x-litellm-call-id": attempt},
            ) as upstream:
                status = upstream.status
                output.status = status
                output.content_type = upstream.content_type
                if upstream.headers.get("Content-Encoding", "identity") != "identity":
                    raise ValueError("compressed proxy responses are disabled")
                if upstream.content_type not in ("application/json", "text/event-stream"):
                    raise ValueError("unexpected proxy content type")
                parser.streaming = upstream.content_type == "text/event-stream"
                output.ready.set_result(None)
                received = 0
                async for chunk in upstream.content.iter_chunked(16384):
                    received += len(chunk)
                    if received > self.policy.max_response_bytes:
                        raise ValueError("proxy response exceeds the byte cap")
                    events = parser.feed(chunk)
                    if status < 400:
                        for event in events:
                            await output.send(event)
                value = parser.finish()
                observation["complete"] = True
                if status < 400:
                    usage, bounded = self.policy.usage(value, body["max_output_tokens"])
                    observation.update(usage=usage, bounded=bounded, model=value["model"])
                    if not parser.streaming:
                        payload = encode(value)
                        for offset in range(0, len(payload), 16384):
                            await output.send(payload[offset:offset + 16384])
                else:
                    observation["refusal"] = True
                    await output.send(encode({"error": {"message": "model proxy refused the request",
                                                        "type": "upstream_error", "code": status}}))
        except (AdmissionExceeded, PermissionError, ValueError) as exc:
            if isinstance(exc, AdmissionExceeded):
                self.admission["admission_refused"] += 1
            failure = exc
        except asyncio.CancelledError:
            failure = ModelTransportError("model transport interrupted")
        except Exception:
            failure = ModelTransportError("model transport or accounting failed")
        finally:
            observation.update(status=status, client_gone=output.gone.is_set())
            if admitted:
                try:
                    if forwarded:
                        await self.ledger.response(attempt, observation)
                        await self._settle(attempt, key_hash, observation)
                    else:
                        await self.ledger.settle(attempt, kind="not_forwarded",
                                                 reason="admission_failed", proxy_records=[])
                except Exception:
                    self.failed = True
                    failure = AccountingUnavailable("model accounting is incomplete")
            if failure:
                output.error = "model response or accounting is incomplete"
            if not output.ready.done():
                output.ready.set_exception(failure or ModelTransportError("missing proxy response"))
            output.done.set()

    async def _settle(self, attempt, key_hash, observation):
        deadline = time.monotonic() + self.accounting_timeout
        records = []
        while time.monotonic() < deadline:
            records = await self.ledger.proxy_usage(attempt, key_hash)
            if records:
                break
            await asyncio.sleep(min(0.1, max(0, deadline - time.monotonic())))
        if usage_matches(observation, records):
            await self.ledger.settle(
                attempt, kind="usage_verified", reason="usage_and_proxy_record", proxy_records=records,
            )
        else:
            # A missing or contradictory native record cannot establish completion.
            # Keep the attempt explicitly unknown and stop further dispatch.
            await self.ledger.settle(
                attempt, kind="usage_unknown", reason="usage_or_proxy_log_unresolved",
                proxy_records=records,
            )
            self.failed = True

    async def close(self):
        self.closed = True
        self._wake_waiters()
        if self._close_task is None:
            self._close_task = asyncio.create_task(self._close())
        try:
            return await asyncio.shield(self._close_task)
        except asyncio.CancelledError:
            # A shutdown caller does not own upstream requests or their durable
            # attempt records. Finish the retained drain before propagating loss.
            await _drain(self._close_task)
            raise

    async def _close(self):
        try:
            await asyncio.gather(*tuple(self.tasks), return_exceptions=True)
            return await self.ledger.evidence()
        finally:
            await self.session.close()
