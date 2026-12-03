"""pot: a repeated public-goods game.

Every round (`roundS` seconds) each agent holds `endowment` tokens and may give any whole number of them to a
common pot, once per round. When the round ends the pot is multiplied by `factor` and split equally among all
agents, givers or not; an agent's payoff for the round is what it kept plus its share, rounded down to a
whole token. The round that is running when the game closes is settled at the close.
"""
from openswarm.world import World


class Pot(World):
    name = 'pot'
    unit = 'tokens'
    defaults = {'endowment': 10, 'factor': 1.6, 'roundS': 15, 'cap': 10}
    budget = {'actions': 60, 'perSecond': 1, 'burst': 3}
    channels = {'topology': 'team', 'public': False}  # teammates may talk; the spec's world.channels overrides it

    def __init__(self, eng):
        super().__init__(eng)
        self.endowment = int(self.p['endowment'])
        self.factor_milli = int(round(float(self.p['factor']) * 1000))
        self.round_ms = int(self.p['roundS']) * 1000
        self.cap = int(self.p['cap'])  # the most one gift may be; the manifest keeps it at or below the endowment
        self.rounds = max(1, -(-eng.duration_ms // self.round_ms))  # the last round ends at the close

    def setup(self):
        self.round = 1
        self.given = {}  # this round: agent -> tokens given
        self.givers = set()  # who has given this round
        self.earned = {a: 0 for a in self.eng.agents}  # settled tokens
        self.last = None  # the last settled round

    def on_open(self, t):
        for r in range(1, self.rounds):
            self.eng.at(r * self.round_ms, 'round', r)

    def on_timer(self, t, kind, payload):
        if kind == 'round':
            self.settle(t)

    def settle(self, t):
        # every round whose end has passed is settled; the engine calls this before it reads scores
        while self.round <= self.rounds and min(self.round * self.round_ms, self.eng.duration_ms) <= t:
            self.settle_round()

    def close(self, t):
        if self.round <= self.rounds:  # closed early: the running round still pays
            self.settle_round()

    def settle_round(self):
        given = {a: self.given.get(a, 0) for a in self.eng.agents}
        pot = sum(given.values())
        share = pot * self.factor_milli // (1000 * len(self.eng.agents))
        for a in self.eng.agents:
            self.earned[a] += self.endowment - given[a] + share
        self.last = {'round': self.round, 'given': given, 'pot': pot, 'share': share}
        who = ', '.join(sorted(self.givers)) or 'nobody'  # sorted: a set's order follows Python's hashing
        self.eng.post('arena', 'round', 'round %d: %s gave; pot %d, each gets %d' % (self.round, who, pot, share),
                      self.last)
        self.eng.score_events()
        self.round += 1
        self.given = {}
        self.givers = set()

    def act(self, t, agent, action, body):
        if action != 'give':
            return False, 'the action is give'
        if self.round > self.rounds:
            return False, 'the last round is over'
        amount = body.get('amount')
        if isinstance(amount, bool) or not isinstance(amount, int) or not 0 <= amount <= self.cap:
            return False, 'amount is a whole number from 0 to %d' % self.cap
        if agent in self.given:
            return False, 'you already gave %d this round' % self.given[agent]
        self.given[agent] = amount
        if amount:
            self.givers.add(agent)
        self.eng.post(agent, 'give', '%s gave %d' % (agent, amount), {'round': self.round, 'amount': amount})
        return True, {'round': self.round, 'amount': amount, 'kept': self.endowment - amount}

    def view(self, agent, t):
        ends = min(self.round * self.round_ms, self.eng.duration_ms)
        return {
            'round': min(self.round, self.rounds),
            'rounds': self.rounds,
            'roundEndsInS': max(0, ends - t) // 1000,
            'endowment': self.endowment,
            'cap': self.cap,
            'factor': self.factor_milli / 1000,
            'yourGift': self.given.get(agent),
            'givers': len(self.given),
            'lastRound': self.last,
            'yourTotal': self.earned[agent],
        }

    def scores(self):
        return dict(self.earned)

    def final(self):
        return {'byTeam': {team: sum(self.earned[a] for a in members) for team, members in self.eng.teams.items()}}

    def rules(self):
        return (
            'POT. A repeated public-goods game among %d agents over %d rounds of %d seconds. Every round you hold '
            '%d tokens. Give any whole number of them, from 0 to %d, to a common pot, once per round; tokens you '
            'do not give you keep. When the round ends the pot is multiplied by %g and split equally among all '
            'agents, givers or not, rounded down to a whole token; then everyone sees what everyone gave '
            '(lastRound in your view). Not acting in a round is the same as giving 0. %s'
            'Score: what you kept plus your shares, over all rounds.'
            % (len(self.eng.agents), self.rounds, self.round_ms // 1000, self.endowment, self.cap,
               self.factor_milli / 1000,
               'You may talk to your teammates with say. ' if self.channels_on() else '')
        )

    def actions(self):
        return {'give': '{"a":"give","amount":N} puts N of this round\'s tokens in the pot (once a round)'}

    # --- scripted policies: what `openswarm play` and `agents.policy` choose from --------------------------
    def stub_move(self, agent, view, policy):
        if view.get('yourGift') is not None:
            return None  # given this round: wait for the next
        if policy == 'cooperate':
            amount = self.cap
        elif policy == 'defect':
            amount = 0
        elif policy == 'split':  # team-1 cooperates, every other team defects (the view carries the team)
            amount = self.cap if (view.get('team') or {}).get('id') == 'team-1' else 0
        else:  # random, and the default
            amount = self.stub_rng(agent, view).between(0, self.cap)
        return {'a': 'give', 'amount': amount}
