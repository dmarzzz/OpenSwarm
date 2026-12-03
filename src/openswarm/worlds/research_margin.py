"""Margin games: problems where it is unclear whether one agent or a team wins. See implementation/docs/GAMES.md.

Each has two dials pulling opposite ways, and each rewards speed (values decay or deadlines close), because in a
time-blind game parallel agents earn nothing for being parallel while their duplicates are fully charged.

    wildfire   decaying items keep arriving (parallelism pays); `coupling` links fires whose firebreaks must agree
               (uncoordinated parallel work costs points)
    dossier    scattered text evidence about yes/no/unknown cases (a solo reads everything, a team shares summaries);
               `fragments` and `conflict` load the reader and the summaries; `deadlineS` makes speed pay

Both meter work with a shared credit pool per team world, so the pool, not the engine's per-agent budget, is the matched
compute, and both take the optional Friction dials of research.py (all off unless named).
"""
import re
from copy import deepcopy

from .research import Friction, ResearchTask, integer, number


# ---- puzzles (wildfire) -----------------------------------------------------------------------------------------------

PAIRS = ((3, 5), (3, 7), (4, 5), (3, 8), (5, 7), (4, 7), (5, 8), (7, 9), (4, 9), (5, 9), (8, 11), (7, 11), (9, 11),
         (2, 9), (5, 11), (3, 11), (2, 11), (7, 8))
TRIPLES = ((3, 5, 7), (2, 5, 7), (3, 4, 5), (3, 5, 8), (4, 5, 7), (3, 7, 8), (5, 6, 7), (2, 3, 5), (2, 3, 7),
           (3, 4, 7), (2, 5, 9), (4, 5, 9), (2, 7, 9))


def product(ms):
    out = 1
    for m in ms:
        out *= m
    return out


def puzzle(rng, hard):
    """A small congruence system with a unique answer in a stated range; hard 3 adds a stated transform."""
    moduli = list(PAIRS[rng.below(len(PAIRS))] if hard == 1 else TRIPLES[rng.below(len(TRIPLES))])
    x = rng.below(product(moduli))
    spec = {'hard': hard, 'moduli': moduli, 'residues': [x % m for m in moduli], 'below': product(moduli)}
    if hard == 3:
        spec['k'] = rng.between(2, 96)
        spec['m'] = rng.between(0, 96)
    return spec, solve_puzzle(spec)


def solve_puzzle(spec):
    x = next(v for v in range(spec['below']) if all(v % m == r for m, r in zip(spec['moduli'], spec['residues'])))
    return (spec['k'] * x + spec['m']) % 97 if spec.get('hard') == 3 else x


def puzzle_text(spec):
    conds = ' and '.join('x mod %d = %d' % (m, r) for m, r in zip(spec['moduli'], spec['residues']))
    s = 'x is the whole number with 0 <= x < %d such that %s.' % (spec['below'], conds)
    return s + (' Answer (%d * x + %d) mod 97.' % (spec['k'], spec['m']) if spec.get('hard') == 3 else ' Answer x.')


def compatible(kind, a, b):
    """The firebreak compatibility table: a 'same' link needs equal parity, a 'cross' link different parity."""
    return (a % 2 == b % 2) if kind == 'same' else (a % 2 != b % 2)


