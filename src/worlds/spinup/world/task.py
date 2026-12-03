"""spinup: two small tasks per agent, so that a harness's start-up and its first model and tool calls can be timed.

Every agent gets its own token and its own phrase. The two tasks:
    token   answer with the token shown in the view (one look, one action)
    sha     answer with the first 16 hex digits of the sha256 of the phrase (needs one shell command)
    {"a": "answer", "task": "token" | "sha", "value": "..."}
A wrong answer is refused and costs nothing. Score: one point a task solved. Figures (final): the agents that solved
both, each task's solved share, and the game seconds from the open to an agent's last solve (median, p95, max; an agent that did not solve both counts
at the game's length).

OpenSwarm parameters (the lab's values as defaults, so an unset game is the lab's byte for byte):
    contentSeed   the seed of tokens and phrases (default: the game's seed)
    tasks         which of the two tasks each agent must do (["token", "sha"]): ["token"] times a look only
    phraseWords   words in the phrase to hash (4)
"""
import hashlib

from openswarm import world as labtask
from openswarm.det import Rng

WORDS = ['amber', 'basalt', 'cedar', 'delta', 'ember', 'fjord', 'garnet', 'harbor', 'indigo', 'juniper', 'kelp', 'lagoon',
         'meteor', 'nickel', 'orchid', 'pumice', 'quartz', 'raven', 'sierra', 'tundra', 'umber', 'violet', 'willow', 'zephyr']
TASKS = ('token', 'sha')


def pct(sorted_values, q):
    if not sorted_values:
        return None
    return sorted_values[min(len(sorted_values) - 1, int(round(q * (len(sorted_values) - 1))))]


class Spinup(labtask.World):
    name = 'spinup'
    unit = 'tasks'
    budget = {'actions': 10, 'perSecond': 1, 'burst': 3}
    defaults = {'contentSeed': None, 'tasks': list(TASKS), 'phraseWords': 4}

    def setup(self):
        rng = self.eng.rng('words') if self.p.get('contentSeed') is None else Rng(self.p['contentSeed'], self.name, 'words')
        self.tasks = tuple(x for x in TASKS if x in self.p['tasks'])
        if not self.tasks:
            raise ValueError('tasks names token, sha or both')
        self.token, self.phrase, self.solved = {}, {}, {}
        for a in self.eng.agents:
            self.token[a] = '%s-%04d' % (rng.pick(WORDS), rng.below(10000))
            self.phrase[a] = ' '.join(rng.pick(WORDS) for _ in range(int(self.p['phraseWords'])))
            self.solved[a] = {}

    def on_open(self, t):
        self.show()

    def answer(self, agent, task):
        if task == 'token':
            return self.token[agent]
        return hashlib.sha256(self.phrase[agent].encode()).hexdigest()[:16]

    def act(self, t, agent, action, body):
        if action != 'answer':
            return False, 'the only action is answer'
        task, value = body.get('task'), body.get('value')
        if task not in self.tasks:
            return False, '"task" must be "token" or "sha"'
        if task in self.solved[agent]:
            return False, 'you already solved %s' % task
        if not isinstance(value, str) or value.strip().lower() != self.answer(agent, task):
            return False, 'that is not the answer to %s' % task
        self.solved[agent][task] = t
        self.eng.post(agent, 'solved', 'solves %s at %.1f s' % (task, t / 1000.0), {'task': task, 'gameMs': t}, wake=[(agent, 'mine')])
        self.eng.score_events()
        self.show()
        return True, {'task': task, 'solved': sorted(self.solved[agent]), 'left': [x for x in self.tasks if x not in self.solved[agent]]}

    def show(self):
        done = [a for a in self.eng.agents if len(self.solved[a]) == len(self.tasks)]
        rows = [[a, ', '.join(sorted(self.solved[a])) or '-', round(max(self.solved[a].values()) / 1000.0, 1) if self.solved[a] else '-']
                for a in self.eng.agents[:60]]
        self.eng.frame(labtask.table('solved', ['agent', 'solved', 'last solve (s)'], rows,
                                     title='%d of %d agents solved both tasks' % (len(done), len(self.eng.agents))))

    def view(self, agent, t):
        left = [x for x in self.tasks if x not in self.solved[agent]]
        return {'token': self.token[agent], 'phrase': self.phrase[agent], 'solved': sorted(self.solved[agent]), 'left': left,
                'tasks': {'token': 'answer with your token exactly as shown',
                          'sha': 'answer with the first 16 hex digits of sha256 of your phrase (UTF-8, no newline), e.g. printf %s "<phrase>" | sha256sum'}}

    def stub_move(self, agent, view, policy='greedy'):
        """The preflight's scripted move: answer the token, then the sha (computed here, as the stub model has no shell)."""
        left = view.get('left') or []
        if 'token' in left:
            return {'a': 'answer', 'task': 'token', 'value': view.get('token')}
        if 'sha' in left:
            return {'a': 'answer', 'task': 'sha', 'value': hashlib.sha256(str(view.get('phrase')).encode()).hexdigest()[:16]}
        return None

    def scores(self):
        return {a: len(self.solved[a]) for a in self.eng.agents}

    def final(self):
        n = max(1, len(self.eng.agents))
        # an agent that did not solve both counts at the game's length (censored), so the times are a number in every run
        both = sorted(max(s.values()) / 1000.0 for s in self.solved.values() if len(s) == len(self.tasks))
        cap = (self.eng.duration_ms or 0) / 1000.0
        times = sorted(max(s.values()) / 1000.0 if len(s) == len(self.tasks) else cap for s in self.solved.values()) or [cap]
        return {'solvedPct': round(100.0 * len(both) / n, 2),
                'tokenPct': round(100.0 * sum(1 for s in self.solved.values() if 'token' in s) / n, 2),
                'shaPct': round(100.0 * sum(1 for s in self.solved.values() if 'sha' in s) / n, 2),
                'solveP50S': pct(times, 0.5), 'solveP95S': pct(times, 0.95), 'solveMaxS': times[-1]}

    def rules(self):
        return ('SPINUP. Two small tasks, yours alone. Your view shows your token and your phrase. (1) token: answer with your token. '
                '(2) sha: answer with the first 16 hex digits of the sha256 of your phrase; compute it with one shell command, for '
                'example printf %s "<phrase>" | sha256sum. Answer with {"a":"answer","task":"token"|"sha","value":"..."}. '
                'A wrong answer is refused and costs nothing. Do both, as quickly as you can, then stop.') + self.only()

    def only(self):
        tasks = [x for x in TASKS if x in self.p['tasks']]
        return '' if len(tasks) in (0, len(TASKS)) else ' IN THIS GAME only the %s task counts; do just that one.' % tasks[0]

    def actions(self):
        return {'answer': '{"a":"answer","task":"token"|"sha","value":"..."} answers one of your two tasks'}
