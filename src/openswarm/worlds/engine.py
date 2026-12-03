"""The arena engine: budgets, rates, channels, timers, the input log and the event stream, around one task.

Pure and deterministic. It has no clock and opens no file: the caller passes the time of every input (whole
milliseconds on the arena's clock) and receives the input records and events to store. Feeding the stored inputs to
a fresh engine with the same config reproduces every event and every score (tasks/replay.py does exactly that).

    eng = Engine(config)            config: see CONFIG below
    eng.open(t)                     the game opens; game time is t - opened
    eng.act(t, agent, body)         one action; returns the reply for the agent
    eng.advance(t)                  fire the timers due up to t (act and close do this themselves)
    eng.tick(t)                     record authoritative timer progress, then advance
    eng.close(t, why)
    eng.view(agent, t), eng.wait_ready(agent, since, topics), eng.final()

Inputs come out through `on_input(record)` and events through `on_event(event)`; both are called in order, on the
caller's thread. Nothing here decides who moves when: an action is applied when it arrives.

Only the trusted built-in world registry is executable here. External bundles require a separate sandboxed
world host and are rejected by this engine until that boundary is available.
Any task may show the page its state as frames (emit_frame, tasks/frames.py), throttled here by game time.
"""
import bisect
import heapq
import json
from typing import Any, Optional

from .channels import Channels, sanitise
from .det import Rng
from . import frames as _frames

CONFIG = {
    'task': 'market | sites | jobs | ...',
    'seed': 'any string or number; with the inputs it fixes the whole game',
    'agents': ['agent-1', '...'],                 # or a number N, meaning agent-1 .. agent-N
    'teams': {'team-1': ['agent-1', '...']},     # optional; or 'KxN' for K teams of N in agent order
    'params': {},                                 # task parameters (see each task's `defaults`)
    'budget': {'actions': 30, 'perSecond': 0.5, 'burst': 3},   # per agent; defaults come from the task
    'channels': {'topology': 'none', 'public': False, 'messageBudget': 20, 'maxChars': 200},   # 'inbox': N caps what each keeps
    'durationS': 600,                             # the backstop: the game closes by itself at this game time
    'standingsEveryS': 10,                        # everyone's score is emitted this often (changes no state)
    'stubMoves': False,                           # true on the stub model: a view carries the task's scripted move
    'showBudget': False,                          # true: a view carries the agent's own model spend and allowance (modelBudget), from the gateway's books (service.py)
}
MAX_BODY_KEYS = 8
PREVIEW = 10            # the view's newest messages; `messages()` pages the whole inbox
PAGE = 50               # messages per page by default ...
PAGE_MAX = 200          # ... and at most
PAGE_CHARS = 12000      # and at most this much text per page (always at least one message)
TOPICS = ('open', 'closed', 'messages', 'mine', 'board', 'market', 'sites', 'occupancy', 'team')


def expand(config):
    """A game config with its short forms written out: "agents": 200 means agent-1 .. agent-200, and "teams": "20x10"
    means 20 teams of 10 in agent order ("all": one team of every agent). A config that already lists them is returned as it is (a copy)."""
    c = dict(config)
    if isinstance(c.get('agents'), int):
        c['agents'] = ['agent-%d' % i for i in range(1, c['agents'] + 1)]
    teams = c.get('teams')
    if teams == 'all':      # one team of every agent, whatever their number
        c['teams'] = {'team-1': list(c['agents'])}
    elif isinstance(teams, str):
        k, size = (int(x) for x in teams.lower().split('x'))
        if k * size != len(c['agents']):
            raise ValueError('teams %s do not cover %d agents' % (c['teams'], len(c['agents'])))
        c['teams'] = {'team-%d' % (t + 1): c['agents'][t * size:(t + 1) * size] for t in range(k)}
    return c


def ranks(scores):
    """{id: rank}, 1 is best; equal scores share a rank."""
    order = sorted(scores.values(), reverse=True)
    first = {}
    for i, v in enumerate(order):
        first.setdefault(v, i + 1)
    return {a: first[v] for a, v in scores.items()}


def team_members(engine):
    """{team: [agents]} as the arena itself holds it, or None when the game has no teams. The arena says it once at
    its start (service.ready, `teamMembers`), so the live state knows who is with whom before anyone has acted."""
    return {t: list(m) for t, m in sorted(engine.teams.items())} or None


