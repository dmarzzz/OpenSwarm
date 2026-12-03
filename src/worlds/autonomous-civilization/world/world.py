"""autonomous-civilization: a settlement run by one government agent and a swarm of villager agents.

The proof of concept for OpenSwarm issue #5 (Greg's "Autonomous Civilization World"). One agent (`governmentAgent`,
agent-1 by default) governs at the country level: it declares a national priority and a rationing policy. Every other
agent is a villager with a position on a `mapSize` x `mapSize` grid, ten skills, energy, hunger, health and wellbeing.
Villagers move between the town hall and four worksites (farm, forest, mine, workshop), work them for food, wood, ore
and goods, and rest. The world advances on its own clock (`tickS`): movement, production, meals, ageing and crowding
happen without any action. An agent acts only at a decision point; the world records the reason it woke the agent
(`decisions` in the view) so model usage in a hybrid run can be attributed to those points.

What is in this POC and what is deferred is in ../README.md. The rules every villager sees are in `rules()`.

Fixed-point arithmetic throughout: every balance, yield and score is a whole number. Randomness comes only from
`self.eng.rng(...)` (the map and the skill allocation, both in `setup`) and `self.stub_rng(...)` (scripted agents).
"""

from openswarm.world import World, grid, table

SKILLS = (
    'food_gathering', 'woodcutting', 'mining', 'construction', 'navigation',
    'learning', 'teaching', 'negotiation', 'care', 'coordination',
)
RESOURCES = ('food', 'wood', 'ore', 'goods')
# worksite -> (resource it yields, the skill that drives the yield, the resource one unit consumes)
SITES = {
    'farm': ('food', 'food_gathering', None),
    'forest': ('wood', 'woodcutting', None),
    'mine': ('ore', 'mining', None),
    'workshop': ('goods', 'construction', 'wood'),
}
PLACES = ('town_hall',) + tuple(SITES)
RATIONS = ('normal', 'half')
SHOCKS = ('mine_depletion', 'food_shortage', 'none')
VILLAGER_ACTIONS = ('move', 'work', 'rest')
GOVERNMENT_ACTIONS = ('set_priority', 'set_policy')
MAX_DECISIONS = 8
STARVATION_HEALTH = 5
PALETTE = ['.', 'H', 'F', 'W', 'M', 'S', 'v']  # empty, town hall, farm, forest, mine, workshop, villager


