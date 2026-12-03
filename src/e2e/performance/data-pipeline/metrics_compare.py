#!/usr/bin/env python3
"""Linux exporter comparison. Explicit pinned sources, owned directory, no live data.

Each worker owns a fresh corpus and importer; parent alternates baseline/candidate.
No native throughput claim is derived here. See INCREMENTAL_METRICS.md.
"""
import argparse
import hashlib
import importlib.util
import json
import os
from pathlib import Path
import resource
import random
import statistics
import subprocess
import sys
import time

MIB = 1 << 20


def digest(path):
    return hashlib.sha256(Path(path).read_bytes()).hexdigest()


def save(path, value):
    with Path(path).open('x') as out:
        json.dump(value, out, indent=2, sort_keys=True, allow_nan=False)
        out.write('\n')


def load(path):
    spec = importlib.util.spec_from_file_location('pinned_exporter', path)
    module = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(module)
    return module


def counters():
    own = resource.getrusage(resource.RUSAGE_SELF)
    children = resource.getrusage(resource.RUSAGE_CHILDREN)
    io = dict(line.split(':', 1) for line in Path('/proc/self/io').read_text().splitlines())
    return {'cpu_ns': round(1e9 * (own.ru_utime + own.ru_stime + children.ru_utime + children.ru_stime)),
            'rchar': int(io['rchar'])}


def measured(call):
    before = counters()
    start = time.monotonic_ns()
    value = call()
    elapsed = time.monotonic_ns() - start
    after = counters()
    return value, {'wall_ns': elapsed, **{key: after[key] - before[key] for key in before}}


def row(value):
    return (json.dumps(value, sort_keys=True, separators=(',', ':')) + '\n').encode()


