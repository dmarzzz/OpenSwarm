"""Native evidence decoder refusals, with synthetic records only."""
import copy
import importlib.util
from pathlib import Path
import unittest

spec = importlib.util.spec_from_file_location('metrics_native_audit', Path(__file__).with_name('metrics_native_audit.py'))
m = importlib.util.module_from_spec(spec)
spec.loader.exec_module(m)


def fixture():
    events, inputs, access = [], [], []
    def append(agent, kind, data, body, t):
        n = len(events) + 1
        req = f'{agent}-{n}'
        events.append({'n': n, 'seq': n, 't': t, 'actor': agent, 'kind': kind, 'data': data})
        inputs.append({'seq': n, 'k': 'act', 'agent': agent, 'req': req, 'body': body})
        access.append({'request': req, 'path': '/world/act', 'method': 'POST', 'status': 200, 'agent': 'local/' + agent, 'at_ms': t, 'ms': 1})
    for i in range(600):
        for agent in ('agent-1', 'agent-2'):
            append(agent, 'task.ping', {'x': i, 'pings': i + 1}, {'a': 'ping', 'x': i}, i * 100)
    for agent in ('agent-1', 'agent-2'):
        for part in range(11):
            text = ('metrics-probe-v1 data ' + str(part) + ' ' + ','.join(['1000000'] * (64 if part < 9 else 24))) if part < 10 else 'metrics-probe-v1 end 600 600 59901000000'
            append(agent, 'task.post', {'type': 'msg', 'channel': 'public', 'text': text},
                   {'a': 'say', 'to': 'public', 'text': text}, 75000 + part * 2000)
    return events, inputs, access


class Audit(unittest.TestCase):
    def test_complete_work_is_verified_without_claiming_native_acceptance(self):
        result = m.audit(*fixture(), agents=2)
        self.assertTrue(result['work_verified'])
        self.assertEqual(result['calls'], 1200)
        self.assertEqual(result['p95_ns'], 1_000_000)
        self.assertEqual(result['throughput_per_s'], 20)
        self.assertEqual(result['native_acceptance'], 'requires independent remaining gates')

    def test_missing_work_wrong_identity_and_failed_routes_refuse(self):
        cases = []
        a = fixture(); a[2].pop(); cases.append(a)
        a = fixture(); a[2][0]['agent'] = 'local/agent-2'; cases.append(a)
        a = fixture(); a[2][0]['status'] = 429; cases.append(a)
        a = fixture(); a[0][0]['data']['x'] = 1; cases.append(a)
        a = fixture(); a[2].append({'path': '/v1/responses'}); cases.append(a)
        for case in cases:
            with self.subTest(case=cases.index(case)), self.assertRaises(ValueError):
                m.audit(*case, agents=2)

    def test_transport_overlap_refuses(self):
        rows = fixture()
        rows[0][1200]['t'] = 100
        with self.assertRaisesRegex(ValueError, 'overlap'):
            m.audit(*rows, agents=2)

    def test_accepted_ping_with_delayed_response_or_caller_refuses(self):
        rows = fixture()
        rows[2][1199]['ms'] = 20000
        with self.assertRaisesRegex(ValueError, 'edge response'):
            m.audit(*rows, agents=2)
        rows = fixture()
        # World events look separate, but a shifted first edge origin makes the
        # conservative caller completion bound overlap the transport requests.
        rows[2][0]['at_ms'] = 15000
        with self.assertRaisesRegex(ValueError, 'caller bound'):
            m.audit(*rows, agents=2)

    def test_chunk_coverage_counts_and_clock_consistency_refuse(self):
        messages = [x['data']['text'] for x in fixture()[0] if x['actor'] == 'agent-1' and x['kind'] == 'task.post']
        for changed in (messages[:-1], messages + [messages[0]],
                        messages[:-1] + ['metrics-probe-v1 end 600 599 59901000000'],
                        messages[:-1] + ['metrics-probe-v1 end 600 600 1000']):
            with self.assertRaises(ValueError):
                m.decode_messages(changed)
        changed = copy.deepcopy(messages)
        changed[0] = 'metrics-probe-v1 data 0 ' + ','.join(['0'] * 64)
        with self.assertRaisesRegex(ValueError, 'bound'):
            m.decode_messages(changed)


if __name__ == '__main__':
    unittest.main()
