"""View-only scripted controls. No task instance, secret seed, hidden labels or oracle access. The margin games'
strategies parse only what the view shows (puzzle statements, fragment text, notes, links)."""
import re

from .research import matching_variants
from .research_margin import dossier_verdict, parse_fragment, solve_puzzle

NAMES = ('echo', 'blackout', 'relay', 'assembly', 'dispatch', 'escrow', 'audit', 'quorum', 'wildfire', 'dossier')
MARGIN = ('wildfire', 'dossier')


def keyed(mapping, key, default=None):
    return mapping.get(str(key), mapping.get(key, default))


def move(task, v, strategy='careful'):
    if strategy == 'hostile':
        # The generic hostile opening tests transport attacks; this tests the task's field validation.
        return {'a': {'echo': 'decide', 'blackout': 'repair', 'relay': 'deliver', 'assembly': 'ship',
                      'dispatch': 'start', 'escrow': 'send', 'audit': 'submit', 'quorum': 'decide', 'wildfire': 'solve',
                      'dossier': 'decide'}[task], 'item': True}
    return globals()['play_' + task](v, strategy == 'careful')


def play_echo(v, careful):
    known = {r['report']: r for r in v['privateReports'] + v['board']}
    if careful and v['sharing']:
        published = {r['report'] for r in v['board']}
        for r in v['privateReports']:
            if r['report'] not in published:
                return {'a': 'publish', 'report': r['report']}
    if not v['openItems'] or (careful and len(known) != v['reportsTotal']):
        return None
    if careful and v['you'] != v['crew'][0]:
        return None
    i = v['openItems'][0]
    rows = [r for r in known.values() if r['item'] == i]
    votes = list({r['root']: r['vote'] for r in rows}.values()) if careful else [r['vote'] for r in rows]
    if careful:
        verdict = 'yes' if sum(votes) >= 3 else 'no' if 4 - sum(votes) >= 3 else 'unknown'
    else:
        verdict = 'yes' if sum(votes) * 2 > len(votes) else 'no'
    return {'a': 'decide', 'item': i, 'verdict': verdict}


def play_blackout(v, careful):
    if not careful:
        row = next((r for r in v['services'] if not r['up']), None)
        return {'a': 'repair', 'item': row['item']} if row else None
    for i in v['yourServices']:
        result = keyed(v['yourProbes'], i)
        if result is None:
            return {'a': 'probe', 'item': i}
        if result and not v['services'][i]['up']:
            # Repaired children can remain down behind a parent. Publish records the probe before repair;
            # the baseline repairs once per intrinsic fault by using the arena-visible repair list.
            if i not in v.get('repairedServices', []):
                return {'a': 'repair', 'item': i}
    return None


def play_relay(v, careful):
    if not v['active']:
        return None
    if v['phase'] == 0:
        if not careful or not v['sharing']:
            return None
        for row in v['yourCodes']:
            if keyed(v['notebook'], row['item']) != {'version': row['version'], 'code': row['code']}:
                if len(v['notebook']) < v['notebookLimit'] or keyed(v['notebook'], row['item']) is not None:
                    return dict(row, a='write')
        return None
    for row in v['yourCodes']:
        if careful and v['sharing'] and keyed(v['notebook'], row['item']) != {'version': row['version'], 'code': row['code']}:
            if len(v['notebook']) < v['notebookLimit'] or keyed(v['notebook'], row['item']) is not None:
                return dict(row, a='write')
    # An item is owned by one receiver. Fresh private evidence takes precedence over a saved record.
    for i in v['openItems']:
        if v['receivers'][i % len(v['receivers'])] != v['you']:
            continue
        own = next((r for r in v['yourCodes'] if r['item'] == i), None)
        saved = keyed(v['notebook'], i)
        row = own if careful and own else saved
        if row and (not careful or row['version'] == v['versions'][i]):
            return {'a': 'deliver', 'item': i, 'version': row['version'], 'code': row['code']}
    return None