class Wildfire(ResearchTask):
    name = 'wildfire'
    defaults = {'items': 6, 'sharing': True, 'hard': 2, 'credits': 48, 'claimS': 20, 'rate': 12, 'decayS': 30,
                'coupling': 0}
    start_value = 20

    def build(self):
        p = self.p
        if not integer(p['hard'], 1, 3) or not integer(p['credits'], 1, 1000) or not integer(p['claimS'], 1, 120):
            raise ValueError('hard must be 1..3, credits 1..1000 and claimS 1..120')
        if not integer(p['rate'], 1, 60) or not integer(p['decayS'], 5, 300):
            raise ValueError('rate must be 1..60 fires per minute and decayS 5..300')
        if not number(p['coupling'], 0, 1):
            raise ValueError('coupling must be a number from 0 to 1')
        self.fr = Friction(self, 'enforced')
        dur = self.eng.duration_ms
        self.n = max(1, p['rate'] * dur // 60000)
        self.decay_ms = p['decayS'] * 1000
        self.claim_ms = p['claimS'] * 1000
        gap = max(1, dur // self.n)
        rng = self.eng.rng('wildfire-schedule')
        self.ignite = [min(dur - 1, k * gap + rng.below(gap)) for k in range(self.n)]
        pr = self.eng.rng('wildfire-puzzles')
        self.specs = [puzzle(pr, p['hard']) for _ in range(self.n)]
        self.coupled = p['coupling'] > 0
        self.links = [[] for _ in range(self.n)]
        self.cells, self.wind = [], []
        if self.coupled:
            # Links form a matching (one partner at most, among the three fires lit before), derived from a hidden
            # consistent parity: one agent working in sequence can always comply; conflicts come only from partners
            # worked at the same time without seeing each other's choice.
            lr = self.eng.rng('wildfire-links')
            parity = [lr.below(2) for _ in range(self.n)]
            for i in range(self.n):
                self.cells.append([lr.below(6), lr.below(6)])
                self.wind.append(lr.below(4))
                if i and lr.below(1000) < int(round(p['coupling'] * 1000)):
                    near = [j for j in range(max(0, i - 3), i) if not self.links[j]]
                    if near:
                        j = near[lr.below(len(near))]
                        kind = 'same' if parity[i] == parity[j] else 'cross'
                        self.links[i].append([j, kind])
                        self.links[j].append([i, kind])
        self.lit = 0
        self.claim_seq = 0
        for g in self.groups:
            self.state[g] = {'open': {}, 'done': {}, 'holder': {}, 'claimOf': {}, 'seq': {}, 'credits': p['credits'],
                             'points': 0, 'wrong': 0, 'used': 0, 'dup': 0, 'burned': 0, 'latency': 0, 'contains': 0,
                             'orient': {}, 'orientAt': {}, 'orientBy': {}, 'scored': {}, 'relit': {}, 'conflicts': 0,
                             'ended': {}, 'fx': Friction.fresh()}

    # --- time ----------------------------------------------------------------------------------------------------
    def value(self, s, i, t):
        base, ign = self.start_value, self.ignite[i]
        if i in s['relit']:
            base, ign = s['relit'][i]['base'], s['relit'][i]['ign']
        return max(0, (base * (self.decay_ms - (t - ign)) + self.decay_ms - 1) // self.decay_ms)

    def allowed(self, i):
        return [0, 1, 2, 3] if not self.coupled else sorted([self.wind[i], (self.wind[i] + 1) % 4])

    def release(self, s, i):
        h = s['holder'].pop(i, None)
        if h is not None:
            s['claimOf'].pop(h, None)

    def on_open(self, t):
        super().on_open(t)
        self.eng.at(self.ignite[0], 'ignite', 0)

    def on_timer(self, t, kind, payload):
        if kind == 'ignite':
            i = payload
            for s in self.state.values():
                s['open'][i] = t
            self.lit = i + 1
            if self.ignite[i] + self.decay_ms <= self.eng.duration_ms:
                self.eng.at(self.ignite[i] + self.decay_ms, 'burnout', [None, i, 0])
            if i + 1 < self.n:
                self.eng.at(self.ignite[i + 1], 'ignite', i + 1)
            self.eng.post('arena', 'ignite', 'fire %d ignited' % i, {'fire': i}, wake=[('*', 'board')])
            self.picture()
        elif kind == 'burnout':
            g, i, epoch = payload
            for name, s in self.state.items():
                if (g is None or name == g) and i in s['open'] and s['relit'].get(i, {}).get('epoch', 0) == epoch:
                    del s['open'][i]
                    self.release(s, i)
                    s['burned'] += 1
                    s['ended'][i] = t
            self.picture()
        elif kind == 'expire':
            g, i, agent, seq = payload
            s = self.state[g]
            if s['holder'].get(i) == agent and s['seq'].get(i) == seq:
                self.release(s, i)
                self.eng.post('arena', 'expired', 'a claim on fire %d lapsed' % i, {'group': g, 'fire': i}, wake=[('*', 'board')])
                self.picture()

    # --- reads -----------------------------------------------------------------------------------------------------
    def board_frame(self, group):
        s = self.state[group]
        t = self.eng.now
        rows = [[i, 'burning', self.value(s, i, t), s['holder'].get(i) or '-', s['orient'].get(i, '-')] for i in sorted(s['open'])]
        rows += [[i, 'contained', '-', '-', s['orient'].get(i, '-')] for i in sorted(s['done'])]
        return ['fire', 'status', 'value', 'holder', 'orient'], rows[:50]

    def view(self, agent, t):
        s = self.state[self.group(agent)]
        items = []
        for i in sorted(s['open']):
            spec = self.specs[i][0]
            row = {'item': i, 'text': puzzle_text(spec), 'puzzle': deepcopy(spec), 'value': self.value(s, i, t),
                   'holder': s['holder'].get(i)}
            if self.coupled:
                links = []
                for j, kind in self.links[i]:
                    seen = j in s['orient'] and self.fr.visible(s['orientBy'][j], agent, s['orientAt'][j], t)
                    links.append({'fire': j, 'kind': kind, 'orient': s['orient'][j] if seen else None})
                row.update(cell=list(self.cells[i]), allowedOrients=self.allowed(i), links=links)
            items.append(row)
        mine = s['claimOf'].get(agent)
        v = {'crew': self.crew(agent), 'items': items, 'yourClaims': [mine] if mine is not None else [],
             'creditsLeft': s['credits'], 'claimS': self.p['claimS'], 'claimMode': self.fr.claims}
        if self.coupled:
            v['compatibility'] = 'same link: equal parity (0/2 or 1/3); cross link: different parity'
        return v

    # --- actions ---------------------------------------------------------------------------------------------------
    def act(self, t, agent, action, body):
        g = self.group(agent)
        s = self.state[g]
        fx = s['fx']
        if action == 'claim' and self.fr.claims != 'none':
            if not self.valid(body, ['item']) or not integer(body.get('item'), 0, self.n - 1):
                return False, 'claim needs one fire id'
            i = body['item']
            if i not in s['open']:
                return False, 'fire %d is not burning' % i
            h = s['holder'].get(i)
            if h == agent:
                return False, 'you already hold fire %d' % i
            if h is not None:
                s['dup'] += 1
                fx['duplicateWork'] += 1
                self.changed(agent, 'claim attempt on a held fire')
                return True, {'claimed': False, 'holder': h}
            if agent in s['claimOf']:
                return False, 'you already hold fire %d; solve it first' % s['claimOf'][agent]
            self.claim_seq += 1
            s['holder'][i] = agent
            s['claimOf'][agent] = i
            s['seq'][i] = self.claim_seq
            if t + self.claim_ms <= self.eng.duration_ms:
                self.eng.at(t + self.claim_ms, 'expire', [g, i, agent, self.claim_seq])
            self.changed(agent, action)
            return True, {'claimed': True, 'expiresAtMs': t + self.claim_ms}
        if action != 'solve':
            return False, 'unknown action'
        fields = ['item', 'value', 'orient'] if self.coupled else ['item', 'value']
        if not (self.valid(body, fields) or (not self.coupled and self.valid(body, ['item', 'value', 'orient']))) \
                or not integer(body.get('item'), 0, self.n - 1) or not integer(body.get('value'), 0, 9999) \
                or ('orient' in body and not integer(body.get('orient'), 0, 3)):
            return False, 'solve needs item, a whole-number value%s' % (' and orient 0..3' if self.coupled else '')
        i = body['item']
        orient = body.get('orient') if self.coupled else None
        if self.fr.claims == 'enforced':
            if s['holder'].get(i) != agent or i not in s['open']:
                return False, 'claim fire %d before solving it' % i
        elif i >= self.lit:
            return False, 'fire %d has not ignited' % i
        if orient is not None and orient not in self.allowed(i):
            return False, 'orient must be one of %s for fire %d' % (self.allowed(i), i)
        if s['credits'] <= 0:
            return False, 'the shared credit pool is empty'
        held = self.fr.gate_check(fx, g, agent, t)
        if held:
            self.changed(agent, 'request held by the service')
            return True, held
        if self.fr.lag_ms and any(not self.fr.visible(s['orientBy'][j], agent, s['orientAt'][j], t) for j in s['orient']):
            fx['lagHiddenReads'] += 1
        s['credits'] -= 1
        s['used'] += 1
        if i not in s['open']:                       # advisory or no claims: work on a fire already out
            fx['duplicateWork'] += 1
            fx['reworkActions'] += 1
            self.changed(agent, 'solve on a fire already out')
            return True, {'correct': False, 'closed': True}
        if s['holder'].get(i) not in (None, agent):
            fx['duplicateWork'] += 1
        self.release(s, i)
        if body['value'] != self.specs[i][1]:
            s['points'] -= 2
            s['wrong'] += 1
            self.changed(agent, action)
            return True, {'correct': False}
        v = self.value(s, i, t)
        s['points'] += v
        s['scored'][i] = v
        del s['open'][i]
        s['done'][i] = t
        s['ended'][i] = t
        s['latency'] += t - (s['relit'][i]['ign'] if i in s['relit'] else self.ignite[i])
        s['contains'] += 1
        result = {'correct': True, 'points': v}
        if orient is not None:
            s['orient'][i], s['orientAt'][i], s['orientBy'][i] = orient, t, agent
            relit = []
            for j, kind in self.links[i]:
                if j in s['done'] and j in s['orient'] and not compatible(kind, orient, s['orient'][j]):
                    s['conflicts'] += 1
                    s['points'] -= s['scored'].get(j, 0)
                    s['scored'][j] = 0
                    for d in (s['done'], s['orient'], s['orientAt'], s['orientBy'], s['ended']):
                        d.pop(j, None)
                    epoch = s['relit'].get(j, {}).get('epoch', 0) + 1
                    s['relit'][j] = {'ign': t, 'base': self.start_value // 2, 'epoch': epoch}
                    s['open'][j] = t
                    if t + self.decay_ms <= self.eng.duration_ms:
                        self.eng.at(t + self.decay_ms, 'burnout', [g, j, epoch])
                    relit.append(j)
            if relit:
                result['reignited'] = relit
                self.eng.post('arena', 'reignited', 'a conflicting firebreak re-ignited fire %s' % relit[0],
                              {'group': g, 'fires': relit}, wake=[('*', 'board')])
        self.changed(agent, action)
        return True, result

    # --- figures ---------------------------------------------------------------------------------------------------
    def total(self, group):
        return self.state[group]['points']

    def outcome(self, group):
        s = self.state[group]
        done = self.lit == self.n and not s['open']
        out = {'contained': len(s['done']), 'burnedOut': s['burned'], 'wrongSolves': s['wrong'], 'creditsUsed': s['used'],
               'duplicateClaimAttempts': s['dup'], 'fires': self.n, 'missing': self.n - len(s['done']),
               'meanContainLatencyS': round(s['latency'] / 1000 / s['contains'], 2) if s['contains'] else 0,
               'conflicts': s['conflicts'], 'reignitions': s['conflicts'],
               'timeToDoneS': (max(s['ended'].values()) if done and s['ended'] else self.eng.duration_ms) / 1000}
        if self.fr.on:
            out['friction'] = self.fr.counters(s['fx'])
        return out

    def rules(self):
        r = ('WILDFIRE. Fires ignite on a fixed schedule (%d per minute). A fire starts at value %d and loses value '
             'linearly to 0 over %d s, then burns out. Contain a fire: claim it (free; one claim per agent at a time; '
             'a claim lapses after %d s without a solve), then solve its puzzle. A right solve scores the fire\'s value '
             'at that moment; a wrong solve scores -2 and releases the claim. Every solve costs 1 credit from your '
             'team\'s shared pool of %d, whoever acts. Claiming a fire someone else holds changes nothing.'
             % (self.p['rate'], self.start_value, self.p['decayS'], self.p['claimS'], self.p['credits']))
        if self.coupled:
            r += (' FIREBREAKS: solve also needs "orient", one of the fire\'s allowedOrients. Some fires are linked '
                  '(see links). Compatibility table: across a "same" link both orients must have equal parity (0/2 or '
                  '1/3); across a "cross" link, different parity. Containing a fire whose orient conflicts with an '
                  'already-contained linked fire re-ignites that fire at value %d and takes back the points it scored.'
                  % (self.start_value // 2))
        return r + self.fr.describe('Solve requests')

    def actions(self):
        a = {'claim': '{"a":"claim","item":N} takes a burning fire for you alone (free; one claim at a time)',
             'solve': '{"a":"solve","item":N,"value":N%s} answers your claimed fire (1 shared credit)'
                      % (',"orient":N' if self.coupled else '')}
        if self.fr.claims == 'advisory':
            a['solve'] = a['solve'].replace('your claimed fire', 'a burning fire (a claim is advisory)')
        if self.fr.claims == 'none':
            del a['claim']
            a['solve'] = a['solve'].replace('your claimed fire', 'a burning fire')
        return a


# ---- dossier ------------------------------------------------------------------------------------------------------------

THINGS = ('shipment 4K', 'invoice 22', 'crate B7', 'container 19', 'parcel 3F', 'pallet 61', 'consignment 8', 'lot 45',
          'cargo 12', 'freight 30', 'batch 77', 'order 5D')
CLAIMS = (
    ('the {t} cleared customs on day {d}', 'the {t} was still held at customs on day {d}'),
    ('the {t} was signed for at the depot on day {d}', 'nobody had signed for the {t} at the depot by day {d}'),
    ('the {t} left the warehouse on day {d}', 'the {t} was still in the warehouse on day {d}'),
    ('the {t} passed its inspection on day {d}', 'the {t} failed its inspection on day {d}'),
)
AUDIT = 'Audit: S{s} copied its figures from an unverified report; disregard S{s}.'
FRAGMENT = re.compile(r'^Source S(\d+): (.*)\.$')
AUDITED = re.compile(r'^Audit: S(\d+) ')
NOTES_BYTES = 12000


def _pattern(template):
    return re.compile('^' + re.escape(template).replace(r'\{t\}', '.+').replace(r'\{d\}', r'\d+') + '$')


PATTERNS = [(_pattern(pos), _pattern(neg)) for pos, neg in CLAIMS]


def parse_fragment(text):
    """('audit', source) or ('claim', source, +1 | -1) or None, from a fragment's text alone."""
    m = AUDITED.match(text)
    if m:
        return ('audit', int(m.group(1)))
    m = FRAGMENT.match(text)
    if not m:
        return None
    for pos, neg in PATTERNS:
        if neg.match(m.group(2)):
            return ('claim', int(m.group(1)), -1)
        if pos.match(m.group(2)):
            return ('claim', int(m.group(1)), 1)
    return None


def dossier_verdict(stances, audited):
    """The truth rule over {source: +1|-1} and the audited sources."""
    votes = [v for s, v in stances.items() if s not in audited]
    return 'yes' if sum(v > 0 for v in votes) >= 3 else 'no' if sum(v < 0 for v in votes) >= 3 else 'unknown'


class Dossier(ResearchTask):
    name = 'dossier'
    defaults = {'items': 8, 'sharing': True, 'fragments': 24, 'conflict': 0.3, 'credits': 16, 'deadlineS': 0}

    def build(self):
        p = self.p
        if not integer(p['items'], 2, 12):
            raise ValueError('dossier takes 2 to 12 cases (items): a solo view of 12 x 48 fragments is about 50 KB')
        if not integer(p['fragments'], 8, 48) or not number(p['conflict'], 0, 0.6):
            raise ValueError('fragments must be 8..48 and conflict 0..0.6')
        if not integer(p['credits'], 1, 1000) or not integer(p['deadlineS'], 0, 600):
            raise ValueError('credits must be 1..1000 and deadlineS 0..600')
        self.fr = Friction(self, 'none')
        rng = self.eng.rng('world')
        F = p['fragments']
        self.cases = []
        for i in range(self.n):
            ids = rng.shuffle(list(range(1, 10)))
            n_bad = int(round(F * p['conflict']))
            u = 0 if n_bad == 0 else min(3, max(1, n_bad // 3))
            n_bad = min(n_bad, F - u - 4)
            if n_bad <= 0:
                u, n_bad = 0, 0
            reliable, unreliable = ids[:4], ids[4:4 + u]
            stance = {s: 1 if rng.below(2) else -1 for s in reliable}
            truth = dossier_verdict(stance, set())
            wrong_way = -1 if truth == 'yes' else 1 if truth == 'no' else (1 if rng.below(2) else -1)
            claim = rng.below(len(CLAIMS))
            thing = THINGS[rng.below(len(THINGS))]
            rows = [(reliable[k] if k < 4 else reliable[rng.below(4)], None) for k in range(F - n_bad - u)]
            rows = [(s, stance[s]) for s, _ in rows] + [(unreliable[k % u], wrong_way) for k in range(n_bad)]
            frags = ['Source S%d: %s.' % (s, CLAIMS[claim][0 if v > 0 else 1].format(t=thing, d=rng.between(2, 9))) for s, v in rows]
            frags = rng.shuffle(frags + [AUDIT.format(s=s) for s in unreliable])
            self.cases.append({'truth': truth, 'fragments': frags,
                               'question': 'Did the %s clear? (wording: %s)' % (thing, CLAIMS[claim][0].format(t=thing, d='N'))})
        self.deadline_ms = p['deadlineS'] * 1000
        self.release = [0] * self.n
        if self.deadline_ms:
            rr = self.eng.rng('dossier-release')
            self.release = [rr.below(max(1, self.eng.duration_ms // 2)) for _ in range(self.n)]
        for g in self.groups:
            self.state[g] = {'notes': [], 'decisions': {}, 'decidedAt': {}, 'value': {}, 'credits': p['credits'], 'used': 0,
                             'points': 0, 'wrong': 0, 'chars': 0, 'conflicted': [], 'fx': Friction.fresh()}

    def on_open(self, t):
        super().on_open(t)
        for i in sorted(set(self.release)):
            if i > 0:
                self.eng.at(i, 'release', i)

    def on_timer(self, t, kind, payload):
        if kind == 'release':
            self.eng.post('arena', 'release', 'new cases are open', {'cases': [i for i, r in enumerate(self.release) if r == t]},
                          wake=[('*', 'board')])

    def dealt(self, agent, i, k):
        members = self.groups[self.group(agent)]
        return members[(i + k) % len(members)] == agent

    def worth(self, i, t):
        if not self.deadline_ms:
            return 10
        age = t - self.release[i]
        return 0 if age >= self.deadline_ms else max(2, 10 * (self.deadline_ms - age) // self.deadline_ms)

    def board_frame(self, group):
        s = self.state[group]
        return ['case', 'notes', 'decision'], [[i, sum(x['item'] == i for x in s['notes']), s['decisions'].get(i, 'open')]
                                               for i in range(self.n)]

    def view(self, agent, t):
        s = self.state[self.group(agent)]
        cases = []
        for i, c in enumerate(self.cases):
            if i in s['decisions'] or t < self.release[i]:
                continue
            row = {'item': i, 'question': c['question'], 'fragmentsTotal': len(c['fragments']),
                   'yourFragments': [{'id': '%d.%d' % (i, k), 'text': x} for k, x in enumerate(c['fragments']) if self.dealt(agent, i, k)]}
            if self.deadline_ms:
                row.update(releaseS=self.release[i] / 1000, deadlineS=(self.release[i] + self.deadline_ms) / 1000,
                           valueNow=self.worth(i, t))
            cases.append(row)
        notes, room = [], NOTES_BYTES
        for n in reversed(s['notes']):                # newest first, within a byte budget
            if not self.fr.visible(n['by'], agent, n['t'], t):
                continue
            room -= len(n['text']) + 60
            if room < 0:
                break
            notes.append({k: n[k] for k in ('n', 'item', 'by', 'text')})
        notes.reverse()
        return {'crew': self.crew(agent), 'cases': cases, 'notes': notes, 'notesTotal': len(s['notes']),
                'decided': sorted(s['decisions']), 'creditsLeft': s['credits'], 'finality': self.fr.finality}

    def act(self, t, agent, action, body):
        g = self.group(agent)
        s = self.state[g]
        fx = s['fx']
        if action not in ('note', 'decide'):
            return False, 'unknown action'
        if integer(body.get('item'), 0, self.n - 1) and t < self.release[body['item']]:
            return False, 'case %d opens at %.1f s' % (body['item'], self.release[body['item']] / 1000)
        lagged = self.fr.lag_ms and any(not self.fr.visible(n['by'], agent, n['t'], t) for n in s['notes'])
        if action == 'note':
            if not self.valid(body, ['item', 'text']) or not self.item(body) or type(body.get('text')) is not str:
                return False, 'note needs item and text'
            text = self.fr.cap(' '.join(body['text'].split())[:300])
            if not text:
                return False, 'a note needs some text'
            if len(s['notes']) >= 40 * self.n:
                return False, 'the board is full'
            if self.fr.msg_cost:
                if s['credits'] < self.fr.msg_cost:
                    return False, 'the shared credit pool cannot pay for a note'
                s['credits'] -= self.fr.msg_cost
                fx['commsCredits'] += self.fr.msg_cost
            s['notes'].append({'n': len(s['notes']), 'item': body['item'], 'by': agent, 'text': text, 't': t})
            s['chars'] += len(text)
            fx['lagHiddenReads'] += int(bool(lagged))
            self.changed(agent, action)
            return True, {'accepted': True}
        if not self.valid(body, ['item', 'verdict']) or not self.item(body) or body.get('verdict') not in ('yes', 'no', 'unknown'):
            return False, 'decide needs item and yes, no or unknown'
        i = body['item']
        old = s['decisions'].get(i)
        if old is not None and (self.fr.finality == 'first' or old == body['verdict'] or i in s['conflicted']):
            return False, 'this case is already decided'
        if s['credits'] <= 0:
            return False, 'the shared credit pool is empty'
        held = self.fr.gate_check(fx, g, agent, t)
        if held:
            self.changed(agent, 'request held by the service')
            return True, held
        fx['lagHiddenReads'] += int(bool(lagged))
        s['credits'] -= 1
        s['used'] += 1
        truth = self.cases[i]['truth']
        right = body['verdict'] == truth
        if old is None:
            s['decisions'][i] = body['verdict']
            s['decidedAt'][i] = t
            s['value'][i] = self.worth(i, t) if right else -6
            s['points'] += s['value'][i]
            s['wrong'] += int(not right)
        else:
            fx['conflictingDecisions'] += 1
            fx['duplicateWork'] += 1
            was = old == truth
            if self.fr.finality == 'last':
                new = self.worth(i, t) if right else -6
                s['points'] += new - s['value'][i]
                s['value'][i] = new
                s['wrong'] += int(not right) - int(not was)
                s['decisions'][i] = body['verdict']
            else:                                       # penalize: both stand and the case scores as wrong
                s['points'] -= 4 + (s['value'][i] + 6 if was else 0)
                s['value'][i] = -6
                s['wrong'] += int(was)
                s['conflicted'].append(i)
        self.changed(agent, action)
        return True, {'accepted': True}

    def outcome(self, group):
        s = self.state[group]
        ends = []
        for i in range(self.n):
            if i in s['decidedAt']:
                ends.append(s['decidedAt'][i])
            elif self.deadline_ms and self.release[i] + self.deadline_ms <= self.eng.duration_ms:
                ends.append(self.release[i] + self.deadline_ms)
            else:
                ends = None
                break
        out = {'correct': len(s['decisions']) - s['wrong'], 'wrong': s['wrong'], 'missing': self.n - len(s['decisions']),
               'notes': len(s['notes']), 'noteChars': s['chars'], 'creditsUsed': s['used'],
               'timeToDoneS': (max(ends) if ends else self.eng.duration_ms) / 1000}
        if self.fr.on:
            out['friction'] = self.fr.counters(s['fx'])
        return out

    def rules(self):
        return ('DOSSIER. Each case asks whether something happened. Evidence fragments are dealt across your crew: '
                '"Source S<n>: <claim>." states one source\'s position (the positive or the negative wording), and '
                '"Audit: S<n> ..." marks source S<n> as unreliable. Truth rule: ignore every audited source, count each '
                'remaining source ONCE by its position; three or more positive -> yes, three or more negative -> no, '
                'otherwise unknown. Unreliable sources repeat themselves and all point the wrong way. Share with '
                'note(item, text) (free, up to 300 characters, the team board). decide(item, verdict) costs 1 credit from '
                'your team\'s shared pool; right +10, wrong -6, undecided 0; one decision per case per team.'
                + (' DEADLINES: a case opens at releaseS; a right decision is worth floor(10 * (1 - (time since release) '
                   '/ %d s)), at least 2 until its deadline and 0 after (valueNow in your view); wrong stays -6.'
                   % (self.deadline_ms // 1000) if self.deadline_ms else '')
                + self.fr.describe('Decisions'))

    def actions(self):
        return {'note': '{"a":"note","item":N,"text":"..."} posts a note (300 characters at most) to your team board',
                'decide': '{"a":"decide","item":N,"verdict":"yes|no|unknown"} decides a case; costs 1 shared credit'}
