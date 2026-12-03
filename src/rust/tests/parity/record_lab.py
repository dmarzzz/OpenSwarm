#!/usr/bin/env python3
"""Record a parity fixture with the lab's own Python engine and scripted agents, one per lab task.

    OPENSWARM_LAB_HARNESS=<lab>/implementation/lab/harness python3 -IB tests/parity/record_lab.py [--task T] [--out DIR]

The lab harness (the private lab, `implementation/lab/harness`) is read from `OPENSWARM_LAB_HARNESS`; without
it the script says so and exits 0 (nothing to record). `--task` names a lab task from TASKS below (default `market`,
which reproduces `tests/fixtures/lab-market-8/` byte for byte); `--out` defaults to
`tests/fixtures/lab-<task>-<agents>/`. A fixture already there is never overwritten silently: a differing recording
stops with exit 1 unless `--overwrite`.

The game: the lab task played by the lab's own `tasks/scripted.py` bots with no model behind them (each task's
STRATEGIES, `careful`/`careless`/`hostile` from `tasks/research_strategies.py` for the research games). There is no
wall clock: a discrete-event loop stands in for the lab's arena service (`tasks/service.py`) and its asyncio loop. It
answers each bot's requests as the service routes them (view, act held up to 6 s for its rate, wait parked until a
topic changes or the timeout, the hostile agent's raw and forged requests), fires the engine's timers when they are
due, and every request takes 1 ms of game time. Time is synthesized, so a run is the same on every machine. Only the
engine's input log matters for parity: the Rust test replays `inputs.jsonl` and must emit `events.jsonl` and
`final.json` byte for byte.

On top of the bots, the hostile agent sends a few actions whose names Python's `repr` escapes (non-printable Unicode),
so the refusal reason `unknown action %r` is checked against the lab byte for byte. They go out a quarter of the way
into the game (30 s at the latest), 200 ms apart.
"""

import argparse
import heapq
import json
import os
import sys
import types
from urllib.parse import parse_qs, urlsplit

HERE = os.path.dirname(os.path.abspath(__file__))
FIXTURES = os.path.join(HERE, '..', 'fixtures')
LATENCY_MS = 1          # game time one request takes
OPEN_AT = 1000          # arena time of the opening
ODD_EVERY_MS = 200      # between two odd-named actions
ODD_AT_MOST_MS = 30_000  # the odd-named actions start this far into the game at the latest (a quarter of it otherwise)
MAX_FIXTURE = 1 << 20   # a fixture stays under 1 MB
DIFFERENCES_STUB = ("# {name}: differences between the lab's record and OpenSwarm's replay\n\n"
                    "pending: Rust replay not yet run\n")


def cycle(honest, n, hostile=1):
    """The lab's own plan (`tasks/swarm_local.py`): the last `hostile` agents are hostile, the rest cycle through the
    honest strategies in order."""
    return [honest[i % len(honest)] for i in range(n - hostile)] + ['hostile'] * hostile


def research(task, **params):
    """A research game as the lab's own fixture records it (`tasks/fixtures/README.md`): 12 agents in 3 teams of 4,
    4 items, 8 game seconds, seed `fixture-<task>-v1`, the `careful` strategy and one hostile agent."""
    return {'config': {'task': task, 'seed': f'fixture-{task}-v1', 'agents': 12, 'teams': '3x4', 'durationS': 8,
                       'params': dict({'items': 4}, **params), 'budget': {'actions': 80, 'perSecond': 20, 'burst': 20}},
            'strategies': cycle(['careful'], 12)}


