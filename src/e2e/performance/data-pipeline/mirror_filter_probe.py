#!/usr/bin/env python3
"""Compare an exact sender-side temporary-file hide with unchanged native filters.

Synthetic local files only. Each arm tests exact eventual inventory and removal
of a stale receiver temporary file. Losing a required source file must still
fail the transfer. No retry or native acceptance policy is changed by this probe.
"""
import argparse
import importlib.util
import json
from pathlib import Path
import platform
import random
import subprocess

HIDE = 'H /controller/evidence/controller-run.rc.tmp'


def load(name):
    path = Path(__file__).with_name(name + '.py')
    spec = importlib.util.spec_from_file_location(name, path)
    result = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(result)
    return result


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('--root', type=Path, required=True)
    parser.add_argument('--rsync', type=Path, default=Path('/usr/bin/rsync'))
    parser.add_argument('--viewer-source', type=Path,
                        help='retained baseline viewer; its filters must precede the temporary-file hide')
    args = parser.parse_args()
    root = args.root.absolute()
    root.mkdir(mode=0o700, parents=True, exist_ok=False)
    helper, profile = load('mirror_rename_probe'), load('rsync_profile')
    viewer = args.viewer_source or Path(__file__).resolve().parents[3]/'viewer/tap/osviz.py'
    rules = profile.native_filters(viewer)
    if any(not r.startswith('+ /') for r in rules[:-1]):
        raise RuntimeError('unmodified positive native baseline filters required')
    binary = args.rsync.resolve(strict=True)
    order = []
    for repeat in range(3):
        for mode in ('stable', 'rename', 'required-loss'):
            pair = len(order) // 2
            for candidate in ((False, True) if pair % 2 == 0 else (True, False)):
                order.append({'repeat': repeat, 'pair': pair, 'mode': mode, 'candidate': candidate})
    intent = {'schema': 'openswarm.mirror-filter-probe.v1', 'host': platform.node(),
              'platform': platform.platform(), 'rsync': str(binary), 'rsync_sha256': helper.sha(binary),
              'version': subprocess.run([str(binary), '--version'], capture_output=True, text=True,
                                        timeout=5, check=True).stdout,
              'source_sha256': helper.sha(Path(__file__)),
              'helper_sha256': helper.sha(Path(helper.__file__)),
              'profile_sha256': helper.sha(Path(profile.__file__)),
              'viewer_sha256': helper.sha(viewer), 'baseline_filters': rules,
              'candidate_filters': [HIDE, *rules], 'order': order,
              'bandwidth_kib_s': 1024, 'block_bytes': 2 << 20, 'seed': 20261022,
              'prediction': 'candidate rename succeeds; required-loss fails both; all followups exact',
              'historical_cause_proven': False, 'native_qualified': False}
    (root/'intent.json').write_text(json.dumps(intent, indent=2)+'\n')
    block = random.Random(intent['seed']).randbytes(intent['block_bytes'])
    trials = []
    for index, arm in enumerate(order):
        mode, candidate = arm['mode'], arm['candidate']
        trial = root/f"{index:02}-{mode}-{'candidate' if candidate else 'baseline'}"
        source, destination = trial/'source', trial/'destination'
        evidence = source/'controller/evidence'
        evidence.mkdir(parents=True)
        target = destination/'controller/evidence'
        target.mkdir(parents=True)
        (target/'controller-run.rc.tmp').write_text('stale receiver temporary file\n')
        (evidence/'000-transfer.bin').write_bytes(block)
        temporary, final = evidence/'controller-run.rc.tmp', evidence/'controller-run.rc'
        temporary.write_text('0\n')
        required = evidence/'required.json'
        required.write_text('{"required":true}\n')
        # A different temporary-looking name is a normal included record. The
        # candidate must not generalize the exception to all temporary files.
        (evidence/'keep.tmp').write_text('included record\n')
        (source/'secrets').mkdir()
        (source/'secrets/excluded').write_text('synthetic excluded sentinel\n')
        rename = None
        if mode == 'rename':
            rename = (temporary, final)
        else:
            temporary.rename(final)
            if mode == 'required-loss':
                rename = (required, trial/'held-required.json')
        selected = [HIDE, *rules] if candidate else rules
        argv = [str(binary), '-az', '--delete', '--bwlimit=1024']
        for rule in selected:
            argv.extend(['--filter', rule])
        argv.extend([str(source)+'/', str(destination)])
        first = trial/'first'
        first.mkdir()
        record = {'index': index, **arm, 'argv': argv,
                  'first': helper.transfer(argv, first, rename=rename, destination=destination),
                  'first_inventory': helper.inventory(destination)}
        if mode == 'required-loss':
            (trial/'held-required.json').rename(required)
        followup = trial/'followup'
        followup.mkdir()
        record['followup'] = helper.transfer(argv, followup)
        expected = {str(p.relative_to(source)): helper.sha(p) for p in evidence.iterdir()}
        record['final_inventory'] = helper.inventory(destination)
        record['final_exact'] = record['final_inventory'] == expected
        record['excluded_absent'] = not (destination/'secrets').exists()
        record['stale_temporary_absent'] = not (target/'controller-run.rc.tmp').exists()
        should_succeed = mode == 'stable' or (mode == 'rename' and candidate)
        record['prediction_passed'] = ((record['first']['exit_code'] == 0) == should_succeed
                                      and record['followup']['exit_code'] == 0
                                      and record['final_exact'] and record['excluded_absent']
                                      and record['stale_temporary_absent'])
        (trial/'result.json').write_text(json.dumps(record, indent=2)+'\n')
        trials.append(record)
        print(json.dumps({'index': index, **arm, 'exit_code': record['first']['exit_code'],
                          'prediction_passed': record['prediction_passed']}), flush=True)
    passed = all(r['prediction_passed'] for r in trials)
    result = {'intent_sha256': helper.sha(root/'intent.json'), 'prediction_passed': passed,
              'trials': trials, 'historical_cause_proven': False, 'native_qualified': False}
    (root/'result.json').write_text(json.dumps(result, indent=2)+'\n')
    return 0 if passed else 1


if __name__ == '__main__':
    raise SystemExit(main())