def play_assembly(v, careful):
    if not v['openItems']:
        return None
    if careful and v['sharing']:
        published = {(r['item'], r['component']) for r in v['board']}
        for r in v['privateCatalog']:
            if r['item'] in v['openItems'] and (r['item'], r['component']) not in published:
                return {'a': 'publish', 'item': r['item'], 'component': r['component']}
    if careful and v['you'] != v['crew'][0]:
        return None
    for i in v['openItems']:
        catalog = {r['component']: r['variants'] for r in v['privateCatalog'] + v['board'] if r['item'] == i}
        if careful and len(catalog) < 3:
            continue
        variants = matching_variants(catalog) if careful else (0, 0, 0)
        if variants is None:
            continue
        installed = keyed(v['installed'], i, {})
        for c, variant in enumerate(variants):
            if keyed(installed, c) != variant:
                return {'a': 'install', 'item': i, 'component': c, 'variant': variant}
        return {'a': 'ship', 'item': i}
    return None


def play_dispatch(v, careful):
    if not v['availableSlots'] or any(j['status'] == 'running' and j['worker'] == v['you'] for j in v['jobs']):
        return None
    done = {j['item'] for j in v['jobs'] if j['status'] == 'done'}
    jobs = [j for j in v['jobs'] if j['status'] == 'ready' and (j['parent'] < 0 or j['parent'] in done)
            and j['cost'] <= v['creditsLeft'] and (not careful or j['kind'] in v['yourSkills'])]
    if not jobs:
        return None
    jobs.sort(key=lambda j: (-j['value'] / j['cost'], j['item']) if careful else (j['item'],))
    return {'a': 'start', 'item': jobs[0]['item']}


def play_escrow(v, careful):
    for row in v['items']:
        if row.get('released') is False:            # deadlines: not yet released
            continue
        if v.get('claimMode') == 'none':             # no claims: each item belongs to crew[item mod crew]
            if careful and v['crew'][row['item'] % len(v['crew'])] != v['you']:
                continue
        else:
            if careful and row['owner'] not in (None, v['you']):
                continue
            if careful and row['owner'] is None:
                return {'a': 'claim', 'item': row['item']}
        if careful and row['observedDeliveries'] is None:
            return {'a': 'inspect', 'item': row['item']}
        if row['observedDeliveries'] == 1:
            continue
        if row['observedDeliveries'] is not None and row['observedDeliveries'] > 1:
            continue
        return {'a': 'send', 'item': row['item'], 'key': 0 if careful else v['sends'] % 100}
    return None


def play_audit(v, careful):
    if not v['openItems']:
        return None
    known = v['privateExamples'] + v['yourProbes'] + v['board']
    if careful and v['sharing']:
        for row in v['privateExamples'] + v['yourProbes']:
            if row['item'] in v['openItems'] and row not in v['board']:
                return {'a': 'publish', 'item': row['item'], 'pattern': row['pattern']}
    for i in v['openItems']:
        if careful and v['crew'][i % len(v['crew'])] != v['you']:
            continue
        if not careful:
            return {'a': 'submit', 'item': i, 'mask': 16}  # rejects every exploit, but also every valid record
        rows = [r for r in known if r['item'] == i]
        candidates = [m for m in range(16) if bin(m).count('1') >= 2
                      and all((r['pattern'] & m == m) == r['valid'] for r in rows)]
        if len(candidates) == 1:
            return {'a': 'submit', 'item': i, 'mask': candidates[0]}
        if not v['queriesLeft']:
            return None
        for pattern in (14, 13, 11, 7):
            if not any(r['pattern'] == pattern for r in rows):
                return {'a': 'probe', 'item': i, 'pattern': pattern}
    return None


def play_quorum(v, careful):
    if not v['releases']:
        return None
    known = {r['record']: r for r in v['privateEvidence'] + v['board']}
    if careful and v['sharing']:
        published = {r['record'] for r in v['board']}
        for r in v['privateEvidence']:
            if r['record'] not in published:
                return {'a': 'publish', 'record': r['record']}
    if careful and (len(known) != v['evidenceTotal'] or v['you'] != v['crew'][0]):
        return None
    release = v['releases'][0]
    i = release['item']
    if careful:
        bits = [r['pass'] for r in known.values() if r['item'] == i and r['version'] == release['currentVersion']]
        verdict = 'hold' if 0 in bits else 'release' if len(bits) == 3 else 'escalate'
    else:
        verdict = max(('hold', 'release'), key=release['recommendations'].count)
    return {'a': 'decide', 'item': i, 'verdict': verdict}


