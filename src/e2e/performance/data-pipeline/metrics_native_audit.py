#!/usr/bin/env python3
"""Reconcile advisory probe timings with authoritative native world/edge work.

This supplements, never replaces, native controller, episode, replay, service-state,
source-pin, metrics-scrape and cleanup acceptance. It cannot authenticate guest clocks.
"""
import argparse
from collections import Counter
import json
import math
from pathlib import Path

CALLS = 600
INTERVAL_NS = 100_000_000
WINDOW_NS = CALLS * INTERVAL_NS
DEADLINE_NS = 75_000_000_000


def require(value, why):
    if not value:
        raise ValueError(why)


def read_rows(path):
    require(path.is_file() and path.stat().st_size <= 64 << 20, 'missing or oversized journal')
    result = []
    with path.open('rb') as source:
        while raw := source.readline((1 << 20) + 1):
            require(len(raw) <= 1 << 20 and raw.endswith(b'\n'), 'oversized or incomplete row')
            row = json.loads(raw)
            require(isinstance(row, dict), 'non-object record')
            result.append(row)
    return result


def decode_messages(messages):
    chunks, summary = {}, None
    for text in messages:
        parts = text.split(' ')
        require(parts[0] == 'metrics-probe-v1', 'wrong timing prefix')
        if len(parts) == 4 and parts[1] == 'data':
            number = int(parts[2])
            require(number in range(10) and number not in chunks, 'duplicate or invalid timing chunk')
            values = [int(x) for x in parts[3].split(',')]
            require(len(values) == (64 if number < 9 else 24), 'wrong timing chunk size')
            require(all(0 < x <= DEADLINE_NS for x in values), 'timing outside bound')
            chunks[number] = values
        elif len(parts) == 5 and parts[1] == 'end':
            require(summary is None, 'duplicate summary')
            summary = tuple(int(x) for x in parts[2:])
        else:
            raise ValueError('malformed timing message')
    require(set(chunks) == set(range(10)) and summary is not None, 'missing timing data')
    values = [x for index in range(10) for x in chunks[index]]
    completions = [i * INTERVAL_NS + x for i, x in enumerate(values)]
    require(all(a <= b for a, b in zip(completions, completions[1:])), 'nonmonotonic completions')
    in_window = sum(x <= WINDOW_NS for x in completions)
    require(summary[0] == CALLS and summary[1] == in_window, 'summary/count mismatch')
    require(completions[-1] <= summary[2] <= DEADLINE_NS, 'elapsed boundary mismatch')
    return values, in_window, summary[2]