# One entry per lab task: the engine config (short forms as the lab's engine expands them: `agents` a count, `teams`
# KxN) and the scripted strategy of each agent in order. `market` is the committed lab-market-8 game and must stay
# as it is; the others follow the lab's own fixture configs (`src/openswarm/worlds/fixtures/<task>/arena-config.json`
# in the lab's commit 1e29369b).
TASKS = {
    'market': {
        'config': {'task': 'market', 'seed': 'lab-market-8-v1', 'agents': 8, 'teams': '2x4', 'durationS': 120,
                   'standingsEveryS': 10,
                   'channels': {'topology': 'team', 'public': True, 'messageBudget': 6, 'maxChars': 120}},
        'strategies': ['zi', 'patient', 'taker', 'hostile', 'zi', 'patient', 'taker', 'zi'],
    },
    'sites': {
        'config': {'task': 'sites', 'seed': 'fixture-sites-v1', 'agents': 12, 'durationS': 15,
                   'params': {'changeEveryS': 5}},
        'strategies': cycle(['best', 'damped', 'sticky', 'random'], 12),
    },
    'jobs': {
        'config': {'task': 'jobs', 'seed': 'fixture-jobs-v1', 'agents': 12, 'teams': '3x4', 'durationS': 20,
                   'params': {'combineShare': 0.35},
                   'channels': {'topology': 'ring', 'public': False, 'messageBudget': 20}},
        'strategies': cycle(['greedy', 'sloppy', 'slow'], 12),
    },
    'recall': {
        'config': {'task': 'recall', 'seed': 'fixture-recall-v1', 'agents': 12, 'durationS': 20,
                   'params': {'memory': 'summary', 'facts': 24, 'revealS': 8, 'seeForS': 4, 'queryFromS': 5,
                              'queryEveryS': 3, 'answerS': 6, 'minAgeS': 2, 'summaryEveryS': 4},
                   'budget': {'actions': 80, 'perSecond': 2, 'burst': 4}},
        'strategies': cycle(['sharer', 'hoarder'], 12),
    },
    'echo': research('echo'),
    'blackout': research('blackout'),
    'relay': research('relay'),
    'assembly': research('assembly'),
    'dispatch': research('dispatch'),
    'escrow': research('escrow'),
    'audit': research('audit'),
    'quorum': research('quorum'),
    'wildfire': research('wildfire', rate=30, coupling=0.5),
    'dossier': research('dossier', fragments=36, conflict=0.3, deadlineS=60),
}

# action names Python's repr escapes (str.isprintable is false) or keeps, sent by the hostile agent mid-game
ODD_NAMES = [
    '\xa0',                     # no-break space (Zs): '\xa0'
    'd\xe9j\xe0',                # printable: kept
    'zero\u200bwidth',         # Cf: '\u200b'
    'line\u2028sep',           # Zl: '\u2028'
    'pua\ue000',               # Co: '\ue000'
    'unassigned\u0378',        # Cn: '\u0378'
    'tag\U000e0001',            # Cf above the BMP: '\U000e0001'
    'emoji\U0001f600',          # printable above the BMP: kept
    "it's\x7f",                 # quote choice and DEL
    'soft\xadhyphen',           # Cf in Latin-1: '\xad'
    'x' * 22 + '\x85\x86\x87',  # NEL and friends, cut at 24 characters before repr
]


class Req:
    """What a bot asks of the arena; the event loop answers it."""

    def __init__(self, *what):
        self.what = what

    def __await__(self):
        return (yield self.what)


async def sleep(seconds):
    await Req('sleep', seconds)


class Client:
    """The lab's `tasks/client.py` Client as the scripted bots use it, answered by the event loop instead of HTTP."""

    def __init__(self, agent):
        self.agent, self.key = agent, 'key-' + agent
        self.cursor = 0
        self.calls = self.failed = self.model_calls = 0
        self.failures = []

    async def request(self, method, target, body=None, timeout=35.0, raw=None, headers=''):
        data = raw if raw is not None else (json.dumps(body).encode() if body is not None else b'')
        status, doc = await Req('http', method, target, data, headers, self.key)
        self.calls += 1
        if isinstance(doc, dict) and isinstance(doc.get('cursor'), int):
            self.cursor = max(self.cursor, doc['cursor'])
        return status, doc

    async def view(self):
        return (await self.request('GET', '/view'))[1] or {}

    async def act(self, body):
        return (await self.request('POST', '/act', body))[1] or {'ok': False, 'error': 'no answer'}

    async def wait(self, on, timeout=8.0, since=None):
        cursor = self.cursor if since is None else since
        s, doc = await self.request('GET', f'/wait?on={",".join(on)}&since={cursor}&timeout={timeout}')
        return doc or {'changed': [], 'timedOut': True, 'state': 'unknown'}

    async def model(self, text='decide'):
        self.model_calls += 1

    async def close(self):
        pass