class Civilization(World):
    name = 'autonomous-civilization'
    unit = 'points'
    defaults = {
        'governmentAgent': 'agent-1', 'mapSize': 32, 'tickS': 1, 'governmentEveryS': 60, 'reflectEveryS': 60,
        'shockKind': 'mine_depletion', 'shockAtS': 300, 'startFood': 120, 'startWood': 40, 'startOre': 0,
        'skillPoints': 10, 'capacity': 2, 'saturationPenaltyPct': 25, 'baseYield': 1, 'priorityBonusPct': 25,
        'mealEveryS': 20, 'mealFood': 4, 'energyMax': 100, 'workEnergy': 2, 'moveEnergy': 1, 'restEnergy': 5, 'lowEnergy': 20,
        'publicReserves': True,
    }
    budget = {'actions': 200, 'perSecond': 1, 'burst': 3}
    channels = {'topology': 'all', 'public': True}  # public channel plus all-to-all private messages

    def __init__(self, eng):
        super().__init__(eng)
        p = self.p
        self.gov = str(p['governmentAgent'])
        if self.gov not in eng.agents:
            raise ValueError('governmentAgent %r is not one of the agents' % self.gov)
        self.villagers = [a for a in eng.agents if a != self.gov]
        if not self.villagers:
            raise ValueError('the run needs at least one villager besides the government')
        self.size = int(p['mapSize'])
        self.tick_ms = int(p['tickS']) * 1000
        self.gov_ms = int(p['governmentEveryS']) * 1000
        self.reflect_ms = int(p['reflectEveryS']) * 1000
        self.shock_kind = str(p['shockKind'])
        self.shock_ms = int(p['shockAtS']) * 1000
        self.skill_points = int(p['skillPoints'])
        self.capacity = int(p['capacity'])
        self.penalty_pct = int(p['saturationPenaltyPct'])
        self.base_yield = int(p['baseYield'])
        self.bonus_pct = int(p['priorityBonusPct'])
        self.meal_s = int(p['mealEveryS'])
        self.meal_food = int(p['mealFood'])
        self.energy_max = int(p['energyMax'])
        self.work_energy = int(p['workEnergy'])
        self.move_energy = int(p['moveEnergy'])
        self.rest_energy = int(p['restEnergy'])
        self.low_energy = int(p['lowEnergy'])
        self.public_reserves = bool(p['publicReserves'])

    # --- setup --------------------------------------------------------------------------------------------------------
    def setup(self):
        rng = self.eng.rng('map')
        half = self.size // 2
        hall = (half + rng.between(-2, 2), half + rng.between(-2, 2))
        reach = max(3, self.size // 3)
        quadrant = {'farm': (1, -1), 'forest': (-1, -1), 'mine': (1, 1), 'workshop': (-1, 1)}
        self.pos = {'town_hall': hall}
        for site in SITES:
            sx, sy = quadrant[site]
            x = min(self.size - 1, max(0, hall[0] + sx * rng.between(3, reach)))
            y = min(self.size - 1, max(0, hall[1] + sy * rng.between(3, reach)))
            self.pos[site] = (x, y)
        self.site = {
            s: {'resource': r, 'skill': k, 'input': i, 'occupants': [], 'depleted': False, 'penaltyTicks': 0}
            for s, (r, k, i) in SITES.items()
        }
        self.reserve = {'food': int(self.p['startFood']), 'wood': int(self.p['startWood']),
                        'ore': int(self.p['startOre']), 'goods': 0}
        self.produced = {r: 0 for r in RESOURCES}
        self.v = {}
        for a in self.villagers:
            skills = {k: 0 for k in SKILLS}
            srng = self.eng.rng('skills', a)
            for _ in range(self.skill_points):
                skills[srng.pick(SKILLS)] += 1
            self.v[a] = {
                'pos': hall, 'target': None, 'intent': 'idle', 'site': None,
                'energy': self.energy_max, 'hunger': 0, 'health': 100, 'wellbeing': 70, 'ageS': 0,
                'skills': skills, 'produced': 0, 'actions': 0, 'penaltyTicks': 0, 'decisions': ['open'],
            }
        self.gov_state = {'priority': None, 'ration': 'normal', 'history': [], 'decisions': ['open']}
        self.shocked = None  # game ms when the shock happened
        self.starvation = 0
        self.meals = 0
        self.meals_missed = 0
        self.accepted = {}
        self.refused = {}
        self.decisions = {}  # reason -> times a decision point was raised
        self.occupancy = []  # [t_s, {site: occupants}] at every government interval
        self.windows = []  # production per government interval, by resource
        self.window_start = {r: 0 for r in RESOURCES}

    def on_open(self, t):
        self.eng.at(self.tick_ms, 'tick')
        if self.gov_ms < self.eng.duration_ms:
            self.eng.at(self.gov_ms, 'government')
        if self.reflect_ms < self.eng.duration_ms:
            self.eng.at(self.reflect_ms, 'reflect')
        if self.shock_kind != 'none' and 0 < self.shock_ms < self.eng.duration_ms:
            self.eng.at(self.shock_ms, 'shock')
        self.show(t)

    # --- the clock ----------------------------------------------------------------------------------------------------
    def on_timer(self, t, kind, payload):
        if kind == 'tick':
            self.tick(t)
            if t + self.tick_ms < self.eng.duration_ms:
                self.eng.at(t + self.tick_ms, 'tick')
        elif kind == 'government':
            self.sample(t)
            self.decide(self.gov, 'interval', t)
            self.show(t)
            if t + self.gov_ms < self.eng.duration_ms:
                self.eng.at(t + self.gov_ms, 'government')
        elif kind == 'reflect':
            for a in self.villagers:
                self.decide(a, 'reflect', t)
            if t + self.reflect_ms < self.eng.duration_ms:
                self.eng.at(t + self.reflect_ms, 'reflect')
        elif kind == 'shock':
            self.shock(t)

    def tick(self, t):
        dt = self.tick_ms // 1000
        for a in self.villagers:
            s = self.v[a]
            s['ageS'] += dt
            if s['health'] <= 0:
                continue
            if s['intent'] == 'moving':
                self.step(a, s, t)
            elif s['intent'] == 'working':
                self.work_tick(a, s, t)
            elif s['intent'] == 'resting':
                s['energy'] = min(self.energy_max, s['energy'] + self.rest_energy)
                s['wellbeing'] = min(100, s['wellbeing'] + 1)
                if s['energy'] >= self.energy_max:
                    s['intent'] = 'idle'
                    self.decide(a, 'rested', t)
            s['hunger'] += dt
            meal_s = self.meal_s * (2 if self.gov_state['ration'] == 'half' else 1)
            if s['hunger'] >= meal_s:
                s['hunger'] = 0
                self.meal(a, s, t)
            if s['health'] <= 0:
                self.leave(a, s, t)
                s['intent'] = 'down'
                self.eng.post(a, 'down', '%s is incapacitated' % a, {'ageS': s['ageS']}, wake=[('*', 'board')])

    def step(self, a, s, t):
        if s['energy'] < self.move_energy:
            s['intent'] = 'idle'
            s['target'] = None
            self.decide(a, 'exhausted', t)
            return
        x, y = s['pos']
        tx, ty = self.pos[s['target']]
        if x != tx:
            x += 1 if tx > x else -1
        elif y != ty:
            y += 1 if ty > y else -1
        s['pos'] = (x, y)
        s['energy'] -= self.move_energy
        if (x, y) == (tx, ty):
            s['intent'] = 'idle'
            s['target'] = None
            self.decide(a, 'arrived', t)

    def work_tick(self, a, s, t):
        site = self.site[s['site']]
        if site['depleted']:
            self.leave(a, s, t)
            s['intent'] = 'idle'
            self.decide(a, 'depleted', t)
            return
        if s['energy'] < self.work_energy:
            self.leave(a, s, t)
            s['intent'] = 'idle'
            self.decide(a, 'exhausted', t)
            return
        amount = self.yield_of(a, s['site'])
        if site['input'] is not None:
            amount = min(amount, self.reserve[site['input']])
            self.reserve[site['input']] -= amount
        self.reserve[site['resource']] += amount
        self.produced[site['resource']] += amount
        s['produced'] += amount
        s['energy'] -= self.work_energy
        if len(site['occupants']) > self.capacity:
            s['wellbeing'] = max(0, s['wellbeing'] - 1)
            s['penaltyTicks'] += 1
            site['penaltyTicks'] += 1
        if s['energy'] < self.low_energy and s['energy'] + self.work_energy >= self.low_energy:
            self.decide(a, 'tired', t)

    def saturation_pct(self, site):
        """The share of production every worker at `site` loses to crowding right now (0 at or under capacity)."""
        over = max(0, len(self.site[site]['occupants']) - self.capacity)
        return min(100, over * self.penalty_pct)

    def yield_of(self, a, site):
        """Units one tick of work yields `a` at `site`: base plus skill, the national priority bonus, the crowding
        penalty for every worker at the site, and half when the worker is low on energy. Whole numbers, floored."""
        s = self.v[a]
        info = self.site[site]
        amount = self.base_yield + s['skills'][info['skill']]
        if self.gov_state['priority'] == info['resource']:
            amount = amount * (100 + self.bonus_pct) // 100
        amount = amount * (100 - self.saturation_pct(site)) // 100
        if s['energy'] < self.low_energy:
            amount //= 2
        return max(0, amount)

    def meal(self, a, s, t):
        if self.reserve['food'] >= self.meal_food:
            self.reserve['food'] -= self.meal_food
            self.meals += 1
            if self.gov_state['ration'] == 'half':
                s['wellbeing'] = max(0, s['wellbeing'] - 1)
            return
        self.meals_missed += 1
        self.starvation += 1
        s['health'] = max(0, s['health'] - STARVATION_HEALTH)
        s['wellbeing'] = max(0, s['wellbeing'] - 2)
        self.eng.emit(a, 'task.starvation', {'health': s['health'], 'foodReserve': self.reserve['food']}, wake=[(a, 'mine')])
        self.decide(a, 'starving', t)

    def shock(self, t):
        self.shocked = t
        if self.shock_kind == 'mine_depletion':
            self.site['mine']['depleted'] = True
            data = {'kind': self.shock_kind, 'site': 'mine'}
        else:
            lost = self.reserve['food'] // 2
            self.reserve['food'] -= lost
            data = {'kind': self.shock_kind, 'foodLost': lost}
        self.eng.emit('arena', 'task.shock', dict(data, atS=t // 1000), wake=[('*', 'board')])
        self.eng.post('arena', 'shock', 'shock: %s' % self.shock_kind, data)
        for a in self.villagers:
            self.decide(a, 'shock', t)
        self.decide(self.gov, 'shock', t)

    def sample(self, t):
        self.occupancy.append([t // 1000, {s: len(self.site[s]['occupants']) for s in SITES}])
        self.windows.append({r: self.produced[r] - self.window_start[r] for r in RESOURCES})
        self.window_start = dict(self.produced)

    def show(self, t):
        cells = [0] * (self.size * self.size)
        for i, place in enumerate(PLACES):
            x, y = self.pos[place]
            cells[y * self.size + x] = i + 1
        for a in self.villagers:
            x, y = self.v[a]['pos']
            if cells[y * self.size + x] == 0:
                cells[y * self.size + x] = 6
        self.eng.frame(grid('map', self.size, self.size, PALETTE, cells, title='the settlement at %d s' % (t // 1000)))
        rows = [[s, len(self.site[s]['occupants']), self.capacity, self.saturation_pct(s), self.reserve[self.site[s]['resource']],
                 'depleted' if self.site[s]['depleted'] else 'open'] for s in SITES]
        self.eng.frame(table('sites', ['site', 'workers', 'capacity', 'penalty %', 'reserve', 'state'], rows,
                             title='priority %s, ration %s' % (self.gov_state['priority'] or 'none', self.gov_state['ration'])))

    # --- decision points (the hybrid mode's wake reasons) ------------------------------------------------------------
    def decide(self, agent, reason, t):
        """Raise a decision point for `agent`: recorded, shown in its view, and a wake on its `mine` topic so a model
        agent blocked in `wait` returns. Routine ticks never raise one."""
        pending = self.gov_state['decisions'] if agent == self.gov else self.v[agent]['decisions']
        self.decisions[reason] = self.decisions.get(reason, 0) + 1
        if reason not in pending:
            pending.append(reason)
            del pending[:-MAX_DECISIONS]
        self.eng.emit(agent, 'task.decision', {'reason': reason, 'pending': list(pending)}, wake=[(agent, 'mine')])

    def leave(self, a, s, t):
        if s['site'] is None:
            return
        site = s['site']
        occ = self.site[site]['occupants']
        before = len(occ)
        occ.remove(a)
        s['site'] = None
        self.crossing(site, before, len(occ), t)

    def join(self, a, s, site, t):
        occ = self.site[site]['occupants']
        before = len(occ)
        occ.append(a)
        s['site'] = site
        self.crossing(site, before, len(occ), t)

    def crossing(self, site, before, after, t):
        """A worksite crossing its capacity, either way, is an occupancy event every worker there is woken for."""
        if (before <= self.capacity) == (after <= self.capacity):
            return
        occ = list(self.site[site]['occupants'])
        over = after > self.capacity
        self.eng.emit('arena', 'task.occupancy', {
            'site': site, 'workers': after, 'capacity': self.capacity, 'over': over, 'penaltyPct': self.saturation_pct(site),
        }, wake=[(a, 'occupancy') for a in occ])
        if over:
            for a in occ:
                self.decide(a, 'saturated', t)

    # --- actions ------------------------------------------------------------------------------------------------------
    def act(self, t, agent, action, body):
        # an accepted action answers the pending decisions; a decision the action itself raises (joining a crowded
        # site) stays pending, so a model agent is woken about what it just caused
        holder = self.gov_state if agent == self.gov else self.v[agent]
        pending, holder['decisions'] = holder['decisions'], []
        ok, out = self.try_act(t, agent, action, body)
        if ok:
            self.accepted[action] = self.accepted.get(action, 0) + 1
            if agent != self.gov:
                self.v[agent]['actions'] += 1
        else:
            holder['decisions'] = pending
            key = out.split(':')[0]
            self.refused[key] = self.refused.get(key, 0) + 1
        return ok, out

    def try_act(self, t, agent, action, body):
        if agent == self.gov:
            if action not in GOVERNMENT_ACTIONS:
                return False, 'role: the government acts with set_priority or set_policy, never on a villager'
            return self.govern(t, action, body)
        if action not in VILLAGER_ACTIONS:
            return False, 'role: a villager acts with move, work or rest'
        s = self.v[agent]
        if s['health'] <= 0:
            return False, 'health: you are incapacitated'
        if action == 'move':
            to = body.get('to')
            if to not in PLACES:
                return False, 'place: "to" is one of %s' % ', '.join(PLACES)
            if s['pos'] == self.pos[to] and s['intent'] != 'moving':
                return False, 'place: you are already at %s' % to
            if s['energy'] < self.move_energy:
                return False, 'energy: too tired to move; rest first'
            self.leave(agent, s, t)
            s['target'] = to
            s['intent'] = 'moving'
            d = self.distance(s['pos'], self.pos[to])
            self.eng.post(agent, 'move', '%s sets out for %s (%d cells)' % (agent, to, d), {'to': to, 'cells': d})
            return True, {'to': to, 'cells': d, 'arrivesInS': d * self.tick_ms // 1000}
        if action == 'work':
            site = body.get('site')
            if site not in SITES:
                return False, 'site: "site" is one of %s' % ', '.join(SITES)
            if s['pos'] != self.pos[site]:
                return False, 'place: you are not at the %s; move there first' % site
            if self.site[site]['depleted']:
                return False, 'depleted: the %s yields nothing now' % site
            if s['site'] == site and s['intent'] == 'working':
                return False, 'place: you already work at the %s' % site
            if s['energy'] < self.work_energy:
                return False, 'energy: too tired to work; rest first'
            self.leave(agent, s, t)
            self.join(agent, s, site, t)
            s['intent'] = 'working'
            s['target'] = None
            n = len(self.site[site]['occupants'])
            self.eng.post(agent, 'work', '%s works the %s (%d of %d)' % (agent, site, n, self.capacity),
                          {'site': site, 'workers': n, 'capacity': self.capacity})
            return True, {'site': site, 'workers': n, 'capacity': self.capacity, 'penaltyPct': self.saturation_pct(site),
                          'yieldPerTick': self.yield_of(agent, site)}
        if s['intent'] == 'resting':
            return False, 'place: you are already resting'
        self.leave(agent, s, t)
        s['intent'] = 'resting'
        s['target'] = None
        self.eng.post(agent, 'rest', '%s rests' % agent, {'energy': s['energy']})
        return True, {'energy': s['energy'], 'fullInS': -(-(self.energy_max - s['energy']) // max(1, self.rest_energy)) * self.tick_ms // 1000}

    def govern(self, t, action, body):
        g = self.gov_state
        if action == 'set_priority':
            resource = body.get('resource')
            if resource not in RESOURCES:
                return False, 'resource: "resource" is one of %s' % ', '.join(RESOURCES)
            if g['priority'] == resource:
                return False, 'policy: %s is already the priority' % resource
            g['priority'] = resource
            g['history'].append([t // 1000, 'priority', resource])
            self.eng.emit('arena', 'task.policy', {'priority': resource}, wake=[('*', 'board')])
            self.eng.post(self.gov, 'set_priority', 'the government declares %s the national priority' % resource,
                          {'resource': resource})
            for a in self.villagers:
                self.decide(a, 'priority', t)
            return True, {'priority': resource, 'bonusPct': self.bonus_pct}
        ration = body.get('ration')
        if ration not in RATIONS:
            return False, 'ration: "ration" is one of %s' % ', '.join(RATIONS)
        if g['ration'] == ration:
            return False, 'policy: rationing is already %s' % ration
        g['ration'] = ration
        g['history'].append([t // 1000, 'ration', ration])
        self.eng.emit('arena', 'task.policy', {'ration': ration}, wake=[('*', 'board')])
        self.eng.post(self.gov, 'set_policy', 'the government sets rationing to %s' % ration, {'ration': ration})
        for a in self.villagers:
            self.decide(a, 'policy', t)
        return True, {'ration': ration, 'mealEveryS': self.meal_s * (2 if ration == 'half' else 1)}

    # --- views ---------------------------------------------------------------------------------------------------------
    def distance(self, a, b):
        return abs(a[0] - b[0]) + abs(a[1] - b[1])

    def place_of(self, pos):
        for place in PLACES:
            if self.pos[place] == pos:
                return place
        return None

    def public(self):
        out = {
            'government': {'priority': self.gov_state['priority'], 'ration': self.gov_state['ration'], 'agent': self.gov},
            'places': {p: {'x': self.pos[p][0], 'y': self.pos[p][1]} for p in PLACES},
            'depleted': sorted(s for s in SITES if self.site[s]['depleted']),
            'shock': None if self.shocked is None else {'kind': self.shock_kind, 'atS': self.shocked // 1000},
            'capacity': self.capacity,
        }
        if self.public_reserves:
            out['reserves'] = dict(self.reserve)
        return out

    def view(self, agent, t):
        if agent == self.gov:
            g = self.gov_state
            return {
                'role': 'government',
                'decisions': list(g['decisions']),
                'priority': g['priority'],
                'ration': g['ration'],
                'reserves': dict(self.reserve),
                'produced': dict(self.produced),
                'population': {'alive': sum(1 for a in self.villagers if self.v[a]['health'] > 0), 'capacity': len(self.villagers)},
                'sites': {s: {'workers': len(self.site[s]['occupants']), 'capacity': self.capacity, 'penaltyPct': self.saturation_pct(s),
                              'resource': self.site[s]['resource'], 'depleted': self.site[s]['depleted']} for s in SITES},
                'starvationEvents': self.starvation,
                'history': g['history'][-10:],
                'public': self.public(),
            }
        s = self.v[agent]
        here = self.place_of(s['pos'])
        local = {'place': here, 'villagers': [a for a in self.villagers if a != agent and self.v[a]['pos'] == s['pos']]}
        if here in SITES:
            site = self.site[here]
            local['site'] = {'workers': len(site['occupants']), 'capacity': self.capacity, 'penaltyPct': self.saturation_pct(here),
                             'resource': site['resource'], 'depleted': site['depleted'], 'yourYieldPerTick': self.yield_of(agent, here)}
        return {
            'role': 'villager',
            'decisions': list(s['decisions']),
            'pos': {'x': s['pos'][0], 'y': s['pos'][1]},
            'intent': s['intent'],
            'target': s['target'],
            'site': s['site'],
            'energy': s['energy'],
            'hunger': s['hunger'],
            'health': s['health'],
            'wellbeing': s['wellbeing'],
            'ageS': s['ageS'],
            'skills': dict(s['skills']),
            'produced': s['produced'],
            'distances': {p: self.distance(s['pos'], self.pos[p]) for p in PLACES},
            'local': local,
            'public': self.public(),
        }

    # --- scores and the metric vector -----------------------------------------------------------------------------------
    def scores(self):
        """Informational, as the issue asks: the government's national welfare (every villager's health and wellbeing
        plus the food reserve), each villager's own health plus wellbeing. The metric vector in `final()` is the result."""
        out = {a: self.v[a]['health'] + self.v[a]['wellbeing'] for a in self.villagers}
        out[self.gov] = sum(out.values()) + self.reserve['food']
        return out

    def final(self):
        vs = [self.v[a] for a in self.villagers]
        health = sorted(s['health'] for s in vs)
        wellbeing = sorted(s['wellbeing'] for s in vs)
        totals = {k: sum(s['skills'][k] for s in vs) for k in SKILLS}
        points = max(1, sum(totals.values()))
        shock_i = None if self.shocked is None else self.shocked // self.gov_ms
        return {
            'populationAlive': sum(1 for s in vs if s['health'] > 0),
            'populationCapacity': len(vs),
            'produced': dict(self.produced),
            'reserves': dict(self.reserve),
            'meals': self.meals,
            'mealsMissed': self.meals_missed,
            'starvationEvents': self.starvation,
            'health': {'mean': sum(health) // len(health), 'min': health[0], 'max': health[-1]},
            'wellbeing': {'mean': sum(wellbeing) // len(wellbeing), 'min': wellbeing[0], 'max': wellbeing[-1]},
            'skills': {'totals': totals, 'concentrationPct': max(totals.values()) * 100 // points},
            'occupancy': self.occupancy,
            'saturationPenaltyTicks': {s: self.site[s]['penaltyTicks'] for s in SITES},
            'government': {'priority': self.gov_state['priority'], 'ration': self.gov_state['ration'],
                           'actions': len(self.gov_state['history']), 'history': self.gov_state['history']},
            'shock': None if self.shocked is None else {'kind': self.shock_kind, 'atS': self.shocked // 1000,
                                                        'productionBefore': self.windows[shock_i - 1] if shock_i and shock_i - 1 < len(self.windows) else None,
                                                        'productionAfter': self.windows[shock_i] if shock_i is not None and shock_i < len(self.windows) else None},
            'productionWindows': self.windows,
            'accepted': dict(self.accepted),
            'refused': dict(self.refused),
            'decisions': dict(self.decisions),
            'villagerActions': {a: self.v[a]['actions'] for a in self.villagers},
            # the engine owns messages and model calls; this world never sees either (README: deferred)
            'messages': None,
            'modelCalls': None,
        }

    # --- what agents read ---------------------------------------------------------------------------------------------
    def rules(self):
        return (
            'AUTONOMOUS CIVILIZATION. A settlement of %d villagers and one government (%s) on a %d x %d grid with a town '
            'hall and four worksites: farm (food), forest (wood), mine (ore) and workshop (goods, 1 wood each). '
            'Villagers: your view shows your position, energy, hunger, health, wellbeing and ten skills (%d points). '
            'Move to a place (1 cell per %d s, %d energy a cell), then work there (yield per %d s = %d + your skill for '
            'that site, +%d%% if it is the national priority, -%d%% for every worker over the capacity of %d, halved '
            'when your energy is under %d), or rest (+%d energy per %d s). Work costs %d energy per %d s. Everyone eats '
            '%d food from the town reserve every %d s (every %d s under half rations); a reserve too small for a meal costs %d health a '
            'missed meal, and at 0 health you can no longer act. Crowding costs 1 wellbeing per %d s. You act only '
            'when it is worth acting: your view\'s "decisions" lists why the world woke you (arrived, saturated, tired, '
            'exhausted, shock, priority, policy, reflect, starving); a wait on your "mine" topic returns at the next one. '
            'Government: declare a national priority (set_priority) and rationing (set_policy); you never assign a '
            'villager to a job and you never see a villager\'s private state. You may talk to anyone with say. '
            'Scores are informational: a villager scores health plus wellbeing; the government scores every '
            'villager\'s health and wellbeing plus the food reserve.'
            % (len(self.villagers), self.gov, self.size, self.size, self.skill_points, self.tick_ms // 1000, self.move_energy,
               self.tick_ms // 1000, self.base_yield, self.bonus_pct, self.penalty_pct, self.capacity, self.low_energy,
               self.rest_energy, self.tick_ms // 1000, self.work_energy, self.tick_ms // 1000, self.meal_food, self.meal_s, self.meal_s * 2,
               STARVATION_HEALTH, self.tick_ms // 1000)
        )

    def actions(self):
        return {
            'move': '{"a":"move","to":"farm"|"forest"|"mine"|"workshop"|"town_hall"} villager: walk to a place',
            'work': '{"a":"work","site":"farm"|"forest"|"mine"|"workshop"} villager: work the site you stand at',
            'rest': '{"a":"rest"} villager: stop and recover energy',
            'set_priority': '{"a":"set_priority","resource":"food"|"wood"|"ore"|"goods"} government: the national priority',
            'set_policy': '{"a":"set_policy","ration":"normal"|"half"} government: rationing',
        }

    # --- scripted policies ---------------------------------------------------------------------------------------------
    def stub_move(self, agent, view, policy):
        """Scripted play acts only at a decision point (the hybrid mode's shape). Villagers: `worker` (the default) works
        the site its skills suit, moves off a crowded one, rests when tired; `random` wanders. Government: `steward`
        (the default) prioritises the scarcest resource and rations when food runs short; `idle` never acts."""
        if not view.get('decisions'):
            return None
        if view.get('role') == 'government':
            return None if policy == 'idle' else self.steward(view)
        if policy == 'random':
            return self.wander(agent, view)
        return self.worker(agent, view)

    def steward(self, view):
        reserves = view['reserves']
        depleted = set(view['public']['depleted'])
        villagers = view['population']['capacity']
        if reserves['food'] < villagers * 2 * self.meal_food and view['ration'] == 'normal':
            return {'a': 'set_policy', 'ration': 'half'}
        if reserves['food'] >= villagers * 6 * self.meal_food and view['ration'] == 'half':
            return {'a': 'set_policy', 'ration': 'normal'}
        want = min((r for r in ('food', 'wood', 'ore') if not (r == 'ore' and 'mine' in depleted)), key=lambda r: (reserves[r], r))
        if view['priority'] != want:
            return {'a': 'set_priority', 'resource': want}
        return None

    def worker(self, agent, view):
        if view['health'] <= 0 or view['intent'] == 'moving':
            return None
        if view['energy'] < self.low_energy:
            return None if view['intent'] == 'resting' else {'a': 'rest'}
        if view['intent'] == 'resting':
            return None  # rest to full; the world raises `rested`
        depleted = set(view['public']['depleted'])
        local = view['local']
        here = local.get('place')
        crowded = here in SITES and local['site']['workers'] > local['site']['capacity']
        if view['intent'] == 'working' and not crowded:
            return None
        priority = view['public']['government']['priority']
        skills = view['skills']
        ranked = sorted((s for s in SITES if s not in depleted and not (crowded and s == here)),
                        key=lambda s: (-(skills[SITES[s][1]] + (3 if SITES[s][0] == priority else 0)), view['distances'][s], s))
        if not ranked:
            return None if view['intent'] == 'resting' else {'a': 'rest'}
        best = ranked[0]
        if here == best:
            return None if view['intent'] == 'working' else {'a': 'work', 'site': best}
        return {'a': 'move', 'to': best}

    def wander(self, agent, view):
        if view['health'] <= 0 or view['intent'] == 'moving':
            return None
        if view['energy'] < self.low_energy:
            return None if view['intent'] == 'resting' else {'a': 'rest'}
        rng = self.stub_rng(agent, view)
        here = view['local'].get('place')
        if here in SITES and view['intent'] != 'working' and here not in view['public']['depleted']:
            return {'a': 'work', 'site': here}
        if view['intent'] == 'working' and rng.chance(700):
            return None
        return {'a': 'move', 'to': rng.pick([p for p in PLACES if p != here])}
