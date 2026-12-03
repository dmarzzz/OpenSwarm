"""Manual v2 usage-ledger role proof against an externally prepared fresh DB.

This reference does not provision or enable the retired LiteLLM runtime. Supply
matching OpenSwarm source on PYTHONPATH and independently prepared operator
configuration. The child receives only its edge DB DSN and a disposable key;
proxy administration remains in the parent. No real provider is configured.
"""

import asyncio
import json
import os
from pathlib import Path
import secrets
import subprocess
import sys
import uuid

from openswarm.models import ModelPolicy
from openswarm.models.accounting import PostgresLedger, SCHEMA
from openswarm.models.proxy import ProxyControl
from openswarm.models.service import ModelService

ROOT = Path('/opt/openswarm/models')
TABLES = ('runs', 'agents', 'attempts', 'events')


def bootstrap():
    config_path = ROOT / 'operator.json'
    config = json.loads(config_path.read_text())
    if 'EDGE_DATABASE_URL' in config:
        raise RuntimeError('edge role already provisioned; use --prove for v2 or fresh setup; no automatic migration')
    password = secrets.token_hex(24)
    # A fresh v2 schema; historical tables are never moved or modified.
    sql = SCHEMA
    for suffix in TABLES:
        sql += f'ALTER TABLE openswarm_usage_v2.openswarm_model_{suffix} OWNER TO postgres;\n'
    sql += f'''CREATE ROLE openswarm_edge LOGIN PASSWORD '{password}';
REVOKE ALL ON SCHEMA openswarm_usage_v2 FROM PUBLIC, openswarm_models;
GRANT USAGE ON SCHEMA openswarm_usage_v2 TO openswarm_edge;
GRANT SELECT, INSERT, UPDATE ON openswarm_usage_v2.openswarm_model_runs,
    openswarm_usage_v2.openswarm_model_agents, openswarm_usage_v2.openswarm_model_attempts TO openswarm_edge;
GRANT SELECT, INSERT ON openswarm_usage_v2.openswarm_model_events TO openswarm_edge;
GRANT USAGE, SELECT ON SEQUENCE openswarm_usage_v2.openswarm_model_events_seq_seq TO openswarm_edge;
GRANT SELECT (request_id, litellm_call_id, api_key, prompt_tokens,
    completion_tokens, model, status) ON public."LiteLLM_SpendLogs" TO openswarm_edge;
'''
    subprocess.run(['runuser', '-u', 'postgres', '--', 'psql', '--dbname', 'openswarm_models',
                    '--no-psqlrc', '-v', 'ON_ERROR_STOP=1', '--single-transaction'],
                   input=sql, text=True, check=True, stdout=subprocess.DEVNULL)
    config['EDGE_DATABASE_URL'] = (
        f'postgresql://openswarm_edge:{password}@127.0.0.1:5432/openswarm_models')
    # Existing operator file is root-owned 0600 from native staging. Atomic
    # replacement preserves those permissions from creation, including failures.
    temporary = ROOT / 'operator.json.new'
    fd = os.open(temporary, os.O_WRONLY | os.O_CREAT | os.O_EXCL, 0o600)
    with os.fdopen(fd, 'w') as stream:
        json.dump(config, stream)
        stream.flush()
        os.fsync(stream.fileno())
    os.replace(temporary, config_path)
    print('Edge DB role provisioned; no master credential in child configuration.')


