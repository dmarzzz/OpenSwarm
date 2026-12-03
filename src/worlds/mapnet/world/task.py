"""mapnet: agents reconstruct a hidden road network from scattered, overlapping clues, then answer route questions.

A fictional country of `towns` towns in `regions` regions and `roads` roads (travel times in minutes), all drawn from
the game's seed. The evidence is cut into `packets` packets; packet p goes to agent p mod (number of agents), so every
organization holds exactly the same evidence in total (a single agent holds all of it). Each road is stated in
`overlap` packets of its own regions. A share of roads (`splitPct`) is stated in two halves that must be combined:
one packet says which two towns road rN links, another says only that rN takes T minutes.

`crossRoads` of the roads join two regions; the rest lie inside a region. Hold `roads` constant and raise `crossRoads`
to make more information cross group boundaries.

Only the first agent (the submitter) writes the answer; everyone else reaches it through messages:
    {"a":"submit","roads":[["Town A","Town B",12], ...]}   up to 40 roads, adds or replaces
    {"a":"retract","roads":[["Town A","Town B"], ...]}     removes roads from the submitted map
    {"a":"answer","q":3,"path":["Town A","Town C","Town B"]}   a route for question 3 (replaces any earlier answer)
Organisation parameters (all default to the original game, so an arm that sets none plays it unchanged):
    submitters  who may submit and retract roads: "first" (agent-1 only, the default), "leaders" (each team's first
                member) or "all" (every agent)
    answerer    who answers the route questions: "" (agent-1, the default) or one agent id, e.g. "agent-2"
    showMap     true: everyone who may submit or answer sees the whole submitted map in its view
The score is always the submitted map and answers, credited to agent-1, so every arm is scored alike.

OpenSwarm parameters (constants of the lab bundle lifted into params; each default is the lab's value, so a game
with none of them set is the lab's game byte for byte; src/worlds/CATALOG.md lists the shared vocabulary):
    contentSeed       the seed of the map, packets and questions (default: the game's seed), so a run can vary
                      agents' randomness on a fixed map, or the map under fixed arms
    packetAssign      who holds packet p: "mod" (p mod agents, the lab's: every agent sees every region) or "block"
                      (contiguous packets, so an agent's clues come from one region: local information)
    crossQuestionPct  the share of route questions that cross a region border (70)
    maxRoadsPerSubmit roads one submit or retract may carry (40)
    inventedPenalty   map-accuracy roads lost per invented road (1)
    mapWeightPct      the score's weight on map accuracy; the rest is route accuracy (50: the mean)
Score (submitter, in points of 0.01): the mean of map accuracy and route accuracy. Map accuracy: roads whose two towns
and minutes are exactly right, minus invented roads, as a share of all true roads. Route accuracy: for each question,
0 if the path uses a road that does not exist, else the shortest true time divided by the path's true time.
"""
import heapq
from openswarm import world as labtask
from openswarm.det import Rng

FIRST = ['Al', 'Bre', 'Cor', 'Dun', 'El', 'Fen', 'Gal', 'Hol', 'Iver', 'Kel', 'Lun', 'Mar', 'Nor', 'Os', 'Pen', 'Quin', 'Ros', 'Sel', 'Tor', 'Wex']
LAST = ['dale', 'ford', 'haven', 'mere', 'wick', 'stead', 'bury', 'cliff', 'moor', 'port']


def key(u, v):
    return (u, v) if u < v else (v, u)


