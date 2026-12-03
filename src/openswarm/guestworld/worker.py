"""Fixed guest entrypoint. This module is never a host bundle execution API.

PID1 supplies an immutable bundle fd 4, private response pipe fd 3, and stdin.
stdout/stderr remain bounded untrusted diagnostic logs. All imports of bundle
source occur after the runtime confines this process as guest uid 1000.
"""
from __future__ import annotations

import hashlib
import importlib.util
import os
from pathlib import Path
import struct
import sys

from .bundle import MAX_BUNDLE, canonical, decode, validate
from .protocol import PROTOCOL, REQUEST_LIMIT, RESPONSE_LIMIT


def _confined():
    values = dict(line.split(':', 1) for line in Path('/proc/self/status').read_text().splitlines())
    if os.geteuid() != 1000 or values.get('NoNewPrivs', '').strip() != '1' \
            or values.get('Seccomp', '').strip() != '2' or int(values.get('CapEff', '1').strip(), 16):
        raise PermissionError('world worker requires the confined guest execution profile')


def _load(source):
    # Only reached by main after confinement. No archive parser or host extraction.
    directory = Path('/work/world-source')
    directory.mkdir(mode=0o700)
    for name, text in source['files'].items():
        fd = os.open(directory / name, os.O_WRONLY | os.O_CREAT | os.O_EXCL | os.O_NOFOLLOW, 0o400)
        with os.fdopen(fd, 'w') as stream:
            stream.write(text)
    module, class_name = source['manifest']['entry'].split(':')
    sys.path.append(str(directory))
    spec = importlib.util.spec_from_file_location('openswarm_bundle', directory / (module + '.py'))
    loaded = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(loaded)
    return getattr(loaded, class_name)


def _write(fd, raw):
    if len(raw) > RESPONSE_LIMIT:
        raise ValueError('world projection exceeds its bound')
    pending = memoryview(struct.pack('!I', len(raw)) + raw)
    while pending:
        pending = pending[os.write(fd, pending):]


def main():
    _confined()
    with os.fdopen(4, 'rb') as source_stream:
        bundle = validate(source_stream.read(MAX_BUNDLE + 1))
    task_class = _load(bundle)
    from openswarm.worlds import Engine, TASKS
    if bundle['manifest']['name'] in TASKS:
        raise ValueError('extension cannot replace a pinned built-in world')
    TASKS[bundle['manifest']['name']] = task_class
    engine = None
    events, emitted = [], []

    def event(item):
        if len(events) >= 512:
            raise ValueError('too many events in one world transition')
        events.append(item)

    for number in range(1, 10001):
        raw = sys.stdin.buffer.readline(REQUEST_LIMIT + 2)
        if not raw:
            return
        if not raw.endswith(b'\n'):
            raise ValueError('incomplete world request')
        raw = raw[:-1]
        req = decode(raw, maximum=REQUEST_LIMIT)
        if type(req) is not dict or set(req) != {'protocol', 'id', 'op', 'payload'} \
                or req['protocol'] != PROTOCOL or req['id'] != number:
            raise ValueError('foreign world request')
        events.clear()
        emitted.clear()
        record, result = None, None
        if req['op'] == 'init' and engine is None:
            payload = req['payload']
            if set(payload) != {'bundle_sha256', 'config'} or payload['bundle_sha256'] != bundle['sha256']:
                raise ValueError('world bundle differs')
            engine = Engine(payload['config'], on_input=emitted.append, on_event=event)
        elif req['op'] == 'apply' and engine is not None:
            record = req['payload']
            kind, t = record['k'], record['t']
            if kind == 'open':
                result = engine.open(t)
            elif kind == 'act':
                result = engine.act(t, record['agent'], record['body'])
            elif kind == 'tick':
                result = engine.tick(t)
            elif kind == 'close':
                result = engine.close(t, record['why'])
            else:
                raise ValueError('unknown world input')
            if emitted != [record]:
                raise ValueError('engine input differs from host ordered input')
        else:
            raise ValueError('world request out of order')
        # This is the only read schedule. Arbitrary client reads never call the
        # task, so a task with mutating view/final methods has reproducible calls.
        views = {agent: engine.view(agent, engine.last_t) for agent in engine.agents}
        description = {'task': engine.task.name, 'rules': engine.task.rules(),
                       'actions': engine.task.actions(), 'budget': engine.budget}
        final = engine.final() if engine.state == 'closed' else None
        projection = {'input': record, 'seq': engine.seq, 'cursor': engine.cursor, 'state': engine.state,
            'events': events, 'views': views, 'description': description, 'next_timer': engine.next_timer(),
            'final': final, 'result': result,
            'mail': {a: {'messages': engine.inbox[a], 'received': engine.delivered[a], 'evicted': engine.evicted[a]}
                     for a in engine.agents},
            'changed': sorted([who, topic, cursor] for (who, topic), cursor in engine.changed.items())}
        response = {'protocol': PROTOCOL, 'id': number, 'request_sha256': hashlib.sha256(raw).hexdigest(),
                    'bundle_sha256': bundle['sha256'], 'projection': projection}
        _write(3, canonical(response))


if __name__ == '__main__':
    try:
        main()
    except BaseException:
        os.write(2, b'guest world worker failed\n')
        raise SystemExit(1) from None
