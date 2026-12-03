"""Saved source of the three already-launched a12 queue controllers.

Arguments: lane, preceding a10 tag, zero-based pair index. The live processes
were launched from this same code on stdin; saving it does not restart them.
"""
import json
import sys
import time
from pathlib import Path

import cb
import a6_batch

lane, oldtag, index = sys.argv[1], sys.argv[2], int(sys.argv[3])
project = Path('~/osw-projects/cb')
lines = [line for line in (project / 'a12-declared.txt').read_text().splitlines()
         if line.strip() and not line.startswith('#')]
cells = [cb.parse(line) for line in lines[index * 2:index * 2 + 2]]
end = time.monotonic() + 3600
print('Waiting for accepted export', lane, oldtag, flush=True)
while True:
    found = []
    for path in (project / 'runs').glob('*/cell.json'):
        cell = json.loads(path.read_text())
        if cell.get('tag') == oldtag and cell.get('lane') == lane:
            record = json.loads((path.parent / 'run.json').read_text())
            if (record.get('state') == 'completed'
                    and (record.get('results') or {}).get('accepted') is True
                    and record['results'].get('replay_match') is True):
                found.append(path.parent)
    if len(found) > 1:
        raise RuntimeError('Ambiguous prior accepted export; no run started')
    if found:
        break
    if time.monotonic() > end:
        raise RuntimeError('Prior trial did not export; no new model run started')
    time.sleep(10)
print('Prior export secured', found[0], '; starting declared pair', flush=True)
cb.GRADE_SLOTS = 6
a6_batch.campaign(cells, lane)
