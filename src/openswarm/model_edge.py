"""Responses endpoint at the existing guest edge; provider keys stay upstream."""
from __future__ import annotations

import asyncio

from aiohttp import web

from .edge import AGENT
from .models.accounting import AccountingUnavailable, AdmissionExceeded
from .models.service import ModelTransportError
from .replay import _decode


class ModelGateway:
    def __init__(self, service):
        self.service = service
        self.timeout = service.request_timeout + service.accounting_timeout + 5

    def mount(self, edge):
        if edge.model_gateway is not None:
            raise ValueError("the edge already has a model gateway")
        edge.model_gateway = self
        edge.app.router.add_post("/v1/responses", self.responses)
        return self

    async def responses(self, request):
        call, response = None, None
        try:
            async with asyncio.timeout(self.timeout):
                if request.query_string or request.content_type != "application/json" \
                        or request.headers.get("Content-Encoding", "identity") != "identity":
                    raise ValueError("model requests require uncompressed application/json without query parameters")
                limit = self.service.policy.max_input_bytes
                if request.content_length is not None and request.content_length > limit:
                    return web.json_response({"error": "model request exceeds byte limit"}, status=413)
                raw = bytearray()
                async with asyncio.timeout(5):
                    async for chunk in request.content.iter_chunked(8192):
                        raw.extend(chunk)
                        if len(raw) > limit:
                            return web.json_response({"error": "model request exceeds byte limit"}, status=413)
                body = _decode(raw.decode())
                # The service accepts only identity assigned by the existing
                # socket guard. No guest headers or routing fields are forwarded.
                call = await self.service.responses(request[AGENT], body)
                if call.content_type not in {"application/json", "text/event-stream"} \
                        or type(call.status) is not int or not 200 <= call.status <= 599:
                    raise ModelTransportError("invalid model response metadata")
                response = web.StreamResponse(status=call.status, headers={
                    "Content-Type": call.content_type, "Cache-Control": "no-store",
                })
                await response.prepare(request)
                async for chunk in call:
                    await response.write(chunk)
                await response.write_eof()
                return response
        except (ValueError, PermissionError, AdmissionExceeded, AccountingUnavailable,
                ModelTransportError, OSError, TimeoutError) as error:
            if response is not None and response.prepared:
                # A partial SSE/JSON stream must terminate as incomplete; never
                # append an invented successful terminal or a second response.
                if request.transport is not None:
                    request.transport.abort()
                return response
            status = 400
            if isinstance(error, PermissionError):
                status = 403
            elif isinstance(error, AdmissionExceeded):
                status = 429
            elif isinstance(error, TimeoutError):
                status = 408
            elif isinstance(error, (AccountingUnavailable, ModelTransportError, OSError)):
                status = 503
            return web.json_response({"error": "model request refused or incomplete"}, status=status)
        finally:
            if call is not None:
                # Marks consumer loss. Its separate service-owned pump still
                # drains the provider and reconciles its Postgres attempt.
                await call.aclose()