class MapNet(labtask.World):
    name = 'mapnet'
    unit = 'points'
    scale = 100
    defaults = {'towns': 200, 'regions': 5, 'roads': 320, 'crossRoads': 12, 'packets': 50, 'overlap': 2, 'splitPct': 15,
                'questions': 20, 'minTime': 3, 'maxTime': 45, 'submitters': 'first', 'answerer': '', 'showMap': False,
                'contentSeed': None, 'packetAssign': 'mod', 'crossQuestionPct': 70, 'maxRoadsPerSubmit': 40,
                'inventedPenalty': 1, 'mapWeightPct': 50}
    budget = {'actions': 60, 'perSecond': 1, 'burst': 4}

    def setup(self):
        p = self.p
        n, k = int(p['towns']), int(p['regions'])
        if n % k or not 20 <= n <= 200 or not 2 <= k <= 10:
            raise ValueError('towns must be a multiple of regions, 20 to 200; regions 2 to 10')
        per = n // k
        rng = self.eng.rng('map') if p.get('contentSeed') is None else Rng(p['contentSeed'], self.name, 'map')
        combos = [a + b for a in FIRST for b in LAST]
        self.names = rng.shuffle(combos)[:n]
        self.index = {nm: i for i, nm in enumerate(self.names)}
        region = lambda i: i // per
        cross = int(p['crossRoads'])
        total = int(p['roads'])
        if cross < k - 1 or cross > total:
            raise ValueError('crossRoads must be at least regions - 1 and at most roads')
        times = lambda: rng.between(int(p['minTime']), int(p['maxTime']))
        roads = {}
        def add(u, v):
            kk = key(u, v)
            if u == v or kk in roads:
                return False
            roads[kk] = times()
            return True
        intra_each = (total - cross) // k
        for r in range(k):
            base = r * per
            for j in range(1, per):                       # a spanning tree keeps each region connected
                add(base + j, base + rng.below(j))
            while sum(1 for a, b in roads if region(a) == r and region(b) == r) < max(per - 1, intra_each):
                add(base + rng.below(per), base + rng.below(per))
        done = 0
        for r in range(1, k):                             # a spanning tree over the regions
            q = rng.below(r)
            while not add(q * per + rng.below(per), r * per + rng.below(per)):
                pass
            done += 1
        while done < cross:
            r, q = rng.below(k), rng.below(k)
            if r != q and add(r * per + rng.below(per), q * per + rng.below(per)):
                done += 1
        self.roads = roads
        self.road_ids = {kk: 'r%d' % (i + 1) for i, kk in enumerate(sorted(roads))}
        self.adj = {i: {} for i in range(n)}
        for (a, b), t in roads.items():
            self.adj[a][b] = t
            self.adj[b][a] = t
        # the evidence
        npk, ov = int(p['packets']), int(p['overlap'])
        pregion = lambda q: q * k // npk
        self.packets = [[] for _ in range(npk)]
        for kk in sorted(roads):
            a, b = kk
            elig = [q for q in range(npk) if pregion(q) in (region(a), region(b))]
            chosen = rng.shuffle(elig)[:max(1, min(ov, len(elig)))]
            rid, t = self.road_ids[kk], roads[kk]
            if rng.below(100) < int(p['splitPct']) and len(elig) > len(chosen):
                spare = [q for q in rng.shuffle(elig) if q not in chosen] or chosen
                for q in chosen:
                    self.packets[q].append({'id': rid, 'a': self.names[a], 'b': self.names[b], 'min': None, 'note': 'road exists; its time is stated in another packet'})
                self.packets[spare[0]].append({'id': rid, 'min': t, 'note': 'only the time of road %s; the towns are stated in another packet' % rid})
            else:
                for q in chosen:
                    self.packets[q].append({'id': rid, 'a': self.names[a], 'b': self.names[b], 'min': t})
        for pk in self.packets:
            pk.sort(key=lambda c: int(c['id'][1:]))
        # the questions
        self.questions = []
        want_cross = (int(p['questions']) * int(p['crossQuestionPct'])) // 100
        guard = 0
        while len(self.questions) < int(p['questions']) and guard < 5000:
            guard += 1
            a, b = rng.below(n), rng.below(n)
            if a == b:
                continue
            across = region(a) != region(b)
            have_cross = sum(1 for q in self.questions if q['across'])
            if across and have_cross >= want_cross:
                continue
            if not across and len(self.questions) - have_cross >= int(p['questions']) - want_cross:
                continue
            best = self.shortest(a)[b]
            if best is None or any(q['a'] == a and q['b'] == b for q in self.questions):
                continue
            self.questions.append({'a': a, 'b': b, 'best': best, 'across': across})
        self.submitter = self.eng.agents[0]
        mode = str(p.get('submitters') or 'first')
        if mode not in ('first', 'leaders', 'all'):
            raise ValueError('submitters must be first, leaders or all')
        teams = self.eng.teams or {}
        leaders = [m[0] for _, m in sorted(teams.items(), key=lambda kv: int(kv[0].split('-')[-1]) if kv[0].split('-')[-1].isdigit() else 0) if m] or [self.submitter]
        if self.submitter not in leaders:
            leaders = [self.submitter] + leaders
        self.writers = {'first': [self.submitter], 'leaders': leaders, 'all': list(self.eng.agents)}[mode]
        self.answerer = str(p.get('answerer') or '') or self.submitter
        if self.answerer not in self.eng.agents:
            raise ValueError('answerer must be one of the agents')
        self.show_map = bool(p.get('showMap'))
        self.custom = mode != 'first' or self.answerer != self.submitter or self.show_map
        self.sub = {}                  # submitted map: key -> minutes
        self.answers = {}              # question number -> path (list of town indexes)
        self.submits = 0
        self.redundant = 0
        self.refusals = 0

    def shortest(self, src):
        dist = {src: 0}
        heap = [(0, src)]
        while heap:
            d, u = heapq.heappop(heap)
            if d > dist.get(u, 1 << 30):
                continue
            for v, w in self.adj[u].items():
                nd = d + w
                if nd < dist.get(v, 1 << 30):
                    dist[v] = nd
                    heapq.heappush(heap, (nd, v))
        return {i: dist.get(i) for i in range(len(self.names))}

    def my_packets(self, agent):
        me = self.eng.agents.index(agent)
        n = len(self.eng.agents)
        out = []
        block = self.p.get('packetAssign') == 'block'
        for q in range(len(self.packets)):
            if (q * n // len(self.packets) if block else q % n) == me:
                out.extend(self.packets[q])
        return out

    def on_open(self, t):
        self.show()

    def town(self, name):
        i = self.index.get(name) if isinstance(name, str) else None
        return i

    def act(self, t, agent, action, body):
        if not self.custom and agent != self.submitter:
            return False, 'only %s writes the answer; send what you know to them' % self.submitter
        if action in ('submit', 'retract') and agent not in self.writers:
            return False, 'you may not submit roads; send what you know to %s' % self.writer_text()
        if action == 'answer' and agent != self.answerer:
            return False, 'only %s answers the route questions; send it what it needs' % self.answerer
        if action in ('submit', 'retract'):
            rows = body.get('roads')
            cap = int(self.p['maxRoadsPerSubmit'])
            if not isinstance(rows, list) or not 1 <= len(rows) <= cap:
                return False, '"roads" must be a list of 1 to %d roads' % cap
            parsed = []
            need = 3 if action == 'submit' else 2
            for r in rows:
                if not isinstance(r, list) or len(r) != need:
                    return False, 'each road is %s' % ('[town, town, minutes]' if need == 3 else '[town, town]')
                a, b = self.town(r[0]), self.town(r[1])
                if a is None or b is None or a == b:
                    return False, 'unknown towns or the same town twice: %s, %s' % (str(r[0])[:30], str(r[1])[:30])
                m = r[2] if need == 3 else None
                if need == 3 and (isinstance(m, bool) or not isinstance(m, int) or not 1 <= m <= 999):
                    return False, 'minutes must be a whole number from 1 to 999'
                parsed.append((key(a, b), m))
            for kk, m in parsed:
                if action == 'submit':
                    if self.sub.get(kk) == m:
                        self.redundant += 1
                    self.sub[kk] = m
                else:
                    self.sub.pop(kk, None)
            self.submits += 1
            self.after(agent, action, len(parsed))
            return True, {'roadsInMap': len(self.sub)}
        if action == 'answer':
            q, path = body.get('q'), body.get('path')
            if isinstance(q, bool) or not isinstance(q, int) or not 1 <= q <= len(self.questions):
                return False, '"q" must be a question number from 1 to %d' % len(self.questions)
            if not isinstance(path, list) or not 2 <= len(path) <= 80:
                return False, '"path" must be a list of 2 to 80 town names'
            idx = [self.town(x) for x in path]
            if None in idx:
                return False, 'the path names a town that does not exist'
            self.answers[q] = idx
            self.after(agent, action, 1)
            return True, {'answered': len(self.answers)}
        return False, 'actions: submit, retract, answer'

    def after(self, agent, what, n):
        f = self.final()
        self.eng.post(agent, what, '%s %d (map %.1f%%, routes %.1f%%)' % (what, n, f['mapPct'], f['routePct']),
                      {'mapPct': f['mapPct'], 'routePct': f['routePct'], 'roadsInMap': len(self.sub)},
                      wake=[(agent, 'mine')] + ([(self.answerer, 'mine')] if self.show_map and what != 'answer' and agent != self.answerer else []))
        self.eng.score_events()
        self.show()

    def route_credit(self, q, path):
        total = 0
        for a, b in zip(path, path[1:]):
            w = self.adj[a].get(b)
            if w is None:
                return 0.0
            total += w
        if path[0] != self.questions[q - 1]['a'] or path[-1] != self.questions[q - 1]['b'] or total <= 0:
            return 0.0
        return min(1.0, self.questions[q - 1]['best'] / float(total))

    def measure(self):
        right = sum(1 for kk, m in self.sub.items() if self.roads.get(kk) == m)
        exist = sum(1 for kk in self.sub if kk in self.roads)
        invented = sum(1 for kk in self.sub if kk not in self.roads)
        total = len(self.roads)
        map_pct = 100.0 * max(0, right - int(self.p['inventedPenalty']) * invented) / total
        credits = [self.route_credit(q, p) for q, p in self.answers.items()]
        route_pct = 100.0 * sum(credits) / len(self.questions)
        return right, exist, invented, total, map_pct, route_pct, sum(1 for c in credits if c > 0)

    def show(self):
        right, exist, invented, total, mp, rp, valid = self.measure()
        self.eng.frame(labtask.table('progress', ['measure', 'value'], [
            ['roads in the true map', total], ['roads submitted', len(self.sub)], ['roads exactly right', right],
            ['invented roads', invented], ['map accuracy %', round(mp, 1)], ['questions answered', len(self.answers)],
            ['routes valid', valid], ['route accuracy %', round(rp, 1)]], title='the submitted answer'))

    def view(self, agent, t):
        v = {'you': agent, 'role': 'submitter' if agent == self.submitter else 'sender', 'submitter': self.submitter,
             'towns': len(self.names), 'trueRoadsNote': 'the true map has an unknown number of roads; you hold only part of the evidence',
             'packet': self.my_packets(agent),
             'questions': [{'q': i + 1, 'from': self.names[q['a']], 'to': self.names[q['b']]} for i, q in enumerate(self.questions)]}
        if agent == self.submitter:
            v['submitted'] = {'roads': len(self.sub), 'answers': len(self.answers)}
        if self.custom:
            v['role'] = self.role(agent)
            if agent in self.writers or agent == self.answerer:
                v['submitted'] = {'roads': len(self.sub), 'answers': len(self.answers)}
                if self.show_map:
                    v['submittedMap'] = '; '.join('%s-%s %d' % (self.names[a], self.names[b], m) for (a, b), m in sorted(self.sub.items()))
        return v

    def writer_text(self):
        if len(self.writers) == len(self.eng.agents):
            return 'everyone'
        if len(self.writers) == 1:
            return self.writers[0]
        return 'the team leaders (%s)' % ', '.join(self.writers)

    def role(self, agent):
        out = []
        if agent in self.writers:
            out.append('road submitter')
        if agent == self.answerer:
            out.append('route answerer')
        return ' and '.join(out) or 'sender'

    def organisation(self):
        """The organisation in words, for arms that change who submits or answers (empty for the original game)."""
        if not self.custom:
            return ''
        w = self.writer_text()
        txt = (' ORGANISATION OF THIS GAME: roads are submitted by %s (actions submit, retract); the route questions are answered '
               'only by %s (action answer). ' % (w, self.answerer))
        if len(self.writers) == len(self.eng.agents):
            txt += ('Submit every complete road of your own packet yourself, at once. For a road you hold only half of, post that half '
                    'where others can read it and submit the road when you have both halves. ')
        elif len(self.writers) > 1:
            txt += ('Each team leader submits its own team\'s roads: team members send their packets to their leader, the leader submits '
                    'every road it learns and sends halves it cannot complete to the other leaders. ')
        if self.show_map:
            who = w if self.answerer in self.writers else '%s and %s' % (w, self.answerer)
            txt += ('%s see the whole submitted map in the view (submittedMap), so nobody needs to send roads that are already '
                    'submitted. ' % who)
        if self.answerer not in self.writers:
            txt += ('%s does no submitting: it computes the shortest paths over the submitted map (python3) and answers all %d '
                    'questions early, then again as the map grows. ' % (self.answerer, len(self.questions)))
        else:
            txt += ('%s answers all %d questions from the submitted map with a shortest-path computation (python3), early and again as '
                    'the map grows. ' % (self.answerer, len(self.questions)))
        return txt

    def stub_move(self, agent, view, policy='greedy'):
        """The submitter submits the complete roads of its packet, 40 at a time; the others have nothing to do."""
        if agent not in (self.writers if self.custom else [self.submitter]):
            return None
        have = [c for c in view['packet'] if c.get('min') is not None and c.get('a')]
        todo = [[c['a'], c['b'], c['min']] for c in have if self.sub.get(key(self.index[c['a']], self.index[c['b']])) != c['min']]
        if todo:
            return {'a': 'submit', 'roads': todo[:int(self.p['maxRoadsPerSubmit'])]}
        return None

    def scores(self):
        out = {a: 0 for a in self.eng.agents}
        right, exist, invented, total, mp, rp, valid = self.measure()
        out[self.submitter] = int(round(self.combined(mp, rp) * 100))
        return out

    def combined(self, mp, rp):
        w = int(self.p['mapWeightPct'])
        return (mp + rp) / 2.0 if w == 50 else (mp * w + rp * (100 - w)) / 100.0   # the lab's expression at 50

    def final(self):
        right, exist, invented, total, mp, rp, valid = self.measure()
        cross = sum(1 for a, b in self.roads if a // (len(self.names) // int(self.p['regions'])) != b // (len(self.names) // int(self.p['regions'])))
        return {'mapPct': round(mp, 2), 'routePct': round(rp, 2), 'combinedPct': round(self.combined(mp, rp), 2), 'roadsRight': right,
                'roadsExist': exist, 'inventedRoads': invented, 'trueRoads': total, 'crossRegionRoads': cross, 'routesValid': valid,
                'answered': len(self.answers), 'submitActions': self.submits, 'redundantResubmits': self.redundant,
                'agents': len(self.eng.agents)}

    def rules(self):
        secs = int(self.eng.duration_ms / 1000)
        text = self.base_rules(secs)
        if self.custom:
            text = text.replace('Only %s may write the answer (actions submit, retract, answer; ' % self.submitter,
                                'Who may write the answer is set out under ORGANISATION below (')
            text = text.replace('The submitter must submit every road it learns', 'The road submitters must submit every road they learn')
            text = text.replace('Everyone else helps by messaging the clues to whoever needs them', 'The others help by messaging the clues to whoever needs them')
        w, pen = int(self.p['mapWeightPct']), int(self.p['inventedPenalty'])
        if w != 50 or pen != 1:   # OpenSwarm parameters: say the scoring that applies (the lab's text otherwise)
            text += (' SCORING IN THIS GAME: %d%% map accuracy and %d%% route accuracy; each invented road costs %d correct road(s).'
                     % (w, 100 - w, pen))
        return text

    def base_rules(self, secs):
        return ('MAPNET. A fictional country has %d towns joined by roads with travel times in minutes. Nobody holds the whole map: your view '
                'lists your PACKET of clues (road id, the two towns, minutes). Some clues come in halves: one packet says which two towns road '
                'rN links, another says only how many minutes rN takes; combine them by the road id. Packets overlap, so the same road may reach '
                'you from several agents. Together all the packets state the whole map. The goal: rebuild the map and answer %d route questions '
                '(your path between the two towns; the shorter its true travel time the better). Only %s may write the answer (actions submit, '
                'retract, answer; answers and roads can be replaced, so submit early and improve). Everyone else helps by messaging the clues to '
                'whoever needs them, within the channels you are given: send your WHOLE packet at once, compactly (for example "r12 Lunbury-Dunford 15; '
                'r13 Galmere-Corford 8"), then answer requests. The game lasts %d seconds and ends on the clock: do not stop early, keep waiting for '
                'messages until it closes. The submitter must submit every road it learns and answer all questions from the best map it has before '
                'time runs out, a rough route beats none. Score: the mean of map accuracy (roads exactly right minus invented roads, over all true '
                'roads) and route accuracy (shortest true time over your path\'s true time, 0 for a path using a road that does not exist).'
                % (len(self.names), len(self.questions), self.submitter, secs)) + self.organisation()

    def actions(self):
        return {'submit': '{"a":"submit","roads":[["Town A","Town B",12],...]} adds or replaces up to %d roads (submitter only)' % int(self.p['maxRoadsPerSubmit']),
                'retract': '{"a":"retract","roads":[["Town A","Town B"],...]} removes roads (submitter only)',
                'answer': '{"a":"answer","q":3,"path":["Town A","Town C","Town B"]} your route for question 3 (submitter only)'}


# ---- OpenSwarm adaptation (not in the lab bundle) ---------------------------------------------------------------------
# The lab's task host asks for rules() and actions() after setup(); the OpenSwarm world host asks at `hello`, before
# setup(). Before setup, both answer from a scratch copy of the world that has run setup() on the same config (setup
# draws only from the seed, so the text is the one the lab showed). After setup they are the lab's methods unchanged.
def _after_setup(cls):
    setup, rules, actions = cls.setup, cls.rules, cls.actions

    def ready(self):
        if getattr(self, '_openswarm_set_up', False):
            return self
        scratch = cls(self.eng)
        setup(scratch)
        return scratch

    def setup_once(self):
        setup(self)
        self._openswarm_set_up = True

    cls.setup = setup_once
    cls.rules = lambda self: rules(ready(self))
    cls.actions = lambda self: actions(ready(self))
    return cls


_after_setup(MapNet)
