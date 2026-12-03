"""Host-assigned order/time around a durably recorded, guest-only world.

The Edge and local WorldService can use this surface. This does not change the
pure built-in Engine, nor expose arbitrary guest runtime commands to an agent.
"""
from __future__ import annotations

import asyncio
import copy
import math
import time

from ..sequencer import RunClosed, validate_action
from .protocol import TOPICS
from .recording import RecordingPort


class GuestWorldSequencer:
    def __init__(self, recording: RecordingPort, replay_factory, *, clock=time.monotonic,
                 max_actions=1000, action_rate=20, action_burst=40):
        if not isinstance(recording, RecordingPort) or not callable(replay_factory):
            raise TypeError('guest sequencer requires a recorder and independent replay factory')
        if type(max_actions) is not int or not 1 <= max_actions <= 10000 \
                or type(action_rate) not in {int, float} or not math.isfinite(action_rate) or not 0 < action_rate <= 100 \
                or type(action_burst) is not int or not 1 <= action_burst <= 100:
            raise ValueError('invalid host world admission budget')
        self.recording, self.world = recording, recording.world
        self.replay_factory, self.clock = replay_factory, clock
        self.config = copy.deepcopy(self.world.config)
        self.agent_set = frozenset(self.config['agents'])
        self.team_of = {agent: team for team, members in self.config.get('teams', {}).items() for agent in members}
        self.lock = asyncio.Lock()
        self.changed = asyncio.Condition(self.lock)
        self.epoch = None
        self.failed = self.finished = False
        self.waiters = {}
        self.max_actions, self.action_rate, self.action_burst = max_actions, action_rate, action_burst
        self.admitted = dict.fromkeys(self.agent_set, 0)
        self.buckets = {agent: [float(action_burst), 0] for agent in self.agent_set}
        self._terminal = None
        self.ack = None

    def _healthy(self):
        if self.failed or self.world.failed or self.recording.failed:
            raise RunClosed('guest world failed; recording/result is incomplete')

    def _agent(self, agent):
        if agent not in self.agent_set:
            raise PermissionError('unknown world participant')

    def now(self):
        previous = self.world.projection['input'] if self.world.projection else None
        return max(previous['t'] if previous else 0, 0 if self.epoch is None else int((self.clock() - self.epoch) * 1000))

    async def initialize(self):
        async with self.changed:
            self._healthy()
            if self.world.projection is None:
                try:
                    await self.world.initialize()
                except BaseException:
                    self.failed = self.recording.failed = True
                    self.changed.notify_all()
                    raise

    async def _input(self, kind, **fields):
        self._healthy()
        record = {'seq': self.world.projection['seq'] + 1, 't': self.now(), 'k': kind, **fields}
        try:
            result = await self.world.apply(record)
            self.changed.notify_all()
            return result
        except BaseException:
            self.failed = self.recording.failed = True
            self.changed.notify_all()
            raise

    async def open(self):
        await self.initialize()
        async with self.changed:
            self._healthy()
            if self.epoch is not None or self.world.projection['state'] != 'waiting':
                raise RunClosed('guest world has already been opened or closed')
            self.epoch = self.clock()
            # Do not let another clock read move the opening away from t=0.
            try:
                await self.world.apply({'seq': 1, 't': 0, 'k': 'open'})
                self.changed.notify_all()
            except BaseException:
                self.failed = self.recording.failed = True
                self.changed.notify_all()
                raise

    async def _due(self):
        p = self.world.projection
        if p['state'] == 'open' and p['next_timer'] is not None and p['next_timer'] <= self.now():
            await self._input('tick')

    async def tick(self):
        async with self.changed:
            self._healthy()
            if self.world.projection is not None:
                await self._due()

    async def act(self, agent, body):
        body = validate_action(body)
        async with self.changed:
            self._healthy()
            self._agent(agent)
            if self.world.projection is None or self.world.projection['state'] != 'open' or self._terminal:
                raise RunClosed('guest world is closed')
            await self._due()
            if self.world.projection['state'] != 'open':
                raise RunClosed('guest world reached its time limit')
            now = self.now()
            tokens, last = self.buckets[agent]
            tokens = min(self.action_burst, tokens + (now - last) * self.action_rate / 1000)
            if tokens < 1 or self.admitted[agent] >= self.max_actions:
                raise OverflowError('host world action admission budget exhausted')
            self.buckets[agent] = [tokens - 1, now]
            self.admitted[agent] += 1
            result = (await self._input('act', agent=agent, body=body))['result']
            if type(result) is not dict or type(result.get('ok')) is not bool:
                self.failed = self.recording.failed = True
                raise RunClosed('world action returned an invalid result')
            return copy.deepcopy(result)

    async def view(self, agent):
        async with self.lock:
            self._healthy()
            self._agent(agent)
            return self.world.view(agent)

    async def describe(self):
        async with self.lock:
            self._healthy()
            if self.world.projection is None:
                raise RunClosed('guest world is not initialized')
            return copy.deepcopy(self.world.projection['description'])

    async def rules(self):
        return (await self.describe()).get('rules', '')

    async def health(self):
        async with self.lock:
            return {'ok': not (self.failed or self.world.failed or self.recording.failed),
                    'protocol': 'openswarm-http-v0', 'world_protocol': 'openswarm.guest-world.v1',
                    'state': self.world.projection['state'] if self.world.projection else 'waiting',
                    'replay_verified': self.finished}

    async def messages(self, agent, since=0, limit=50):
        if type(since) is not int or since < 0 or type(limit) is not int or not 1 <= limit <= 200:
            raise ValueError('invalid message page')
        async with self.lock:
            self._healthy()
            self._agent(agent)
            if self.world.projection is None:
                raise RunClosed('guest world is not initialized')
            mailbox = self.world.projection['mail'][agent]
            unread = [m for m in mailbox['messages'] if m['n'] > since]
            page, chars = [], 0
            for message in unread:
                if page and (len(page) >= limit or chars + len(message['untrustedText']) > 12000):
                    break
                page.append(message)
                chars += len(message['untrustedText'])
            return copy.deepcopy({'messages': page, 'more': len(page) < len(unread),
                'next': page[-1]['n'] if page else since, 'unread': len(unread) - len(page),
                'received': mailbox['received'], 'evicted': mailbox['evicted']})

    def _ready(self, agent, since, topics):
        p = self.world.projection
        if p is None:
            return False
        if p['state'] == 'closed':
            return True
        team = self.team_of.get(agent)
        return any(cursor > since and topic in topics and who in ((team,) if topic == 'team' else (agent, '*', team))
                   for who, topic, cursor in p['changed'])

    async def wait(self, agent, since, topics, timeout):
        if type(since) is not int or since < 0 or type(topics) is not list or not 1 <= len(topics) <= len(TOPICS) \
                or any(type(topic) is not str or topic not in TOPICS for topic in topics) \
                or type(timeout) not in {int, float} or not math.isfinite(timeout) or not 0 < timeout <= 25:
            raise ValueError('invalid bounded world wait')
        async with self.changed:
            self._healthy()
            self._agent(agent)
            if self.waiters.get(agent, 0) >= 2:
                raise OverflowError('agent already has two blocked waits')
            self.waiters[agent] = self.waiters.get(agent, 0) + 1
            try:
                async with asyncio.timeout(timeout):
                    while not self.failed and not self._ready(agent, since, topics):
                        await self.changed.wait()
            except TimeoutError:
                pass
            finally:
                self.waiters[agent] -= 1
            self._healthy()
            return self.world.view(agent)

    async def finish(self, why='operator stopped'):
        if type(why) is not str or not 1 <= len(why) <= 256:
            raise ValueError('invalid world finish reason')
        if self._terminal is None:
            self._terminal = asyncio.create_task(self._finish(why))
        # A disconnected admin request cannot abandon an already dispatched
        # replay or fabricate success; the supervisor retains/drains this task.
        return await asyncio.shield(self._terminal)

    async def _finish(self, why):
        try:
            async with self.changed:
                self._healthy()
                if self.world.projection is None or self.world.projection['state'] == 'waiting':
                    raise RunClosed('guest world must open before it can finish')
                await self._due()
                if self.world.projection['state'] == 'open':
                    await self._input('close', why=why)
            ack, final = await self.recording.finalize(self.replay_factory)
            async with self.changed:
                self.ack, self.finished = ack, True
                self.changed.notify_all()
                return copy.deepcopy(final)
        except BaseException:
            async with self.changed:
                self.failed = self.recording.failed = True
                self.changed.notify_all()
            raise

    async def drain(self):
        """Supervisor barrier before either world/replay guest is killed."""
        if self._terminal is not None:
            return await asyncio.shield(self._terminal)

    async def replication_head(self):
        raise ValueError('guest-world replication requires its sealed transcript protocol')

    async def replication_page(self, **params):
        raise ValueError('guest-world replication requires its sealed transcript protocol')