async def child():
    import psycopg

    assert os.getuid() == 65011
    config = json.loads(sys.stdin.read())
    dsn = config['dsn']
    denied = []
    async with await psycopg.AsyncConnection.connect(dsn, autocommit=True) as connection:
        for name, sql in (
            ('proxy_key_table', 'SELECT * FROM public."LiteLLM_VerificationToken" LIMIT 1'),
            ('alter_native_usage', 'UPDATE public."LiteLLM_SpendLogs" SET prompt_tokens=0 WHERE false'),
            ('create_public_table', 'CREATE TABLE public.edge_must_not_create (x int)'),
            ('alter_ledger_schema', 'ALTER TABLE openswarm_usage_v2.openswarm_model_runs ADD COLUMN bad int'),
            ('delete_ledger_events', 'DELETE FROM openswarm_usage_v2.openswarm_model_events WHERE false'),
        ):
            try:
                await connection.execute(sql)
            except psycopg.errors.InsufficientPrivilege:
                denied.append(name)
            else:
                raise AssertionError('edge role unexpectedly authorized ' + name)
    policy = ModelPolicy('gpt-6-luna', ('gpt-6-luna',),
                         input_token_limit=32768, max_input_bytes=16384, output_token_limit=100)
    ledger = await PostgresLedger.open(dsn, config['run'], {'box/a': 10000}, policy_hash=policy.digest)
    service = ModelService(ledger, policy, config['proxy'], {'box/a': config['key']},
                           accounting_timeout=15)
    try:
        call = await service.responses('box/a', {'input': 'normal', 'stream': True})
        chunks = [chunk async for chunk in call]
        await call.aclose()
        assert chunks
        evidence = await service.close()
        assert evidence['reconciled'] and len(evidence['attempts']) == 1
        print(json.dumps({'ok': True, 'case': 'native_edge_role', 'uid': os.getuid(),
                          'run_id': config['run'], 'denied': denied,
                          'pending': evidence['pending'], 'reconciled': True}))
    finally:
        await service.close()
        await ledger.close()


async def prove():
    import psycopg

    config = json.loads((ROOT / 'operator.json').read_text())
    # The proxy must not read or rewrite the independent admission ledger.
    async with await psycopg.AsyncConnection.connect(config['DATABASE_URL'], autocommit=True) as db:
        try:
            await db.execute('SELECT * FROM openswarm_usage_v2.openswarm_model_runs LIMIT 1')
        except psycopg.errors.InsufficientPrivilege:
            pass
        else:
            raise AssertionError('proxy owner can access the independent ledger')
    control = ProxyControl(config['OPENSWARM_PROXY_URL'], config['LITELLM_MASTER_KEY'])
    run_id = 'native-role-' + uuid.uuid4().hex
    keys = await control.provision(run_id, ['box/a'], 'gpt-6-luna')
    try:
        child_input = json.dumps({'dsn': config['EDGE_DATABASE_URL'], 'run': run_id,
                                 'proxy': config['OPENSWARM_PROXY_URL'], 'key': keys['box/a']})

        def identity():
            os.setgroups([])
            os.setgid(65011)
            os.setuid(65011)

        env = {'PATH': str(ROOT / 'venv/bin') + ':/usr/bin:/bin',
               'PYTHONPATH': os.environ['PYTHONPATH'], 'PYTHONDONTWRITEBYTECODE': '1',
               'PYTHONNOUSERSITE': '1'}
        # Secret input uses an anonymous pipe, never command arguments or logs.
        result = await asyncio.to_thread(subprocess.run,
            [str(ROOT / 'venv/bin/python'), str(Path(__file__).resolve()), '--child'],
            input=child_input, text=True, capture_output=True, env=env,
            preexec_fn=identity, cwd='/tmp', timeout=60)
        if result.returncode:
            # Tracebacks are useful but redact every configured secret first.
            output = result.stderr
            for value in (config['EDGE_DATABASE_URL'], config['LITELLM_MASTER_KEY'], *keys.values()):
                output = output.replace(value, '[redacted]')
            raise RuntimeError('edge role proof failed: ' + output[-4000:])
        receipt = json.loads(result.stdout)
        assert receipt['uid'] == 65011 and receipt['reconciled']
        (ROOT / 'edge-role-proof.json').write_text(json.dumps(receipt, indent=2))
        print(json.dumps(receipt))
    finally:
        await control.revoke(keys)


if __name__ == '__main__':
    if '--child' in sys.argv:
        asyncio.run(child())
    else:
        if os.getuid() != 0:
            raise SystemExit('operator bootstrap requires root')
        if '--prove' not in sys.argv:
            bootstrap()
        asyncio.run(prove())
