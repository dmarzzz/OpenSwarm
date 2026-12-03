"""Manual native-wire reference against an externally prepared legacy proxy.

The bundled LiteLLM runtime is retired because upstream calculates token costs.
This is not a supported deployment without cost calculation; tools are not executed here.

Run as Linux operator with the market-v1 mock enabled. Provisioning/revocation
stays in the parent. The actual Requests/SSE/accounting work runs as edge UID
65011 with only its restricted DSN and one disposable virtual key on stdin.
The separate onebox run must prove real guest tool execution and world effects.
"""

import asyncio
import json
import os
from pathlib import Path
import subprocess
import sys
import uuid

from openswarm.models import ModelPolicy
from openswarm.models.accounting import PostgresLedger
from openswarm.models.proxy import ProxyControl
from openswarm.models.service import ModelService, _ResponseUsage

ROOT = Path('/opt/openswarm/models')


async def child():
    assert os.getuid() == 65011
    config = json.loads(sys.stdin.read())
    policy = ModelPolicy('gpt-6-luna', ('gpt-6-luna',))
    ledger = await PostgresLedger.open(config['dsn'], config['run'], {'box/a': 10000}, policy_hash=policy.digest)
    service = ModelService(ledger, policy, config['proxy'], {'box/a': config['key']},
                           accounting_timeout=15)
    body = config['body']
    lengths = []
    kinds = []
    try:
        for expected in ('tool_search_call', 'custom_tool_call', 'message'):
            lengths.append(len(json.dumps(body).encode()))
            call = await service.responses('box/a', body)
            parser = _ResponseUsage(True)
            try:
                async for chunk in call:
                    parser.feed(chunk)
            finally:
                await call.aclose()
            result = parser.finish()
            item = result['output'][0]
            kinds.append(item['type'])
            assert item['type'] == expected
            if expected == 'tool_search_call':
                body['input'].extend([item, {'type': 'tool_search_output', 'execution': 'client',
                                            'call_id': item['call_id'], 'status': 'completed', 'tools': []}])
            elif expected == 'custom_tool_call':
                body['input'].extend([item, {'type': 'custom_tool_call_output',
                                            'call_id': item['call_id'], 'output': 'wire-test-only'}])
        evidence = await service.close()
        assert evidence['reconciled'] and len(evidence['attempts']) == 3
        assert all(row['kind'] == 'usage_verified' for row in evidence['attempts'])
        print(json.dumps({'ok': True, 'case': 'native_wire_real_proxy', 'uid': os.getuid(),
                          'run_id': config['run'], 'request_bytes': lengths, 'response_items': kinds,
                          'pending': evidence['pending'], 'reconciled': True,
                          'tool_execution': False, 'provider': 'offline mock'}))
    finally:
        await service.close()
        await ledger.close()


async def prove(fixture):
    from openswarm.models.deployment import inspect_prisma_engine

    proof = inspect_prisma_engine()
    config = json.loads((ROOT / 'operator.json').read_text())
    control = ProxyControl(config['OPENSWARM_PROXY_URL'], config['LITELLM_MASTER_KEY'])
    run_id = 'native-wire-' + uuid.uuid4().hex
    keys = await control.provision(run_id, ['box/a'], 'gpt-6-luna')
    try:
        payload = {'dsn': config['EDGE_DATABASE_URL'], 'run': run_id,
                   'proxy': config['OPENSWARM_PROXY_URL'], 'key': keys['box/a'],
                   'body': json.loads(fixture.read_text())}

        def identity():
            os.setgroups([])
            os.setgid(65011)
            os.setuid(65011)

        env = {'PATH': str(ROOT / 'venv/bin') + ':/usr/bin:/bin',
               'PYTHONPATH': os.environ.get('PYTHONPATH', ''), 'PYTHONDONTWRITEBYTECODE': '1',
               'PYTHONNOUSERSITE': '1'}
        result = await asyncio.to_thread(subprocess.run,
            [str(ROOT / 'venv/bin/python'), str(Path(__file__).resolve()), '--child'],
            input=json.dumps(payload), text=True, capture_output=True, env=env,
            preexec_fn=identity, cwd='/tmp', timeout=90)
        if result.returncode:
            output = result.stderr
            for value in (config['EDGE_DATABASE_URL'], config['LITELLM_MASTER_KEY'], *keys.values()):
                output = output.replace(value, '[redacted]')
            raise RuntimeError('native wire proof failed: ' + output[-4000:])
        receipt = json.loads(result.stdout)
        receipt['engine'] = inspect_prisma_engine(expected=proof)
        (ROOT / 'native-wire-proof.json').write_text(json.dumps(receipt, indent=2))
        print(json.dumps(receipt))
    finally:
        await control.revoke(keys)


if __name__ == '__main__':
    if '--child' in sys.argv:
        asyncio.run(child())
    else:
        if os.getuid() != 0:
            raise SystemExit('operator setup requires Linux root')
        asyncio.run(prove(Path(sys.argv[1])))
