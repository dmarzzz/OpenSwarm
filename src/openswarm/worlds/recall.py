"""recall: a swarm remembers facts that each member saw only once, under one of four ways of sharing memory.

The arena holds `facts` facts, each a key (f01, f02, ...) and a three-digit value. Each fact is shown to exactly one
agent, at a time drawn from the seed in the first `revealS` seconds, and stays in that agent's view for `seeForS`
seconds only. From `queryFromS` on, every agent is asked about a fact about every `queryEveryS` seconds (most often
one that another agent saw) and has `answerS` seconds to answer. A right answer scores `right` points, a wrong one
costs `wrong`, no answer scores nothing. What differs between games is `memory`, how agents may share what they saw:

    none       nobody shares; an agent knows only what it saw itself
    board      one shared board: anyone may post a fact or ask for a key; the view shows the last `boardShow` posts
    summary    the board, and every `summaryEveryS` seconds the arena writes a digest of every fact posted so far
               (one value per key, the value posted most often; at most `summaryMax` keys, the most recently posted)
    pairwise   no board: an agent may send a fact, or ask for a key, to one other agent; it lands in that agent's inbox,
               whose last `inboxShow` items the view shows

Everything an agent sends is a key the arena made and a whole number, both checked; no agent text reaches another
agent. Scores are whole points. Rules for a replayable task: tasks/base.py and playbooks/add-a-task.md.
"""
from .base import Task

MODES = ('none', 'board', 'summary', 'pairwise')
LOW, HIGH = 100, 999          # every value is a three-digit number