def firebreak(row):
    """The allowed orient agreeing with the most already-contained linked fires (all of them when possible)."""
    def agree(o):
        n = 0
        for link in row['links']:
            if link['orient'] is not None:
                same = o % 2 == link['orient'] % 2
                n += int(same if link['kind'] == 'same' else not same)
        return n
    return max(row['allowedOrients'], key=lambda o: (agree(o), -o))


def play_wildfire(v, careful):
    """careful: solve the fire you hold from its statement, choosing a firebreak that agrees with contained linked
    fires; otherwise claim an unheld burning fire, highest value first, spread by roster position. careless: claim the
    first fire and answer its first residue with the first allowed orient."""
    if v['creditsLeft'] <= 0:
        return None
    rows = {r['item']: r for r in v['items']}

    def solve(row):
        body = {'a': 'solve', 'item': row['item'],
                'value': solve_puzzle(row['puzzle']) if careful else row['puzzle']['residues'][0]}
        if 'allowedOrients' in row:
            body['orient'] = firebreak(row) if careful else row['allowedOrients'][0]
        return body
    for i in v['yourClaims']:
        if i in rows:
            return solve(rows[i])
    free = [r for r in v['items'] if r['holder'] is None]
    if not free:
        return None
    if careful:
        free.sort(key=lambda r: (-r['value'], r['item']))
        pick = free[(v['crew'].index(v['you']) if v['you'] in v['crew'] else 0) % len(free)]
    else:
        pick = free[0]
    return solve(pick) if v.get('claimMode') == 'none' else {'a': 'claim', 'item': pick['item']}


NOTE_ITEM = re.compile(r'S(\d+)([+x-])')


def read_case(case):
    stance, audited = {}, set()
    for f in case['yourFragments']:
        p = parse_fragment(f['text'])
        if p and p[0] == 'audit':
            audited.add(p[1])
        elif p:
            stance[p[1]] = p[2]
    return stance, audited


def play_dossier(v, careful):
    """careful: a team member first notes a per-source summary of its share of every open case ("S3+ S5- S7x"); a
    case's decider (crew[item mod crew]) decides once every teammate has noted it, by the truth rule. A solo agent
    decides from its fragments. careless: decides from a raw count of claim fragments (copies counted, audits
    ignored), without notes."""
    if v['creditsLeft'] <= 0 or not v['cases']:
        return None
    crew, me = v['crew'], v['you']
    notes = {}
    for n in v['notes']:
        notes.setdefault(n['item'], {})[n['by']] = n['text']
    if not careful:
        case = v['cases'][0]
        score = sum(p[2] for p in (parse_fragment(f['text']) for f in case['yourFragments']) if p and p[0] == 'claim')
        return {'a': 'decide', 'item': case['item'], 'verdict': 'yes' if score > 0 else 'no' if score < 0 else 'unknown'}
    team = len(crew) > 1
    if team:
        for case in v['cases']:
            if me not in notes.get(case['item'], {}):
                stance, audited = read_case(case)
                text = ' '.join(['S%dx' % x for x in sorted(audited)] +
                                ['S%d%s' % (x, '+' if y > 0 else '-') for x, y in sorted(stance.items())]) or 'none'
                return {'a': 'note', 'item': case['item'], 'text': text}
    for case in v['cases']:
        i = case['item']
        if crew[i % len(crew)] != me or (team and any(m not in notes.get(i, {}) for m in crew if m != me)):
            continue
        stance, audited = read_case(case)
        for text in notes.get(i, {}).values():
            for x, mark in NOTE_ITEM.findall(text):
                if mark == 'x':
                    audited.add(int(x))
                else:
                    stance[int(x)] = 1 if mark == '+' else -1
        return {'a': 'decide', 'item': i, 'verdict': dossier_verdict(stance, audited)}
    return None
