"""sites: a congestion game with asynchronous moves.

There are several sites. A site pays its rate to each occupant while it holds at most its capacity, and shares
rate x capacity equally when it holds more. Every agent is on exactly one site at all times (the first placement
is drawn from the seed) and may move at any time; a move costs a fee and an agent must stay a few seconds between
moves. Sites change on a schedule. Pay accrues per millisecond, so an agent keeps earning while it thinks.

Scores are whole millionths of a point, integrated exactly between consecutive inputs.
"""
from .base import Task


class Sites(Task):
    name = 'sites'
    unit = 'points'
    scale = 1000000
    defaults = {'sites': 10, 'capacitySlack': 1.1, 'rateLow': 2, 'rateHigh': 10, 'feePoints': 20, 'staySeconds': 5,
                'changeEveryS': 45, 'changes': None}
    budget = {'actions': 25, 'perSecond': 0.5, 'burst': 2}

    def setup(self):
        e, p = self.eng, self.p
        rng = e.rng('setup')
        k, n = int(p['sites']), len(e.agents)
        weights = [1 + rng.below(9) for _ in range(k)]
        total = int(n * float(p['capacitySlack']))
        self.cap = [max(1, total * w // sum(weights)) for w in weights]
        # smaller sites pay more per head: the good places are scarce
        order = sorted(range(k), key=lambda i: self.cap[i])
        lo, hi = int(p['rateLow']), int(p['rateHigh'])
        self.rate = [0] * k                      # micro-points per millisecond per occupant = points per second x 1000
        for pos, i in enumerate(order):
            self.rate[i] = 1000 * (hi - (hi - lo) * pos // max(1, k - 1))
        self.site = {a: rng.below(k) for a in e.agents}
        self.count = [0] * k
        for a in e.agents:
            self.count[self.site[a]] += 1
        self.earned = {a: 0 for a in e.agents}
        self.fees = {a: 0 for a in e.agents}
        self.moves = {a: 0 for a in e.agents}
        self.moved_at = {a: None for a in e.agents}
        self.settled = 0
        self.paid = 0                             # micro-points paid in total
        self.best_paid = 0                        # what the best assignment would have paid over the same time
        self.changes = []                         # (game ms, site, new rate, new capacity)
        every = int(float(p['changeEveryS']) * 1000)
        at = every
        while every > 0 and at < e.duration_ms:
            i = rng.below(k)
            self.changes.append((at, i, 1000 * rng.between(lo, hi), max(1, total * (1 + rng.below(9)) // sum(weights))))
            at += every
        if p.get('changes') is not None:
            self.changes = [tuple(c) for c in p['changes']]
        self.change_n = 0

    def on_open(self, t):
        for c in self.changes:
            self.eng.at(c[0], 'change', list(c))
        self.occupancy_event('arena')

    def pay_each(self, i, n=None):
        n = self.count[i] if n is None else n
        if n <= 0:
            return self.rate[i]
        return self.rate[i] if n <= self.cap[i] else self.rate[i] * self.cap[i] // n

    def best_rate(self):
        """Total pay per millisecond under the best assignment of everyone: fill the highest rates first."""
        left, total = len(self.eng.agents), 0
        for r, c in sorted(zip(self.rate, self.cap), reverse=True):
            take = min(left, c)
            total += r * take
            left -= take
        return total

    def settle(self, t):
        dt = t - self.settled
        if dt <= 0:
            return
        each = [self.rate[i] * dt if self.count[i] <= self.cap[i] else (self.rate[i] * self.cap[i] * dt) // max(1, self.count[i])
                for i in range(len(self.rate))]
        for a, i in self.site.items():
            self.earned[a] += each[i]
        self.paid += sum(each[i] * self.count[i] for i in range(len(each)))
        self.best_paid += self.best_rate() * dt
        self.settled = t

    def occupancy_event(self, actor, changed=False):
        self.eng.post(actor, 'occupancy', 'occupancy ' + ' '.join(str(c) for c in self.count),
                      {'n': list(self.count), 'capacity': list(self.cap), 'rate': [r / 1000 for r in self.rate],
                       'payEach': [self.pay_each(i) / 1000 for i in range(len(self.count))]},
                      wake=[('*', 'occupancy')] + ([('*', 'sites')] if changed else []))

    def on_timer(self, t, kind, payload):
        _, i, rate, cap = payload
        self.settle(t)
        old = (self.rate[i], self.cap[i])
        self.rate[i], self.cap[i] = rate, cap
        self.change_n += 1
        self.eng.post('arena', 'site.change', 'site %d now pays %s per second for up to %d' % (i + 1, rate / 1000, cap),
                      {'site': i + 1, 'rate': rate / 1000, 'capacity': cap, 'was': {'rate': old[0] / 1000, 'capacity': old[1]}}, wake=[('*', 'sites')])
        self.occupancy_event('arena', changed=True)

    def act(self, t, agent, action, body):
        to = body.get('site')
        k = len(self.rate)
        if isinstance(to, bool) or not isinstance(to, int) or to < 1 or to > k:
            return False, '"site" must be a whole number from 1 to %d' % k
        to -= 1
        if to == self.site[agent]:
            return False, 'you are already on site %d' % (to + 1)
        stay = int(float(self.p['staySeconds']) * 1000)
        if self.moved_at[agent] is not None and t - self.moved_at[agent] < stay:
            return False, 'you must stay %s seconds between moves (%.1f s left)' % (self.p['staySeconds'], (stay - (t - self.moved_at[agent])) / 1000.0)
        self.settle(t)
        src = self.site[agent]
        self.count[src] -= 1
        self.count[to] += 1
        self.site[agent] = to
        self.moved_at[agent] = t
        fee = int(float(self.p['feePoints']) * self.scale)
        self.fees[agent] += fee
        self.moves[agent] += 1
        self.eng.post(agent, 'move', 'site %d -> site %d' % (src + 1, to + 1), {'from': src + 1, 'to': to + 1, 'fee': fee / self.scale,
                                                                              'payEachThere': self.pay_each(to) / 1000})
        self.occupancy_event(agent)
        self.eng.score_events([agent])
        return True, {'site': to + 1, 'payEachNow': self.pay_each(to) / 1000, 'fee': fee / self.scale}

    def view(self, agent, t):
        stay = int(float(self.p['staySeconds']) * 1000)
        since = None if self.moved_at[agent] is None else t - self.moved_at[agent]
        mine = self.site[agent]
        pending = t - self.settled    # pay not yet settled is shown too, so the view is current
        each = self.pay_each(mine)
        return {'yourSite': mine + 1, 'earned': round((self.earned[agent] - self.fees[agent] + each * max(0, pending)) / self.scale, 3),
                'moveFee': float(self.p['feePoints']), 'staySeconds': float(self.p['staySeconds']),
                'secondsUntilYouMayMove': 0 if since is None or since >= stay else round((stay - since) / 1000.0, 1),
                'sites': [{'site': i + 1, 'payPerSecondIfNotFull': self.rate[i] / 1000, 'capacity': self.cap[i], 'occupants': self.count[i],
                           'payEachNow': round(self.pay_each(i) / 1000, 3),
                           'payEachIfYouJoin': round(self.pay_each(i, self.count[i] + (0 if i == mine else 1)) / 1000, 3)} for i in range(len(self.rate))],
                'changesSoFar': self.change_n}

    def scores(self):
        return {a: self.earned[a] - self.fees[a] for a in self.eng.agents}

    def final(self):
        return {'paid': self.paid, 'bestPaid': self.best_paid, 'efficiencyPct': round(100.0 * self.paid / self.best_paid, 2) if self.best_paid else None,
                'moves': sum(self.moves.values()), 'movesByAgent': self.moves, 'feesPaid': sum(self.fees.values()), 'occupancy': list(self.count),
                'capacity': list(self.cap), 'rate': list(self.rate), 'changes': self.change_n,
                'overCapacity': sum(max(0, c - k) for c, k in zip(self.count, self.cap))}

    def rules(self):
        p = self.p
        return ('SITES. There are %d sites. A site pays its rate (points per second) to each occupant while it holds at most its capacity; when it '
                'holds more, rate x capacity is shared equally among everyone on it. You are always on exactly one site and you earn its current pay '
                'every moment, including while you think. You may move to another site at any time: a move costs %s points and you must then stay '
                '%s seconds. From time to time a site\'s rate or capacity changes. Everyone sees the same table. Score: points earned minus fees.'
                % (int(p['sites']), p['feePoints'], p['staySeconds']))

    def actions(self):
        return {'move': '{"a":"move","site":N} moves you to site N'}
