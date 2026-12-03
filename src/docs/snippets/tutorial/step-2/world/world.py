"""pot: a public-goods game in one shot.

Every agent holds `endowment` tokens and may give any whole number of them to a common pot, once. The pot is
multiplied by `factor` and split equally among all agents, givers or not. An agent's score is what it kept
plus its share, rounded down to a whole token.
"""
from openswarm.world import World


class Pot(World):
    name = 'pot'
    unit = 'tokens'
    defaults = {'endowment': 10, 'factor': 1.6}
    budget = {'actions': 60, 'perSecond': 1, 'burst': 3}

    def __init__(self, eng):
        super().__init__(eng)
        # read the knobs here, not in setup(): rules() and actions() are asked before setup()
        self.endowment = int(self.p['endowment'])
        self.factor_milli = int(round(float(self.p['factor']) * 1000))  # whole numbers from here on

    def setup(self):
        self.given = {}  # agent -> tokens given

    def share(self):
        pot = sum(self.given.values())
        return pot * self.factor_milli // (1000 * len(self.eng.agents))

    def act(self, t, agent, action, body):
        if action != 'give':
            return False, 'the action is give'
        amount = body.get('amount')
        if isinstance(amount, bool) or not isinstance(amount, int) or not 0 <= amount <= self.endowment:
            return False, 'amount is a whole number from 0 to %d' % self.endowment
        if agent in self.given:
            return False, 'you already gave %d' % self.given[agent]
        self.given[agent] = amount
        self.eng.post(agent, 'give', '%s gave %d' % (agent, amount), {'amount': amount})
        self.eng.score_events()
        return True, {'amount': amount, 'kept': self.endowment - amount}

    def view(self, agent, t):
        return {
            'endowment': self.endowment,
            'factor': self.factor_milli / 1000,
            'yourGift': self.given.get(agent),
            'givers': len(self.given),
            'pot': sum(self.given.values()),
        }

    def scores(self):
        share = self.share()
        return {a: self.endowment - self.given.get(a, 0) + share for a in self.eng.agents}

    def rules(self):
        return (
            'POT. You hold %d tokens. Give any whole number of them, from 0 to %d, to a common pot, once; '
            'tokens you do not give you keep. At the close the pot is multiplied by %g and split equally '
            'among all %d agents, givers or not, rounded down to a whole token. '
            'Score: what you kept plus your share.'
            % (self.endowment, self.endowment, self.factor_milli / 1000, len(self.eng.agents))
        )

    def actions(self):
        return {'give': '{"a":"give","amount":N} puts N of your tokens in the pot (once)'}

    def stub_move(self, agent, view, policy):
        if view.get('yourGift') is not None:
            return None  # given already: nothing left to do
        return {'a': 'give', 'amount': self.stub_rng(agent, view).between(0, self.endowment)}