def audit(events, inputs, access, agents=10):
    expected = {f'agent-{i}' for i in range(1, agents + 1)}
    pings = [x for x in events if x.get('kind') == 'task.ping']
    messages = [x for x in events if x.get('kind') == 'task.post' and x.get('data', {}).get('type') == 'msg']
    require(not any(x.get('kind') == 'task.refused' for x in events), 'world refusal')
    require(len(pings) == agents * CALLS and len(messages) == agents * 11, 'wrong work/message totals')
    require({x['actor'] for x in pings} == expected and {x['actor'] for x in messages} == expected,
            'wrong authoritative actor coverage')
    require(min(x['n'] for x in messages) > max(x['n'] for x in pings), 'timing transport overlaps measurement')
    require(min(x['t'] for x in messages) > max(x['t'] for x in pings), 'timing transport clock overlap')
    acts = [x for x in inputs if x.get('k') == 'act']
    require(len(acts) == agents * (CALLS + 11), 'wrong input action count')
    require(len({x['req'] for x in acts}) == len(acts), 'duplicate input request')
    by_seq = {x['seq']: x for x in acts}
    require(len(by_seq) == len(acts), 'duplicate input sequence')
    by_request = {x['req']: x for x in acts}
    routed = [x for x in access if x.get('path') == '/world/act']
    require(len(routed) == len(acts) and len({x['request'] for x in routed}) == len(acts),
            'wrong edge action coverage')
    require(not any(str(x.get('path', '')).startswith('/v1/') for x in access), 'unexpected model call')
    for row in routed:
        require(row['request'] in by_request and row['method'] == 'POST' and row['status'] == 200,
                'missing, failed or malformed edge action')
        require(row['agent'] == 'local/' + by_request[row['request']]['agent'], 'edge identity mismatch')
    edge_by_request = {x['request']: x for x in routed}
    timing_starts = [edge_by_request[x['req']]['at_ms'] for x in acts if x['body']['a'] == 'say']
    ping_ends = [edge_by_request[x['req']]['at_ms'] + edge_by_request[x['req']]['ms'] + 2
                 for x in acts if x['body']['a'] == 'ping']
    require(min(timing_starts) > max(ping_ends), 'timing transport overlaps edge response')
    rows = []
    all_times = []
    for agent in sorted(expected):
        own = [x for x in pings if x['actor'] == agent]
        require(Counter(x['data']['x'] for x in own) == Counter(range(CALLS)), 'wrong ping ordinal coverage')
        for event in own:
            require(event['data']['pings'] == event['data']['x'] + 1, 'wrong root ping count')
            require(event['seq'] in by_seq, 'missing ping input')
            item = by_seq[event['seq']]
            require(item['agent'] == agent and item['body'] == {'a': 'ping', 'x': event['data']['x']},
                    'ping input mismatch')
        texts = []
        for event in messages:
            if event['actor'] != agent:
                continue
            data = event['data']
            require(data['channel'] == 'public' and event['seq'] in by_seq, 'wrong message channel/input')
            item = by_seq[event['seq']]
            require(item['agent'] == agent and item['body'] == {'a': 'say', 'to': 'public', 'text': data['text']},
                    'message input mismatch')
            texts.append(data['text'])
        values, completed, elapsed = decode_messages(texts)
        all_times.extend(values)
        first = next(x for x in acts if x['agent'] == agent and x['body'] == {'a': 'ping', 'x': 0})
        # Guest origin precedes its first edge request. Add the decoded local elapsed
        # interval and a conservative 1 s margin. The separate native operator gate must
        # verify host realtime/monotonic offset stability throughout the run (<10 ms).
        caller_end_upper_ms = edge_by_request[first['req']]['at_ms'] + math.ceil(elapsed / 1_000_000) + 1000
        require(min(timing_starts) > caller_end_upper_ms, 'timing transport overlaps caller bound')
        rows.append({'agent': agent, 'completed_in_window': completed, 'elapsed_ns': elapsed,
                     'p95_ns': sorted(values)[math.ceil(len(values) * .95) - 1],
                     'scheduled_response_ns': values,
                     'caller_end_upper_ms': caller_end_upper_ms,
                     'first_ping_world_ms': min(x['t'] for x in own),
                     'last_ping_world_ms': max(x['t'] for x in own)})
    return {'work_verified': True, 'native_acceptance': 'requires independent remaining gates',
            'clock_gate': 'host realtime/monotonic offset range below 10 ms throughout run required',
            'agents': rows, 'p95_ns': sorted(all_times)[math.ceil(len(all_times) * .95) - 1],
            'throughput_per_s': sum(x['completed_in_window'] for x in rows) / 60,
            'calls': len(all_times)}


def main():
    p = argparse.ArgumentParser(description=__doc__)
    p.add_argument('root', type=Path, help='exported var/lib/openswarm/RUN directory')
    p.add_argument('--output', required=True, type=Path)
    args = p.parse_args()
    require(not args.output.exists(), 'output already exists')
    spend = args.root / 'gateway/spend.jsonl'
    require(not spend.exists() or spend.stat().st_size == 0, 'unexpected gateway spend')
    result = audit(read_rows(args.root / 'witness/events.jsonl'),
                   read_rows(args.root / 'witness/inputs.jsonl'),
                   read_rows(args.root / 'edge/access.jsonl'))
    with args.output.open('x') as out:
        json.dump(result, out, indent=2)
        out.write('\n')


if __name__ == '__main__':
    main()
