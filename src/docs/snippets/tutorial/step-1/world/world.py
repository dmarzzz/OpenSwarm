"""A new world: replace this game with yours.

Agents claim cells of a strip; a claimed cell scores one point for its owner. Every rule is here: the engine
calls these methods with the game time and keeps nothing else. A world is deterministic: no clock, no file, no
network, no `hash()` order (iterate sorted). `openswarm play` runs it twice under different hash seeds and diffs
every event, so an order that depends on Python's hashing fails there first.
"""
from openswarm.world import World


class Claims(World):
    name = 'claims'
    unit = 'cells'
    # the knobs' defaults; their types, ranges and meanings are in manifest.json beside this file
    # (`openswarm params` lists them; `openswarm check` and the SDK refuse a bad value)
    defaults = {'cells': 40, 'perClaim': 1}
    budget = {'actions': 60, 'perSecond': 1, 'burst': 3}

    def setup(self):
        self.owner = [None] * int(self.p['cells'])

    def act(self, t, agent, action, body):
        if action != 'claim':
            return False, 'the action is claim'
        cell = body.get('cell')
        if not isinstance(cell, int) or not 0 <= cell < len(self.owner):
            return False, 'cell is 0 to %d' % (len(self.owner) - 1)
        if self.owner[cell] is not None:
            return False, 'cell %d is taken' % cell
        self.owner[cell] = agent
        self.eng.post(agent, 'claim', '%s claimed cell %d' % (agent, cell), {'cell': cell})
        self.eng.score_events([agent])
        return True, {'cell': cell}

    def view(self, agent, t):
        return {'free': [i for i, o in enumerate(self.owner) if o is None][:50]}

    def scores(self):
        per = int(self.p['perClaim'])
        return {a: per * sum(1 for o in self.owner if o == a) for a in self.eng.agents}

    def rules(self):
        return 'Claim free cells of the strip; each cell you hold scores %d.' % int(self.p['perClaim'])

    def actions(self):
        return {'claim': '{"a":"claim","cell":N} takes a free cell'}

    def stub_move(self, agent, view, policy):
        free = view.get('free') or []  # the world's view keys sit beside the engine's
        return {'a': 'claim', 'cell': self.stub_rng(agent, view).pick(free)} if free else None