def fixture(root, size, runs):
    root.mkdir()
    count = None
    for run in range(runs):
        base = root / f'run-{run:04d}'
        for folder in ('helper', 'witness', 'gateway'):
            (base / folder).mkdir(parents=True)
        events = b''.join(row({'actor': f'agent-{i}', 'kind': 'act', 'data': {'x': i, 'text': 'metrics-fixture'}}) for i in range(10))
        spend = b''.join(row({'agent': f'agent-{i}', 'input_tokens': 2, 'output_tokens': 3, 'status': 200}) for i in range(10))
        batches = max(1, size // runs // max(len(events), len(spend)))
        for name, data in (('witness/events.jsonl', events), ('gateway/spend.jsonl', spend)):
            with (base / name).open('xb') as out:
                for _ in range(batches):
                    out.write(data)
        for i in range(10):
            save(base / 'helper' / f'event-{i:04d}.json',
                 {'status': {'role': 'agent', 'handle': f'agent-{i}', 'state': 'running'}})
        count = batches * 10
    return count, events, spend


def validate(module, body, runs, count):
    rows = dict(line.split(' ', 1) for line in body.splitlines() if line and not line.startswith('#'))
    if int(rows['openswarm_runs']) != runs:
        raise ValueError('run count mismatch')
    for i in range(runs):
        label = '{run="run-%04d"}' % i
        for name, value in {'actions_total': count, 'witness_events_total': count,
                            'model_calls_total': count, 'tokens_in_total': 2 * count,
                            'tokens_out_total': 3 * count, 'agents_seen': 10,
                            'agents_ready': 10, 'agents_acting': 10,
                            'model_calls_refused_total': 0}.items():
            if int(rows['openswarm_' + name + label]) != value:
                raise ValueError(f'metric mismatch {name}')
    normalized = '\n'.join(line for line in body.splitlines()
                           if not line.startswith('openswarm_exporter_scrape_seconds '))
    return hashlib.sha256(normalized.encode()).hexdigest()


def worker(args):
    root = args.output
    root.mkdir()
    source = args.baseline
    if digest(source) != args.baseline_sha256:
        raise ValueError('worker source mismatch')
    module = load(source)
    count, events, spend = fixture(root / 'corpus', args.size, args.runs)
    module.BASE = str(root / 'corpus')
    inventory = [{'path': str(p.relative_to(root / 'corpus')), 'bytes': p.stat().st_size,
                  'sha256': digest(p)} for p in sorted((root / 'corpus').rglob('*')) if p.is_file()]
    samples = []
    for mode in ['initial'] + ['idle', 'append'] * 8:
        if mode == 'append':
            for i in range(args.runs):
                base = root / 'corpus' / f'run-{i:04d}'
                for name, data in (('witness/events.jsonl', events), ('gateway/spend.jsonl', spend)):
                    with (base / name).open('ab') as out:
                        out.write(data)
            count += 10
        body, usage = measured(module.render)
        output_hash = validate(module, body, args.runs, count)
        samples.append({'mode': mode, 'count_per_run': count, 'output_sha256': output_hash, **usage})
    result = {'source': str(source), 'sha256': digest(source), 'size': args.size, 'runs': args.runs,
              'samples': samples, 'initial_inventory': inventory,
              'maxrss_kib': resource.getrusage(resource.RUSAGE_SELF).ru_maxrss}
    save(root / 'result.json', result)
    # Remove only this worker's generated corpus after retaining inventory and results.
    import shutil
    shutil.rmtree(root / 'corpus')


def compare(args):
    args.output.mkdir()
    sources = {}
    for name, path, expected in [('baseline', args.baseline, args.baseline_sha256),
                                  ('candidate', args.candidate, args.candidate_sha256)]:
        if digest(path) != expected or path.stat().st_size > MIB:
            raise ValueError('source pin mismatch')
        target = args.output / (name + '.py')
        with target.open('xb') as out:
            out.write(path.read_bytes())
        target.chmod(0o400)
        sources[name] = target.resolve()
    save(args.output / 'plan.json', {'baseline_sha256': args.baseline_sha256,
         'candidate_sha256': args.candidate_sha256, 'harness_sha256': digest(__file__),
         'pairs': 6, 'sizes': [MIB, 24 * MIB], 'runs': [1, 32],
         'boot_id': Path('/proc/sys/kernel/random/boot_id').read_text().strip(),
         'kernel': os.uname().release, 'python': sys.version, 'cpu_count': os.cpu_count()})
    results = []
    for size in [MIB, 24 * MIB]:
        for runs in [1, 32]:
            for pair in range(6):
                records = {}
                for arm in (['baseline', 'candidate'] if pair % 2 == 0 else ['candidate', 'baseline']):
                    destination = args.output / f'{size}-{runs}-{pair}-{arm}'
                    command = [sys.executable, '-IB', str(Path(__file__).resolve()), '--worker',
                               '--baseline', str(sources[arm]), '--baseline-sha256', digest(sources[arm]),
                               '--output', str(destination), '--size', str(size), '--runs', str(runs)]
                    with (args.output / (destination.name + '.log')).open('xb') as log:
                        subprocess.run(command, stdout=log, stderr=log, check=True, timeout=180)
                    records[arm] = json.loads((destination / 'result.json').read_text())
                if records['baseline']['initial_inventory'] != records['candidate']['initial_inventory']:
                    raise ValueError('corpus mismatch')
                for a, b in zip(records['baseline']['samples'], records['candidate']['samples']):
                    if (a['mode'], a['count_per_run'], a['output_sha256']) != (b['mode'], b['count_per_run'], b['output_sha256']):
                        raise ValueError('arm output mismatch')
                results.append({'size': size, 'runs': runs, 'pair': pair,
                    'ratios': {mode: {key: statistics.median(x[key] for x in records['candidate']['samples'] if x['mode'] == mode) /
                                    statistics.median(x[key] for x in records['baseline']['samples'] if x['mode'] == mode)
                                    for key in ('cpu_ns', 'rchar', 'wall_ns')}
                               for mode in ('initial', 'idle', 'append')}})
                print(json.dumps({'size': size, 'runs': runs, 'pair': pair, 'verified': True}), flush=True)
    save(args.output / 'paired-results.json', results)
    save(args.output / 'analysis.json', analyze(results))


def analyze(results):
    rng = random.Random(20261022)
    cells = []
    for size in [MIB, 24 * MIB]:
        for runs in [1, 32]:
            pairs = [x for x in results if x['size'] == size and x['runs'] == runs]
            if len(pairs) != 6 or sorted(x['pair'] for x in pairs) != list(range(6)):
                raise ValueError('incomplete independent pairs')
            for mode in ('initial', 'idle', 'append'):
                metrics = {}
                for key in ('cpu_ns', 'rchar', 'wall_ns'):
                    values = [x['ratios'][mode][key] for x in pairs]
                    samples = sorted(statistics.median(rng.choices(values, k=6)) for _ in range(10000))
                    metrics[key] = {'median_ratio': statistics.median(values),
                                    'lower_95': samples[249], 'upper_95': samples[9749],
                                    'paired_ratios': values}
                primary = size == 24 * MIB and mode != 'initial'
                qualified = (metrics['cpu_ns']['upper_95'] <= 0.2 and
                             metrics['rchar']['upper_95'] <= 0.1) if primary else None
                cells.append({'size': size, 'runs': runs, 'mode': mode,
                              'primary': primary, 'qualified': qualified, 'metrics': metrics})
    return {'component_qualified': all(x['qualified'] for x in cells if x['primary']),
            'native_qualified': False, 'native_status': 'not established by this harness',
            'cells': cells}


def main():
    p = argparse.ArgumentParser(description=__doc__)
    p.add_argument('--worker', action='store_true')
    p.add_argument('--baseline', required=True, type=Path)
    p.add_argument('--baseline-sha256', required=True)
    p.add_argument('--candidate', type=Path)
    p.add_argument('--candidate-sha256')
    p.add_argument('--output', required=True, type=Path)
    p.add_argument('--size', type=int, default=MIB)
    p.add_argument('--runs', type=int, default=1)
    args = p.parse_args()
    if not sys.platform.startswith('linux'):
        p.error('Linux logical-I/O counters required; no Mac performance runs')
    if args.output.exists() or args.size not in (MIB, 24 * MIB) or args.runs not in (1, 32):
        p.error('fresh output and bounded fixture dimensions required')
    if args.worker:
        worker(args)
    elif args.candidate and args.candidate_sha256:
        compare(args)
    else:
        p.error('candidate source and hash required')


if __name__ == '__main__':
    main()
