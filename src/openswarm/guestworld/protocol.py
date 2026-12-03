"""Pure validation for guest world transitions. Guest output is never a fact."""
from __future__ import annotations

import hashlib
import re

from .bundle import canonical, decode

PROTOCOL = 'openswarm.guest-world.v1'
REQUEST_LIMIT = 32768
RESPONSE_LIMIT = 1 << 20
EVENT_LIMIT = 512
VIEW_LIMIT = 65536
AGENT = re.compile(r'[a-z0-9-]{1,40}/[a-z0-9-]{1,40}\Z')
TOPICS = ('open', 'closed', 'messages', 'mine', 'board', 'market', 'sites', 'occupancy', 'team')


def config(value, task):
    raw = canonical(value)
    value = decode(raw, maximum=REQUEST_LIMIT - 1024)
    if type(value) is not dict or value.get('task') != task or 'bundle' in value:
        raise ValueError('world configuration must name the pinned manifest')
    agents = value.get('agents')
    if type(agents) is not list or not 1 <= len(agents) <= 50 \
            or any(type(a) is not str or not AGENT.fullmatch(a) for a in agents) \
            or len(set(agents)) != len(agents):
        raise ValueError('world needs one to fifty unique infrastructure identities')
    teams = value.get('teams', {})
    if type(teams) is not dict or len(teams) > 50 or any(
            type(name) is not str or not re.fullmatch('[a-z0-9-]{1,40}', name)
            or type(members) is not list or not members or any(a not in agents for a in members)
            for name, members in teams.items()):
        raise ValueError('invalid bounded world teams')
    members = [a for names in teams.values() for a in names]
    if len(members) != len(set(members)):
        raise ValueError('an agent cannot belong to multiple world teams')
    return value


def input_record(value, *, seq, last_t, state, agents):
    value = decode(canonical(value), maximum=8192)
    if type(value) is not dict or type(value.get('seq')) is not int or value['seq'] != seq + 1 \
            or type(value.get('t')) is not int or not last_t <= value['t'] <= 86400000:
        raise ValueError('world input has a gap or invalid time')
    kind = value.get('k')
    keys = {'seq', 't', 'k'}
    if kind == 'open':
        if state != 'waiting' or value['t'] != 0:
            raise ValueError('world may open once at time zero')
    elif kind == 'act':
        keys |= {'agent', 'body'}
        if state != 'open' or value.get('agent') not in agents or type(value.get('body')) is not dict:
            raise ValueError('world action identity or state differs')
    elif kind == 'tick':
        if state != 'open':
            raise ValueError('world timer requires an open world')
    elif kind == 'close':
        keys |= {'why'}
        if state != 'open' or type(value.get('why')) is not str or len(value['why']) > 300:
            raise ValueError('invalid world close')
    else:
        raise ValueError('unknown world input')
    if set(value) != keys:
        raise ValueError('world input contains unexpected fields')
    return value


def request(number, operation, payload):
    if type(number) is not int or not 1 <= number <= 10000 or operation not in {'init', 'apply'}:
        raise ValueError('unknown world request')
    raw = canonical({'protocol': PROTOCOL, 'id': number, 'op': operation, 'payload': payload})
    decode(raw, maximum=REQUEST_LIMIT)
    return raw


