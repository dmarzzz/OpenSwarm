"""Trusted provisioning plane for narrowly scoped LiteLLM virtual keys."""

import asyncio
import hashlib
import re
import secrets

import aiohttp

from ..replay import _decode


async def _read_reply(response):
    raw = bytearray()
    while True:
        chunk = await response.content.read(65537 - len(raw))
        raw.extend(chunk)
        if len(raw) > 65536:
            raise RuntimeError('LiteLLM provisioning reply exceeds its bound')
        if not chunk:
            return bytes(raw)


class ProxyControl:
    """Keep the administrative credential out of ModelService and the guest edge.

    The caller supplies a trusted private proxy origin and owns secret storage.
    A provisioning error never returns a partially usable key set.
    """

    def __init__(self, origin: str, master_key: str):
        self.origin = origin.rstrip("/")
        self._master_key = master_key
        self._pending: dict[str, str] = {}

    @property
    def pending(self):
        """Caller-visible ownership survives a lost generate/rollback reply."""
        return self._pending.copy()

    async def _post(self, route, payload):
        async with aiohttp.ClientSession(timeout=aiohttp.ClientTimeout(total=10),
                                         trust_env=False) as session:
            async with session.post(self.origin + route, json=payload, allow_redirects=False,
                                    headers={"Authorization": "Bearer " + self._master_key}) as response:
                raw = await _read_reply(response)
                if response.status != 200:
                    # Do not echo upstream content: it can include credentials.
                    raise RuntimeError("LiteLLM provisioning failed")
                value = _decode(raw.decode())
                if not isinstance(value, dict):
                    raise RuntimeError("invalid LiteLLM provisioning reply")
                return value

    async def _key_absent(self, key):
        """Pinned LiteLLM 1.105.0 readback, never a plaintext key in a URL.

        GET /key/info queries the live table first, then the deleted archive.
        Only its exact not-found error or a bound archived/deleted row proves
        absence. A blocked, expired or active key still exists and is retained.
        """
        identity = hashlib.sha256(key.encode('utf-8')).hexdigest()
        try:
            async with aiohttp.ClientSession(timeout=aiohttp.ClientTimeout(total=10), trust_env=False) as session:
                async with session.get(self.origin + '/key/info', params={'key': identity},
                        allow_redirects=False, headers={'Authorization': 'Bearer ' + self._master_key}) as response:
                    raw = await _read_reply(response)
                    if response.status not in {200, 404}:
                        raise RuntimeError('LiteLLM virtual-key absence is unverified')
                    value = _decode(raw.decode())
                    if type(value) is not dict:
                        raise ValueError('invalid readback')
                    if response.status == 404:
                        error = value.get('error')
                        if type(error) is dict and error.get('type') == 'not_found_error' \
                                and error.get('param') == 'key' and error.get('code') in {404, '404'} \
                                and error.get('message') == 'Key not found in database':
                            return True
                        raise ValueError('unrecognized missing-key response')
                    if set(value) != {'key', 'info'} or value['key'] != identity or type(value['info']) is not dict:
                        raise ValueError('foreign key readback')
                    state = value['info'].get('status')
                    if state not in {'active', 'expired', 'revoked', 'deleted'}:
                        raise ValueError('unknown key state')
                    return state == 'deleted'
        except (aiohttp.ClientError, TimeoutError, ValueError, TypeError, UnicodeError):
            # Upstream bodies and network exception representations may contain
            # credentials. The ownership map is the retry mechanism, not logs.
            raise RuntimeError('LiteLLM virtual-key absence is unverified') from None

    async def _key_rejected(self, key):
        """A read-only request must fail credential lookup, not route policy.

        Database absence alone cannot rule out a stale worker auth cache after
        a partial delete. This never calls a provider: /key/info is a management
        read, and the virtual key appears only in its Authorization header.
        """
        identity = hashlib.sha256(key.encode('utf-8')).hexdigest()
        try:
            async with aiohttp.ClientSession(timeout=aiohttp.ClientTimeout(total=10), trust_env=False) as session:
                async with session.get(self.origin + '/key/info', params={'key': identity},
                        allow_redirects=False, headers={'Authorization': 'Bearer ' + key}) as response:
                    raw = await _read_reply(response)
                    value = _decode(raw.decode())
                    if type(value) is not dict:
                        return False
                    error = value.get('error')
                    return response.status == 401 and type(error) is dict \
                        and error.get('type') == 'token_not_found_in_db'
        except (aiohttp.ClientError, TimeoutError, ValueError, TypeError, UnicodeError):
            raise RuntimeError('LiteLLM virtual-key authentication rejection is unverified') from None

    async def provision(self, run_id, agents: list[str] | tuple[str, ...], model: str, *,
                        rpm=60, tpm=200000, max_parallel=2):
        if self._pending:
            raise RuntimeError("prior virtual key ownership is still active or unresolved")
        if (type(agents) not in (list, tuple) or not 1 <= len(agents) <= 1000
                or any(type(agent) is not str
                       or not re.fullmatch(r"[a-z0-9-]{1,40}/[a-z0-9-]{1,40}", agent) for agent in agents)
                or len(set(agents)) != len(agents)):
            raise ValueError("invalid model agent set")
        keys = {}
        try:
            for agent in agents:
                # Mint before the HTTP request so rollback can revoke even if
                # /key/generate committed but its response was lost.
                key = "sk-" + secrets.token_hex(32)
                keys[agent] = key
                self._pending[agent] = key
                reply = await self._post("/key/generate", {
                    "key": key, "key_alias": f"{run_id}/{agent}", "models": [model],
                    "rpm_limit": rpm, "tpm_limit": tpm,
                    "max_parallel_requests": max_parallel,
                    "allowed_routes": ["/v1/responses", "/responses"],
                    "metadata": {"openswarm_run": run_id, "openswarm_agent": agent},
                })
                if reply.get("key") != key:
                    raise RuntimeError("LiteLLM changed the provisioned virtual key")
            return keys
        except BaseException as error:
            rollback = asyncio.create_task(self.revoke())
            try:
                # Shield alone leaves an unowned task after repeated signals.
                # Drain the bounded rollback before relinquishing the owner.
                while not rollback.done():
                    try:
                        await asyncio.shield(rollback)
                    except asyncio.CancelledError:
                        continue
                rollback.result()
            except BaseException:
                error.add_note("Virtual-key revocation is unverified; revoke this run before reuse.")
            raise

    async def revoke(self, keys: dict[str, str] | None = None):
        keys = self.pending if keys is None else dict(keys)
        if any(self._pending.get(agent) != key for agent, key in keys.items()):
            raise ValueError("cannot revoke keys not owned by this control")
        if not keys and self._pending:
            raise RuntimeError("known virtual keys remain unreconciled")
        if keys:
            try:
                await self._post("/key/delete", {"keys": list(keys.values())})
            except Exception:
                # A lost reply may follow a committed delete. Readback is also
                # required after HTTP200: deleted_keys may just echo the input,
                # while internal failed_tokens are hidden by the route.
                pass
            entries = iter(keys.items())

            async def verify():
                for agent, key in entries:
                    try:
                        absent = await self._key_absent(key)
                        rejected = absent is True and await self._key_rejected(key)
                    except Exception:
                        continue
                    if rejected is True and self._pending.get(agent) == key:
                        del self._pending[agent]

            # Bound total rollback latency and outstanding read-only calls.
            # Cancellation drains gather's children; unverified keys remain.
            try:
                async with asyncio.timeout(20):
                    await asyncio.gather(*(verify() for _ in range(min(8, len(keys)))))
            except TimeoutError:
                pass
            if any(self._pending.get(agent) == key for agent, key in keys.items()):
                raise RuntimeError('LiteLLM virtual-key revocation remains unverified')
        return {'verified_absent': len(keys), 'authentication_rejected': len(keys),
                'readback': 'authenticated SHA-256 key info plus rejected virtual-key lookup'}
