"""Async client for the credential-free guest edge and trusted local rehearsal."""

from __future__ import annotations

import json

from aiohttp import ClientSession, ClientTimeout


class WorldClient:
    def __init__(self, url: str, *, rehearsal_token: str | None = None):
        self.url = url.rstrip("/")
        self.headers = {"Authorization": f"Bearer {rehearsal_token}"} if rehearsal_token else {}
        self.session: ClientSession | None = None

    async def __aenter__(self):
        self.session = ClientSession(headers=self.headers, timeout=ClientTimeout(total=30),
                                     trust_env=False)
        return self

    async def __aexit__(self, *_):
        await self.session.close()

    async def request(self, method, path, **kwargs):
        async with self.session.request(method, self.url + path, allow_redirects=False, **kwargs) as r:
            r.raise_for_status()
            raw = bytearray()
            async for block in r.content.iter_chunked(65536):
                raw.extend(block)
                if len(raw) > 1 << 20:
                    raise ValueError("edge response exceeds client byte cap")
            return json.loads(raw)

    async def view(self):
        return await self.request("GET", "/view")

    async def act(self, body: dict):
        return await self.request("POST", "/act", json=body)

    async def wait(self, since: int, *, topics=("mine", "market", "closed"), timeout=8):
        return await self.request("GET", "/wait", params={
            "since": str(since), "on": ",".join(topics), "timeout": str(timeout),
        })
