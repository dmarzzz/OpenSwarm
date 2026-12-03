"""Virtual-key deletion/absence proof with no model calls, for existing LiteLLM.

Run as root on the isolated worker with a separately copied candidate proxy.py.
No installed package or proxy configuration is modified. Only fresh proof keys
are generated/deleted; unresolved keys stay in a root-only cleanup file.
"""
import argparse
import asyncio
import hashlib
import importlib.util
import json
import os
from pathlib import Path
import secrets

import aiohttp


async def run(source):
    spec = importlib.util.spec_from_file_location('openswarm.models.revoke_proof', source)
    module = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(module)
    config = json.loads(Path('/opt/openswarm/models/operator.json').read_text())
    control = module.ProxyControl(config['OPENSWARM_PROXY_URL'], config['LITELLM_MASTER_KEY'])
    token = secrets.token_hex(6)
    cleanup = Path('/opt/openswarm/proxy-revoke-proof') / ('pending-' + token + '.json')
    proof = {'schema': 'openswarm.native-key-revoke.v1', 'model_calls': 0,
             'source_sha256': hashlib.sha256(Path(source).read_bytes()).hexdigest(), 'checks': {}}

    async def probe(key):
        async with aiohttp.ClientSession(timeout=aiohttp.ClientTimeout(total=10), trust_env=False) as session:
            async with session.get(control.origin + '/key/info',
                    params={'key': hashlib.sha256(key.encode()).hexdigest()},
                    headers={'Authorization': 'Bearer ' + key}, allow_redirects=False) as response:
                raw = await response.content.read(65537)
                value = json.loads(raw)
                # Never retain the response body; failures may contain key data.
                return {'status': response.status, 'error_type': value.get('error', {}).get('type'),
                        'live_status': value.get('info', {}).get('status')}

    try:
        keys = await control.provision('revoke-proof-' + token, ['box/proof'], 'gpt-6-luna')
        key = keys['box/proof']
        proof['checks']['present_before_delete'] = await control._key_absent(key) is False
        proof['auth_before'] = await probe(key)
        original = control._post

        async def lost_reply(route, payload):
            await original(route, payload)
            raise TimeoutError('simulated lost successful delete response')

        control._post = lost_reply
        proof['lost_reply_cleanup'] = await control.revoke()
        control._post = original
        proof['checks']['absent_after_lost_reply'] = await control._key_absent(key)
        proof['auth_after'] = await probe(key)
        control._pending['box/never-created'] = 'sk-' + secrets.token_hex(32)
        proof['never_created_cleanup'] = await control.revoke()
        proof['checks']['ownership_empty'] = not control.pending
    except BaseException as error:
        proof['failure_type'] = type(error).__name__
    finally:
        if control.pending:
            try:
                control._post = module.ProxyControl._post.__get__(control)
                await control.revoke()
            except BaseException:
                pass
        if control.pending:
            fd = os.open(cleanup, os.O_WRONLY | os.O_CREAT | os.O_EXCL | os.O_NOFOLLOW, 0o600)
            with os.fdopen(fd, 'w') as out:
                json.dump(control.pending, out)
        proof['cleanup_pending_count'] = len(control.pending)
    proof['ok'] = 'failure_type' not in proof and all(proof['checks'].values()) and not control.pending
    return proof


if __name__ == '__main__':
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('source', type=Path)
    args = parser.parse_args()
    result = asyncio.run(run(args.source))
    print(json.dumps(result, indent=2, sort_keys=True))
    raise SystemExit(0 if result['ok'] else 1)