def response(raw, *, request_raw, bundle_sha256, agents, previous_cursor, expected_input, teams=()):
    value = decode(raw, maximum=RESPONSE_LIMIT)
    req = decode(request_raw, maximum=REQUEST_LIMIT)
    if type(value) is not dict or set(value) != {'protocol', 'id', 'request_sha256', 'bundle_sha256', 'projection'} \
            or value['protocol'] != PROTOCOL or type(value['id']) is not int or value['id'] != req['id'] \
            or value['request_sha256'] != hashlib.sha256(request_raw).hexdigest() \
            or value['bundle_sha256'] != bundle_sha256:
        raise ValueError('world response is foreign or incomplete')
    p = value['projection']
    if type(p) is not dict or set(p) != {'input', 'seq', 'cursor', 'state', 'events', 'views', 'description', 'next_timer', 'final', 'result', 'mail', 'changed'} \
            or p['input'] != expected_input or p['state'] not in {'waiting', 'open', 'closed'}:
        raise ValueError('world projection shape or input differs')
    seq = 0 if expected_input is None else expected_input['seq']
    if expected_input is None and p['state'] != 'waiting' or \
            expected_input is not None and expected_input['k'] == 'close' and p['state'] != 'closed':
        raise ValueError('world lifecycle projection differs from its input')
    if expected_input is not None and p['state'] == 'waiting':
        raise ValueError('world cannot return to waiting after an input')
    if type(p['seq']) is not int or p['seq'] != seq or type(p['cursor']) is not int:
        raise ValueError('world sequence differs')
    events = p['events']
    if type(events) is not list or len(events) > EVENT_LIMIT or p['cursor'] != previous_cursor + len(events):
        raise ValueError('world event cursor or count differs')
    event_seq = seq - 1 if expected_input is not None and expected_input['k'] in {'act', 'close'} else seq
    for index, event in enumerate(events, previous_cursor + 1):
        if type(event) is not dict or not {'n', 'seq', 't', 'actor', 'kind', 'data'} <= set(event) \
                or set(event) - {'n', 'seq', 't', 'actor', 'kind', 'data', 'reason'} \
                or type(event['n']) is not int or event['n'] != index \
                or type(event['seq']) is not int or not event_seq <= event['seq'] <= seq \
                or type(event['t']) is not int or not 0 <= event['t'] <= (expected_input or {'t': 0})['t'] \
                or type(event['actor']) is not str or event['actor'] not in {*agents, 'arena'} \
                or type(event['kind']) is not str or not re.fullmatch(r'[a-zA-Z0-9_.-]{1,64}', event['kind']) \
                or type(event['data']) is not dict or len(canonical(event['data'])) > 8192:
            raise ValueError('invalid bounded world event')
        event_seq = event['seq']
    if type(p['views']) is not dict or set(p['views']) != set(agents):
        raise ValueError('world views do not match infrastructure identities')
    for agent, view in p['views'].items():
        if type(view) is not dict or len(canonical(view)) > VIEW_LIMIT or view.get('you') != agent \
                or type(view.get('cursor')) is not int or view.get('cursor') != p['cursor'] or view.get('state') != p['state']:
            raise ValueError('world view overwrites authoritative identity or progress')
    timer = p['next_timer']
    if timer is not None and (type(timer) is not int or not 0 <= timer <= 86460000):
        raise ValueError('world timer exceeds its bound')
    if type(p['changed']) is not list or len(p['changed']) > 1024:
        raise ValueError('world wake projection exceeds its bound')
    for item in p['changed']:
        if type(item) is not list or len(item) != 3 or type(item[0]) is not str \
                or item[0] not in {*agents, *teams, '*'} or item[1] not in TOPICS \
                or type(item[2]) is not int or not 0 <= item[2] <= p['cursor']:
            raise ValueError('world wake projection has a foreign identity or cursor')
    if type(p['mail']) is not dict or set(p['mail']) != set(agents):
        raise ValueError('world mailboxes do not match participants')
    for mailbox in p['mail'].values():
        if type(mailbox) is not dict or set(mailbox) != {'messages', 'received', 'evicted'} \
                or type(mailbox['messages']) is not list or len(mailbox['messages']) > 256 \
                or any(type(mailbox[k]) is not int or not 0 <= mailbox[k] <= 1000000 for k in ('received', 'evicted')) \
                or mailbox['received'] != mailbox['evicted'] + len(mailbox['messages']):
            raise ValueError('invalid bounded world mailbox')
        last = 0
        for message in mailbox['messages']:
            if type(message) is not dict or set(message) != {'n', 'from', 'channel', 'untrustedText'} \
                    or type(message['n']) is not int or not last < message['n'] <= 1000000 \
                    or message['from'] not in agents or type(message['channel']) is not str or len(message['channel']) > 128 \
                    or type(message['untrustedText']) is not str or len(message['untrustedText']) > 2048:
                raise ValueError('invalid world message')
            last = message['n']
    if type(p['description']) is not dict or len(canonical(p['description'])) > 8192 \
            or len(canonical(p['result'])) > 8192:
        raise ValueError('world description or action result exceeds its bound')
    if expected_input is not None and expected_input['k'] == 'act' and (
            type(p['result']) is not dict or type(p['result'].get('ok')) is not bool):
        raise ValueError('world action result lacks a boolean outcome')
    if p['state'] == 'closed':
        final = p['final']
        if type(final) is not dict or final.get('state') != 'closed' or type(final.get('inputs')) is not int or final.get('inputs') != seq \
                or type(final.get('events')) is not int or final.get('events') != p['cursor'] or type(final.get('scores')) is not dict \
                or set(final['scores']) != set(agents) or any(type(s) is not int or abs(s) >= 10**15 for s in final['scores'].values()) \
                or len(canonical(final)) > VIEW_LIMIT:
            raise ValueError('invalid unverified world final projection')
    elif p['final'] is not None:
        raise ValueError('world reported a final result before closure')
    return p