class Recall(Task):
    name = 'recall'
    unit = 'points'
    scale = 1
    defaults = {'memory': 'none', 'facts': 40, 'revealS': 120, 'seeForS': 15, 'queryFromS': 30, 'queryEveryS': 20, 'answerS': 45,
                'minAgeS': 10, 'ownPerMille': 200, 'right': 2, 'wrong': 1, 'boardShow': 12, 'summaryEveryS': 30, 'summaryMax': 30,
                'inboxShow': 12}
    budget = {'actions': 80, 'perSecond': 1, 'burst': 4}

    def setup(self):
        e, p = self.eng, self.p
        self.mode = p['memory']
        if self.mode not in MODES:
            raise ValueError('memory must be one of %s, not %r' % (', '.join(MODES), self.mode))
        n = int(p['facts'])
        if n < 1 or n > 99:
            raise ValueError('facts must be from 1 to 99')
        rng = e.rng('setup')
        self.keys = ['f%02d' % (i + 1) for i in range(n)]
        self.value = {k: rng.between(LOW, HIGH) for k in self.keys}
        # who sees which fact, and when: the facts in a drawn order, dealt round the agents, spread over revealS
        order = rng.shuffle(list(self.keys))
        agents = list(e.agents)
        start = rng.below(len(agents))
        reveal_ms = int(float(p['revealS']) * 1000)
        step = reveal_ms // n
        self.witness, self.seen_at = {}, {}
        for i, k in enumerate(order):
            self.witness[k] = agents[(start + i) % len(agents)]
            self.seen_at[k] = min(reveal_ms, i * step + rng.below(max(1, step)))
        # every question of the game, drawn now: (game ms, agent, key); a key is asked only after it has been seen
        every = int(float(p['queryEveryS']) * 1000)
        first = int(float(p['queryFromS']) * 1000)
        min_age = int(float(p['minAgeS']) * 1000)
        last = e.duration_ms - 5000
        self.schedule = []
        for a in agents:
            q = e.rng('questions', a)
            at = first + q.below(max(1, every))
            while every > 0 and at <= last:
                ready = [k for k in order if self.seen_at[k] + min_age <= at]
                if ready:
                    own = [k for k in ready if self.witness[k] == a]
                    other = [k for k in ready if self.witness[k] != a]
                    pool = own if own and (not other or q.chance(int(p['ownPerMille']))) else other
                    self.schedule.append((at, a, q.pick(pool)))
                at += every
        self.schedule.sort()
        self.questions = {}            # id -> {agent, key, asked, closes, state: open|right|wrong|missed, answeredAt}
        self.points = {a: 0 for a in agents}
        self.seen = {a: [] for a in agents}          # [key, game ms] in the order the agent saw them
        self.board = []                # {n, from, key, value} or {n, from, asks}
        self.inbox = {a: [] for a in agents}
        self.posted = {}               # key -> {value: count}, every value posted to the board for it
        self.posted_at = {}            # key -> board number of its latest post
        self.summary, self.summary_at, self.summaries = {}, None, 0
        self.shares = {a: 0 for a in agents}
        self.asks = {a: 0 for a in agents}
        self.item_n = 0

    def on_open(self, t):
        for k in self.keys:
            self.eng.at(self.seen_at[k], 'reveal', k)
        for i, (at, a, k) in enumerate(self.schedule):
            self.eng.at(at, 'question', [i + 1, a, k])
        if self.mode == 'summary':
            every = int(float(self.p['summaryEveryS']) * 1000)
            at = every
            while every > 0 and at < self.eng.duration_ms:
                self.eng.at(at, 'summary', None)
                at += every

    def on_timer(self, t, kind, payload):
        e = self.eng
        if kind == 'reveal':
            k, a = payload, self.witness[payload]
            self.seen[a].append([k, t])
            e.post('arena', 'reveal', '%s sees %s = %d' % (a, k, self.value[k]), {'agent': a, 'key': k, 'value': self.value[k]}, wake=[(a, 'mine')])
        elif kind == 'question':
            qid, a, k = payload
            closes = t + int(float(self.p['answerS']) * 1000)
            self.questions[qid] = {'agent': a, 'key': k, 'asked': t, 'closes': closes, 'state': 'open'}
            e.at(closes, 'expire', qid)
            e.post('arena', 'question', '%s is asked %s (seen by %s)' % (a, k, self.witness[k]),
                   {'agent': a, 'q': qid, 'key': k, 'witness': self.witness[k], 'own': self.witness[k] == a}, wake=[(a, 'mine')])
        elif kind == 'expire':
            q = self.questions[payload]
            if q['state'] == 'open':
                q['state'] = 'missed'
                e.post('arena', 'missed', '%s let question %d (%s) close unanswered' % (q['agent'], payload, q['key']),
                       {'agent': q['agent'], 'q': payload, 'key': q['key']}, wake=[(q['agent'], 'mine')])
        elif kind == 'summary':
            ranked = sorted(self.posted, key=lambda k: -self.posted_at[k])[:int(self.p['summaryMax'])]
            self.summary = {k: self.consensus(k) for k in sorted(ranked)}
            self.summary_at = t
            self.summaries += 1
            right = sum(1 for k, v in self.summary.items() if v == self.value[k])
            e.post('arena', 'summary', 'the board summary now holds %d facts (%d right)' % (len(self.summary), right),
                   {'facts': len(self.summary), 'right': right, 'postedKeys': len(self.posted)}, wake=[('*', 'board'), ('*', 'messages')])

    def consensus(self, k):
        """The value posted most often for a key; a tie goes to the smaller value (any fixed rule replays)."""
        counts = self.posted[k]
        return sorted(counts, key=lambda v: (-counts[v], v))[0]

    # --- actions -----------------------------------------------------------------------------------------------------------
    def check_key(self, body, field='key'):
        k = body.get(field)
        if not isinstance(k, str) or k not in self.value:
            return None, '"%s" must be a fact key such as "f07" (f01 to f%02d)' % (field, len(self.keys))
        return k, None

    def check_value(self, body):
        v = body.get('value')
        if isinstance(v, bool) or not isinstance(v, int) or v < LOW or v > HIGH:
            return None, '"value" must be a whole number from %d to %d' % (LOW, HIGH)
        return v, None

    def check_to(self, agent, body):
        to = body.get('to')
        if not isinstance(to, str) or to not in self.eng.agent_set or to == agent:
            return None, '"to" must be another agent id such as "agent-3"'
        return to, None

    def act(self, t, agent, action, body):
        if action == 'answer':
            return self.answer(t, agent, body)
        k, why = self.check_key(body)
        if why:
            return False, why
        if action == 'share':
            v, why = self.check_value(body)
            if why:
                return False, why
        else:
            v = None
        if self.mode == 'pairwise':
            to, why = self.check_to(agent, body)
            if why:
                return False, why
            return self.send(t, agent, to, action, k, v)
        return self.post_board(t, agent, action, k, v)

    def answer(self, t, agent, body):
        qid = body.get('q')
        if isinstance(qid, bool) or not isinstance(qid, int) or qid not in self.questions or self.questions[qid]['agent'] != agent:
            return False, '"q" must be the number of one of your questions (see "questions" in your view)'
        q = self.questions[qid]
        if q['state'] != 'open':
            return False, 'question %d is %s; it takes one answer, while it is open' % (qid, 'closed' if q['state'] == 'missed' else 'answered')
        v, why = self.check_value(body)
        if why:
            return False, why
        good = v == self.value[q['key']]
        q['state'], q['answeredAt'] = ('right' if good else 'wrong'), t
        delta = int(self.p['right']) if good else -int(self.p['wrong'])
        self.points[agent] += delta
        self.eng.post(agent, 'answer', '%s answers %s: %s (%+d)' % (agent, q['key'], 'right' if good else 'wrong', delta),
                      {'q': qid, 'key': q['key'], 'right': good, 'points': delta, 'own': self.witness[q['key']] == agent,
                       'afterMs': t - q['asked']}, wake=[(agent, 'mine')])
        self.eng.score_events([agent])
        return True, {'q': qid, 'right': good, 'points': delta}

    def post_board(self, t, agent, action, k, v):
        if self.mode == 'none':
            return False, 'nobody shares in this game: the only action is answer'
        self.item_n += 1
        item = {'n': self.item_n, 'from': agent}
        if action == 'share':
            item.update(key=k, value=v)
            counts = self.posted.setdefault(k, {})
            counts[v] = counts.get(v, 0) + 1
            self.posted_at[k] = self.item_n
            self.shares[agent] += 1
            line = '%s posts %s = %d to the board%s' % (agent, k, v, '' if v == self.value[k] else ' (wrong)')
        else:
            item['asks'] = k
            self.asks[agent] += 1
            line = '%s asks the board for %s' % (agent, k)
        self.board.append(item)
        self.eng.post(agent, 'board-' + action, line, dict(item, right=(v == self.value[k]) if v is not None else None),
                      wake=[('*', 'board'), ('*', 'messages')])
        return True, {'posted': self.item_n}

    def send(self, t, agent, to, action, k, v):
        self.item_n += 1
        item = {'n': self.item_n, 'from': agent}
        if action == 'share':
            item.update(key=k, value=v)
            self.shares[agent] += 1
            line = '%s tells %s %s = %d%s' % (agent, to, k, v, '' if v == self.value[k] else ' (wrong)')
        else:
            item['asks'] = k
            self.asks[agent] += 1
            line = '%s asks %s for %s' % (agent, to, k)
        self.inbox[to].append(item)
        self.eng.post(agent, 'dm-' + action, line, dict(item, to=to, right=(v == self.value[k]) if v is not None else None),
                      wake=[(to, 'messages'), (to, 'mine')])
        return True, {'sent': self.item_n}

    # --- reads -----------------------------------------------------------------------------------------------------------
    def view(self, agent, t):
        see = int(float(self.p['seeForS']) * 1000)
        v = {'memory': self.mode,
             'seeingNow': [{'key': k, 'value': self.value[k], 'goneInS': round((at + see - t) / 1000.0, 1)} for k, at in self.seen[agent] if at + see > t],
             'factsSeenByYou': len(self.seen[agent]),
             'factsShownSoFar': sum(1 for k in self.keys if self.seen_at[k] <= t),
             'questions': [{'q': i, 'key': q['key'], 'closesInS': round((q['closes'] - t) / 1000.0, 1)}
                           for i, q in sorted(self.questions.items()) if q['agent'] == agent and q['state'] == 'open'],
             'answered': self.tally(agent)}
        if self.mode in ('board', 'summary'):
            v['board'] = self.board[-int(self.p['boardShow']):]
            v['boardPosts'] = len(self.board)
        if self.mode == 'summary':
            v['summary'] = self.summary
            v['summaryAgeS'] = round((t - self.summary_at) / 1000.0, 1) if self.summary_at is not None else None
        if self.mode == 'pairwise':
            v['inbox'] = self.inbox[agent][-int(self.p['inboxShow']):]
            v['inboxItems'] = len(self.inbox[agent])
            v['others'] = [a for a in self.eng.agents if a != agent]
        return v

    def tally(self, agent=None):
        out = {'right': 0, 'wrong': 0, 'missed': 0, 'open': 0}
        for q in self.questions.values():
            if agent is None or q['agent'] == agent:
                out[q['state']] += 1
        return out

    def scores(self):
        return dict(self.points)

    def final(self):
        tally = self.tally()
        asked = sum(tally.values())
        others = [q for q in self.questions.values() if self.witness[q['key']] != q['agent']]
        owns = [q for q in self.questions.values() if self.witness[q['key']] == q['agent']]
        latency = sorted(q['answeredAt'] - q['asked'] for q in self.questions.values() if q['state'] == 'right')
        return {'memory': self.mode, 'facts': len(self.keys), 'questions': asked, 'right': tally['right'], 'wrong': tally['wrong'],
                'missed': tally['missed'], 'open': tally['open'],
                'recallPct': round(100.0 * tally['right'] / asked, 1) if asked else 0.0,
                'recallOthersPct': round(100.0 * sum(1 for q in others if q['state'] == 'right') / len(others), 1) if others else 0.0,
                'recallOwnPct': round(100.0 * sum(1 for q in owns if q['state'] == 'right') / len(owns), 1) if owns else 0.0,
                'answeredPct': round(100.0 * (tally['right'] + tally['wrong']) / asked, 1) if asked else 0.0,
                'medianRightMs': latency[len(latency) // 2] if latency else None,
                'shares': sum(self.shares.values()), 'asks': sum(self.asks.values()), 'sharesByAgent': self.shares,
                'boardPosts': len(self.board), 'keysOnBoard': len(self.posted), 'summaries': self.summaries,
                'directItems': sum(len(b) for b in self.inbox.values())}

    def rules(self):
        p = self.p
        head = ('RECALL. There are %d facts, each a key (f01 to f%02d) and a number from %d to %d. Each fact is shown to exactly one agent, '
                'once: it appears under "seeingNow" in that agent\'s view for %s seconds and is then gone, so write down what you see. '
                'From about %s seconds in, you are asked about a fact about every %s seconds, often one that another agent saw; your open '
                'questions are under "questions" and each closes %s seconds after it is asked. Answer with the fact\'s number: right +%d, '
                'wrong -%d, no answer 0. Score: your points. '
                % (len(self.keys), len(self.keys), LOW, HIGH, p['seeForS'], p['queryFromS'], p['queryEveryS'], p['answerS'],
                   int(p['right']), int(p['wrong'])))
        mode = {
            'none': 'In this game nobody can share: you know only the facts you saw yourself.',
            'board': ('Everyone shares one board: post a fact you know with share, or ask for a key with ask; anyone may answer an ask '
                      'by sharing. Your view shows the last %d board posts under "board"; older posts scroll away. Posts can be wrong.'
                      % int(p['boardShow'])),
            'summary': ('Everyone shares one board: post a fact you know with share, or ask for a key with ask; anyone may answer an ask '
                        'by sharing. Your view shows the last %d board posts under "board"; older posts scroll away. Every %s seconds '
                        'the arena also writes "summary": every key posted so far with the value posted most often (at most %d keys, '
                        'the most recently posted). Posts, and so the summary, can be wrong.' % (int(p['boardShow']), p['summaryEveryS'], int(p['summaryMax']))),
            'pairwise': ('There is no board. You may send a fact you know to ONE other agent with share, or ask ONE other agent for a key '
                         'with ask. What others send you lands under "inbox" in your view (the last %d items). Reaching everyone '
                         'takes one action per agent. What you are sent can be wrong.' % int(p['inboxShow'])),
        }[self.mode]
        return head + mode

    def actions(self):
        out = {'answer': '\'{"a":"answer","q":Q,"value":N}\' answers your question Q with the number N'}
        if self.mode in ('board', 'summary'):
            out['share'] = '\'{"a":"share","key":"f07","value":N}\' posts fact f07 = N to the board'
            out['ask'] = '\'{"a":"ask","key":"f07"}\' asks the board for fact f07'
        elif self.mode == 'pairwise':
            out['share'] = '\'{"a":"share","to":"agent-3","key":"f07","value":N}\' sends fact f07 = N to agent-3 only'
            out['ask'] = '\'{"a":"ask","to":"agent-3","key":"f07"}\' asks agent-3 for fact f07'
        return out