class Engine:
    def __init__(self, config, on_input=None, on_event=None):
        from . import TASKS
        if 'bundle' in config:
            raise ValueError('external world bundles require a sandboxed world host; unavailable in this release')
        config = expand(config)
        if config.get('task') not in TASKS:
            raise ValueError('unknown built-in world: %s' % config.get('task'))
        self.config = config
        self.agents = list(config['agents'])
        self.agent_set = set(self.agents)
        self.teams = {k: list(v) for k, v in (config.get('teams') or {}).items()}
        self.team_of = {a: t for t, m in self.teams.items() for a in m}
        self.seed = config.get('seed', 0)
        self.on_input = on_input or (lambda r: None)
        self.on_event = on_event or (lambda e: None)
        self.frames = _frames.Throttle()
        self.frame_timer_at = None      # game ms of the `_frame` timer scheduled, if any
        self.task: Any = TASKS[config['task']](self)
        b = dict(self.task.budget)
        b.update(config.get('budget') or {})
        self.budget = b
        self.channels = Channels(config.get('channels'), self.agents, self.teams)
        self.duration_ms = int(float(config.get('durationS', 600)) * 1000)
        self.standings_ms = int(float(config.get('standingsEveryS', 10)) * 1000)
        self.state = 'waiting'          # waiting, open, closed
        self.opened = None              # arena time of the opening
        self.last_t = 0
        self.seq = 0                    # inputs applied
        self.cursor = 0                 # events emitted; an agent's wait resumes from a cursor
        self.timers = []                # (due game ms, n, kind, payload)
        self.timer_n = 0
        self.used = {a: 0 for a in self.agents}          # actions accepted
        self.refused = {a: 0 for a in self.agents}       # actions refused (any reason)
        self.said = {a: 0 for a in self.agents}          # messages accepted
        self.bucket = {a: [float(b['burst']), 0] for a in self.agents}       # tokens, game ms of the last refill
        self.say_bucket = {a: [self.channels.burst, 0] for a in self.agents}
        self.inbox = {a: [] for a in self.agents}       # every message to this agent, oldest first (n increases)
        self.inbox_n = {a: [] for a in self.agents}     # the same messages' numbers, for paging
        self.delivered = {a: 0 for a in self.agents}    # messages addressed to this agent
        self.evicted = {a: 0 for a in self.agents}      # of those, dropped by a declared `inbox` cap
        self.msg_n = 0
        self.changed = {}               # (who or '*', topic) -> cursor at which it last changed
        self.woken = set()              # (who or '*', topic) changed since the caller last looked
        self.first_action_ms = {}       # agent -> game ms of its first accepted action
        self.last_scores = {}
        self.close_reason = None
        self.now = 0
        self._standing_at = -1
        self._standing_value: Optional[tuple] = None
        self.task.setup()

    # --- helpers a task uses ---------------------------------------------------------------------------------------
    def rng(self, *name):
        return Rng(self.seed, self.config['task'], *name)

    def at(self, game_ms, kind, payload=None):
        """Schedule a timer at a game time. Timers fire in due order, each at exactly its due time."""
        self.timer_n += 1
        heapq.heappush(self.timers, (int(game_ms), self.timer_n, kind, payload))

    def emit(self, actor, kind, data, wake=(), reason=None):
        """One event. `wake` lists (agent or '*', topic) pairs whose blocked waits should return."""
        self.cursor += 1
        e = {'n': self.cursor, 'seq': self.seq, 't': self.now, 'actor': actor, 'kind': kind, 'data': data}
        if reason:
            e['reason'] = reason
        for who, topic in wake:
            self.changed[(who, topic)] = self.cursor
            self.woken.add((who, topic))
        self.on_event(e)
        return e

    def post(self, actor, type_, summary, data=None, wake=()):
        """A task event in the shape the live view's feed reads: kind task.post, data.type, data.move (one line)."""
        d = {'type': type_, 'move': summary}
        d.update(data or {})
        return self.emit(actor, 'task.post', d, wake)

    def emit_frame(self, actor, frame):
        """A picture of the game's state for the page (tasks/frames.py): checked, then emitted now, or kept for the next
        frame slot (a `_frame` timer, so a replay emits it at the same game time). Returns 'now', 'wait' or the reason
        it was refused (said once as task.frame.dropped)."""
        clean, why = _frames.check(frame)
        if clean is not None:
            why = self.frames.offer(self.now, actor, clean)
            if why == 'now':
                self.emit(actor, _frames.KIND, clean)
                return why
            if why == 'wait':
                self._frame_timer()
                return why
        if not getattr(self, '_frame_refused_said', False):
            self._frame_refused_said = True
            self.emit('arena', 'task.frame.dropped', {'why': str(why)[:200], 'frameId': str((frame or {}).get('id') if isinstance(frame, dict) else '')[:64]})
        return why

    def _frame_timer(self):
        slot = self.frames.slot()
        if slot is not None and self.state == 'open' and self.frame_timer_at != slot:
            self.frame_timer_at = slot
            self.at(slot, '_frame', None)

    def _frames_due(self, g):
        if self.frame_timer_at != g:
            return       # an older `_frame` timer, already replaced by a later slot
        self.frame_timer_at = None
        for actor, frame in self.frames.due(g):
            self.emit(actor, _frames.KIND, frame)
        self._frame_timer()

    def score_events(self, who=None):
        """Emit `score` for the named agents (or everyone) with their rank among all agents."""
        scores = self.task.scores()
        rk = ranks(scores)
        for a in (who if who is not None else self.agents):
            if who is not None or self.last_scores.get(a) != (scores[a], rk[a]):
                self.last_scores[a] = (scores[a], rk[a])
                self.emit(a, 'score', {'value': scores[a] / self.task.scale, 'rank': rk[a], 'units': scores[a]})

    def team_scores(self, scores=None):
        scores = scores or self.task.scores()
        return {t: sum(scores[a] for a in m) for t, m in sorted(self.teams.items())}

    # --- inputs ----------------------------------------------------------------------------------------------------
    def _input(self, t, kind, agent=None, body=None, why=None):
        t = max(int(t), self.last_t)
        self.last_t = t
        self.seq += 1
        self.now = t - self.opened if self.opened is not None else 0
        rec = {'seq': self.seq, 't': t, 'k': kind}
        if agent is not None:
            rec['agent'] = agent
        if body is not None:
            rec['body'] = body
        if why:
            rec['why'] = why
        self.on_input(rec)
        return t

    def open(self, t):
        if self.state != 'waiting':
            return False
        t = max(int(t), self.last_t)
        self.opened = t
        self._input(t, 'open')
        self.state = 'open'
        self.at(self.duration_ms, '_close', None)
        if self.standings_ms > 0:
            self.at(self.standings_ms, '_standings', None)
        self.emit('arena', 'task.post', {'type': 'open', 'move': 'the game is open', 'task': self.config['task'], 'agents': len(self.agents),
                                         'teams': len(self.teams), 'durationS': self.duration_ms / 1000, 'budget': self.budget,
                                         'channels': {'topology': self.channels.topology, 'public': self.channels.public,      # as recorded games have it
                                                      'messageBudget': self.channels.budget, 'maxChars': self.channels.max_chars},
                                         'params': self.task.p, 'seed': str(self.seed)}, wake=[('*', 'open')])
        self.task.on_open(0)
        self.score_events(self.agents)
        self.advance(t)       # whatever is scheduled for the opening moment happens now
        return True

    def tick(self, t):
        """Record sequencer-assigned time so a live replica advances identically."""
        if self.state != 'open':
            return False
        t = self._input(t, 'tick')
        self.advance(t)
        return True

    def advance(self, t):
        """Fire every timer due at or before arena time t."""
        if self.state != 'open' or self.opened is None:      # open() sets opened before the state
            return
        g = int(t) - self.opened
        while self.state == 'open' and self.timers and self.timers[0][0] <= g:
            due, _, kind, payload = heapq.heappop(self.timers)
            self.now = due
            self.last_t = max(self.last_t, self.opened + due)
            if kind == '_close':
                self._close(self.opened + due, 'time limit')
            elif kind == '_frame':
                self._frames_due(due)
            elif kind == '_standings':
                self.task.settle(due)
                self.score_events()
                if self.teams:
                    ts = self.team_scores()
                    self.emit('arena', 'task.post', {'type': 'teams', 'move': 'team standings', 'scores': {k: v / self.task.scale for k, v in ts.items()}})
                self.at(due + self.standings_ms, '_standings', None)
            else:
                self.task.on_timer(due, kind, payload)
        self.now = max(0, g)

    def next_timer(self):
        """Arena time of the next due timer, or None."""
        return self.opened + self.timers[0][0] if self.state == 'open' and self.timers else None

    def next_allowed(self, agent, t, say=False):
        """Arena time at which this agent's next action (or message) would pass its rate."""
        if self.state != 'open' or self.opened is None or agent not in self.agent_set:
            return int(t)
        g = int(t) - self.opened
        tokens, last = (self.say_bucket if say else self.bucket)[agent]
        rate, burst = (self.channels.rate, self.channels.burst) if say else (float(self.budget['perSecond']), float(self.budget['burst']))
        tokens = min(burst, tokens + (g - last) * rate / 1000.0)
        if tokens >= 1.0 or rate <= 0:
            return int(t)
        return int(t) + int((1.0 - tokens) * 1000.0 / rate) + 1

    def _take(self, bucket, agent, g, rate, burst):
        b = bucket[agent]
        b[0] = min(burst, b[0] + (g - b[1]) * rate / 1000.0)
        b[1] = g
        if b[0] >= 1.0:
            b[0] -= 1.0
            return True
        return False

    def act(self, t, agent, body):
        """Apply one action now. Always returns a reply dict with `ok`."""
        if not isinstance(body, dict) or len(body) > MAX_BODY_KEYS:
            body = {'a': None}
        action = body.get('a')
        if self.state == 'open':
            self.advance(t)
        t = self._input(t, 'act', agent, body)
        g = self.now
        why = None
        if agent not in self.agent_set:
            why = 'unknown agent'
        elif self.state == 'waiting':
            why = 'the game has not opened yet; wait on "open"'
        elif self.state == 'closed':
            why = 'the game is closed'
        elif not isinstance(action, str):
            why = 'the body must be a JSON object with "a": the action name'
        if why is None and action == 'say':
            return self._say(g, agent, body)
        if why is None and action not in self.task.actions():
            why = 'unknown action %r; actions: %s' % (str(action)[:24], ', '.join(sorted(self.task.actions()) + (['say'] if self.channels.on else [])))
        if why is None and self.used[agent] >= int(self.budget['actions']):
            why = 'your action budget (%d) is spent' % int(self.budget['actions'])
        if why is None and not self._take(self.bucket, agent, g, float(self.budget['perSecond']), float(self.budget['burst'])):
            why = 'too fast: at most %s actions per second (burst %s)' % (self.budget['perSecond'], self.budget['burst'])
        if why is None:
            ok, out = self.task.act(g, agent, action, body)
            if ok:
                self.used[agent] += 1
                self.first_action_ms.setdefault(agent, g)
                reply = {'ok': True, 'actionsLeft': int(self.budget['actions']) - self.used[agent]}
                reply.update(out or {})
                reply['cursor'] = self.cursor
                return reply
            why = out
        return self._refuse(agent, action, why)

    def _refuse(self, agent, action, why):
        if agent in self.agent_set:
            self.refused[agent] += 1
        self.emit(agent if agent in self.agent_set else 'arena', 'task.refused',
                  {'type': str(action)[:24] if action is not None else None, 'why': why,
                   'refusedSoFar': self.refused.get(agent, 0)}, reason=why)
        return {'ok': False, 'error': why, 'cursor': self.cursor}

    def _say(self, g, agent, body):
        ch = self.channels
        if not ch.on:
            return self._refuse(agent, 'say', 'there are no channels in this game')
        if self.said[agent] >= ch.budget:
            return self._refuse(agent, 'say', 'your message budget (%d) is spent' % ch.budget)
        text = sanitise(body.get('text') if isinstance(body.get('text'), str) else '', ch.max_chars)
        if not text:
            return self._refuse(agent, 'say', 'a message needs "text" with some plain characters')
        channel, recipients = ch.route(agent, body.get('to') if isinstance(body.get('to'), str) else '')
        if channel is None:
            return self._refuse(agent, 'say', recipients)
        if not self._take(self.say_bucket, agent, g, ch.rate, ch.burst):
            return self._refuse(agent, 'say', 'too fast: at most one message every %g seconds (burst %d)' % (1 / ch.rate, ch.burst))
        self.said[agent] += 1
        self.msg_n += 1
        msg = {'n': self.msg_n, 'from': agent, 'channel': channel, 'untrustedText': text}
        dropped = 0
        for r in recipients:
            box, ns = self.inbox[r], self.inbox_n[r]
            box.append(msg)
            ns.append(self.msg_n)
            self.delivered[r] += 1
            if ch.keep is not None and len(box) > ch.keep:
                del box[0]
                del ns[0]
                self.evicted[r] += 1
                dropped += 1
        to = recipients if len(recipients) <= 12 else {'count': len(recipients)}
        self.emit(agent, 'task.post', {'type': 'msg', 'channel': channel, 'to': to, 'text': text, 'chars': len(text), 'msg': self.msg_n,
                                       'messagesLeft': ch.budget - self.said[agent]}, wake=[(r, 'messages') for r in recipients])
        if dropped:      # loss is never silent: a declared inbox cap that drops messages says so in the record
            self.emit('arena', 'task.post', {'type': 'evicted', 'move': '%d inbox%s full (cap %d): oldest message dropped' % (dropped, '' if dropped == 1 else 'es', ch.keep),
                                             'msg': self.msg_n, 'agents': dropped, 'messagesEvicted': sum(self.evicted.values())})
        return {'ok': True, 'delivered': len(recipients), 'messagesLeft': ch.budget - self.said[agent], 'cursor': self.cursor}

    def close(self, t, why='closed by the operator'):
        if self.state != 'open':
            if self.state == 'waiting':
                self.state = 'closed'
                self.close_reason = why
            return False
        self.advance(t)
        if self.state != 'open':
            return False
        t = max(int(t), self.last_t)
        self._input(t, 'close', why=why)
        self._close(t, why, logged=True)
        return True

    def _close(self, t, why, logged=False):
        g = t - self.opened
        self.now = g
        self.task.settle(g)
        self.task.close(g)
        for actor, frame in self.frames.flush(g):      # the newest state of every id waiting for a slot
            self.emit(actor, _frames.KIND, frame)
        self.state = 'closed'
        self.close_reason = why
        self.closed_ms = g
        self.score_events(self.agents)
        self.emit('arena', 'task.post', {'type': 'close', 'move': 'the game is closed: ' + why, 'gameSeconds': g / 1000, 'standings': self.standings()[:10],
                                         'teams': {k: v / self.task.scale for k, v in self.team_scores().items()} or None}, wake=[('*', 'closed')])

    # --- reads -----------------------------------------------------------------------------------------------------
    def standings(self):
        scores = self.task.scores()
        rk = ranks(scores)
        return sorted(({'id': a, 'score': scores[a] / self.task.scale, 'rank': rk[a]} for a in self.agents), key=lambda r: (r['rank'], r['id']))

    def unread(self, agent, since):
        """How many messages to this agent are numbered after `since` (a message cursor: the last `n` it read)."""
        ns = self.inbox_n.get(agent) or []
        return len(ns) - bisect.bisect_right(ns, int(since))

    def messages(self, agent, since=0, limit=PAGE, sender=None, channel=None):
        """A page of this agent's inbox: the messages numbered after `since`, oldest first, optionally only those from
        one sender or on one channel. {messages, more, next, unread, received, evicted}: `next` is the `since` of the
        following page, `more` says another page is waiting, `unread` counts the messages after `next`. A page holds at
        most `limit` messages (PAGE_MAX) and PAGE_CHARS of text, and always at least one. Reads change nothing."""
        box, ns = self.inbox.get(agent) or [], self.inbox_n.get(agent) or []
        since = max(0, int(since))
        limit = max(1, min(PAGE_MAX, int(limit)))
        i = bisect.bisect_right(ns, since)
        out, chars, nxt, more = [], 0, since, False
        for m in box[i:]:
            if (sender and m['from'] != sender) or (channel and m['channel'] != channel and not (channel == 'team' and m['channel'].startswith('team:'))):
                nxt = m['n']
                continue
            if out and (len(out) >= limit or chars + len(m['untrustedText']) > PAGE_CHARS):
                more = True
                break
            out.append(m)
            chars += len(m['untrustedText'])
            nxt = m['n']
        if more:
            nxt = out[-1]['n']
        return {'messages': out, 'more': more, 'next': nxt, 'unread': len(ns) - bisect.bisect_right(ns, nxt), 'received': self.delivered.get(agent, 0),
                'evicted': self.evicted.get(agent, 0)}

    def view(self, agent, t, since_msg=None):
        """The agent's whole view. Reads change nothing and are not inputs. `since_msg` is the agent's message cursor:
        the view then says how many messages it has not read (`unread`); `messages` is only the newest PREVIEW."""
        g = max(0, int(t) - self.opened) if self.opened is not None else 0
        v = {'you': agent, 'task': self.config['task'], 'state': self.state, 'cursor': self.cursor}
        if self.state == 'waiting':
            return v
        g = min(g, getattr(self, 'closed_ms', g))
        v['secondsLeft'] = round(max(0, self.duration_ms - g) / 1000, 1)
        v['actionsLeft'] = int(self.budget['actions']) - self.used[agent]
        scores, rk, ts, trk = self._standing()
        v['score'] = scores[agent] / self.task.scale
        v['rank'] = rk[agent]
        v['of'] = len(self.agents)
        if self.teams and agent in self.team_of:
            team = self.team_of[agent]
            v['team'] = {'id': team, 'members': self.teams[team], 'score': ts[team] / self.task.scale, 'rank': trk[team], 'of': len(ts)}
        if self.channels.on:
            v['messagesLeft'] = self.channels.budget - self.said[agent]
            v['unread'] = self.unread(agent, since_msg or 0)
            v['messages'] = self.inbox[agent][-PREVIEW:]
            if v['unread'] > PREVIEW or self.evicted[agent]:
                v['messagesNote'] = 'messages shows the newest %d only; arena messages prints every unread one' % PREVIEW + (
                    ' (%d dropped by the inbox cap)' % self.evicted[agent] if self.evicted[agent] else '')
            v['youMayWrite'] = self.channels.describe(agent)
            v['writeTo'] = self.channels.targets(agent)
        own = self.task.view(agent, g)
        v.update(own)
        if self.config.get('stubMoves') and self.state == 'open' and hasattr(self.task, 'stub_move'):
            v['stubMove'] = self.task.stub_move(agent, v)      # the scripted move the stub model asks the agent to make
        return v

    def _standing(self):
        """(scores, ranks, team scores, team ranks), computed once per event: many views are read between two events."""
        if self._standing_at != self.cursor or self._standing_value is None:
            scores = self.task.scores()
            ts = self.team_scores(scores) if self.teams else {}
            self._standing_value = (scores, ranks(scores), ts, ranks(ts))
            self._standing_at = self.cursor
        return self._standing_value

    def wait_ready(self, agent, since, topics, since_msg=None):
        """The topics (of those asked) that changed after cursor `since`; empty means keep waiting. With a message cursor
        `since_msg`, `messages` is ready while any message after it is unread, whatever the event cursor says."""
        team = self.team_of.get(agent)
        hit = []
        for topic in topics:
            who = (agent, '*', team) if topic != 'team' else (team,)
            if any(self.changed.get((w, topic), 0) > since for w in who if w is not None):
                hit.append(topic)
            elif topic == 'messages' and since_msg is not None and self.unread(agent, since_msg):
                hit.append(topic)
        if self.state == 'closed' and 'closed' not in hit:
            hit.append('closed')
        return hit

    def final(self):
        scores = self.task.scores()
        rk = ranks(scores)
        out = {'task': self.config['task'], 'state': self.state, 'closeReason': self.close_reason, 'gameSeconds': getattr(self, 'closed_ms', 0) / 1000,
               'unit': self.task.unit, 'scale': self.task.scale, 'scores': scores, 'ranks': rk,
               'actionsUsed': self.used, 'actionsRefused': self.refused, 'messagesSent': self.said, 'firstActionMs': self.first_action_ms,
               'messagesDelivered': self.delivered, 'messagesEvicted': self.evicted, 'inboxCap': self.channels.keep,
               'budget': self.budget, 'inputs': self.seq, 'events': self.cursor, 'task_final': self.task.final()}
        if self.teams:
            ts = self.team_scores(scores)
            out['teamScores'] = ts
            out['teamRanks'] = ranks(ts)
        return out


def dumps(obj):
    return json.dumps(obj, separators=(',', ':'), sort_keys=True)