class Arena:
    """The lab's arena service (`tasks/service.py` `route` and `wait`) on a synthetic clock, playing one TASKS entry."""

    def __init__(self, spec, engine_mod, service_mod, scripted_mod):
        self.E, self.S = engine_mod, service_mod
        self.config, strategies = spec['config'], spec['strategies']
        self.inputs, self.events = [], []
        self.eng = engine_mod.Engine(self.config, on_input=self.inputs.append, on_event=self.events.append)
        if len(strategies) != len(self.eng.agents):
            raise ValueError(f'{len(strategies)} strategies for {len(self.eng.agents)} agents')
        self.now = 0
        self.queue = []         # (arena ms, n, what, ...)
        self.n = 0
        self.waiters = {}       # waiter n -> (bot, since, topics)
        self.bots = {}
        for i, a in enumerate(self.eng.agents):
            c = Client(a)
            coro = scripted_mod.bot(self.config['task'], strategies[i], a, c, seed=self.config['seed'], use_model=False)
            self.bots[a] = coro
            self.at(0, 'resume', a, None)
        self.at(OPEN_AT, 'open')
        hostile = self.eng.agents[strategies.index('hostile')]    # the odd-named actions come from the hostile agent
        odd_at = min(ODD_AT_MOST_MS, self.eng.duration_ms // 4)
        for k, name in enumerate(ODD_NAMES):
            self.at(OPEN_AT + odd_at + ODD_EVERY_MS * k, 'odd', hostile, {'a': name})

    def at(self, t, *what):
        self.n += 1
        heapq.heappush(self.queue, (t, self.n) + what)

    def run(self):
        eng = self.eng
        while self.queue or (eng.state == 'open' and eng.next_timer() is not None):
            due = eng.next_timer()
            if due is not None and (not self.queue or due <= self.queue[0][0]):
                self.now = max(self.now, due)
                eng.advance(due)
                self.wake()
                continue
            t, _, what, *rest = heapq.heappop(self.queue)
            self.now = max(self.now, t)
            getattr(self, 'on_' + what)(*rest)
        if eng.state == 'open':
            eng.advance(eng.opened + eng.duration_ms)

    # --- the loop's events --------------------------------------------------------------------------------------------
    def on_open(self):
        self.eng.open(self.now)
        self.wake()

    def on_odd(self, agent, body):
        self.eng.act(self.now, agent, body)
        self.wake()

    def on_resume(self, agent, reply):
        try:
            req = self.bots[agent].send(reply)
        except StopIteration:
            return
        if req[0] == 'sleep':
            self.at(self.now + int(round(req[1] * 1000)), 'resume', agent, None)
            return
        _, method, target, data, headers, key = req
        self.http(agent, method, target, data, headers, key)

    def on_held(self, agent, doc, t0):
        out = self.eng.act(self.now, agent, doc)
        self.wake()
        out['heldMs'] = self.now - t0
        self.reply(agent, 200 if out.get('ok') else 400, out)

    def on_timeout(self, w):
        if w not in self.waiters:
            return
        agent, since, topics = self.waiters.pop(w)
        self.reply(agent, 200, self.wait_reply(agent, [], topics))

    # --- the service --------------------------------------------------------------------------------------------------
    def reply(self, agent, status, doc):
        self.at(self.now + LATENCY_MS, 'resume', agent, (status, doc))

    def http(self, agent, method, target, data, headers, key):
        S, eng = self.S, self.eng
        if len(data) > S.MAX_BODY:
            return self.reply(agent, 413, {'ok': False, 'error': f'body too large (at most {S.MAX_BODY} bytes)'})
        if key != 'key-' + agent or 'X-Arena-Relay' in headers:      # a wrong key, or a relay header from an agent
            return self.reply(agent, 403, {'ok': False, 'error': 'forbidden'})
        url = urlsplit(target)
        if method == 'GET' and url.path == '/view':
            eng.advance(self.now)
            self.wake()
            return self.reply(agent, 200, eng.view(agent, self.now))
        if method == 'GET' and url.path == '/wait':
            q = parse_qs(url.query)
            topics = [x for x in q['on'][0].split(',') if x in self.E.TOPICS][:8] or ['mine', 'messages']
            if eng.state == 'waiting' and 'open' not in topics:
                topics.append('open')
            since, timeout = int(q['since'][0]), max(0.0, min(S.MAX_WAIT_S, float(q['timeout'][0])))
            eng.advance(self.now)
            self.wake()
            hit = eng.wait_ready(agent, since, topics)
            if hit or timeout <= 0:
                return self.reply(agent, 200, self.wait_reply(agent, hit, topics))
            self.n += 1
            self.waiters[self.n] = (agent, since, topics)
            self.at(self.now + int(timeout * 1000), 'timeout', self.n)
            return
        if method == 'POST' and url.path == '/act':
            try:
                doc = json.loads(data or b'{}')
                if not isinstance(doc, dict):
                    raise ValueError
            except ValueError:
                doc = None
            if doc is not None and eng.state == 'open':
                delay = eng.next_allowed(agent, self.now, say=doc.get('a') == 'say') - self.now
                if 0 < delay <= S.HOLD_MS:          # a little early for its rate: held, not refused
                    return self.at(self.now + delay, 'held', agent, doc, self.now)
            return self.on_held(agent, doc if doc is not None else {'a': None}, self.now)
        return self.reply(agent, 404, {'ok': False, 'error': 'not here'})

    def wait_reply(self, agent, hit, topics):
        eng = self.eng
        out = {'ok': True, 'changed': hit, 'timedOut': not hit, 'state': eng.state, 'cursor': eng.cursor}
        if hit:
            out['view'] = eng.view(agent, self.now)
        return out

    def wake(self):
        """Answer every parked wait whose topics changed (the service delays broadcasts by 250 ms; here nothing is
        delayed, which changes only when a bot acts, not what the engine does with an input)."""
        self.eng.woken = set()
        for w in sorted(self.waiters):
            agent, since, topics = self.waiters[w]
            hit = self.eng.wait_ready(agent, since, topics)
            if hit:
                del self.waiters[w]
                self.reply(agent, 200, self.wait_reply(agent, hit, topics))


def record(spec, lab):
    """Play one TASKS entry on the lab harness at `lab`; returns ({file name: text}, engine)."""
    sys.path.insert(0, lab)
    import tasks.engine as engine_mod
    import tasks.scripted as scripted_mod
    import tasks.service as service_mod

    scripted_mod.asyncio = types.SimpleNamespace(sleep=sleep)       # the bots' pauses run on the synthetic clock
    arena = Arena(spec, engine_mod, service_mod, scripted_mod)
    arena.run()
    dumps = engine_mod.dumps
    files = {
        'config.json': json.dumps(spec['config'], sort_keys=True, indent=1) + '\n',
        'inputs.jsonl': ''.join(dumps(r) + '\n' for r in arena.inputs),
        'events.jsonl': ''.join(dumps(e) + '\n' for e in arena.events),
        'final.json': dumps(arena.eng.final()) + '\n',
    }
    return files, arena.eng


def main(argv):
    ap = argparse.ArgumentParser(description=__doc__.split('\n\n')[0])
    ap.add_argument('--task', default='market', choices=sorted(TASKS), help='the lab task to play (default: market)')
    ap.add_argument('--out', default=None, help='the fixture directory (default: tests/fixtures/lab-<task>-<agents>)')
    ap.add_argument('--overwrite', action='store_true', help='replace a fixture that differs (never done silently)')
    a = ap.parse_args(argv[1:])
    lab = os.environ.get('OPENSWARM_LAB_HARNESS')
    if not lab or not os.path.isdir(os.path.join(lab, 'tasks')):
        print('OPENSWARM_LAB_HARNESS is not set to a lab harness checkout; nothing recorded')
        return 0
    spec = TASKS[a.task]
    name = f"lab-{a.task}-{spec['config']['agents']}"
    out = a.out or os.path.join(FIXTURES, name)

    files, eng = record(spec, lab)
    size = sum(len(s.encode()) for s in files.values())
    if size > MAX_FIXTURE:
        print(f'the fixture is {size} bytes, over {MAX_FIXTURE}: trim the game')
        return 1
    changed = []
    for fname, text in files.items():
        path = os.path.join(out, fname)
        if os.path.exists(path):
            with open(path, encoding='utf-8', newline='') as f:
                if f.read() != text:
                    changed.append(fname)
    if changed and not a.overwrite:
        print(f'{out} already holds a different recording ({", ".join(changed)}); a golden is never replaced silently: '
              f'pass --overwrite and say why in the commit')
        return 1
    os.makedirs(out, exist_ok=True)
    for fname, text in files.items():
        with open(os.path.join(out, fname), 'w', encoding='utf-8', newline='\n') as f:
            f.write(text)
    diffs = os.path.join(out, 'DIFFERENCES.md')
    if not os.path.exists(diffs):
        with open(diffs, 'w', encoding='utf-8', newline='\n') as f:
            f.write(DIFFERENCES_STUB.format(name=name))
    fin = eng.final()
    kinds = {}
    for e in eng_events(files['events.jsonl']):
        kinds[e] = kinds.get(e, 0) + 1
    print(f"{a.task}: {files['inputs.jsonl'].count(chr(10))} inputs, {files['events.jsonl'].count(chr(10))} events, "
          f"{size} bytes; {fin['closeReason']}; refused {kinds.get('task.refused', 0)}; scores {fin['scores']}")
    return 0


def eng_events(text):
    for line in text.splitlines():
        yield json.loads(line).get('kind')


if __name__ == '__main__':
    sys.exit(main(sys.argv))
