#!/usr/bin/env python3
"""Bounded local reproduction of an included temporary file vanishing mid-copy.

Uses the viewer's exact native filters and transfer flags with a bandwidth cap
to expose a controlled rename window. Synthetic local files only, no SSH or
native-performance claim. Every trial and original failure is retained.
"""
import argparse
import hashlib
import importlib.util
import json
import os
from pathlib import Path
import platform
import random
import signal
import subprocess
import time


def sha(path):
    return hashlib.sha256(path.read_bytes()).hexdigest()


def inventory(root):
    return {str(p.relative_to(root)): sha(p) for p in sorted(root.rglob('*')) if p.is_file()}


def transfer(argv, directory, *, rename=None, destination=None):
    """Fixture output is file-backed; no unbounded pipe wait or memory capture."""
    observed = None
    with (directory/'stdout').open('xb') as out, (directory/'stderr').open('xb') as err:
        child = subprocess.Popen(argv, stdout=out, stderr=err, start_new_session=True)
        try:
            if rename is not None:
                deadline = time.monotonic() + 10
                while child.poll() is None and time.monotonic() < deadline:
                    # The receiver has started the lexically first data file.
                    # The status temporary file was present during enumeration.
                    candidates = list(destination.glob('controller/evidence/*'))
                    first = [p for p in candidates if '000-transfer' in p.name and p.stat().st_size > 0]
                    if first:
                        observed = {'receiver_file': first[0].name,
                                    'receiver_bytes': first[0].stat().st_size,
                                    'rename_monotonic_ns': time.monotonic_ns()}
                        rename[0].rename(rename[1])
                        break
                    time.sleep(.005)
                if observed is None:
                    raise RuntimeError('no controlled rename window observed')
            code = child.wait(timeout=20)
        finally:
            if child.poll() is None:
                os.killpg(child.pid, signal.SIGKILL)
                child.wait(timeout=5)
    return {'exit_code': code, 'rename': observed,
            'stdout_sha256': sha(directory/'stdout'), 'stderr_sha256': sha(directory/'stderr')}


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('--root', type=Path, required=True)
    parser.add_argument('--rsync', type=Path, default=Path('/usr/bin/rsync'))
    args = parser.parse_args()
    root = args.root.absolute()
    root.mkdir(mode=0o700, parents=True, exist_ok=False)
    helper = Path(__file__).with_name('rsync_profile.py')
    spec = importlib.util.spec_from_file_location('probe_filters', helper)
    module = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(module)
    viewer = Path(__file__).resolve().parents[3]/'viewer/tap/osviz.py'
    rules = module.native_filters(viewer)
    binary = args.rsync.resolve(strict=True)
    version = subprocess.run([str(binary), '--version'], capture_output=True, text=True,
                             timeout=5, check=True).stdout
    intent = {'schema': 'openswarm.mirror-rename-probe.v1', 'host': platform.node(),
              'platform': platform.platform(), 'rsync': str(binary), 'rsync_sha256': sha(binary),
              'version': version, 'source_sha256': sha(Path(__file__)),
              'viewer_sha256': sha(viewer), 'helper_sha256': sha(helper), 'filters': rules,
              'order': ['stable', 'rename', 'rename', 'stable', 'stable', 'rename'],
              'bandwidth_kib_s': 1024, 'block_bytes': 2 << 20, 'seed': 20261022,
              'prediction': 'stable exit 0; rename nonzero; subsequent transfer exact',
              'historical_cause_proven': False, 'native_qualified': False}
    (root/'intent.json').write_text(json.dumps(intent, indent=2)+'\n')
    block = random.Random(intent['seed']).randbytes(intent['block_bytes'])
    trials = []
    for index, mode in enumerate(intent['order']):
        trial = root/f'{index:02}-{mode}'
        source, destination = trial/'source', trial/'destination'
        evidence = source/'controller/evidence'
        evidence.mkdir(parents=True)
        destination.mkdir()
        (evidence/'000-transfer.bin').write_bytes(block)
        temporary, final = evidence/'controller-run.rc.tmp', evidence/'controller-run.rc'
        temporary.write_text('0\n')
        (source/'secrets').mkdir()
        (source/'secrets/excluded').write_text('synthetic excluded sentinel\n')
        if mode == 'stable':
            temporary.rename(final)
        argv = [str(binary), '-az', '--delete', '--bwlimit=1024']
        for rule in rules:
            argv.extend(['--filter', rule])
        argv.extend([str(source)+'/', str(destination)])
        first = trial/'first'
        first.mkdir()
        record = {'index': index, 'mode': mode, 'argv': argv,
                  'first': transfer(argv, first, rename=(temporary, final) if mode == 'rename' else None,
                                    destination=destination),
                  'first_inventory': inventory(destination)}
        followup = trial/'followup'
        followup.mkdir()
        record['followup'] = transfer(argv, followup)
        expected = {str(p.relative_to(source)): sha(p) for p in evidence.iterdir()}
        record['final_inventory'] = inventory(destination)
        record['final_exact'] = record['final_inventory'] == expected
        record['excluded_absent'] = not (destination/'secrets').exists()
        (trial/'result.json').write_text(json.dumps(record, indent=2)+'\n')
        trials.append(record)
        print(json.dumps({'index': index, 'mode': mode, 'exit_code': record['first']['exit_code'],
                          'followup_exact': record['final_exact']}), flush=True)
    passed = all(r['final_exact'] and r['excluded_absent'] and r['followup']['exit_code'] == 0
                 and ((r['first']['exit_code'] == 0) == (r['mode'] == 'stable')) for r in trials)
    result = {'intent_sha256': sha(root/'intent.json'), 'prediction_passed': passed,
              'trials': trials, 'historical_cause_proven': False, 'native_qualified': False}
    (root/'result.json').write_text(json.dumps(result, indent=2)+'\n')
    return 0 if passed else 1


if __name__ == '__main__':
    raise SystemExit(main())
