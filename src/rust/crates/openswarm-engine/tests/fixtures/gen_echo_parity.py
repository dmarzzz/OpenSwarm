#!/usr/bin/env python3
"""Record the echo-parity fixture with the lab's own Python engine (tasks/engine.py).

    python3 gen_echo_parity.py LAB_HARNESS_DIR OUT_DIR

LAB_HARNESS_DIR is a checkout of the lab's harness (the private lab, implementation/lab/harness). EchoTask
below is the Python twin of the Rust `EchoWorld` (crates/openswarm-engine/src/echo.rs): same actions, effects in the
same order, same view and final. The inputs exercise the engine itself: refusals of every kind, budgets, rates,
`say` over a team topology with a public channel and an inbox cap (eviction), world timers, standings with teams,
frames, and the close by the time limit. The Rust test `echo_parity` replays the inputs and must emit the same events
and final state byte for byte (canonical JSON).
"""
import json
import os
import sys

sys.path.insert(0, sys.argv[1])
import tasks  # noqa: E402
from tasks.base import Task  # noqa: E402
from tasks.engine import Engine, dumps  # noqa: E402


class EchoTask(Task):
    name = 'echo'
    unit = 'pings'
    defaults = {'tickMs': 0, 'frames': False}
    budget = {'actions': 30, 'perSecond': 0.5, 'burst': 3}

    def setup(self):
        self.counts = {a: 0 for a in self.eng.agents}
        self.ticks = 0

    def on_open(self, t):
        if self.p['tickMs'] > 0:
            self.eng.at(t + self.p['tickMs'], 'tick', {'n': 1})

    def act(self, t, agent, action, body):
        x = body.get('x')
        if isinstance(x, bool) or not isinstance(x, int):
            return False, 'ping needs "x": a whole number'
        self.counts[agent] += 1
        self.eng.post(agent, 'ping', 'ping %d' % x, {'x': x}, wake=[(agent, 'mine'), ('*', 'board')])
        self.eng.score_events()
        if self.p['frames']:
            self.eng.emit_frame('arena', {'variant': 'table', 'id': 'echo', 'title': 'pings', 'columns': ['agent', 'pings'],
                                          'rows': [[a, self.counts[a]] for a in self.eng.agents]})
        return True, {'count': self.counts[agent]}

    def on_timer(self, t, kind, payload):
        self.ticks += 1
        n = payload.get('n', 0)
        self.eng.post('arena', kind, 'tick %d' % n, {'n': n})
        self.eng.at(t + self.p['tickMs'], 'tick', {'n': n + 1})

    def view(self, agent, t):
        leader, best = None, 0
        for a in self.eng.agents:
            if leader is None or self.counts[a] > best:
                leader, best = a, self.counts[a]
        return {'count': self.counts.get(agent, 0), 'leader': leader, 'leaderCount': best}

    def scores(self):
        return dict(self.counts)

    def final(self):
        return {'pings': sum(self.counts.values()), 'ticks': self.ticks}

    def actions(self):
        return {'ping': 'ping {"x": int}: one point'}


tasks.TASKS['echo'] = EchoTask

CONFIG = {'task': 'echo', 'seed': 'echo-parity-v1', 'agents': 6, 'teams': '2x3', 'durationS': 9.5, 'standingsEveryS': 2,
          'params': {'tickMs': 1500, 'frames': True}, 'budget': {'actions': 6, 'perSecond': 2, 'burst': 2},
          'channels': {'topology': 'team', 'public': True, 'messageBudget': 4, 'maxChars': 40, 'inbox': 3}}


def main():
    out = sys.argv[2]
    inputs, events = [], []
    eng = Engine(CONFIG, on_input=inputs.append, on_event=events.append)
    A = ['agent-%d' % i for i in range(1, 7)]
    eng.act(500, 'agent-1', {'a': 'ping', 'x': 1})                       # not open yet
    eng.open(1000)
    t = 1000
    script = [
        ('agent-1', {'a': 'ping', 'x': 1}), ('agent-1', {'a': 'ping', 'x': 2}), ('agent-1', {'a': 'ping', 'x': 3}),  # burst 2: third too fast
        ('agent-2', {'a': 'ping'}),                                         # the world refuses: costs no action
        ('agent-2', ['not', 'an', 'object']), ('agent-2', {str(i): i for i in range(9)}),
        ('agent-3', {'a': 7}), ('agent-3', {'a': 'order', 'x': 1}), ('agent-3', {'a': 'x' * 40}),
        ('nobody', {'a': 'ping', 'x': 1}),
        ('agent-4', {'a': 'say', 'to': 'team', 'text': 'hello <team>\n\tline two'}),
        ('agent-4', {'a': 'say', 'to': 'public', 'text': 'hi all'}),
        ('agent-4', {'a': 'say', 'to': 'agent-5', 'text': 'dm to a teammate'}),
        ('agent-4', {'a': 'say', 'to': 'agent-1', 'text': 'not my team'}),
        ('agent-4', {'a': 'say', 'to': 'agent-6', 'text': 'four: budget is 4'}),
        ('agent-4', {'a': 'say', 'to': 'agent-6', 'text': 'five: over budget'}),
        ('agent-5', {'a': 'say', 'to': 'team', 'text': '"""'}),
        ('agent-5', {'a': 'say', 'to': 'nowhere', 'text': 'x'}),
        ('agent-6', {'a': 'say', 'to': 'team', 'text': 'a'}), ('agent-6', {'a': 'say', 'to': 'team', 'text': 'b'}),
        ('agent-6', {'a': 'say', 'to': 'team', 'text': 'c'}), ('agent-6', {'a': 'say', 'to': 'team', 'text': 'd'}),
    ]
    for agent, body in script:
        t += 37
        eng.act(t, agent, body)
    for step in range(60):                                                  # everyone pings until the budgets run out
        t += 90
        a = A[(step * 5) % 6]
        eng.act(t, a, {'a': 'ping', 'x': step})
    eng.act(t + 1, 'agent-2', {'a': 'say', 'to': 'agent-3', 'text': 'still here?'})
    eng.advance(eng.opened + eng.duration_ms + 5)                         # the time limit closes the game
    eng.act(eng.opened + eng.duration_ms + 10, 'agent-1', {'a': 'ping', 'x': 1})   # closed
    # views, as the Rust test reads them at the end (reads are not inputs)
    views = {a: eng.view(a, eng.opened + eng.duration_ms + 20, since_msg=1) for a in ('agent-4', 'agent-6')}
    msgs = eng.messages('agent-6', since=0, limit=2, channel='team')
    os.makedirs(out, exist_ok=True)
    with open(os.path.join(out, 'config.json'), 'w') as f:
        json.dump(CONFIG, f)
    with open(os.path.join(out, 'inputs.jsonl'), 'w') as f:
        f.writelines(dumps(r) + '\n' for r in inputs)
    with open(os.path.join(out, 'events.jsonl'), 'w') as f:
        f.writelines(dumps(e) + '\n' for e in events)
    with open(os.path.join(out, 'final.json'), 'w') as f:
        f.write(dumps(eng.final()) + '\n')
    with open(os.path.join(out, 'reads.json'), 'w') as f:
        f.write(dumps({'views': views, 'messages': msgs}) + '\n')
    print('%d inputs, %d events' % (len(inputs), len(events)))


if __name__ == '__main__':
    main()
